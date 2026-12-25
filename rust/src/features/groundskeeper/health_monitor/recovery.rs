//! Auto-recovery of health_monitor.py: usage by part, diagnosis, slowing/pausing/easing parts, restart last resort.
use super::blocks::{facts, open_accessory, strip_stars, v};
use super::probe::{Values, NORMAL, PAUSED, SLOWED};
use super::{now, Monitor, TAG};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

pub const RECOVERABLE: [&str; 3] = ["bot_mb", "cpu", "free_pct"];
pub const RESTARTABLE: [&str; 2] = ["bot_mb", "cpu"];
pub const SETTLE: u64 = 3;
pub const MIN_SHARE: f64 = 0.2;
pub const ACTIONS: [(&str, &str); 9] = [
    ("relieved", "banned the heaviest user of"), ("slowed", "slowed"), ("paused", "paused"), ("restored", "eased"),
    ("resumed", "resumed by hand"), ("unknown", "found no part to slow"), ("restart", "restarted the bot"), ("gave_up", "hit the restart limit"),
    ("disk", "cleaned up disk space"),
];

pub fn action_text(action: &str) -> String {
    ACTIONS.iter().find(|(k, _)| *k == action).map(|(_, t)| t.to_string()).unwrap_or_else(|| action.to_string())
}

#[derive(Clone, Debug, Default)]
pub struct UsageRow {
    pub label: String,
    pub part: Option<String>,
    pub cpu: f64,
    pub mb: f64,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum PrevKey {
    Proc(u32),
    Thread(u64),
}

#[derive(Default, Clone, Debug)]
pub struct RecoveryState {
    pub over: u64,
    pub ok: u64,
    pub acted_at: u64,
    pub told: bool,
    /// Samples in a row with the disk over its limit, and when the disk was last cleaned up (urgent / hourly).
    pub disk_over: u64,
    pub disk_acted_at: f64,
    pub disk_routine_at: f64,
}

#[derive(Default)]
pub struct UsageState {
    pub rows: Vec<(String, UsageRow)>,
    pub prev: HashMap<PrevKey, f64>,
    pub prev_at: Option<f64>,
}

struct Acc {
    rows: Vec<(String, UsageRow)>,
    seen: HashMap<PrevKey, f64>,
    prev: HashMap<PrevKey, f64>,
    elapsed: f64,
}

impl Acc {
    fn add(&mut self, part: Option<String>, label: String, key: PrevKey, seconds: f64, mb: f64) {
        let k = part.clone().unwrap_or_else(|| label.clone());
        let i = match self.rows.iter().position(|(rk, _)| *rk == k) {
            Some(i) => i,
            None => {
                self.rows.push((k, UsageRow { label, part, cpu: 0.0, mb: 0.0 }));
                self.rows.len() - 1
            }
        };
        self.seen.insert(key, seconds);
        if self.elapsed > 0.0 {
            let default = if matches!(key, PrevKey::Thread(_)) { seconds } else { 0.0 };
            self.rows[i].1.cpu += (seconds - self.prev.get(&key).copied().unwrap_or(default)).max(0.0) / self.elapsed * 100.0;
        }
        self.rows[i].1.mb += mb;
    }
}

pub fn amount(row: &UsageRow, metric: &str) -> String {
    if metric == "cpu" { format!("{:.0}% CPU", row.cpu) } else { format!("{:.0} MB", row.mb) }
}

fn plural(n: f64) -> &'static str {
    if n != 1.0 { "s" } else { "" }
}

impl Monitor {
    /// `_child_groups`: [(part, label, pids)].
    fn child_groups(&self) -> Vec<(Option<String>, String, Vec<u32>)> {
        let own = self.probe.own_command();
        let gov = self.governor();
        self.probe.child_families().into_iter().map(|f| {
            let part = gov.part_for_command(&f.command, !own.is_empty() && f.command == own);
            let label = match part.as_ref().and_then(|p| gov.part(p)) {
                Some(p) => p.label,
                None => {
                    let first = f.command.split(' ').next().unwrap_or("");
                    let base = first.rsplit('/').next().unwrap_or("");
                    format!("{} (child process)", if base.is_empty() { "a child process" } else { base })
                }
            };
            (part, label, f.pids)
        }).collect()
    }

    /// `measure_usage`: CPU (% of a core since the last call) and memory (MB) by part of the bot.
    pub fn measure_usage(&self) {
        let t = super::mono();
        let gov = self.governor();
        let (prev, prev_at) = {
            let st = self.state.lock().unwrap();
            (st.usage.prev.clone(), st.usage.prev_at)
        };
        let mut acc = Acc { rows: vec![], seen: HashMap::new(), prev, elapsed: t - prev_at.unwrap_or(t) };
        for (part, label, pids) in self.child_groups() {
            for pid in pids {
                if let Some((secs, mb)) = self.probe.process_usage(pid) {
                    acc.add(part.clone(), label.clone(), PrevKey::Proc(pid), secs, mb);
                }
            }
        }
        for (tid, seconds) in self.probe.thread_cpu() {
            if let Some(part) = gov.part_for_thread(tid) {
                let label = gov.part(&part).map(|p| p.label).unwrap_or_else(|| part.clone());
                acc.add(Some(part), label, PrevKey::Thread(tid), seconds, 0.0);
            } else {
                let before = acc.prev.get(&PrevKey::Thread(tid)).copied().unwrap_or(seconds);
                if acc.elapsed > 0.0 && (seconds - before) / acc.elapsed >= 0.02 {
                    // `_blame_thread`: a named task thread belongs to the feature it runs (its part, else
                    // "<name> handlers"); handler and connection threads are "Slack connection and handlers"
                    let name = self.probe.thread_name(tid).unwrap_or_default().replace('-', "_");
                    let known = !name.is_empty() && !name.starts_with("tokio") && !name.starts_with("health_tee") && !name.starts_with("izies_pet") && !name.starts_with("main");
                    match known.then(|| gov.part(&name)).flatten() {
                        Some(p) => acc.add(Some(p.name.clone()), p.label, PrevKey::Thread(tid), seconds, 0.0),
                        None if known => acc.add(None, format!("{name} handlers"), PrevKey::Thread(tid), seconds, 0.0),
                        None => acc.add(None, "Slack connection and handlers".into(), PrevKey::Thread(tid), seconds, 0.0),
                    }
                } else {
                    acc.seen.insert(PrevKey::Thread(tid), seconds);
                }
            }
        }
        let mut st = self.state.lock().unwrap();
        st.usage.prev = acc.seen;
        st.usage.prev_at = Some(t);
        st.usage.rows = acc.rows;
    }

    /// `USAGE` as a list.
    pub fn usage_rows(&self) -> Vec<UsageRow> {
        self.state.lock().unwrap().usage.rows.iter().map(|(_, r)| r.clone()).collect()
    }

    /// `diagnose(metric)`: who is using the CPU ("cpu") or the memory ("mb"), biggest first.
    pub fn diagnose(&self, metric: &str) -> Vec<UsageRow> {
        let mut rows: Vec<(String, UsageRow)> = self.state.lock().unwrap().usage.rows.clone();
        if metric == "mb" {
            let gov = self.governor();
            for (module, mb) in self.probe.held_by_module() {
                let part = gov.part_for_module(&module);
                let label = match part.as_ref().and_then(|p| gov.part(p)) {
                    Some(p) => p.label,
                    None => format!("{} data", module.rsplit('.').next().unwrap_or(&module)),
                };
                let k = part.clone().unwrap_or_else(|| label.clone());
                match rows.iter_mut().find(|(rk, _)| *rk == k) {
                    Some((_, r)) => r.mb += mb,
                    None => rows.push((k, UsageRow { label, part, cpu: 0.0, mb })),
                }
            }
        }
        let mut out: Vec<UsageRow> = rows.into_iter().map(|(_, r)| r).filter(|r| if metric == "cpu" { r.cpu } else { r.mb } > 0.0).collect();
        out.sort_by(|a, b| {
            let (x, y) = if metric == "cpu" { (a.cpu, b.cpu) } else { (a.mb, b.mb) };
            y.partial_cmp(&x).unwrap_or(std::cmp::Ordering::Equal)
        });
        out
    }

    /// `_stop_children`: ends the child processes of one part.
    pub fn stop_children(&self, part: &str) -> usize {
        let pids: Vec<u32> = self.child_groups().into_iter().filter(|(o, ..)| o.as_deref() == Some(part)).flat_map(|(_, _, p)| p).collect();
        self.probe.stop_processes(&pids);
        pids.len()
    }

    /// `_record`: appends to the recovery history (last 20) and saves it.
    pub fn record(&self, action: &str, reason: &str, part: Option<&str>) {
        {
            let mut st = self.state.lock().unwrap();
            let mut m = Map::new();
            m.insert("at".into(), json!(now()));
            m.insert("action".into(), json!(action));
            m.insert("reason".into(), json!(reason));
            if let Some(p) = part {
                m.insert("part".into(), json!(p));
            }
            st.recoveries.push(m);
            let n = st.recoveries.len();
            if n > 20 {
                st.recoveries.drain(..n - 20);
            }
        }
        if let Err(e) = self.save_settings() {
            println!("{TAG} couldn't save {}: {e}", self.state_file);
        }
    }

    /// `_announce`: one recovery step posted with an "Open log" button (and "Resume now" for `resume`).
    pub fn announce(&self, line: &str, values: &Values, reason: &str, resume: Option<&str>) {
        println!("{TAG} {}{}", strip_stars(line), if reason.is_empty() { String::new() } else { format!(" ({reason})") });
        let mut buttons = vec![open_accessory()];
        if let Some(r) = resume {
            buttons.insert(0, json!({"type": "button", "action_id": "health_resume", "value": r, "text": {"type": "plain_text", "text": "Resume now"}}));
        }
        let blocks = vec![
            json!({"type": "section", "text": {"type": "mrkdwn", "text": format!("{line}{}", if reason.is_empty() { String::new() } else { format!("\n{reason}") })}}),
            json!({"type": "actions", "elements": buttons}),
            facts(values, ""),
        ];
        if let Err(e) = self.post(&blocks, &strip_stars(format!("{line} {reason}").trim())) {
            println!("{TAG} couldn't post the recovery step: {e}");
        }
    }

    /// `note`: a one-line notice from another part of the bot.
    pub fn note(&self, line: &str) -> Result<(), String> {
        self.post(&[json!({"type": "section", "text": {"type": "mrkdwn", "text": line}})], &strip_stars(line)).map(|_| ()).map_err(|e| e.to_string())
    }

    fn restore_all(&self, values: &Values, why: &str) {
        let gov = self.governor();
        for part in gov.limited() {
            gov.set_level(&part.name, NORMAL, "");
            self.record("resumed", why, Some(&part.name));
            self.announce(&format!("*Auto-recovery:* {} is back to full speed ({why})", part.label), values, "", None);
        }
    }

    fn ease(&self, values: &Values) -> Option<&'static str> {
        let gov = self.governor();
        let parts = gov.limited();
        if parts.is_empty() {
            self.state.lock().unwrap().recovery.ok = 0;
            return None;
        }
        let part = parts.iter().min_by(|a, b| a.since.partial_cmp(&b.since).unwrap_or(std::cmp::Ordering::Equal)).unwrap().clone();
        let restore_after = {
            let mut st = self.state.lock().unwrap();
            st.recovery.ok += 1;
            (st.recovery.ok, st.settings.num("restore_after"))
        };
        let wait = restore_after.1 * (2u64.pow(part.trips.saturating_sub(1).min(3)).min(8)) as f64;
        if (restore_after.0 as f64) < wait {
            return None;
        }
        self.state.lock().unwrap().recovery.ok = 0;
        gov.set_level(&part.name, part.level - 1, &part.reason);
        let level_now = gov.part(&part.name).map(|p| p.level).unwrap_or(part.level - 1);
        let text = if level_now != 0 { "running again, slowed down" } else { "back to full speed" };
        self.record("restored", text, Some(&part.name));
        self.announce(&format!("*Auto-recovery:* {} is {text}", part.label), values, "", if level_now != 0 { Some(&part.name) } else { None });
        Some("restored")
    }

    /// `recover`: called with every sample. Returns the step taken.
    pub fn recover(&self, values: &Values, problems: &[(String, String)]) -> Option<&'static str> {
        let (auto, recover_after, limit) = {
            let st = self.state.lock().unwrap();
            (st.settings.switch("auto_recover"), st.settings.num("recover_after"), st.settings.num("max_restarts_per_hour"))
        };
        if !auto {
            self.state.lock().unwrap().recovery = RecoveryState::default();
            self.restore_all(values, "auto-recovery was switched off");
            return None;
        }
        let keys: Vec<&str> = RECOVERABLE.iter().copied().filter(|k| problems.iter().any(|(p, _)| p == k)).collect();
        if keys.is_empty() {
            {
                let mut st = self.state.lock().unwrap();
                st.recovery.over = 0;
                st.recovery.acted_at = 0;
                st.recovery.told = false;
            }
            return self.ease(values);
        }
        let over = {
            let mut st = self.state.lock().unwrap();
            st.recovery.ok = 0;
            st.recovery.over += 1;
            let r = &st.recovery;
            if (r.over as f64) < recover_after || (r.acted_at != 0 && r.over - r.acted_at < SETTLE) {
                return None;
            }
            let over = r.over;
            st.recovery.acted_at = over;
            over
        };
        let _ = over;
        let metric = if keys[0] == "cpu" { "cpu" } else { "mb" };
        let reason = keys.iter().map(|k| strip_stars(&problems.iter().find(|(p, _)| p == k).unwrap().1)).collect::<Vec<_>>().join("; ");
        let ranked = self.diagnose(metric);
        let sum: f64 = ranked.iter().map(|r| if metric == "cpu" { r.cpu } else { r.mb }).sum();
        let total = (if metric == "cpu" { v(values, "cpu") } else { v(values, "bot_mb") }).max(sum).max(1.0);
        let gov = self.governor();
        for row in &ranked {
            let share = if metric == "cpu" { row.cpu } else { row.mb } / total;
            let Some(part) = row.part.as_deref().and_then(|p| gov.part(p)) else { continue };
            if share < MIN_SHARE {
                continue;
            }
            let ceiling = if part.pausable && !self.never_pause.lock().unwrap().contains(&part.name) { PAUSED } else { SLOWED };
            if part.level >= ceiling {
                continue;
            }
            let relief = match gov.relieve(&part.name, &reason) {
                Ok(r) => r,
                Err(e) => {
                    println!("{TAG} {} relief failed: {e}", part.name);
                    None
                }
            };
            if let Some(relief) = relief {
                self.record("relieved", &reason, Some(&part.name));
                self.announce(&format!("*Auto-recovery:* {} is using {}; {relief}", part.label, amount(row, metric)), values, &reason, None);
                return Some("relieved");
            }
            let level = part.level + 1;
            gov.set_level(&part.name, level, &reason);
            let (action, line) = if level == PAUSED {
                self.stop_children(&part.name);
                ("paused", format!("*Auto-recovery:* paused {}; slowing it down wasn't enough (still {})", part.label, amount(row, metric)))
            } else {
                ("slowed", format!("*Auto-recovery:* slowed down {}, which is using {}", part.label, amount(row, metric)))
            };
            self.record(action, &reason, Some(&part.name));
            self.announce(&line, values, &reason, Some(&part.name));
            return Some(action);
        }
        let top = {
            let t = ranked.iter().take(3).map(|r| format!("{} {}", r.label, amount(r, metric))).collect::<Vec<_>>().join(", ");
            if t.is_empty() { "nothing stands out".to_string() } else { t }
        };
        if limit > 0.0 && keys.iter().any(|k| RESTARTABLE.contains(k)) {
            let t = now();
            let recent = self.state.lock().unwrap().recoveries.iter().filter(|r| r.get("action").and_then(Value::as_str) == Some("restart") && t - r.get("at").and_then(Value::as_f64).unwrap_or(0.0) < 3600.0).count();
            if (recent as f64) < limit {
                self.record("restart", &reason, None);
                self.announce(&format!("*Auto-recovery:* restarting the bot as a last resort; no part left to slow down (biggest: {top})"), values, &reason, None);
                self.probe.restart_self();
                return Some("restart");
            }
            let told = std::mem::replace(&mut self.state.lock().unwrap().recovery.told, true);
            if !told {
                self.record("gave_up", &reason, None);
                self.announce(&format!("*Auto-recovery:* not restarting the bot, the limit of {} automatic restart{} an hour is used up (biggest: {top})", super::blocks::fmt_g(limit), plural(limit)), values, &reason, None);
                return Some("gave_up");
            }
            return None;
        }
        let told = std::mem::replace(&mut self.state.lock().unwrap().recovery.told, true);
        if !told {
            self.record("unknown", &reason, None);
            self.announce(&format!("*Auto-recovery:* couldn't pin this on a part I can slow down (biggest: {top})"), values, &reason, None);
            return Some("unknown");
        }
        None
    }

    /// `_confirm_restart`: after an automatic restart, the first sample of the new process says how it went.
    pub fn confirm_restart(&self, values: &Values) {
        let last = {
            let mut st = self.state.lock().unwrap();
            let Some(last) = st.recoveries.last_mut() else { return };
            let at = last.get("at").and_then(Value::as_f64).unwrap_or(0.0);
            if last.get("action").and_then(Value::as_str) != Some("restart") || last.get("confirmed").and_then(Value::as_bool).unwrap_or(false) || now() - at > 900.0 {
                return;
            }
            last.insert("confirmed".into(), json!(true));
            true
        };
        let _ = last;
        let _ = self.save_settings();
        let still = self.problems(values);
        let line = format!("*Auto-recovery:* the bot is back after its restart{}", if still.is_empty() { " and under its limits" } else { ", but still over a limit" });
        let reason = still.iter().map(|(_, p)| strip_stars(p)).collect::<Vec<_>>().join("; ");
        self.announce(&line, values, &reason, None);
    }
}

#[allow(dead_code)]
fn _unused() -> u8 {
    let _ = NORMAL;
    0
}

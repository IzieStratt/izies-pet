//! Health monitor (`helpers/health_monitor.py`): watches the bot's resources and its log output and posts to a
//! Slack channel when something is wrong (config.yaml `health_monitor:`, overridden by what is saved from `/iz log`).
//!
//! * Every `interval_seconds` it samples the bot's memory (itself plus child processes), its CPU, the machine's
//!   free memory and disk. A limit crossed for `sustain` samples in a row posts an alert with meters and charts,
//!   and again when it recovers.
//! * Auto-recovery slows, then pauses, the part of the bot (see `governor`) that is eating the CPU or memory.
//! * Disk care (see `disk`): the bot's cleaners run every hour, and urgently when the disk stays over its limit.
//! * ERROR/CRITICAL log lines and "... failed" lines are batched and posted once a minute, deduplicated.
//! * Everything posted and every log line goes through `redact()`.
//! * `/iz log` opens a modal (full for the admin, read-only stats for everyone else when `public_log`).
//!
//! Differences from Python, all forced by the language: stdout/stderr are not teed (Rust's `println!` cannot be
//! intercepted), so the error parser is fed from the `log` crate lines through `logging::set_line_hooks` and
//! plain `println!` output is neither redacted nor parsed; `_held_by_module` (module-level Python data) and the
//! frame-based thread blame have no Rust equivalent; the chart text uses a built-in bitmap font instead of
//! Pillow's bundled TrueType font.
pub mod blocks;
pub mod chart;
pub mod disk;
pub mod errors;
pub mod modal;
pub mod probe;
pub mod pyjson;
pub mod recovery;
pub mod redact;
pub mod tee;
#[cfg(test)]
mod tests;

use crate::framework::{Ctx, IzAccess, Registry};
use crate::slack::api::{Auth, FileUpload, SlackApiExt, SlackError, UploadFile};
use errors::{ErrState, LineParser};
use probe::{GovernorApi, Probe, ProcFs, Values};
use recovery::{RecoveryState, UsageState};
use redact::Redactor;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const TAG: &str = "[health]";
pub const SAR_CACHE_SECONDS: f64 = 300.0;
pub const WATCHDOG_EVERY: f64 = 30.0;
pub const WATCHDOG_STALE: f64 = 300.0;
pub const WATCHDOG_NOTICE_EVERY: f64 = 3600.0;

pub fn now() -> f64 {
    crate::framework::globals::now_secs()
}

/// Monotonic seconds (`time.monotonic()`).
pub fn mono() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64() + 1000.0
}

pub fn escape_amp(t: &str) -> String {
    t.replace('&', "&amp;")
}
pub fn escape(t: &str) -> String {
    t.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// One editable number: `SETTINGS[key]`.
#[derive(Clone, Debug)]
pub struct Spec {
    pub key: &'static str,
    pub label: &'static str,
    pub unit: &'static str,
    pub default: f64,
    pub min: f64,
    pub max: f64,
    pub decimals: bool,
}

pub const SWITCHES: [(&str, &str); 4] = [
    ("public_log", "Let everyone open /iz log (read-only: no errors, chart or settings)"),
    ("auto_recover", "Recover automatically (slow down or pause the part causing it)"),
    ("resource_alerts", "Post resource alerts"),
    ("error_reports", "Post error reports"),
];

#[derive(Clone, Debug)]
pub struct Settings {
    nums: Vec<(&'static str, f64)>,
    /// Keys whose value came from the state file as a JSON integer (Python keeps the int until it is edited).
    ints: Vec<&'static str>,
    switches: Vec<(&'static str, bool)>,
}

impl Settings {
    pub fn num(&self, key: &str) -> f64 {
        self.nums.iter().find(|(k, _)| *k == key).map(|(_, v)| *v).unwrap_or(0.0)
    }
    pub fn set_num(&mut self, key: &str, v: f64) {
        self.ints.retain(|k| *k != key);
        if let Some(s) = self.nums.iter_mut().find(|(k, _)| *k == key) {
            s.1 = v;
        }
    }
    pub fn switch(&self, key: &str) -> bool {
        self.switches.iter().find(|(k, _)| *k == key).map(|(_, v)| *v).unwrap_or(false)
    }
    pub fn set_switch(&mut self, key: &str, v: bool) {
        if let Some(s) = self.switches.iter_mut().find(|(k, _)| *k == key) {
            s.1 = v;
        }
    }
    pub fn to_json(&self) -> Map<String, Value> {
        let mut m = Map::new();
        for (k, v) in &self.nums {
            m.insert((*k).into(), if self.ints.contains(k) { json!(*v as i64) } else { json!(v) });
        }
        for (k, v) in &self.switches {
            m.insert((*k).into(), json!(v));
        }
        m
    }
}

/// `float(_config.get(key) or default)`.
fn cfg_num(cfg: &Value, key: &str, default: f64) -> f64 {
    let v = cfg.get(key);
    let n = match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    };
    if n == 0.0 { default } else { n }
}

pub struct State {
    pub settings: Settings,
    pub thresholds: HashMap<&'static str, f64>,
    pub recoveries: Vec<Map<String, Value>>,
    pub history: VecDeque<(f64, Values)>,
    pub usage: UsageState,
    pub recovery: RecoveryState,
    pub heartbeat: Option<f64>,
    pub watchdog_noticed: Option<f64>,
}

#[derive(Default)]
struct MonitorSlot(Mutex<Option<Arc<Monitor>>>);

pub struct Monitor {
    pub app: Ctx,
    pub enabled: bool,
    pub channel_id: String,
    pub interval: u64,
    pub error_flush: u64,
    pub chart_hours: f64,
    pub state_file: String,
    pub specs: Vec<Spec>,
    pub never_pause: Mutex<HashSet<String>>,
    pub sar_dir: String,
    pub(crate) redactor: Redactor,
    pub(crate) probe: Arc<dyn Probe>,
    governor: Mutex<Arc<dyn GovernorApi>>,
    pub(crate) state: Mutex<State>,
    pub(crate) errors: Mutex<ErrState>,
    pub(crate) parsers: [Mutex<LineParser>; 2],
    sar: Mutex<(f64, Vec<(f64, Values)>)>,
}

impl Monitor {
    pub fn new(app: Ctx) -> Arc<Monitor> {
        Self::with(app, Arc::new(ProcFs::default()), Redactor::from_env())
    }

    pub fn with(app: Ctx, probe: Arc<dyn Probe>, redactor: Redactor) -> Arc<Monitor> {
        let cfg: Value = app.cfg.section("health_monitor").and_then(|v| serde_json::to_value(v).ok()).unwrap_or(Value::Null);
        let c = |k: &str, d: f64| cfg_num(&cfg, k, d);
        let sv = |k: &str| cfg.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        let specs = vec![
            Spec { key: "bot_memory_mb", label: "Bot memory limit", unit: "MB", default: c("bot_memory_mb", 900.0), min: 50.0, max: 2048.0, decimals: false },
            Spec { key: "cpu_percent", label: "Bot CPU limit", unit: "% of a core", default: c("cpu_percent", 90.0), min: 5.0, max: 1200.0, decimals: false },
            Spec { key: "min_free_memory_percent", label: "Alert when free memory drops below", unit: "%", default: c("min_free_memory_percent", 15.0), min: 1.0, max: 90.0, decimals: false },
            Spec { key: "disk_percent", label: "Disk limit", unit: "% used", default: c("disk_percent", 90.0), min: 10.0, max: 100.0, decimals: false },
            Spec { key: "sustain", label: "Minutes over a limit before alerting", unit: "samples", default: c("sustain", 3.0), min: 1.0, max: 60.0, decimals: false },
            Spec { key: "alert_cooldown_minutes", label: "Minutes between new resource alerts", unit: "min", default: c("alert_cooldown_seconds", 3600.0) / 60.0, min: 1.0, max: 1440.0, decimals: false },
            Spec { key: "recover_after", label: "Minutes over a limit before auto-recovering", unit: "samples", default: c("recover_after", 5.0), min: 1.0, max: 120.0, decimals: false },
            Spec { key: "restore_after", label: "Minutes back under the limits before easing a part back", unit: "samples", default: c("restore_after", 10.0), min: 1.0, max: 720.0, decimals: false },
            Spec { key: "max_restarts_per_hour", label: "Last resort: bot restarts per hour (0 = never restart)", unit: "restarts", default: c("max_restarts_per_hour", 0.0), min: 0.0, max: 20.0, decimals: false },
            Spec { key: "error_cooldown_minutes", label: "Minutes before the same error is posted again", unit: "min", default: c("error_cooldown_seconds", 1800.0) / 60.0, min: 1.0, max: 1440.0, decimals: false },
        ];
        let truthy = |k: &str| match cfg.get(k) {
            None => true,
            Some(Value::Bool(b)) => *b,
            Some(Value::Null) => false,
            Some(Value::Number(n)) => n.as_f64() != Some(0.0),
            Some(Value::String(s)) => !s.is_empty(),
            Some(_) => true,
        };
        let settings = Settings { nums: specs.iter().map(|s| (s.key, s.default)).collect(), ints: vec![], switches: SWITCHES.iter().map(|(k, _)| (*k, truthy(k))).collect() };
        let interval = (cfg.get("interval_seconds").and_then(Value::as_f64).filter(|v| *v != 0.0).unwrap_or(60.0) as u64).max(10);
        let never: HashSet<String> = match cfg.get("never_pause").and_then(Value::as_array) {
            Some(a) if !a.is_empty() => a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
            _ => HashSet::new(),
        };
        let m = Monitor {
            enabled: !matches!(cfg.get("enabled"), Some(Value::Bool(false))),
            channel_id: sv("channel_id").unwrap_or_default(),
            interval,
            error_flush: cfg.get("error_flush_seconds").and_then(Value::as_i64).filter(|v| *v != 0).unwrap_or(60) as u64,
            chart_hours: c("chart_hours", 6.0),
            state_file: sv("state_file").unwrap_or_else(|| "health_monitor_state.json".into()),
            specs,
            never_pause: Mutex::new(never),
            sar_dir: "/var/log/sysstat".into(),
            redactor,
            probe,
            governor: Mutex::new(Arc::new(probe::RealGovernor)),
            state: Mutex::new(State {
                settings,
                thresholds: HashMap::new(),
                recoveries: vec![],
                history: VecDeque::new(),
                usage: UsageState::default(),
                recovery: RecoveryState::default(),
                heartbeat: None,
                watchdog_noticed: None,
            }),
            errors: Mutex::new(ErrState::default()),
            parsers: [Mutex::new(LineParser::default()), Mutex::new(LineParser::default())],
            sar: Mutex::new((0.0, vec![])),
            app,
        };
        m.state.lock().unwrap().history = VecDeque::with_capacity(16);
        m.load_settings();
        Arc::new(m)
    }

    /// The monitor of this app (created on first use), so other features can call `report_render`, `note`, ...
    pub fn for_app(app: &Ctx) -> Arc<Monitor> {
        let slot = app.globals.ext::<MonitorSlot>();
        let mut g = slot.0.lock().unwrap();
        g.get_or_insert_with(|| Monitor::new(app.clone())).clone()
    }

    /// What Python's `_held_by_module` would sum for this module's own containers: the sample history
    /// (tuple 56 + float 24 + a 12-key dict 640 + 12 floats 288 + deque slot 8 per sample) and the recent errors.
    pub fn held_mb(&self) -> f64 {
        let samples = self.state.lock().unwrap().history.len() as f64;
        let errors = self.errors.lock().unwrap().recent.len() as f64;
        (samples * 1016.0 + errors * 700.0) / 1024.0 / 1024.0
    }

    pub fn governor(&self) -> Arc<dyn GovernorApi> {
        self.governor.lock().unwrap().clone()
    }
    pub fn set_governor(&self, g: Arc<dyn GovernorApi>) {
        *self.governor.lock().unwrap() = g;
    }

    pub fn history_capacity(&self) -> usize {
        (24.0 * 3600.0 / self.interval as f64) as usize
    }

    pub fn redact(&self, text: &str) -> String {
        self.redactor.redact(text)
    }

    pub fn sync_thresholds(&self) {
        let mut st = self.state.lock().unwrap();
        let s = &st.settings;
        let t: HashMap<&'static str, f64> = [("bot_mb", s.num("bot_memory_mb")), ("cpu", s.num("cpu_percent")), ("free_pct", s.num("min_free_memory_percent")), ("disk_pct", s.num("disk_percent"))].into_iter().collect();
        st.thresholds = t;
    }

    /// `_load_settings`.
    pub fn load_settings(&self) {
        match std::fs::read_to_string(&self.state_file) {
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                Ok(saved) => {
                    let mut st = self.state.lock().unwrap();
                    if let Some(obj) = saved.as_object() {
                        for (k, v) in obj {
                            if let Some(n) = v.as_f64().filter(|_| self.specs.iter().any(|s| s.key == k)) {
                                st.settings.set_num(k, n);
                                if v.is_i64() {
                                    if let Some(spec) = self.specs.iter().find(|s| s.key == k) {
                                        st.settings.ints.push(spec.key);
                                    }
                                }
                            } else if SWITCHES.iter().any(|(s, _)| s == k) {
                                st.settings.set_switch(k, match v { Value::Bool(b) => *b, Value::Null => false, Value::Number(n) => n.as_f64() != Some(0.0), Value::String(s) => !s.is_empty(), _ => true });
                            }
                        }
                    }
                    st.recoveries = saved.get("recoveries").and_then(Value::as_array).map(|a| a.iter().filter_map(|r| r.as_object()).filter(|r| r.contains_key("at") && r.contains_key("action")).cloned().collect()).unwrap_or_default();
                }
                Err(e) => println!("{TAG} couldn't read {}: {e}", self.state_file),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => println!("{TAG} couldn't read {}: {e}", self.state_file),
        }
        self.sync_thresholds();
    }

    /// `_save_settings`: `{**_settings, "recoveries": RECOVERIES}`.
    pub fn save_settings(&self) -> std::io::Result<()> {
        let st = self.state.lock().unwrap();
        let mut m = st.settings.to_json();
        m.insert("recoveries".into(), Value::Array(st.recoveries.iter().cloned().map(Value::Object).collect()));
        drop(st);
        write_json_ascii(&self.state_file, &Value::Object(m))
    }

    // --- sampling -------------------------------------------------------------------------------------

    pub fn sample(&self) -> Values {
        self.probe.sample()
    }

    /// `current()`: the latest sample (taking one if the monitor hasn't yet).
    pub fn current(&self) -> Values {
        let last = self.state.lock().unwrap().history.back().map(|(_, v)| v.clone());
        last.unwrap_or_else(|| self.sample())
    }

    /// `chart_history`: free memory from sysstat for the whole window, then this process's samples.
    pub fn chart_history(&self, hours: f64, at: Option<f64>) -> Vec<(f64, Values)> {
        let now_ = at.unwrap_or_else(now);
        let start = now_ - hours * 3600.0;
        let sar: Vec<(f64, Values)> = {
            let mut c = self.sar.lock().unwrap();
            if now_ - c.0 > SAR_CACHE_SECONDS {
                c.0 = now_;
                c.1 = self.read_sar(now_);
            }
            c.1.iter().filter(|(t, _)| start <= *t).cloned().collect()
        };
        let own: Vec<(f64, Values)> = self.state.lock().unwrap().history.iter().filter(|(t, _)| *t >= start).cloned().collect();
        let first_own = own.first().map(|(t, _)| *t).unwrap_or(now_);
        let mut out: Vec<(f64, Values)> = sar.into_iter().filter(|(t, _)| *t < first_own).collect();
        out.extend(own);
        out
    }

    fn read_sar(&self, now_: f64) -> Vec<(f64, Values)> {
        use chrono::{Datelike, TimeZone, Utc};
        let mut points = vec![];
        for t in [now_, now_ - 86400.0] {
            let Some(day) = Utc.timestamp_opt(t as i64, 0).single() else { continue };
            let path = format!("{}/sa{:02}", self.sar_dir, day.day());
            if !std::path::Path::new(&path).exists() {
                continue;
            }
            match run_sadf(&path) {
                Ok(text) => match serde_json::from_str::<Value>(&text) {
                    Ok(doc) => points.extend(parse_sar(&doc)),
                    Err(e) => println!("{TAG} couldn't read {path}: {e}"),
                },
                Err(e) => println!("{TAG} couldn't read {path}: {e}"),
            }
        }
        points.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        points
    }

    // --- posting --------------------------------------------------------------------------------------

    /// `_post`: the channel message, joining the channel when the bot isn't in it.
    pub fn post(&self, blocks: &[Value], text: &str) -> Result<Value, SlackError> {
        post_to(&self.app, &self.channel_id, blocks, &self.redact(text))
    }

    /// `_post_bounded`: `post` on its own thread, waiting at most `wait` seconds. `Ok(None)` when it is still running.
    pub fn post_bounded(&self, blocks: &[Value], text: &str, wait: f64) -> Result<Option<Value>, String> {
        let (app, channel, text, blocks) = (self.app.clone(), self.channel_id.clone(), self.redact(text), blocks.to_vec());
        bounded(wait, move || post_to(&app, &channel, &blocks, &text).map_err(|e| e.to_string()))
    }

    // --- /iz log --------------------------------------------------------------------------------------

    /// "admin", "viewer" (read-only) or None. `user` must be the id Slack put in the payload.
    pub fn may_open(&self, user: &str) -> Option<&'static str> {
        if !user.is_empty() && self.app.is_admin(user) {
            return Some("admin");
        }
        if !user.is_empty() && self.state.lock().unwrap().settings.switch("public_log") { Some("viewer") } else { None }
    }

    pub fn open_log_modal(self: &Arc<Self>, trigger_id: &str, admin: bool) -> Result<(), SlackError> {
        let values = self.current();
        let opened = self.app.api.bot("views.open", json!({"trigger_id": trigger_id, "view": self.modal(&values, None, admin)}))?;
        if !admin {
            return Ok(());
        }
        let view_id = opened.pointer("/view/id").and_then(Value::as_str).unwrap_or("").to_string();
        let m = self.clone();
        let run = move || {
            if let Err(e) = m.add_chart(&view_id, &values) {
                println!("{TAG} modal chart failed: {e}");
            }
        };
        if cfg!(test) { run() } else { std::thread::spawn(run); }
        Ok(())
    }

    fn add_chart(&self, view_id: &str, values: &Values) -> Result<(), SlackError> {
        let history = self.chart_history(self.chart_hours, None);
        let limits = |k: &str| self.threshold(k);
        let png = chart::render_chart(&history, self.chart_hours, &[], &limits, now());
        let file_id = self.upload_chart(png, "resource usage")?;
        for attempt in 0..16 {
            match self.app.api.bot("views.update", json!({"view_id": view_id, "view": self.modal(values, file_id.as_deref(), true)})) {
                Ok(_) => return Ok(()),
                Err(e) => {
                    let s = e.to_string();
                    if attempt == 15 || !(s.contains("invalid_blocks") || s.contains("invalid_arguments")) {
                        return Err(e);
                    }
                    self.app.shutdown.sleep(Duration::from_millis(300));
                }
            }
        }
        Ok(())
    }

    fn upload_chart(&self, png: Vec<u8>, title: &str) -> Result<Option<String>, SlackError> {
        let up = FileUpload { files: vec![UploadFile { filename: "health.png".into(), title: Some(title.into()), data: png, ..Default::default() }], ..Default::default() };
        let r = self.app.api.upload_file(&Auth::Bot, &up)?;
        let id = r.pointer("/file/id").or_else(|| r.pointer("/files/0/id")).and_then(Value::as_str).map(str::to_string);
        Ok(id)
    }

    /// `save_from_modal`: `Some(errors)` (block id -> message) when something is wrong.
    pub fn save_from_modal(&self, view: &Value) -> Option<Map<String, Value>> {
        let state = view.pointer("/state/values").cloned().unwrap_or(json!({}));
        let mut errors = Map::new();
        for spec in &self.specs {
            let raw = state.pointer(&format!("/set_{}/value/value", spec.key)).and_then(Value::as_str);
            let number = raw.and_then(|r| r.trim().parse::<f64>().ok()).filter(|n| spec.min <= *n && *n <= spec.max);
            match number {
                Some(n) => self.state.lock().unwrap().settings.set_num(spec.key, n),
                None => {
                    errors.insert(format!("set_{}", spec.key), json!(format!("pick a number from {} to {}", blocks::fmt_g(spec.min), blocks::fmt_g(spec.max))));
                }
            }
        }
        if !errors.is_empty() {
            return Some(errors);
        }
        let chosen: HashSet<String> = state.pointer("/switches/value/selected_options").and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|o| o.get("value").and_then(Value::as_str).map(str::to_string)).collect()).unwrap_or_default();
        {
            let mut st = self.state.lock().unwrap();
            for (key, _) in SWITCHES {
                st.settings.set_switch(key, chosen.contains(key));
            }
        }
        self.sync_thresholds();
        if let Err(e) = self.save_settings() {
            println!("{TAG} couldn't save {}: {e}", self.state_file);
        }
        None
    }

    // --- watchdog -------------------------------------------------------------------------------------

    /// One watchdog pass; true when it raised the alarm. `at` is monotonic seconds.
    pub fn watchdog_check(&self, at: Option<f64>) -> bool {
        let t = at.unwrap_or_else(mono);
        let hb = {
            let mut st = self.state.lock().unwrap();
            let hb = st.heartbeat;
            if !stale(hb, t, WATCHDOG_STALE) || !may_notice(st.watchdog_noticed, t, WATCHDOG_NOTICE_EVERY) {
                return false;
            }
            st.watchdog_noticed = Some(t);
            hb.unwrap()
        };
        let minutes = (t - hb) / 60.0;
        eprintln!("{TAG} watchdog: the health monitor loop hasn't run for {minutes:.0} minutes");
        let line = format!("*Health watchdog:* the monitor loop hasn't run for {minutes:.0} minutes; alerts and auto-recovery are stalled");
        if let Err(e) = self.post_bounded(&[json!({"type": "section", "text": {"type": "mrkdwn", "text": line}})], &blocks::strip_stars(&line), 10.0) {
            eprintln!("{TAG} watchdog couldn't post: {}", self.redact(&e));
        }
        true
    }

    // --- the loop -------------------------------------------------------------------------------------

    /// `run_health_monitor` until shutdown (disabled: just waits, so the tee stays up).
    pub fn run_loop(&self, ctx: &crate::framework::tasks::TaskCtx) {
        if !self.enabled {
            while !ctx.sleep_secs(3600.0) {}
            return;
        }
        let mut ls = LoopState { next_flush: now() + self.error_flush as f64, ..Default::default() };
        self.state.lock().unwrap().heartbeat = Some(mono());
        self.sample(); // primes the CPU counters
        loop {
            if ctx.sleep_secs(self.interval as f64) {
                return;
            }
            self.tick(&mut ls);
        }
    }

    /// One pass of `run_health_monitor` after its sleep.
    pub fn tick(&self, ls: &mut LoopState) {
        self.state.lock().unwrap().heartbeat = Some(mono());
        if let Err(e) = self.sample_and_alert(ls) {
            println!("{TAG} sample/alert failed: {e}");
        }
        let values = { let last = self.state.lock().unwrap().history.back().map(|(_, v)| v.clone()); last.unwrap_or_else(|| self.sample()) };
        self.measure_usage();
        if !ls.confirmed {
            ls.confirmed = true;
            self.confirm_restart(&values);
        }
        let problems = self.problems(&values);
        self.recover(&values, &problems);
        self.care_for_disk(&values, &problems, now());
        if now() >= ls.next_flush {
            ls.next_flush = now() + self.error_flush as f64;
            if let Err(e) = self.flush_errors() {
                println!("{TAG} error report failed: {e}");
            }
        }
    }

    fn sample_and_alert(&self, ls: &mut LoopState) -> Result<(), String> {
        let values = self.sample();
        let at = now();
        {
            let mut st = self.state.lock().unwrap();
            st.history.push_back((at, values.clone()));
            let cap = self.history_capacity().max(1);
            while st.history.len() > cap {
                st.history.pop_front();
            }
        }
        let problems = self.problems(&values);
        ls.streak.retain(|k, _| problems.iter().any(|(p, _)| p == k));
        for (k, _) in &problems {
            *ls.streak.entry(k.clone()).or_insert(0) += 1;
        }
        let (sustain, alerts_on, cooldown_min) = {
            let st = self.state.lock().unwrap();
            (st.settings.num("sustain"), st.settings.switch("resource_alerts"), st.settings.num("alert_cooldown_minutes"))
        };
        let sustained: Vec<(String, String)> = problems.iter().filter(|(k, _)| ls.streak[k] as f64 >= sustain).cloned().collect();
        let is_new = sustained.iter().any(|(k, _)| !ls.active.contains(k));
        if alerts_on && is_new && (now() - ls.last_alert > cooldown_min * 60.0 || ls.active.is_empty()) {
            self.post_status(&values, &sustained, &[])?;
            ls.last_alert = now();
        }
        let recovered: Vec<String> = blocks::METERS.iter().map(|(k, _)| k.to_string()).filter(|k| ls.active.contains(k) && !problems.iter().any(|(p, _)| p == k)).collect();
        for (k, _) in &sustained {
            ls.active.insert(k.clone());
        }
        for k in &recovered {
            ls.active.remove(k);
        }
        if alerts_on && !recovered.is_empty() {
            self.post_status(&values, &[], &recovered)?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct LoopState {
    pub streak: HashMap<String, u64>,
    pub active: HashSet<String>,
    pub last_alert: f64,
    pub confirmed: bool,
    pub next_flush: f64,
}

pub fn stale(heartbeat: Option<f64>, now_: f64, limit: f64) -> bool {
    matches!(heartbeat, Some(h) if now_ - h > limit)
}

pub fn may_notice(last: Option<f64>, now_: f64, every: f64) -> bool {
    last.map(|l| now_ - l >= every).unwrap_or(true)
}

/// Runs `f` on its own thread and waits at most `wait` seconds: `Ok(None)` when it is still running,
/// `Err` when it failed in time.
pub fn bounded(wait: f64, f: impl FnOnce() -> Result<Value, String> + Send + 'static) -> Result<Option<Value>, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new().name("health-post".into()).spawn(move || {
        let _ = tx.send(f());
    }).map_err(|e| e.to_string())?;
    match rx.recv_timeout(Duration::from_secs_f64(wait)) {
        Ok(Ok(v)) => Ok(Some(v)),
        Ok(Err(e)) => Err(e),
        Err(_) => {
            println!("{TAG} a post to the health channel is taking over {}s; not waiting for it", blocks::fmt_g(wait));
            Ok(None)
        }
    }
}

pub fn post_to(app: &Ctx, channel: &str, blocks: &[Value], text: &str) -> Result<Value, SlackError> {
    let params = json!({"channel": channel, "text": text, "blocks": blocks, "unfurl_links": false, "unfurl_media": false});
    match app.api.bot("chat.postMessage", params.clone()) {
        Err(e) if e.to_string().contains("not_in_channel") => {
            app.api.bot("conversations.join", json!({"channel": channel}))?;
            app.api.bot("chat.postMessage", params)
        }
        other => other,
    }
}

/// `json.dump(obj, f, indent=2)` via a temp file.
pub fn write_json_ascii(path: &str, value: &Value) -> std::io::Result<()> {
    let tmp = format!("{path}.tmp");
    std::fs::write(&tmp, pyjson::dumps(value))?;
    std::fs::rename(tmp, path)
}

fn run_sadf(path: &str) -> Result<String, String> {
    use std::io::Read;
    let mut child = std::process::Command::new("sadf").args(["-j", path, "--", "-u", "-r"]).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).spawn().map_err(|e| e.to_string())?;
    let mut out = child.stdout.take().ok_or("no stdout")?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let text = reader.join().unwrap_or_default();
                return if status.success() { Ok(text) } else { Err(format!("sadf exited with {status}")) };
            }
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let _ = child.kill();
                return Err("sadf timed out".into());
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// Python's `round(x, digits)`: correctly rounded from the exact binary value (ties to even on the decimal string).
pub fn round_to(x: f64, digits: usize) -> f64 {
    format!("{:.*}", digits, x).parse().unwrap_or(x)
}

/// `parse_sar`: `[(epoch, {"free_pct": %})]` from `sadf -j` output (sar's CPU is the host's, so it is not read).
pub fn parse_sar(doc: &Value) -> Vec<(f64, Values)> {
    let mut out = vec![];
    let empty = vec![];
    for host in doc.pointer("/sysstat/hosts").and_then(Value::as_array).unwrap_or(&empty) {
        for stat in host.get("statistics").and_then(Value::as_array).unwrap_or(&empty) {
            let stamp = stat.get("timestamp").cloned().unwrap_or(json!({}));
            let (Some(d), Some(t)) = (stamp.get("date").and_then(Value::as_str), stamp.get("time").and_then(Value::as_str)) else { continue };
            let Ok(dt) = chrono::NaiveDateTime::parse_from_str(&format!("{d} {t}"), "%Y-%m-%d %H:%M:%S") else { continue };
            let at = dt.and_utc().timestamp() as f64;
            let mut point = Values::new();
            if let Some(used) = stat.pointer("/memory/memused-percent").and_then(Value::as_f64) {
                point.insert("free_pct".into(), round_to(100.0 - used, 2));
            }
            if !point.is_empty() {
                out.push((at, point));
            }
        }
    }
    out
}

/// Called by other features: a one-line notice into the health channel (`health_monitor.note`).
pub fn note(app: &Ctx, line: &str) -> Result<(), String> {
    Monitor::for_app(app).note(line)
}

/// `health_monitor.report_error`.
pub fn report_error(app: &Ctx, title: &str, detail: &str, source: &str) {
    Monitor::for_app(app).report_error(title, detail, source);
}

/// `governor` installs itself here so the monitor can slow and pause its parts.
pub fn set_governor(app: &Ctx, g: Arc<dyn GovernorApi>) {
    Monitor::for_app(app).set_governor(g);
}

pub fn register(reg: &mut Registry) {
    let app = reg.app();
    let m = Monitor::for_app(&app);
    {
        let held = m.clone();
        probe::register_held("src.helpers.health_monitor", move || held.held_mb());
    }

    {
        let m = m.clone();
        reg.iz_command("log", "log - Bot health: how the bot is doing (the admin also gets errors, limits and settings)", IzAccess::Anyone, move |app, cmd, _args, respond| {
            let Some(role) = m.may_open(&cmd.user_id) else {
                return respond.text(&app.cfg.permission_denied_message());
            };
            if let Err(e) = m.open_log_modal(&cmd.trigger_id, role == "admin") {
                respond.text(&format!("couldn't open the log: `{}`", m.redact(&e.to_string())));
            }
        });
    }
    {
        let m = m.clone();
        reg.action("health_open_log", move |app, i| {
            let user = i.user_id();
            let Some(role) = m.may_open(user) else {
                let _ = app.api.bot("chat.postEphemeral", json!({"channel": i.channel_id(), "user": user, "text": app.cfg.permission_denied_message()}));
                return;
            };
            if let Err(e) = m.open_log_modal(i.trigger_id(), role == "admin") {
                log::warn!("health_open_log failed: {e}");
            }
        });
    }
    {
        let m = m.clone();
        reg.action("health_resume", move |app, i| {
            let user = i.user_id();
            let name = i.action_value();
            let ephemeral = |text: String| {
                let _ = app.api.bot("chat.postEphemeral", json!({"channel": i.channel_id(), "user": user, "text": text}));
            };
            if !app.is_admin(user) {
                return ephemeral(app.cfg.permission_denied_message());
            }
            let gov = m.governor();
            let Some(part) = gov.part(name).filter(|p| p.level != probe::NORMAL) else {
                return ephemeral("that part is already running at full speed".into());
            };
            gov.set_level(name, probe::NORMAL, "");
            {
                let mut st = m.state.lock().unwrap();
                st.recovery.over = 0;
                st.recovery.acted_at = 0;
            }
            m.record("resumed", "by hand", Some(name));
            m.announce(&format!("*Auto-recovery:* {} is back to full speed (resumed by <@{user}>)", part.label), &m.current(), "", None);
        });
    }
    {
        let m = m.clone();
        reg.view("health_settings", move |app, i| {
            if !app.is_admin(i.payload.pointer("/user/id").and_then(Value::as_str).unwrap_or("")) {
                let msg: String = app.cfg.permission_denied_message().chars().take(150).collect();
                return Some(json!({"response_action": "errors", "errors": {"switches": msg}}));
            }
            if let Some(errors) = m.save_from_modal(i.view()) {
                return Some(json!({"response_action": "errors", "errors": errors}));
            }
            let saved = m.state.lock().unwrap().settings.to_json();
            println!("{TAG} limits saved: {}", pyjson::dumps_compact(&Value::Object(saved)));
            None
        });
    }

    // install(): redact logs, feed the error parser, start the monitor and its watchdog
    {
        let m = m.clone();
        reg.task("health-monitor", move |ctx| {
            // the redact filter is installed either way; the error parser only when enabled. Not in tests: it
            // would swallow the test harness's own output.
            let tee = if cfg!(test) { None } else { tee::install(&m, m.enabled) };
            m.run_loop(&ctx);
            if let Some(t) = tee {
                t.uninstall();
            }
        });
    }
    {
        let m = m.clone();
        reg.task("health-watchdog", move |ctx| {
            if !m.enabled {
                return;
            }
            loop {
                if ctx.sleep_secs(WATCHDOG_EVERY) {
                    return;
                }
                m.watchdog_check(None);
            }
        });
    }
}

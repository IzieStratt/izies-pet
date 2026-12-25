//! `src/stalkers/eepy.py` (`EepyPoster`), `shared.set_eepy_status` / `clear_eepy_status`, and the `eepy` `/iz`
//! command plus the `eepy_confirm` button (`commands/quote.py`).
use crate::framework::tasks::Shutdown;
use crate::features::groundskeeper::health_monitor::report_error;
use crate::framework::{Ctx, IzAccess, Registry};
use crate::slack::api::SlackApiExt;
use chrono::{DateTime, Datelike, Duration as ChronoDuration, NaiveDate, TimeZone, Timelike};
use crate::tz::Tz;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

/// `shared.set_eepy_status(text=None, emoji=None)`.
pub fn set_eepy_status(app: &Ctx, text: Option<&str>, emoji: Option<&str>) -> bool {
    let c = &app.cfg;
    if !c.bool_at("eepy_status.enabled", true) {
        return false;
    }
    let status_text = match text {
        Some(t) => t.to_string(),
        None => c.string_or("eepy_status.text", "izie go eepy"),
    };
    let status_emoji = match emoji {
        Some(e) => e.to_string(),
        None => c.string_or("eepy_status.emoji", ":sleeping:"),
    };
    let target = {
        let u = c.string_or("slack.userid", "");
        if u.is_empty() { app.admin_user() } else { u }
    };
    let status_text = crate::features::stalkers::clamp_status_text(&status_text);
    match app.api.user_form("users.profile.set", json!({"user": target, "profile": {"status_text": status_text, "status_emoji": status_emoji}})) {
        Ok(_) => true,
        Err(e) => {
            report_error(app, "eepy status failed", &e.to_string(), "eepy");
            println!("Error setting eepy Slack status: {e}");
            false
        }
    }
}

/// `shared.clear_eepy_status()`.
pub fn clear_eepy_status(app: &Ctx) -> bool {
    set_eepy_status(app, Some(""), Some(""))
}

/// `shared._EEPY_POSTER`.
#[derive(Default)]
pub struct EepySlot(pub Mutex<Option<Arc<EepyPoster>>>);

#[derive(Default)]
struct St {
    last_sent_date: Option<String>,
    last_auto_status_date: Option<String>,
}

pub struct EepyPoster {
    app: Ctx,
    st: Mutex<St>,
    pub eepy_time: String,
    pub channel: Option<String>,
    message_template: String,
    pub tz: Tz,
    pub timezone_name: String,
    hour: u32,
    minute: u32,
    auto_status_enabled: bool,
    auto_status_time: String,
    auto_status_hour: u32,
    auto_status_minute: u32,
    status_off: (u32, u32),
    school_status_enabled: bool,
    school_status: (u32, u32),
    school_status_text: String,
    school_status_emoji: String,
    pub status_holidays: HashSet<String>,
    pub state_file: Mutex<String>,
    stop: super::stalkers::StopFlag,
}

impl EepyPoster {
    pub fn new(app: Ctx) -> EepyPoster {
        Self::with_state_file(app, "eepy_state.json")
    }

    pub fn with_state_file(app: Ctx, state_file: &str) -> EepyPoster {
        let c = &app.cfg;
        let eepy_time = c.string_or("settings.eepy_time", "8:30PM");
        let (tz, tzname) = super::stalkers::central_timezone(c);
        let (hour, minute) = parse_clock_default(&eepy_time, (20, 30));
        let channel = Some(c.string_or("slack.izie_noms_channel", "")).filter(|s| !s.is_empty()).or_else(|| Some(c.string_or("slack.channel", "")).filter(|s| !s.is_empty()));
        let auto_time = c.string_or("eepy_status.auto_time", &eepy_time);
        let parse_or = parse_clock_default;
        let auto = parse_or(&auto_time, (hour, minute));
        let status_off = parse_or(&c.string_or("eepy_status.status_off_time", "6:00AM"), (6, 0));
        let school = parse_or(&c.string_or("eepy_status.school_status_time", "9:00AM"), (9, 0));
        let eepy = (hour, minute);
        let enabled = super::stalkers::yaml_truthy(c.setting("eepy_enabled"), true);
        app.globals.update_toggles(|t| t.eepy_poster_enabled = enabled);
        let p = EepyPoster {
            st: Mutex::new(St::default()),
            eepy_time,
            channel,
            message_template: c.string_or("messages.eepy_time_message", "{admin_mention} it's time for eepy :3"),
            tz,
            timezone_name: tzname,
            hour: eepy.0,
            minute: eepy.1,
            auto_status_enabled: c.bool_at("eepy_status.auto_enabled", true),
            auto_status_time: auto_time.clone(),
            auto_status_hour: auto.0,
            auto_status_minute: auto.1,
            status_off,
            school_status_enabled: c.bool_at("eepy_status.school_status_enabled", true),
            school_status: school,
            school_status_text: c.string_or("eepy_status.school_status_text", "in school"),
            school_status_emoji: c.string_or("eepy_status.school_status_emoji", ":coffee:"),
            status_holidays: c.str_list_at("eepy_status.holidays").into_iter().collect(),
            state_file: Mutex::new(state_file.to_string()),
            stop: Default::default(),
            app: app.clone(),
        };
        p.load_state();
        p
    }

    pub fn enabled(&self) -> bool {
        self.app.globals.toggles().eepy_poster_enabled
    }

    fn load_state(&self) {
        let path = self.state_file.lock().unwrap().clone();
        if !std::path::Path::new(&path).exists() {
            return;
        }
        match super::stalkers::read_json_py(&path) {
            Ok(Some(d)) => {
                let mut st = self.st.lock().unwrap();
                if let Some(s) = d.get("last_sent_date").and_then(Value::as_str) {
                    st.last_sent_date = Some(s.to_string());
                }
                if let Some(s) = d.get("last_auto_status_date").and_then(Value::as_str) {
                    st.last_auto_status_date = Some(s.to_string());
                }
            }
            Ok(None) => {}
            Err(e) => println!("Error reading {path}: {e}"),
        }
    }

    fn save_state(&self, st: &St) {
        let path = self.state_file.lock().unwrap().clone();
        let body = json!({"last_sent_date": st.last_sent_date, "last_auto_status_date": st.last_auto_status_date});
        if let Err(e) = std::fs::write(&path, body.to_string()) {
            println!("Error writing {path}: {}", super::stalkers::py_io_error(&e, &path));
        }
    }

    pub fn last_sent_date(&self) -> Option<String> {
        self.st.lock().unwrap().last_sent_date.clone()
    }

    /// `_build_message`.
    pub fn build_message(&self) -> String {
        let admin = self.app.admin_user();
        let mention = if admin.is_empty() { "@admin".to_string() } else { format!("<@{admin}>") };
        let base = crate::config::py_format(&self.message_template, &[("admin_mention", &mention)]);
        if !admin.is_empty() && !base.contains(&format!("<@{admin}>")) {
            return format!("{mention} {base}");
        }
        base
    }

    fn post_eepy(&self, local_date: NaiveDate) -> bool {
        let Some(channel) = &self.channel else {
            println!("Eepy skipped: no Slack channel configured.");
            return false;
        };
        let text = self.build_message();
        let r = self.app.api.bot("chat.postMessage", json!({
            "channel": channel,
            "text": text,
            "blocks": [
                {"type": "section", "text": {"type": "mrkdwn", "text": text}},
                {"type": "actions", "elements": [
                    {"type": "button", "text": {"type": "plain_text", "text": "i go slep"}, "action_id": "eepy_confirm"}
                ]},
            ],
            "unfurl_links": false,
            "unfurl_media": false,
        }));
        match r {
            Ok(_) => {
                println!("Posted eepy message for {} to {channel}", local_date.format("%Y-%m-%d"));
                true
            }
            Err(e) => {
                report_error(&self.app, "eepy post failed", &e.to_string(), "eepy");
                println!("Error posting eepy message: {e}");
                false
            }
        }
    }

    /// `send_now()` (`/iz eepy`).
    pub fn send_now(&self) -> bool {
        let today = chrono::Utc::now().with_timezone(&self.tz).date_naive();
        if self.post_eepy(today) {
            let mut st = self.st.lock().unwrap();
            st.last_sent_date = Some(today.format("%Y-%m-%d").to_string());
            self.save_state(&st);
            return true;
        }
        false
    }

    pub fn stop(&self) {
        self.stop.set();
    }

    /// `_is_school_day`.
    pub fn is_school_day(&self, day: NaiveDate) -> bool {
        day.weekday().num_days_from_monday() < 5 && !self.status_holidays.contains(&day.format("%Y-%m-%d").to_string())
    }

    /// `self.auto_status_enabled`: `/iz config auto_eepy` flips it through the shared `EepyInfo`.
    fn auto_enabled(&self) -> bool {
        match &*self.app.globals.ext::<crate::framework::stalker_hooks::StalkerThreads>().eepy.lock().unwrap() {
            Some(i) => i.auto_status_enabled,
            None => self.auto_status_enabled,
        }
    }

    /// The fields `/iz config` shows (`shared._EEPY_POSTER`).
    pub fn info(&self) -> crate::framework::stalker_hooks::EepyInfo {
        crate::framework::stalker_hooks::EepyInfo { eepy_time: self.eepy_time.clone(), auto_status_time: self.auto_status_time.clone(), auto_status_enabled: self.auto_status_enabled }
    }

    /// `_status_events(day)`: (hour, minute, event).
    pub fn status_events(&self, day: NaiveDate) -> Vec<(u32, u32, &'static str)> {
        if !self.is_school_day(day) {
            return vec![];
        }
        let mut ev = vec![(self.status_off.0, self.status_off.1, "off")];
        if self.school_status_enabled {
            ev.push((self.school_status.0, self.school_status.1, "school"));
        }
        ev.push((16, 0, "off"));
        if self.auto_enabled() {
            ev.push((self.auto_status_hour, self.auto_status_minute, "eepy"));
        }
        ev
    }

    fn apply_status_event(&self, event: &str) -> bool {
        match event {
            "school" => set_eepy_status(&self.app, Some(&self.school_status_text), Some(&self.school_status_emoji)),
            "eepy" => set_eepy_status(&self.app, None, None),
            _ => clear_eepy_status(&self.app),
        }
    }

    fn at(&self, day: NaiveDate, h: u32, m: u32) -> Option<DateTime<Tz>> {
        self.tz.from_local_datetime(&day.and_hms_opt(h, m, 0)?).earliest()
    }

    /// Seconds until the next eepy post or status change after `now` (the first half of a loop pass).
    pub fn seconds_until_next_event(&self, now: DateTime<Tz>) -> f64 {
        let today = now.date_naive();
        let mut next_eepy = self.at(today, self.hour, self.minute).unwrap_or(now);
        if next_eepy <= now {
            next_eepy += ChronoDuration::days(1);
        }
        let mut next_status: Option<DateTime<Tz>> = None;
        for off in 0..3 {
            let day = today + ChronoDuration::days(off);
            for (h, m, _) in self.status_events(day) {
                if let Some(c) = self.at(day, h, m) {
                    if c > now && next_status.map(|n| c < n).unwrap_or(true) {
                        next_status = Some(c);
                    }
                }
            }
        }
        let next_event = match next_status {
            Some(s) => next_eepy.min(s),
            None => next_eepy,
        };
        (next_event - now).num_milliseconds() as f64 / 1000.0
    }

    /// The second half of a loop pass: act when the clock matches.
    pub fn fire(&self, now: DateTime<Tz>) {
        let today = now.date_naive();
        let key = today.format("%Y-%m-%d").to_string();
        let mut st = self.st.lock().unwrap();
        if now.hour() == self.hour && now.minute() == self.minute && st.last_sent_date.as_deref() != Some(&key) && self.post_eepy(today) {
            st.last_sent_date = Some(key);
            self.save_state(&st);
        }
        drop(st);
        for (h, m, ev) in self.status_events(today) {
            if now.hour() == h && now.minute() == m {
                self.apply_status_event(ev);
            }
        }
    }

    pub fn run(&self, shutdown: &Shutdown) {
        println!("Eepy poster thread started ({} {}) -> {}", self.eepy_time, self.timezone_name, self.channel.clone().unwrap_or_else(|| "None".into()));
        let gov = crate::framework::tasks::TaskCtx { name: "eepy".into(), shutdown: shutdown.clone(), globals: self.app.globals.clone() };
        while !self.stop.is_set() && !shutdown.is_set() {
            super::groundskeeper::governor::checkpoint_ctx(&gov, "izies_pet::features::eepy", "eepy", "the eepy poster", true);
            if !self.enabled() {
                if self.stop.wait(300.0, shutdown) {
                    return;
                }
                continue;
            }
            let now = chrono::Utc::now().with_timezone(&self.tz);
            let secs = self.seconds_until_next_event(now);
            // `_stop.wait(...)` waking early because of stop() still runs the checks below, like Python.
            if secs > 0.0 && self.stop.wait(secs, shutdown) && shutdown.is_set() {
                return;
            }
            let now = chrono::Utc::now().with_timezone(&self.tz);
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.fire(now))).is_err() {
                println!("Error in eepy loop: panic");
            }
        }
    }
}

/// `parse_clock_time(value, default=...)`.
fn parse_clock_default(value: &str, default: (u32, u32)) -> (u32, u32) {
    let v = value.trim().to_uppercase();
    let (body, pm) = if let Some(b) = v.strip_suffix("PM") {
        (b.to_string(), Some(true))
    } else if let Some(b) = v.strip_suffix("AM") {
        (b.to_string(), Some(false))
    } else {
        (v.clone(), None)
    };
    let parts: Vec<&str> = body.split(':').collect();
    if parts.len() != 2 {
        return default;
    }
    let (Ok(mut h), Ok(m)) = (parts[0].trim().parse::<i64>(), parts[1].trim().parse::<i64>()) else { return default };
    match pm {
        Some(true) if h != 12 => h += 12,
        Some(false) if h == 12 => h = 0,
        _ => {}
    }
    if (0..=23).contains(&h) && (0..=59).contains(&m) { (h as u32, m as u32) } else { default }
}

pub fn register(reg: &mut Registry) {
    let app = reg.app();
    let poster = Arc::new(EepyPoster::new(app.clone()));
    *app.globals.ext::<EepySlot>().0.lock().unwrap() = Some(poster.clone());
    app.globals.ext::<crate::framework::stalker_hooks::StalkerThreads>().set_eepy(Some(poster.info()));
    {
        let p = poster.clone();
        reg.task("eepy-poster", move |ctx| p.run(&ctx.shutdown));
    }

    // @app.action("eepy_confirm")
    reg.action("eepy_confirm", |app, i| {
        if !app.is_admin(i.user_id()) {
            app.webhook.post(i.response_url(), &json!({"replace_original": false, "response_type": "ephemeral", "text": app.cfg.permission_denied_message()}));
            return;
        }
        let (tz, _) = super::stalkers::central_timezone(&app.cfg);
        let now = chrono::Utc::now().with_timezone(&tz);
        let pressed_at = now.format("%I:%M %p").to_string();
        let pressed_at = pressed_at.trim_start_matches('0');
        let text = format!("izie go eepy {pressed_at}");
        set_eepy_status(app, None, None);
        app.webhook.post(i.response_url(), &json!({"replace_original": true, "text": text, "blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": text}}]}));
    });

    reg.iz_command("eepy", "eepy - resend the eepy message now", IzAccess::Admin, |app, _cmd, _args, respond| {
        let Some(p) = app.globals.ext::<EepySlot>().0.lock().unwrap().clone() else {
            return respond.text("❌ Eepy poster not initialized.");
        };
        if p.send_now() {
            let target = p.channel.clone().unwrap_or_else(|| "configured channel".into());
            respond.text(&format!("✅ Resent the eepy message to <#{target}>."));
        } else {
            respond.text("❌ Failed to resend the eepy message.");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::TestApp;

    const CFG: &str = "slack:\n  userid: UADMIN\n  channel: CMAIN\n  izie_noms_channel: CNOMS\nmessages:\n  eepy_time_message: \"{admin_mention} it's time for eepy :3\"\neepy_status:\n  text: eepy\n  emoji: ':zz:'\n  holidays: ['2026-09-15']\n";

    fn poster(extra: &str) -> (TestApp, Arc<EepyPoster>) {
        let t = TestApp::new(&format!("{CFG}{extra}"), |_| {});
        let p = Arc::new(EepyPoster::with_state_file(t.app.clone(), &tmp("none")));
        (t, p)
    }

    fn tmp(name: &str) -> String {
        let d = std::env::temp_dir().join(format!("eepy-test-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_file(&d);
        d.to_string_lossy().into_owned()
    }

    /// tests/test_stalkers.py::TestEepyPoster
    #[test]
    fn school_day_excludes_weekends_and_configured_holidays() {
        let (_t, p) = poster("");
        assert!(p.is_school_day(NaiveDate::from_ymd_opt(2026, 9, 14).unwrap()));
        assert!(!p.is_school_day(NaiveDate::from_ymd_opt(2026, 9, 15).unwrap()));
        assert!(!p.is_school_day(NaiveDate::from_ymd_opt(2026, 9, 19).unwrap()));
    }

    #[test]
    fn build_message_prepends_admin_mention() {
        let t = TestApp::new("slack:\n  userid: UADMIN\nmessages:\n  eepy_time_message: \"it's time for eepy :3\"\n", |_| {});
        let p = EepyPoster::with_state_file(t.app.clone(), &tmp("a"));
        assert!(p.build_message().starts_with("<@UADMIN>"));
    }

    #[test]
    fn build_message_does_not_duplicate_mention() {
        let t = TestApp::new("slack:\n  userid: UADMIN\nmessages:\n  eepy_time_message: \"pst <@UADMIN> time for eepy\"\n", |_| {});
        let p = EepyPoster::with_state_file(t.app.clone(), &tmp("b"));
        assert_eq!(p.build_message().matches("<@UADMIN>").count(), 1);
    }

    #[test]
    fn eepy_command_resends_and_reports_the_channel() {
        let t = TestApp::new(CFG, register);
        let slot = t.app.globals.ext::<EepySlot>().0.lock().unwrap().clone().unwrap();
        *slot.state_file.lock().unwrap() = tmp("cmd");
        let r = t.slash("UADMIN", "C1", "eepy");
        assert_eq!(r.texts(), ["✅ Resent the eepy message to <#CNOMS>."]);
        let m = t.fake.messages();
        assert_eq!(m[0]["channel"], "CNOMS");
        assert_eq!(m[0]["blocks"][1]["elements"][0]["action_id"], "eepy_confirm");
        t.fake.fail("chat.postMessage", "channel_not_found");
        assert_eq!(t.slash("UADMIN", "C1", "eepy").texts(), ["❌ Failed to resend the eepy message."]);
        assert_eq!(t.slash("UOTHER", "C1", "eepy").texts(), ["nuh uh :stuck_out_tongue:"]);
    }

    #[test]
    fn confirm_button_is_admin_only_and_sets_the_status() {
        let t = TestApp::new(CFG, register);
        t.action_payload(json!({"type": "block_actions", "user": {"id": "UOTHER"}, "response_url": "http://r", "actions": [{"action_id": "eepy_confirm"}]}));
        assert!(t.fake.calls_to("users.profile.set").is_empty());
        assert_eq!(t.webhook.posts.lock().unwrap()[0].1["text"], "nuh uh :stuck_out_tongue:");
        t.action_payload(json!({"type": "block_actions", "user": {"id": "UADMIN"}, "response_url": "http://r", "actions": [{"action_id": "eepy_confirm"}]}));
        let set = t.fake.calls_to("users.profile.set");
        assert_eq!(set[0]["profile"]["status_text"], "eepy");
        assert_eq!(set[0]["profile"]["status_emoji"], ":zz:");
        let posts = t.webhook.posts.lock().unwrap();
        assert!(posts[1].1["text"].as_str().unwrap().starts_with("izie go eepy "));
        assert_eq!(posts[1].1["replace_original"], true);
    }

    #[test]
    fn status_events_follow_school_days() {
        let (_t, p) = poster("");
        let mon = NaiveDate::from_ymd_opt(2026, 9, 14).unwrap();
        let ev: Vec<_> = p.status_events(mon).iter().map(|e| e.2).collect();
        assert_eq!(ev, ["off", "school", "off", "eepy"]);
        assert!(p.status_events(NaiveDate::from_ymd_opt(2026, 9, 19).unwrap()).is_empty());
    }

    #[test]
    fn school_status_can_be_disabled() {
        let (_t, p) = poster("  school_status_enabled: false\n");
        let ev: Vec<_> = p.status_events(NaiveDate::from_ymd_opt(2026, 9, 14).unwrap()).iter().map(|e| e.2).collect();
        assert!(!ev.contains(&"school"));
    }

    #[test]
    fn fire_posts_once_and_applies_status_events() {
        let t = TestApp::new(&format!("{CFG}settings:\n  eepy_time: '8:30PM'\n"), |_| {});
        let file = tmp("fire");
        let p = EepyPoster::with_state_file(t.app.clone(), &file);
        let tz: Tz = "America/New_York".parse().unwrap();
        // 9:00AM on a school day: only the school status
        p.fire(tz.with_ymd_and_hms(2026, 9, 14, 9, 0, 0).unwrap());
        assert_eq!(t.fake.calls_to("users.profile.set")[0]["profile"]["status_text"], "in school");
        assert!(t.fake.messages().is_empty());
        // 8:30PM: the message and the eepy status, once
        let at = tz.with_ymd_and_hms(2026, 9, 14, 20, 30, 0).unwrap();
        p.fire(at);
        p.fire(at);
        assert_eq!(t.fake.messages().len(), 1);
        assert_eq!(p.last_sent_date().as_deref(), Some("2026-09-14"));
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(saved["last_sent_date"], "2026-09-14");
        assert_eq!(t.fake.calls_to("users.profile.set").last().unwrap()["profile"]["status_text"], "eepy");
        // reloading remembers it
        assert_eq!(EepyPoster::with_state_file(t.app.clone(), &file).last_sent_date().as_deref(), Some("2026-09-14"));
    }

    #[test]
    fn next_event_is_the_nearest_status_or_post() {
        let (_t, p) = poster("");
        let tz: Tz = "America/New_York".parse().unwrap();
        // Monday 08:00 -> the 09:00 school status is one hour away
        let s = p.seconds_until_next_event(tz.with_ymd_and_hms(2026, 9, 14, 8, 0, 0).unwrap());
        assert_eq!(s, 3600.0);
    }

    #[test]
    fn register_publishes_the_poster_info_and_auto_flag_follows_config_command() {
        use crate::framework::stalker_hooks::StalkerThreads;
        let t = TestApp::new(&format!("{CFG}settings:\n  eepy_time: '8:30PM'\n"), register);
        let th = t.app.globals.ext::<StalkerThreads>();
        let info = th.eepy.lock().unwrap().clone().unwrap();
        assert_eq!((info.eepy_time.as_str(), info.auto_status_time.as_str(), info.auto_status_enabled), ("8:30PM", "8:30PM", true));
        let slot = t.app.globals.ext::<EepySlot>().0.lock().unwrap().clone().unwrap();
        let mon = NaiveDate::from_ymd_opt(2026, 9, 14).unwrap();
        assert_eq!(slot.status_events(mon).len(), 4);
        th.eepy.lock().unwrap().as_mut().unwrap().auto_status_enabled = false;
        assert_eq!(slot.status_events(mon).len(), 3);
    }

    #[test]
    fn clock_parse_uses_the_given_default() {
        assert_eq!(parse_clock_default("garbage", (6, 0)), (6, 0));
        assert_eq!(parse_clock_default("8:30PM", (6, 0)), (20, 30));
        assert_eq!(parse_clock_default("6:00AM", (1, 1)), (6, 0));
    }
}

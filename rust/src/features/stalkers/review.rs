//! `DailyReviewPoster` (src/stalkers/stalkers.py): the Hackatime + lostfm review posted once a day.
use super::*;
use crate::slack::api::SlackApiExt;
use crate::util::{format_short_duration, parse_clock_time};
use chrono::{DateTime, NaiveDate};
use std::sync::Mutex;

#[derive(Default)]
struct St {
    last_attempted_date: Option<String>,
    last_posted_date: Option<String>,
    deferred_date: Option<String>,
    session_ended_at: Option<DateTime<Tz>>,
}

pub struct DailyReviewPoster {
    app: Ctx,
    st: Mutex<St>,
    pub review_time: String,
    pub timezone_name: String,
    pub tz: Tz,
    hackatime_base: String,
    request_timeout: f64,
    pub channel: Option<String>,
    hackatime_user: String,
    excluded_names: Vec<String>,
    pub state_file: String,
    pub daily_stats_file: String,
    hour: u32,
    minute: u32,
    delay_minutes: i64,
    check_interval: f64,
    show_alltime: bool,
}

impl DailyReviewPoster {
    pub fn new(app: Ctx) -> DailyReviewPoster {
        Self::with_files(app, "daily_review_state.json", "daily_stats.json")
    }

    pub fn with_files(app: Ctx, state_file: &str, daily_stats_file: &str) -> DailyReviewPoster {
        let c = &app.cfg;
        let (tz, tzname) = central_timezone(c);
        let review_time = c.string_or("settings.daily_review_time", "21:30");
        let (hour, minute) = parse_clock_time(&review_time);
        let channel = Some(c.string_or("slack.izie_noms_channel", "")).filter(|s| !s.is_empty()).or_else(|| Some(c.string_or("slack.channel", "")).filter(|s| !s.is_empty()));
        let hackatime_user = {
            let u = c.string_or("slack.hackatime_user", "");
            if u.is_empty() { c.string_or("slack.userid", "") } else { u }
        };
        let excluded_names = match app.secrets.hackatime_excluded_names() {
            Some(e) => e.split(',').map(|n| n.trim().to_lowercase()).collect(),
            None => vec![],
        };
        // `self.enabled = bool(settings.get("daily_review_enabled", True))`; Python never loads toggles.json.
        let enabled = yaml_truthy(c.setting("daily_review_enabled"), true);
        app.globals.update_toggles(|t| t.daily_review_poster_enabled = enabled);
        let p = DailyReviewPoster {
            st: Mutex::new(St::default()),
            review_time,
            timezone_name: tzname,
            tz,
            hackatime_base: c.string_or("settings.hackatime_api_base", "https://hackatime.hackclub.com/api").trim_end_matches('/').to_string(),
            request_timeout: c.f64_at("settings.hackatime_timeout", 20.0),
            channel,
            hackatime_user,
            excluded_names,
            state_file: state_file.to_string(),
            daily_stats_file: daily_stats_file.to_string(),
            hour,
            minute,
            delay_minutes: c.i64_at("settings.daily_review_delay", 5),
            check_interval: c.f64_at("settings.daily_review_check_interval", 300.0),
            show_alltime: c.bool_at("settings.daily_review_show_alltime", false),
            app: app.clone(),
        };
        p.st.lock().unwrap().last_posted_date = p.load_last_posted_date();
        p
    }

    pub fn enabled(&self) -> bool {
        self.app.globals.toggles().daily_review_poster_enabled
    }

    fn load_last_posted_date(&self) -> Option<String> {
        if !std::path::Path::new(&self.state_file).exists() {
            return None;
        }
        match read_json_py(&self.state_file) {
            Ok(d) => d.and_then(|d| json_str(&d, "last_posted_date")),
            Err(e) => {
                println!("Error reading {}: {e}", self.state_file);
                None
            }
        }
    }

    fn save_last_posted_date(&self, st: &mut St, date: &str) {
        match write_json(&self.state_file, &json!({"last_posted_date": date})) {
            Ok(()) => st.last_posted_date = Some(date.to_string()),
            Err(e) => println!("Error writing {}: {}", self.state_file, py_io_error(&e, &self.state_file)),
        }
    }

    /// `_fetch_hackatime_today`. Returns (top_projects, top_language, total, error).
    fn fetch_today(&self, date: NaiveDate) -> Today {
        let Some(key) = self.app.secrets.hackatime_api_key() else {
            return Today { error: Some("Missing HACKATIME_API_KEY in .env.".into()), ..Default::default() };
        };
        let d = date.format("%Y-%m-%d").to_string();
        let q = vec![("start".to_string(), d.clone()), ("end".to_string(), d), ("user".to_string(), self.hackatime_user.clone())];
        let url = format!("{}/summary", self.hackatime_base);
        let full = py_request_url(&url, &q);
        let payload = match http(&self.app).get(&url, &q, Some((key, "")), self.request_timeout) {
            Ok(r) => {
                if let Some(e) = py_status_error(&r, &full) {
                    return Today { error: Some(format!("Hackatime request failed: {e}")), ..Default::default() };
                }
                match r.json() {
                    Some(v) => v,
                    None => return Today { error: Some(format!("Hackatime request failed: {}", py_json_error(&r.text()))), ..Default::default() },
                }
            }
            Err(e) => return Today { error: Some(format!("Hackatime request failed: {e}")), ..Default::default() },
        };
        let mut projects = Counter::default();
        let mut languages = Counter::default();
        let num = |v: &Value| v.get("total").and_then(|t| t.as_f64().or_else(|| t.as_str().and_then(|s| s.parse().ok()))).unwrap_or(0.0);
        let mut ptotals: Vec<(String, f64)> = vec![];
        let mut ltotals: Vec<(String, f64)> = vec![];
        let add = |v: &mut Vec<(String, f64)>, k: &str, n: f64| match v.iter_mut().find(|(a, _)| a == k) {
            Some((_, t)) => *t += n,
            None => v.push((k.to_string(), n)),
        };
        for p in payload.get("projects").and_then(Value::as_array).into_iter().flatten() {
            if let Some(name) = p.get("key").and_then(Value::as_str).filter(|n| !n.is_empty()) {
                if !self.excluded_names.contains(&name.to_lowercase()) {
                    add(&mut ptotals, name, num(p));
                }
            }
        }
        for l in payload.get("languages").and_then(Value::as_array).into_iter().flatten() {
            if let Some(name) = l.get("key").and_then(Value::as_str).filter(|n| !n.is_empty()) {
                add(&mut ltotals, name, num(l));
            }
        }
        let _ = (&mut projects, &mut languages);
        let most = |v: &Vec<(String, f64)>, n: usize| {
            let mut s = v.clone();
            s.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            s.truncate(n);
            s
        };
        Today { top_projects: most(&ptotals, 3), top_language: most(&ltotals, 1).into_iter().next(), total_seconds: ptotals.iter().map(|(_, t)| t).sum(), error: None }
    }

    /// `_fetch_hackatime_alltime`.
    fn fetch_alltime(&self) -> Vec<(String, f64)> {
        let Some(key) = self.app.secrets.hackatime_api_key() else { return vec![] };
        let url = format!("{}/v1/users/{}/projects/details", self.hackatime_base, self.hackatime_user);
        let payload = match http(&self.app).get(&url, &[], Some((key, "")), self.request_timeout) {
            Ok(r) => {
                if let Some(e) = py_status_error(&r, &url) {
                    println!("Hackatime alltime request failed: {e}");
                    return vec![];
                }
                match r.json() {
                    Some(v) => Some(v),
                    None => {
                        println!("Hackatime alltime request failed: {}", py_json_error(&r.text()));
                        return vec![];
                    }
                }
            }
            Err(e) => {
                println!("Hackatime alltime request failed: {e}");
                return vec![];
            }
        };
        let mut out = vec![];
        for p in payload.as_ref().and_then(|v| v.get("projects")).and_then(Value::as_array).into_iter().flatten() {
            if let Some(name) = p.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()) {
                if !self.excluded_names.contains(&name.to_lowercase()) {
                    out.push((name.to_string(), p.get("total_seconds").and_then(Value::as_f64).unwrap_or(0.0)));
                }
            }
        }
        out
    }

    /// `_build_review_message`.
    pub fn build_review_message(&self, local_date: NaiveDate) -> String {
        let date_label = local_date.format("%A, %B %d, %Y").to_string();
        let summary = self.fetch_today(local_date);
        let alltime = if self.show_alltime { self.fetch_alltime() } else { vec![] };
        let mut coding: Vec<String> = vec![];
        if let Some(e) = &summary.error {
            coding.push(format!("• Error: {e}"));
        } else if summary.total_seconds > 0.0 {
            coding.push(format!("• Total time: {}", format_short_duration(summary.total_seconds)));
            coding.push("• Top focus areas:".into());
            for (i, (name, secs)) in summary.top_projects.iter().enumerate() {
                match alltime.iter().find(|(n, _)| n == name) {
                    Some((_, all)) => coding.push(format!("    {}. {name} ({}) - Total {}", i + 1, format_short_duration(*secs), format_short_duration(*all))),
                    None => coding.push(format!("    {}. {name} ({})", i + 1, format_short_duration(*secs))),
                }
            }
            if let Some((name, secs)) = &summary.top_language {
                coding.push(format!("• Top language: {name} ({})", format_short_duration(*secs)));
            }
        } else {
            coding.push("• No coding tracked today.".into());
        }
        let coding_section = coding.join("\n");

        let mut music: Vec<String> = vec![];
        match std::fs::read_to_string(&self.daily_stats_file) {
            Ok(t) => match serde_json::from_str::<Value>(&t).map_err(|_| py_json_error(&t)) {
                Ok(m) => {
                    if json_str(&m, "date").as_deref() == Some(local_date.format("%Y-%m-%d").to_string().as_str()) {
                        let count = m.get("track_count").and_then(Value::as_i64).unwrap_or(0);
                        if count > 0 {
                            music.push(format!("• Total scrobbles: {count}"));
                            let artists = Counter::from_json(m.get("artists"));
                            let songs = Counter::from_json(m.get("songs"));
                            if let Some((a, n)) = artists.most_common(1).into_iter().next() {
                                music.push(format!("• Top artist: <{}|{a}> ({n} plays)", super::lastfm::lostfm_artist_link(&a)));
                            }
                            if let Some((s, n)) = songs.most_common(1).into_iter().next() {
                                music.push({
                                    let link = match s.split_once(" - ") { Some((ar, t)) => super::lastfm::lostfm_track_link(ar, t), None => super::lastfm::LOSTFM_URL.to_string() };
                                    format!("• Top song: <{link}|{s}> ({n} plays)")
                                });
                            }
                        } else {
                            music.push("• No music scrobbled today.".into());
                        }
                    } else {
                        music.push("• No music data found for today.".into());
                    }
                }
                Err(e) => music.push(format!("• Error reading music stats: {e}")),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => music.push("• No music stats file found.".into()),
            Err(e) => music.push(format!("• Error reading music stats: {}", py_io_error(&e, &self.daily_stats_file))),
        }
        let music_section = music.join("\n");

        if let Some(t) = self.app.cfg.msg("review_message", &[("date_label", &date_label), ("coding_section", &coding_section), ("music_section", &music_section)]).filter(|t| !t.is_empty()) {
            return t;
        }
        format!("*Daily review for {date_label}*\n\n*💻 Coding (Hackatime)*\n{coding_section}\n\n*🎵 Music (<https://vs.izie.top/lostfm/|lostfm>)*\n{music_section}")
    }

    fn post(&self, channel: &str, message: &str) -> Result<(), crate::slack::api::SlackError> {
        self.app.api.bot("chat.postMessage", json!({"channel": channel, "text": message, "unfurl_links": false, "unfurl_media": false})).map(|_| ())
    }

    fn post_daily_review(&self, local_date: NaiveDate) -> bool {
        let Some(channel) = &self.channel else {
            println!("Daily review skipped: no Slack channel configured.");
            return false;
        };
        let message = self.build_review_message(local_date);
        match self.post(channel, &message) {
            Ok(()) => {
                println!("Posted daily review for {} to {channel}", local_date.format("%Y-%m-%d"));
                true
            }
            Err(e) => {
                println!("Error posting daily review: {e}");
                false
            }
        }
    }

    /// `post_test_review(channel_id)` (`/iz review`).
    pub fn post_test_review(&self, channel_id: &str) -> bool {
        let today = chrono::Utc::now().with_timezone(&self.tz).date_naive();
        let message = self.build_review_message(today);
        match self.post(channel_id, &message) {
            Ok(()) => true,
            Err(e) => {
                println!("Error posting test review: {e}");
                false
            }
        }
    }

    /// One pass of the `run` loop body.
    pub fn tick(&self, now: DateTime<Tz>) {
        let mut st = self.st.lock().unwrap();
        let today = now.date_naive();
        let today_key = today.format("%Y-%m-%d").to_string();
        let scheduled = now.timezone().from_local_datetime(&today.and_hms_opt(self.hour, self.minute, 0).unwrap()).earliest().unwrap_or(now);

        if st.deferred_date.is_some() && st.deferred_date.as_deref() != Some(today_key.as_str()) {
            st.deferred_date = None;
            st.session_ended_at = None;
        }
        let session_active = registry(&self.app).music_session_active();

        if now >= scheduled && st.last_posted_date.as_deref() != Some(&today_key) && st.last_attempted_date.as_deref() != Some(&today_key) {
            st.last_attempted_date = Some(today_key.clone());
            if session_active {
                st.deferred_date = Some(today_key.clone());
                st.session_ended_at = None;
                println!("Daily review deferred for {today_key}: music session active at scheduled time");
            } else if self.post_daily_review(today) {
                self.save_last_posted_date(&mut st, &today_key);
            }
        }

        if st.deferred_date.as_deref() == Some(today_key.as_str()) && st.last_posted_date.as_deref() != Some(&today_key) {
            if session_active {
                st.session_ended_at = None;
            } else if let Some(ended) = st.session_ended_at {
                let elapsed = (now - ended).num_milliseconds() as f64 / 1000.0;
                if elapsed >= (self.delay_minutes * 60) as f64 {
                    st.last_attempted_date = Some(today_key.clone());
                    if self.post_daily_review(today) {
                        self.save_last_posted_date(&mut st, &today_key);
                        st.deferred_date = None;
                        st.session_ended_at = None;
                    }
                }
            } else {
                st.session_ended_at = Some(now);
                println!("Music session ended, will post daily review in {} min", self.delay_minutes);
            }
        }
    }

    pub fn last_posted_date(&self) -> Option<String> {
        self.st.lock().unwrap().last_posted_date.clone()
    }

    pub fn deferred_date(&self) -> Option<String> {
        self.st.lock().unwrap().deferred_date.clone()
    }

    pub fn run(&self, app: &Ctx, shutdown: &Shutdown) {
        println!("Daily review poster thread started ({} {}) -> {}", self.review_time, self.timezone_name, self.channel.clone().unwrap_or_else(|| "None".into()));
        let gov = crate::framework::tasks::TaskCtx { name: "daily_review".into(), shutdown: shutdown.clone(), globals: app.globals.clone() };
        loop {
            if shutdown.is_set() {
                return;
            }
            crate::features::groundskeeper::governor::checkpoint_ctx(&gov, "izies_pet::features::stalkers::review", "daily_review", "the daily review", true);
            if self.enabled() {
                let now = chrono::Utc::now().with_timezone(&self.tz);
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.tick(now))).is_err() {
                    println!("Error in daily review loop: panic");
                }
            }
            if shutdown.sleep(Duration::from_secs_f64(self.check_interval)) {
                return;
            }
        }
    }
}

use chrono::TimeZone;

#[derive(Default)]
struct Today {
    top_projects: Vec<(String, f64)>,
    top_language: Option<(String, f64)>,
    total_seconds: f64,
    error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::stalkers::lastfm::tests::{real_cfg, tmp_dir};
    use crate::testkit::TestApp;

    struct FakeGet(Value);
    impl HttpGet for FakeGet {
        fn get(&self, url: &str, q: &[(String, String)], auth: Option<(&str, &str)>, _t: f64) -> Result<GetResponse, String> {
            if url.ends_with("/projects/details") {
                return Ok(GetResponse { status: 200, body: json!({"projects": [{"name": "bot", "total_seconds": 90000}]}).to_string().into_bytes(), ..Default::default() });
            }
            assert!(url.ends_with("/summary"), "{url}");
            assert!(q.contains(&("end".into(), q[0].1.clone())) && q.contains(&("user".into(), "izie".into())));
            assert_eq!(auth, Some(("hk", "")));
            Ok(GetResponse { status: 200, body: self.0.to_string().into_bytes(), ..Default::default() })
        }
    }

    fn poster(name: &str, edit: impl FnOnce(&mut serde_yaml::Value)) -> (TestApp, DailyReviewPoster, std::path::PathBuf) {
        let dir = tmp_dir(name);
        let cfg = real_cfg(|v| {
            v["settings"]["timezone"] = "UTC".into();
            edit(v)
        });
        let t = TestApp::with(&cfg, &[("HACKATIME_API_KEY", "hk"), ("HACKATIME_EXCLUDED_NAMES", "Secret, other")], |_| {});
        let p = DailyReviewPoster::with_files(t.app.clone(), dir.join("review.json").to_str().unwrap(), dir.join("daily_stats.json").to_str().unwrap());
        (t, p, dir)
    }

    /// tests/test_stalkers.py::TestDailyReviewPoster
    #[test]
    fn parse_review_time() {
        assert_eq!(parse_clock_time("8:30PM"), (20, 30));
        assert_eq!(parse_clock_time("21:30"), (21, 30));
        assert_eq!(parse_clock_time("garbage"), (21, 30));
    }

    #[test]
    fn builds_the_review_from_hackatime_and_the_stats_file() {
        let (t, p, dir) = poster("rev1", |_| {});
        t.app.globals.ext::<HttpSlot>().set(Arc::new(FakeGet(json!({
            "projects": [{"key": "bot", "total": 7260}, {"key": "Secret", "total": 99999}, {"key": "site", "total": 600}],
            "languages": [{"key": "Rust", "total": 7000}]
        }))));
        std::fs::write(dir.join("daily_stats.json"), json!({"date": "2026-10-18", "track_count": 3, "artists": {"A": 2, "B": 1}, "songs": {"A - x": 2}}).to_string()).unwrap();
        let m = p.build_review_message(NaiveDate::from_ymd_opt(2026, 10, 18).unwrap());
        assert!(m.contains("review time for Sunday, October 18, 2026"), "{m}");
        assert!(m.contains("• Total time: 2h 11m"), "{m}");
        assert!(m.contains("    1. bot (2h 1m) - Total 25h"), "{m}");
        assert!(m.contains("    2. site (10m)"), "{m}");
        assert!(!m.contains("Secret"));
        assert!(m.contains("• Top language: Rust (1h 56m)"), "{m}");
        assert!(m.contains("• Total scrobbles: 3"), "{m}");
        assert!(m.contains("• Top artist: <https://vs.izie.top/lostfm/artist/?name=A|A> (2 plays)"), "{m}");
        assert!(m.contains("• Top song: <https://vs.izie.top/lostfm/track/?artist=A&name=x|A - x> (2 plays)"), "{m}");
        let m2 = p.build_review_message(NaiveDate::from_ymd_opt(2026, 10, 19).unwrap());
        assert!(m2.contains("• No music data found for today."));
    }

    #[test]
    fn missing_key_and_missing_stats_file_are_reported() {
        let dir = tmp_dir("rev2");
        let t = TestApp::with(&real_cfg(|_| {}), &[], |_| {});
        let p = DailyReviewPoster::with_files(t.app.clone(), dir.join("r.json").to_str().unwrap(), dir.join("none.json").to_str().unwrap());
        let m = p.build_review_message(NaiveDate::from_ymd_opt(2026, 10, 18).unwrap());
        assert!(m.contains("• Error: Missing HACKATIME_API_KEY in .env."));
        assert!(m.contains("• No music stats file found."));
    }

    fn at(h: u32, m: u32) -> DateTime<Tz> {
        Tz::utc().with_ymd_and_hms(2026, 10, 18, h, m, 0).unwrap()
    }

    #[test]
    fn posts_once_after_the_scheduled_time() {
        let (t, p, dir) = poster("rev3", |v| v["settings"]["daily_review_time"] = "21:30".into());
        t.app.globals.ext::<HttpSlot>().set(Arc::new(FakeGet(json!({"projects": [], "languages": []}))));
        p.tick(at(21, 0));
        assert!(t.fake.messages().is_empty());
        p.tick(at(21, 31));
        p.tick(at(21, 40));
        let m = t.fake.messages();
        assert_eq!(m.len(), 1);
        assert_eq!(m[0]["unfurl_links"], false);
        assert_eq!(p.last_posted_date().as_deref(), Some("2026-10-18"));
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("review.json")).unwrap()).unwrap();
        assert_eq!(saved["last_posted_date"], "2026-10-18");
    }

    /// A review whose time arrives mid-session waits for the session to end, then for `daily_review_delay`.
    #[test]
    fn defers_while_a_music_session_is_active() {
        let (t, p, _d) = poster("rev4", |v| v["settings"]["daily_review_delay"] = 5.into());
        t.app.globals.ext::<HttpSlot>().set(Arc::new(FakeGet(json!({"projects": [], "languages": []}))));
        let fake_music = crate::features::stalkers::lastfm::LastFmStalker::with_files(t.app.clone(), "/nonexistent/x_state.json", "/nonexistent/x_daily.json");
        fake_music.st.lock().unwrap().core.current_thread_ts = Some("1.0".into());
        let s: Arc<dyn Stalker> = Arc::new(fake_music);
        track(&t.app, s.clone());
        p.tick(at(21, 31));
        assert_eq!(p.deferred_date().as_deref(), Some("2026-10-18"));
        assert!(t.fake.messages().is_empty());
        // session ends
        s.as_any().downcast_ref::<crate::features::stalkers::lastfm::LastFmStalker>().unwrap().st.lock().unwrap().core.current_thread_ts = None;
        p.tick(at(21, 40));
        assert!(t.fake.messages().is_empty());
        p.tick(at(21, 43));
        assert!(t.fake.messages().is_empty());
        p.tick(at(21, 46));
        assert_eq!(t.fake.messages().len(), 1);
        assert_eq!(p.deferred_date(), None);
    }

    #[test]
    fn test_review_goes_to_the_given_channel() {
        let (t, p, _d) = poster("rev5", |_| {});
        t.app.globals.ext::<HttpSlot>().set(Arc::new(FakeGet(json!({}))));
        let _ = &t;
        // the date is "today"; the fake only asserts for the fixed date, so use a plain fake here
        struct Any;
        impl HttpGet for Any {
            fn get(&self, _u: &str, _q: &[(String, String)], _a: Option<(&str, &str)>, _t: f64) -> Result<GetResponse, String> {
                Ok(GetResponse { status: 200, body: b"{}".to_vec(), ..Default::default() })
            }
        }
        t.app.globals.ext::<HttpSlot>().set(Arc::new(Any));
        assert!(p.post_test_review("CTEST"));
        assert_eq!(t.fake.messages()[0]["channel"], "CTEST");
        t.fake.fail("chat.postMessage", "boom");
        assert!(!p.post_test_review("CTEST"));
    }
}

//! `SteamStalker` (src/stalkers/stalkers.py).
use super::*;
use crate::slack::api::SlackApiExt;
use std::sync::Mutex;

#[derive(Default)]
pub struct St {
    pub core: Core,
    pub last_game_id: Option<String>,
    pub last_game_name: Option<String>,
}

pub struct SteamStalker {
    app: Ctx,
    stop: StopFlag,
    pub st: Mutex<St>,
    pub state_file: String,
    iv: Mutex<(f64, f64, f64)>,
    session_timeout: f64,
    request_timeout: f64,
    steam_id: Option<String>,
    slack_user_id: String,
    slack_channel: String,
    start_time: f64,
}

impl SteamStalker {
    pub fn new(app: Ctx) -> SteamStalker {
        Self::with_file(app, "steam_state.json")
    }

    pub fn with_file(app: Ctx, state_file: &str) -> SteamStalker {
        let c = &app.cfg;
        let s = SteamStalker {
            stop: StopFlag::default(),
            st: Mutex::new(St::default()),
            state_file: state_file.to_string(),
            iv: Mutex::new((c.setting_f64("poll_interval", 60.0), c.setting_f64("idle_poll_interval", 300.0), 30.0)),
            session_timeout: c.setting_f64("steam_session_timeout", 900.0),
            request_timeout: c.setting_f64("steam_timeout", 10.0),
            steam_id: c.path("slack.steam_id").map(|v| match v {
                serde_yaml::Value::String(s) => s.clone(),
                other => serde_yaml::to_string(other).unwrap_or_default().trim().to_string(),
            }).filter(|s| !s.is_empty()),
            slack_user_id: c.string_or("slack.userid", ""),
            slack_channel: c.string_or("slack.channel", ""),
            start_time: now_secs(),
            app: app.clone(),
        };
        {
            let mut st = s.st.lock().unwrap();
            s.load_state(&mut st, now_secs());
        }
        s
    }

    fn is_our_steam_status(&self, emoji: &str) -> bool {
        emoji == self.app.cfg.string_or("steam_status.emoji", "")
    }

    pub fn set_steam_status(&self, game_name: &str) {
        if !self.app.globals.toggles().steam_status_enabled {
            return;
        }
        let (text, emoji) = current_status(&self.app, &self.slack_user_id);
        if !text.is_empty() && !self.is_our_steam_status(&emoji) {
            return;
        }
        let status_text = crate::config::py_format(&self.app.cfg.string_or("steam_status.template", ""), &[("game_name", game_name)]);
        if let Err(e) = profile_set(&self.app, &self.slack_user_id, &status_text, &self.app.cfg.string_or("steam_status.emoji", "")) {
            println!("Error setting Steam Slack status: {e}");
        }
    }

    pub fn clear_steam_status(&self) {
        if !self.app.globals.toggles().steam_status_enabled {
            return;
        }
        let (_t, emoji) = current_status(&self.app, &self.slack_user_id);
        if self.is_our_steam_status(&emoji) {
            if let Err(e) = profile_set(&self.app, &self.slack_user_id, "", "") {
                println!("Error clearing Steam Slack status: {e}");
            }
        }
    }

    fn save_state(&self, st: &St) {
        let state = json!({
            "last_game_id": st.last_game_id,
            "last_game_name": st.last_game_name,
            "last_activity": st.core.last_activity,
            "thread_ts": st.core.current_thread_ts,
            "root_ts": st.core.root_message_ts,
            "session_start": st.core.session_start,
        });
        if let Err(e) = write_json(&self.state_file, &state) {
            println!("Error saving state: {}", py_io_error(&e, &self.state_file));
        }
    }

    fn clear_state(&self) {
        if std::path::Path::new(&self.state_file).exists() {
            if let Err(e) = std::fs::remove_file(&self.state_file) {
                println!("Error removing state file: {}", py_io_error(&e, &self.state_file));
            }
        }
    }

    fn load_state(&self, st: &mut St, now: f64) {
        if !std::path::Path::new(&self.state_file).exists() {
            return;
        }
        let state: Value = match read_json_py(&self.state_file) {
            Ok(Some(v)) => v,
            Ok(None) => return,
            Err(e) => {
                println!("Error loading state: {e}");
                return;
            }
        };
        st.last_game_id = json_str(&state, "last_game_id");
        st.last_game_name = json_str(&state, "last_game_name");
        st.core.last_activity = state.get("last_activity").and_then(Value::as_f64);
        st.core.current_thread_ts = json_str(&state, "thread_ts");
        st.core.root_message_ts = json_str(&state, "root_ts");
        st.core.session_start = state.get("session_start").and_then(Value::as_i64);
        if let Some(last) = st.core.last_activity.filter(|l| *l != 0.0) {
            let elapsed = now - last;
            if elapsed > self.session_timeout {
                println!("Previous Steam session timed out ({}s ago), clearing state", py_int(elapsed));
                self.end_session_locked(st);
            } else {
                println!("Restored active Steam session (inactive for {}s)", py_int(elapsed));
            }
        }
    }

    pub fn fetch_data(&self) -> Option<Value> {
        let steam_id = self.steam_id.as_ref()?;
        let key = self.app.secrets.steam_api_key()?;
        let q = vec![("key".to_string(), key.to_string()), ("steamids".to_string(), steam_id.clone())];
        let resp = match http(&self.app).get("https://api.steampowered.com/ISteamUser/GetPlayerSummaries/v2/", &q, None, self.request_timeout) {
            Ok(r) => r,
            Err(e) => {
                println!("Error fetching Steam data: {e}");
                return None;
            }
        };
        if resp.status != 200 || resp.body.iter().all(|b| b.is_ascii_whitespace()) {
            println!("Steam API returned HTTP {} with {} bytes; skipping this poll", resp.status, resp.body.len());
            return None;
        }
        let Some(body) = resp.json() else {
            let t: String = resp.text().chars().take(200).collect();
            println!("Steam API returned non-JSON (HTTP {}): {}", resp.status, py_repr(&t));
            return None;
        };
        let players = body.pointer("/response/players").and_then(Value::as_array)?;
        let player = players.first()?;
        let game_id = player.get("gameid").filter(|v| !v.is_null() && **v != json!("") && **v != json!(0));
        match game_id {
            Some(g) => {
                let id = match g {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                Some(json!({"game_id": id, "game_name": player.get("gameextrainfo").and_then(Value::as_str).unwrap_or("Unknown Game"), "playing": true}))
            }
            None => Some(json!({"playing": false})),
        }
    }

    pub fn process_data_at(&self, data: &Value, current_time: f64) {
        if data.is_null() {
            return;
        }
        let mut st = self.st.lock().unwrap();
        let st = &mut *st;
        let is_playing = data.get("playing").and_then(Value::as_bool).unwrap_or(false);
        let current_game_id = json_str(data, "game_id");
        let current_game_name = json_str(data, "game_name");
        if is_playing {
            st.core.last_activity = Some(current_time);
            if current_game_id != st.last_game_id {
                self.app.globals.set_unpause_warmup(false);
                let gid = current_game_id.clone().unwrap_or_default();
                let gname = current_game_name.clone().unwrap_or_default();
                println!("Steam: Started playing {gname} ({gid})");
                let game_link = format!("https://store.steampowered.com/app/{gid}/");
                let tmpl = pick_template(&self.app.cfg, "steam_now_playing", ":video_game: <@{user_id}> is now playing: <{game_link}|{game_name}>!");
                let text = crate::config::py_format(&tmpl, &[("emoji", &self.app.cfg.style("steam_playing")), ("user_id", &self.slack_user_id), ("game_link", &game_link), ("game_name", &gname)]);
                if let Err(e) = self.app.api.bot("chat.postMessage", json!({"channel": self.slack_channel, "text": text, "unfurl_links": false, "unfurl_media": false})) {
                    println!("Error posting to Slack: {e}");
                }
                st.last_game_id = current_game_id;
                st.last_game_name = current_game_name;
                self.set_steam_status(&gname);
            }
        } else if st.last_game_id.is_some() {
            println!("Steam: Stopped playing {}", st.last_game_name.clone().unwrap_or_default());
            self.clear_steam_status();
            self.end_session_locked(st);
        }
        self.save_state(st);
    }

    /// `end_session()`.
    pub fn end_session_locked(&self, st: &mut St) {
        if st.last_game_id.is_some() {
            println!("Steam: Session timed out, stopped playing {}", st.last_game_name.clone().unwrap_or_default());
            let tmpl = pick_template(&self.app.cfg, "steam_stopped_playing", ":octagonal_sign: <@{user_id}> stopped playing games!");
            let text = crate::config::py_format(&tmpl, &[("emoji", &self.app.cfg.style("steam_stopped")), ("user_id", &self.slack_user_id)]);
            if let Err(e) = self.app.api.bot("chat.postMessage", json!({"channel": self.slack_channel, "text": text, "unfurl_links": false, "unfurl_media": false})) {
                println!("Error posting to Slack: {e}");
            }
        }
        st.last_game_id = None;
        st.last_game_name = None;
        st.core.clear();
        self.clear_state();
    }
}

impl Stalker for SteamStalker {
    fn name(&self) -> &str {
        "steam"
    }
    fn stop(&self) {
        self.stop.set();
        registry(&self.app).remove_active(self);
    }
    fn has_session(&self) -> bool {
        self.st.lock().unwrap().core.current_thread_ts.is_some()
    }
    fn end_session(&self) {
        let mut st = self.st.lock().unwrap();
        self.end_session_locked(&mut st);
    }
    fn reset_last_activity(&self, now: f64) {
        self.st.lock().unwrap().core.last_activity = Some(now);
    }
    fn run(&self, shutdown: &Shutdown) {
        run_loop(self, shutdown)
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn intervals(&self) -> (f64, f64, f64) {
        *self.iv.lock().unwrap()
    }
    fn set_intervals(&self, poll: f64, idle: f64, warmup: f64) {
        *self.iv.lock().unwrap() = (poll, idle, warmup);
    }
}

impl Polled for SteamStalker {
    fn app(&self) -> &Ctx {
        &self.app
    }
    fn stop_flag(&self) -> &StopFlag {
        &self.stop
    }
    fn fetch(&self) -> Option<Value> {
        self.fetch_data()
    }
    fn process(&self, data: &Value, now: f64) {
        self.process_data_at(data, now);
    }
    fn timeout_check(&self, now: f64) {
        let mut st = self.st.lock().unwrap();
        if session_timed_out(&self.app, st.core.last_activity, self.session_timeout, now) {
            self.end_session_locked(&mut st);
        }
    }
    fn poll_interval(&self) -> f64 {
        self.iv.lock().unwrap().0
    }
    fn idle_poll_interval(&self) -> f64 {
        self.iv.lock().unwrap().1
    }
    fn warmup_duration(&self) -> f64 {
        120.0
    }
    fn warmup_poll_interval(&self) -> f64 {
        self.iv.lock().unwrap().2
    }
    fn start_time(&self) -> f64 {
        self.start_time
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::stalkers::lastfm::tests::{numbered_posts, real_cfg, tmp_dir};
    use crate::testkit::TestApp;

    struct FakeGet(u16, String);
    impl HttpGet for FakeGet {
        fn get(&self, _u: &str, _q: &[(String, String)], _a: Option<(&str, &str)>, _t: f64) -> Result<GetResponse, String> {
            Ok(GetResponse { status: self.0, body: self.1.clone().into_bytes(), ..Default::default() })
        }
    }

    fn fixture(name: &str) -> (TestApp, SteamStalker, std::path::PathBuf) {
        let dir = tmp_dir(name);
        let cfg = real_cfg(|v| {
            v["slack"]["steam_id"] = "7656".into();
            v["messages"]["steam_now_playing"] = serde_yaml::from_str("[\"{emoji} <@{user_id}> plays <{game_link}|{game_name}>\"]").unwrap();
        });
        let t = TestApp::with(&cfg, &[("STEAM_API_KEY", "k")], |_| {});
        numbered_posts(&t.fake);
        let s = SteamStalker::with_file(t.app.clone(), dir.join("steam_state.json").to_str().unwrap());
        (t, s, dir)
    }

    #[test]
    fn game_start_posts_once_sets_status_and_stop_ends_the_session() {
        let (t, s, dir) = fixture("steam1");
        let playing = json!({"playing": true, "game_id": "10", "game_name": "Portal"});
        s.process_data_at(&playing, 100.0);
        s.process_data_at(&playing, 130.0);
        let m = t.fake.messages();
        assert_eq!(m.len(), 1);
        assert!(m[0]["text"].as_str().unwrap().contains("<https://store.steampowered.com/app/10/|Portal>"));
        assert_eq!(t.fake.calls_to("users.profile.set").len(), 1);
        assert!(dir.join("steam_state.json").exists());
        s.process_data_at(&json!({"playing": false}), 200.0);
        assert_eq!(t.fake.messages().len(), 2);
        assert!(s.st.lock().unwrap().last_game_id.is_none());
        // process_data saves state after ending the session (as Python does): the file holds nulls
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("steam_state.json")).unwrap()).unwrap();
        assert!(saved["last_game_id"].is_null());
    }

    #[test]
    fn fetch_data_handles_playing_idle_and_bad_responses() {
        let (t, s, _d) = fixture("steam2");
        let slot = t.app.globals.ext::<HttpSlot>();
        slot.set(Arc::new(FakeGet(200, json!({"response": {"players": [{"gameid": "10", "gameextrainfo": "Portal"}]}}).to_string())));
        assert_eq!(s.fetch_data(), Some(json!({"game_id": "10", "game_name": "Portal", "playing": true})));
        slot.set(Arc::new(FakeGet(200, json!({"response": {"players": [{}]}}).to_string())));
        assert_eq!(s.fetch_data(), Some(json!({"playing": false})));
        slot.set(Arc::new(FakeGet(200, json!({"response": {"players": []}}).to_string())));
        assert_eq!(s.fetch_data(), None);
        slot.set(Arc::new(FakeGet(503, "  ".into())));
        assert_eq!(s.fetch_data(), None);
        slot.set(Arc::new(FakeGet(200, "<html>".into())));
        assert_eq!(s.fetch_data(), None);
    }

    #[test]
    fn timed_out_saved_session_is_ended_on_load() {
        let dir = tmp_dir("steam3");
        std::fs::write(dir.join("steam_state.json"), json!({"last_game_id": "10", "last_game_name": "Portal", "last_activity": 1.0}).to_string()).unwrap();
        let t = TestApp::with(&real_cfg(|_| {}), &[], |_| {});
        let s = SteamStalker::with_file(t.app.clone(), dir.join("steam_state.json").to_str().unwrap());
        assert!(s.st.lock().unwrap().last_game_id.is_none());
        assert_eq!(t.fake.messages().len(), 1);
        assert!(!dir.join("steam_state.json").exists());
    }

    #[test]
    fn unpause_resets_last_activity_of_every_tracked_stalker() {
        let (t, s, _d) = fixture("steam4");
        let s: Arc<dyn Stalker> = Arc::new(s);
        let mut reg = crate::framework::Registry::new(t.app.clone());
        crate::features::stalkers::register(&mut reg);
        track(&t.app, s.clone());
        t.app.globals.pause();
        t.app.globals.unpause();
        let any = s.as_any().downcast_ref::<SteamStalker>().unwrap();
        assert!(any.st.lock().unwrap().core.last_activity.unwrap() > 1.0e9);
        assert!(t.app.globals.unpause_warmup());
    }
}

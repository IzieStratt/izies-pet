//! `LastFMStalker` (src/stalkers/stalkers.py).
use super::*;
use crate::slack::api::SlackApiExt;
use crate::util::{format_duration, slack_time, spotify_search};
use chrono::{Duration as ChronoDuration, NaiveDate};
use std::sync::Mutex;

/// How far a scrobble's start time may trail the moment we first saw its now-playing post.
pub const CLAIM_SLACK_SECONDS: i64 = 120;

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

#[derive(Default)]
pub struct St {
    pub core: Core,
    pub tracks: Vec<Value>,
    pub artists: Counter,
    pub songs: Counter,
    pub last_scrobble_ts: Option<i64>,
    pub last_nowplaying: Option<String>,
    pub silent_request_count: i64,
    pub daily_artists: Counter,
    pub daily_songs: Counter,
    pub daily_track_count: i64,
    pub daily_period_start: Option<String>,
    pub daily_processed_threads: Vec<String>,
    /// Test hook: replaces `_stats_day()`.
    pub stats_day_override: Option<NaiveDate>,
}

pub struct LastFmStalker {
    app: Ctx,
    stop: StopFlag,
    pub st: Mutex<St>,
    pub state_file: String,
    pub daily_stats_file: String,
    iv: Mutex<(f64, f64, f64)>,
    session_timeout: f64,
    request_timeout: f64,
    recent_tracks_limit: i64,
    warmup_duration: f64,
    flicker_silence_requests: i64,
    lastfm_user: String,
    default_artist: String,
    slack_user_id: String,
    slack_channel: String,
    tz: Tz,
    start_time: f64,
}

impl LastFmStalker {
    /// `LastFMStalker()`: Err carries the exception text when the constructor would have raised (the
    /// `listens.db` of the Spotify scrobbler could not be opened).
    pub fn try_new(app: Ctx) -> Result<LastFmStalker, String> {
        Self::try_with_files(app, "lastfm_state.json", "daily_stats.json")
    }

    pub fn with_files(app: Ctx, state_file: &str, daily_stats_file: &str) -> LastFmStalker {
        Self::try_with_files(app, state_file, daily_stats_file).expect("LastFMStalker constructor")
    }

    pub fn try_with_files(app: Ctx, state_file: &str, daily_stats_file: &str) -> Result<LastFmStalker, String> {
        let c = &app.cfg;
        let poll_interval = c.setting_f64("poll_interval", 15.0);
        let session_timeout = c.setting("lastfm_session_timeout").and_then(serde_yaml::Value::as_f64).unwrap_or_else(|| c.setting_f64("session_timeout", 120.0));
        let s = LastFmStalker {
            stop: StopFlag::default(),
            st: Mutex::new(St::default()),
            state_file: state_file.to_string(),
            daily_stats_file: daily_stats_file.to_string(),
            iv: Mutex::new((poll_interval, c.setting_f64("idle_poll_interval", 300.0), c.setting_f64("warmup_poll_interval", 30.0))),
            session_timeout,
            request_timeout: c.setting_f64("lastfm_timeout", 10.0),
            recent_tracks_limit: c.setting_f64("lastfm_recent_limit", 50.0) as i64,
            warmup_duration: c.setting_f64("warmup_duration", 120.0),
            flicker_silence_requests: c.setting_f64("lastfm_flicker_silence_requests", 2.0) as i64,
            lastfm_user: c.string_or("slack.lastfm_user", ""),
            default_artist: c.str_at("style.default_artist").unwrap_or("Various Artists").to_string(),
            slack_user_id: c.string_or("slack.userid", ""),
            slack_channel: c.string_or("slack.channel", ""),
            tz: central_timezone(c).0,
            start_time: now_secs(),
            app: app.clone(),
        };
        // `SpotifyScrobbler(...)` raising in `__init__` fails the whole `LastFMStalker()`.
        crate::features::scrobbler::install(&app, s.request_timeout)?;
        s.init_daily_stats();
        {
            let mut st = s.st.lock().unwrap();
            s.load_state(&mut st, now_secs());
            if let Some(ts) = &st.core.current_thread_ts {
                println!("Continuing session in thread {ts}");
            } else {
                println!("{}", c.msg("priming", &[]).unwrap_or_default());
            }
        }
        Ok(s)
    }

    fn cfg(&self) -> &crate::config::Config {
        &self.app.cfg
    }

    // --- daily stats ----------------------------------------------------------------------------------

    /// `_parse_time`.
    pub fn parse_time(value: &str) -> (i64, i64) {
        let parts: Vec<&str> = value.split(':').collect();
        if parts.len() != 2 {
            return (0, 0);
        }
        match (parts[0].trim().parse::<i64>(), parts[1].trim().parse::<i64>()) {
            (Ok(h), Ok(m)) => (h, m),
            _ => (0, 0),
        }
    }

    /// `_stats_day(now)`: rolls over at `daily_stats_reset_time`, not midnight.
    pub fn stats_day_at<Z: chrono::TimeZone>(&self, now: chrono::DateTime<Z>) -> NaiveDate {
        let reset = self.cfg().setting("daily_stats_reset_time").and_then(serde_yaml::Value::as_str).unwrap_or("00:00").to_string();
        let (h, m) = Self::parse_time(&reset);
        (now.naive_local() - ChronoDuration::hours(h) - ChronoDuration::minutes(m)).date()
    }

    fn stats_day(&self, st: &St) -> NaiveDate {
        st.stats_day_override.unwrap_or_else(|| self.stats_day_at(chrono::Utc::now().with_timezone(&self.tz)))
    }

    /// `_daily_stats_due(data)`.
    fn daily_stats_due(&self, st: &St, period_start: Option<&str>) -> bool {
        if !self.cfg().setting_bool("daily_stats_reset_enabled", true) {
            return false;
        }
        let reset_days = self.cfg().setting_f64("daily_stats_reset_days", 1.0) as i64;
        match period_start.and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()) {
            Some(start) => (self.stats_day(st) - start).num_days() >= reset_days,
            None => true,
        }
    }

    fn init_daily_stats(&self) {
        let mut st = self.st.lock().unwrap();
        let data: Option<Value> = match read_json_py(&self.daily_stats_file) {
            Ok(d) => d,
            Err(e) => {
                println!("Error loading daily stats: {e}");
                None
            }
        };
        let period = data.as_ref().and_then(|d| json_str(d, "period_start").filter(|s| !s.is_empty()).or_else(|| json_str(d, "date")));
        if data.is_none() || self.daily_stats_due(&st, period.as_deref()) {
            self.reset_daily_stats(&mut st, None);
            return;
        }
        let d = data.unwrap();
        st.daily_artists = Counter::from_json(d.get("artists"));
        st.daily_songs = Counter::from_json(d.get("songs"));
        st.daily_track_count = d.get("track_count").and_then(Value::as_i64).unwrap_or(0);
        st.daily_period_start = period;
        st.daily_processed_threads = d.get("processed_threads").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
    }

    fn reset_daily_stats(&self, st: &mut St, today: Option<String>) {
        st.daily_artists = Counter::default();
        st.daily_songs = Counter::default();
        st.daily_track_count = 0;
        st.daily_processed_threads = vec![];
        let today = today.unwrap_or_else(|| self.stats_day(st).format("%Y-%m-%d").to_string());
        st.daily_period_start = Some(today.clone());
        self.save_daily_stats(st, Some(today));
    }

    fn save_daily_stats(&self, st: &St, today: Option<String>) {
        let today = today.unwrap_or_else(|| self.stats_day(st).format("%Y-%m-%d").to_string());
        let data = json!({
            "date": today,
            "period_start": st.daily_period_start,
            "artists": st.daily_artists.to_json(),
            "songs": st.daily_songs.to_json(),
            "track_count": st.daily_track_count,
            "processed_threads": st.daily_processed_threads,
        });
        if let Err(e) = write_json(&self.daily_stats_file, &data) {
            println!("Error saving daily stats: {}", py_io_error(&e, &self.daily_stats_file));
        }
    }

    /// `_accumulate_to_daily`.
    pub fn accumulate_to_daily(&self, st: &mut St) {
        if !self.app.globals.toggles().daily_stats_enabled {
            println!("Daily stats accumulation is disabled, skipping save.");
            return;
        }
        self.check_daily_reset(st);
        st.daily_track_count += st.tracks.len() as i64;
        let (artists, songs) = (st.artists.clone(), st.songs.clone());
        st.daily_artists.update(&artists);
        st.daily_songs.update(&songs);
        self.save_daily_stats(st, None);
    }

    /// `add_thread_to_daily`: false when the thread was already added.
    pub fn add_thread_to_daily(&self, thread_ts: &str, artists: &Counter, songs: &Counter, track_count: i64) -> bool {
        let mut st = self.st.lock().unwrap();
        self.check_daily_reset(&mut st);
        if st.daily_processed_threads.iter().any(|t| t == thread_ts) {
            return false;
        }
        st.daily_artists.update(artists);
        st.daily_songs.update(songs);
        st.daily_track_count += track_count;
        st.daily_processed_threads.push(thread_ts.to_string());
        self.save_daily_stats(&st, None);
        true
    }

    /// `_check_daily_reset`.
    pub fn check_daily_reset(&self, st: &mut St) {
        let start = st.daily_period_start.clone();
        if self.daily_stats_due(st, start.as_deref()) {
            println!("Daily stats reset (period started {})", start.unwrap_or_else(|| "None".into()));
            self.reset_daily_stats(st, None);
        }
    }

    // --- state ----------------------------------------------------------------------------------------

    pub fn reset_session_data(&self, st: &mut St) {
        st.tracks = vec![];
        st.artists = Counter::default();
        st.songs = Counter::default();
        st.last_nowplaying = None;
        st.silent_request_count = 0;
    }

    fn save_state(&self, st: &St) {
        let state = json!({
            "thread_ts": st.core.current_thread_ts,
            "root_ts": st.core.root_message_ts,
            "session_start": st.core.session_start,
            "last_activity": st.core.last_activity,
            "last_scrobble_ts": st.last_scrobble_ts,
            "last_nowplaying": st.last_nowplaying,
            "tracks": st.tracks,
            "artists": st.artists.to_json(),
            "songs": st.songs.to_json(),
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
        st.core.current_thread_ts = json_str(&state, "thread_ts");
        st.core.root_message_ts = json_str(&state, "root_ts");
        st.core.session_start = state.get("session_start").and_then(Value::as_i64);
        st.core.last_activity = state.get("last_activity").and_then(Value::as_f64);
        st.last_scrobble_ts = state.get("last_scrobble_ts").and_then(Value::as_i64);
        st.last_nowplaying = json_str(&state, "last_nowplaying");
        let saved_tracks: Vec<Value> = state.get("tracks").and_then(Value::as_array).cloned().unwrap_or_default();
        let saved_artists = Counter::from_json(state.get("artists"));
        let saved_songs = Counter::from_json(state.get("songs"));
        if let Some(last) = st.core.last_activity.filter(|l| *l != 0.0) {
            let elapsed = now - last;
            if elapsed > self.session_timeout {
                println!("Previous session timed out ({}s ago), clearing state", py_int(elapsed));
                if !saved_tracks.is_empty() {
                    st.tracks = saved_tracks;
                    st.artists = saved_artists;
                    st.songs = saved_songs;
                    println!("Accumulating {} tracks from timed-out session to daily stats", st.tracks.len());
                    self.accumulate_to_daily(st);
                }
                st.core.clear();
                st.last_nowplaying = None;
                st.tracks = vec![];
                st.artists = Counter::default();
                st.songs = Counter::default();
                self.clear_state();
                self.reset_session_data(st);
            } else {
                println!("Restored active session (inactive for {}s)", py_int(elapsed));
                st.tracks = saved_tracks;
                st.artists = saved_artists;
                st.songs = saved_songs;
            }
        }
    }

    // --- fetching -------------------------------------------------------------------------------------

    pub fn fetch_data(&self) -> Option<Vec<Value>> {
        if let Some(src) = self.app.globals.ext::<SpotifySource>().get() {
            return match src(self.recent_tracks_limit) {
                Ok(v) if !v.is_empty() => Some(v),
                Ok(_) => None,
                // A rate-limit wait is logged once by the scrobbler; skipping the poll is all that's needed here.
                Err(e) if e.starts_with(crate::features::scrobbler::RATE_LIMITED) => None,
                Err(e) => {
                    println!("Error fetching Spotify data: {e}");
                    None
                }
            };
        }
        let q = vec![
            ("method".to_string(), "user.getrecenttracks".to_string()),
            ("user".to_string(), self.lastfm_user.clone()),
            ("api_key".to_string(), self.app.secrets.lastfm_api_key().unwrap_or("").to_string()),
            ("format".to_string(), "json".to_string()),
            ("limit".to_string(), self.recent_tracks_limit.to_string()),
        ];
        let resp = match http(&self.app).get("https://ws.audioscrobbler.com/2.0/", &q, None, self.request_timeout) {
            Ok(r) => r,
            Err(e) => {
                println!("Error fetching Last.fm data: {e}");
                return None;
            }
        };
        let Some(r) = resp.json() else {
            println!("Error fetching Last.fm data: {}", py_json_error(&resp.text()));
            return None;
        };
        let Some(recent) = r.get("recenttracks") else {
            if let Some(err) = r.get("error") {
                println!("Last.fm API error {}: {}", py_val(err), r.get("message").map(py_val).unwrap_or_else(|| "None".into()));
            }
            return None;
        };
        let t = recent.get("track").cloned().unwrap_or(Value::Null);
        let items: Vec<Value> = match t {
            Value::Null => return None,
            Value::Array(a) if a.is_empty() => return None,
            Value::Array(a) => a,
            Value::Object(_) => vec![t],
            _ => return None,
        };
        let mut tracks = vec![];
        for item in &items {
            let nowplaying = item.pointer("/@attr/nowplaying").and_then(Value::as_str) == Some("true");
            let text_of = |k: &str| match item.get(k) {
                Some(Value::Object(o)) => o.get("#text").and_then(Value::as_str).unwrap_or("").to_string(),
                Some(Value::String(s)) => s.clone(),
                _ => String::new(),
            };
            let ts = if !nowplaying && truthy(item.get("date")) {
                let uts = item.pointer("/date/uts");
                Some(match uts {
                    Some(Value::String(s)) => s.parse::<i64>().unwrap_or(0),
                    Some(v) => v.as_i64().unwrap_or(0),
                    None => 0,
                })
            } else {
                None
            };
            tracks.push(json!({
                "artist": text_of("artist"),
                "name": item.get("name").and_then(Value::as_str).unwrap_or(""),
                "album": text_of("album"),
                "url": item.get("url").and_then(Value::as_str).unwrap_or(""),
                "nowplaying": nowplaying,
                "ts": ts,
            }));
        }
        Some(tracks)
    }

    // --- Slack status ---------------------------------------------------------------------------------

    fn is_our_status(&self, emoji: &str) -> bool {
        emoji == self.cfg().string_or("status.emoji", "")
    }

    pub fn set_status(&self, artist: &str, track: &str) {
        if !self.app.globals.toggles().status_enabled {
            return;
        }
        let (text, emoji) = current_status(&self.app, &self.slack_user_id);
        if !text.is_empty() && !self.is_our_status(&emoji) {
            return;
        }
        let status_text = crate::config::py_format(&self.cfg().string_or("status.template", ""), &[("artist", artist), ("track", track)]);
        if let Err(e) = profile_set(&self.app, &self.slack_user_id, &status_text, &self.cfg().string_or("status.emoji", "")) {
            println!("Error setting Slack status: {e}");
        }
    }

    pub fn clear_status(&self) {
        if !self.app.globals.toggles().status_enabled {
            return;
        }
        let (_text, emoji) = current_status(&self.app, &self.slack_user_id);
        if self.is_our_status(&emoji) {
            if let Err(e) = profile_set(&self.app, &self.slack_user_id, "", "") {
                println!("Error clearing Slack status: {e}");
            }
        }
    }

    // --- sessions -------------------------------------------------------------------------------------

    fn start_session(&self, st: &mut St, now: f64) {
        st.core.session_start = Some(now as i64);
        st.core.last_activity = Some(now);
        println!("{}", self.cfg().msg("session_start_console", &[]).unwrap_or_default());
        let text = self.cfg().msg("session_start_slack", &[("emoji", &self.cfg().style("emoji_session")), ("time", &slack_time(now as i64))]).unwrap_or_default();
        match self.app.api.bot("chat.postMessage", json!({"channel": self.slack_channel, "text": text})) {
            Ok(resp) => {
                let ts = resp.get("ts").and_then(Value::as_str).map(str::to_string);
                st.core.root_message_ts = ts.clone();
                st.core.current_thread_ts = ts;
                self.save_state(st);
            }
            Err(e) => println!("Error starting session in Slack: {e}"),
        }
    }

    fn post_track(&self, st: &St, track: &Value) {
        let g = |k: &str| track.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let emoji = self.cfg().style("emoji_now_playing");
        println!("{}", self.cfg().msg("now_playing_console", &[("emoji", &emoji), ("artist", &g("artist")), ("track", &g("name"))]).unwrap_or_default());
        let text = self.cfg().msg("track_message_slack", &[("emoji", &emoji), ("link", &lostfm_track_link(&g("artist"), &g("name"))), ("artist", &g("artist")), ("track", &g("name")), ("album", &g("album"))]).unwrap_or_default();
        let mut params = json!({"channel": self.slack_channel, "unfurl_links": false, "unfurl_media": false, "text": text});
        if let Some(ts) = &st.core.current_thread_ts {
            params["thread_ts"] = json!(ts);
        }
        if let Err(e) = self.app.api.bot("chat.postMessage", params) {
            println!("Error posting track to Slack: {e}");
        }
        if truthy(track.get("nowplaying")) {
            self.set_status(&g("artist"), &g("name"));
        }
    }

    /// `end_session` (LastFMStalker): posts the summary, then resets like `BaseStalker.end_session`.
    pub fn end_session_locked(&self, st: &mut St, now: f64) {
        let Some(start) = st.core.session_start.filter(|s| *s != 0) else { return };
        let duration = format_duration(py_int(now) - start);
        self.accumulate_to_daily(st);

        let (top_artist, artist_count) = if !st.daily_artists.is_empty() {
            let top_count = st.daily_artists.0.iter().map(|(_, c)| *c).max().unwrap_or(0);
            let top: Vec<&String> = st.daily_artists.0.iter().filter(|(_, c)| *c == top_count).map(|(a, _)| a).collect();
            (if top.len() > 1 { self.default_artist.clone() } else { top[0].clone() }, top_count)
        } else {
            (self.default_artist.clone(), 0)
        };
        let (top_song, song_count) = st.daily_songs.most_common(1).into_iter().next().unwrap_or(("N/A".to_string(), 0));
        let artist_display = if top_artist == self.default_artist { top_artist.clone() } else { format!("<{}|{}>", spotify_search(&top_artist), top_artist) };
        let tc = st.daily_track_count.to_string();
        let (ac, sc) = (artist_count.to_string(), song_count.to_string());
        println!("{}", self.cfg().msg("session_summary_console", &[("track_count", &tc), ("duration", &duration), ("top_artist", &top_artist), ("top_count", &ac), ("top_song", &top_song), ("song_count", &sc)]).unwrap_or_default());

        if let Some(ts) = st.core.current_thread_ts.clone() {
            let text = self.cfg().msg("session_summary_slack", &[("emoji", &self.cfg().style("emoji_summary")), ("end_time", &slack_time(now as i64)), ("track_count", &tc), ("duration", &duration), ("top_artist", &artist_display), ("top_count", &ac), ("top_song", &top_song), ("song_count", &sc)]).unwrap_or_default();
            if let Err(e) = self.app.api.bot("chat.postMessage", json!({"channel": self.slack_channel, "thread_ts": ts, "text": text})) {
                println!("Error posting session summary to Slack: {e}");
            }
        }
        self.clear_status();
        // BaseStalker.end_session
        st.core.clear();
        self.clear_state();
        self.reset_session_data(st);
    }

    fn record_track(&self, st: &mut St, track: Value, current_time: f64) {
        self.post_track(st, &track);
        let artist = track.get("artist").and_then(Value::as_str).unwrap_or("").to_string();
        let name = track.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        st.artists.add(&artist, 1);
        st.songs.add(&format!("{artist} - {name}"), 1);
        st.tracks.push(track);
        st.core.last_activity = Some(current_time);
    }

    /// `_claim_nowplaying_post`.
    fn claim_nowplaying_post(&self, st: &mut St, scrobble: &Value) -> bool {
        let sts = scrobble.get("ts").and_then(Value::as_i64).unwrap_or(0);
        let earliest_seen = (sts - CLAIM_SLACK_SECONDS) as f64;
        let seen = |t: &Value| t.get("seen_at").and_then(Value::as_f64).unwrap_or(f64::INFINITY);
        let mut best: Option<usize> = None;
        for (i, t) in st.tracks.iter().enumerate() {
            if truthy(t.get("ts")) || t.get("artist") != scrobble.get("artist") || t.get("name") != scrobble.get("name") || seen(t) < earliest_seen {
                continue;
            }
            if best.map(|b| seen(t) < seen(&st.tracks[b])).unwrap_or(true) {
                best = Some(i);
            }
        }
        match best {
            Some(i) => {
                st.tracks[i]["ts"] = json!(sts);
                true
            }
            None => false,
        }
    }

    /// `process_data(tracks)` at time `current_time`.
    pub fn process_data_at(&self, tracks: &[Value], current_time: f64) {
        let mut st = self.st.lock().unwrap();
        let st = &mut *st;
        self.check_daily_reset(st);
        if tracks.is_empty() {
            return;
        }
        let gs = |t: &Value, k: &str| t.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        if let Some(np) = tracks.iter().find(|t| truthy(t.get("nowplaying"))) {
            st.silent_request_count = 0;
            let now_id = format!("{} - {}", gs(np, "artist"), gs(np, "name"));
            if st.last_nowplaying.as_deref() != Some(now_id.as_str()) {
                self.app.globals.set_unpause_warmup(false);
                println!("{} New track detected: {}", self.cfg().style("emoji_now_playing"), now_id);
                if st.core.current_thread_ts.is_none() {
                    self.start_session(st, current_time);
                }
                let mut np = np.clone();
                np["seen_at"] = json!(current_time);
                self.record_track(st, np, current_time);
                st.last_nowplaying = Some(now_id);
            } else {
                st.core.last_activity = Some(current_time);
            }
        } else if let Some(last) = st.last_nowplaying.clone() {
            st.silent_request_count += 1;
            println!("API reporting silence. Keeping {last} in memory for flicker protection ({}/{}).", st.silent_request_count, self.flicker_silence_requests + 1);
            if st.silent_request_count > self.flicker_silence_requests {
                println!("Silence exceeded flicker threshold. Clearing retained track: {last}");
                st.last_nowplaying = None;
                st.silent_request_count = 0;
                self.clear_status();
            }
        }

        let mut scrobbles: Vec<Value> = tracks.iter().filter(|t| truthy(t.get("ts"))).cloned().collect();
        scrobbles.sort_by_key(|t| t.get("ts").and_then(Value::as_i64).unwrap_or(0));
        if !scrobbles.is_empty() && st.last_scrobble_ts.is_none() {
            // First look at the history: everything here predates us
            st.last_scrobble_ts = scrobbles.last().and_then(|t| t.get("ts").and_then(Value::as_i64));
            scrobbles.clear();
        }

        for track in scrobbles {
            let ts = track.get("ts").and_then(Value::as_i64).unwrap_or(0);
            if ts <= st.last_scrobble_ts.unwrap_or(0) {
                continue;
            }
            st.last_scrobble_ts = Some(ts);
            if st.tracks.iter().any(|t| t.get("ts").and_then(Value::as_i64) == Some(ts)) {
                continue;
            }
            if self.claim_nowplaying_post(st, &track) {
                st.core.last_activity = Some(current_time);
                continue;
            }
            if st.core.current_thread_ts.is_none() {
                // Too old: from a past session the bot wasn't running for.
                if current_time - ts as f64 > self.session_timeout {
                    continue;
                }
                self.start_session(st, current_time);
            } else if let Some(start) = st.core.session_start.filter(|s| *s != 0) {
                if (ts as f64) < start as f64 - self.session_timeout {
                    continue;
                }
            }
            self.record_track(st, track, current_time);
        }
        self.save_state(st);
    }
}

fn py_val(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

impl Stalker for LastFmStalker {
    fn name(&self) -> &str {
        "lastfm"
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
        self.end_session_locked(&mut st, now_secs());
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

impl Polled for LastFmStalker {
    fn app(&self) -> &Ctx {
        &self.app
    }
    fn stop_flag(&self) -> &StopFlag {
        &self.stop
    }
    fn fetch(&self) -> Option<Value> {
        self.fetch_data().map(Value::Array)
    }
    fn process(&self, data: &Value, now: f64) {
        if let Some(a) = data.as_array() {
            self.process_data_at(a, now);
        }
    }
    fn timeout_check(&self, now: f64) {
        let mut st = self.st.lock().unwrap();
        if session_timed_out(&self.app, st.core.last_activity, self.session_timeout, now) {
            self.end_session_locked(&mut st, now);
        }
    }
    fn poll_interval(&self) -> f64 {
        self.iv.lock().unwrap().0
    }
    fn idle_poll_interval(&self) -> f64 {
        self.iv.lock().unwrap().1
    }
    fn warmup_duration(&self) -> f64 {
        self.warmup_duration
    }
    fn warmup_poll_interval(&self) -> f64 {
        self.iv.lock().unwrap().2
    }
    fn start_time(&self) -> f64 {
        self.start_time
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::testkit::{FakeSlack, TestApp};
    use chrono::TimeZone;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The repo's config.yaml with test IDs and `edit` applied (the pytest suite runs against the real CFG too).
    pub fn real_cfg(edit: impl FnOnce(&mut serde_yaml::Value)) -> String {
        let mut v: serde_yaml::Value = serde_yaml::from_str(include_str!("../../../../config.yaml")).unwrap();
        v["slack"]["channel"] = "CMAIN".into();
        v["slack"]["hackatime_user"] = "izie".into();
        edit(&mut v);
        serde_yaml::to_string(&v).unwrap()
    }

    pub fn set_setting(v: &mut serde_yaml::Value, key: &str, val: serde_yaml::Value) {
        v["settings"][key] = val;
    }

    pub fn tmp_dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("ms-lastfm-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Replies to every `chat.postMessage` with a fresh ts, like `FakeSlackClient`.
    pub fn numbered_posts(fake: &Arc<FakeSlack>) {
        let n = Arc::new(AtomicUsize::new(0));
        fake.reply_with("chat.postMessage", move |p| {
            let i = n.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(json!({"ok": true, "ts": format!("{i}.000000"), "channel": p["channel"]}))
        });
    }

    struct Fx {
        t: TestApp,
        s: LastFmStalker,
        dir: std::path::PathBuf,
    }

    fn fixture(name: &str, edit: impl FnOnce(&mut serde_yaml::Value)) -> Fx {
        let dir = tmp_dir(name);
        let cfg = real_cfg(|v| {
            set_setting(v, "daily_stats_reset_time", "00:00".into());
            v["settings"]["timezone"] = "UTC".into();
            edit(v);
        });
        let t = TestApp::with(&cfg, &[], |_| {});
        numbered_posts(&t.fake);
        let emoji = t.app.cfg.string_or("status.emoji", "");
        t.fake.reply_with("users.profile.get", move |_| Ok(json!({"ok": true, "profile": {"status_text": "x", "status_emoji": emoji}})));
        let s = LastFmStalker::with_files(t.app.clone(), dir.join("lastfm_state.json").to_str().unwrap(), dir.join("daily_stats.json").to_str().unwrap());
        // the pytest fixture builds the stalker by hand with a 600 s session timeout
        let s = LastFmStalker { session_timeout: 600.0, ..s };
        Fx { t, s, dir }
    }

    fn track_posts(f: &Fx) -> Vec<String> {
        f.t.fake.messages().iter().filter(|m| m.get("thread_ts").is_some()).map(|m| m["text"].as_str().unwrap().to_string()).collect()
    }

    fn statuses(f: &Fx) -> Vec<Option<String>> {
        f.t.fake.calls_to("users.profile.set").iter().map(|c| Some(c["profile"]["status_text"].as_str().unwrap().to_string()).filter(|s| !s.is_empty())).collect()
    }

    fn playing(name: &str) -> Value {
        json!({"artist": "Artist", "name": name, "album": "Album", "url": "u", "nowplaying": true, "ts": null})
    }

    fn scrobble(name: &str, ts: i64) -> Value {
        json!({"artist": "Artist", "name": name, "album": "Album", "url": "u", "nowplaying": false, "ts": ts})
    }

    fn cat(first: Value, rest: &[Value]) -> Vec<Value> {
        let mut v = vec![first];
        v.extend_from_slice(rest);
        v
    }

    fn songs(f: &Fx) -> Counter {
        f.s.st.lock().unwrap().songs.clone()
    }

    /// tests/test_lastfm_stalker.py
    #[test]
    fn back_to_back_repeats_each_count_once() {
        let f = fixture("b2b", |_| {});
        let t0 = 1_000_000i64;
        let tf = t0 as f64;
        let mut history = vec![scrobble("Older", t0 - 5000)];
        f.s.process_data_at(&cat(playing("Song"), &history), tf);
        assert_eq!(track_posts(&f).len(), 1);

        history.insert(0, scrobble("Song", t0));
        f.s.process_data_at(&cat(playing("Song"), &history), tf + 200.0);
        assert_eq!(track_posts(&f).len(), 1);

        history.insert(0, scrobble("Song", t0 + 200));
        f.s.process_data_at(&cat(playing("Song"), &history), tf + 400.0);
        assert_eq!(track_posts(&f).len(), 2);

        history.insert(0, scrobble("Song", t0 + 400));
        f.s.process_data_at(&cat(playing("Other"), &history), tf + 600.0);
        assert_eq!(track_posts(&f).len(), 4);
        assert_eq!(songs(&f).get("Artist - Song"), 3);
        assert_eq!(songs(&f).get("Artist - Other"), 1);

        f.s.process_data_at(&cat(playing("Other"), &history), tf + 650.0);
        assert_eq!(track_posts(&f).len(), 4);
    }

    #[test]
    fn nowplaying_then_its_scrobble_posts_once() {
        let f = fixture("np", |_| {});
        let t0 = 1_000_000i64;
        f.s.process_data_at(&[playing("A"), scrobble("Old", t0 - 5000)], t0 as f64);
        f.s.process_data_at(&[playing("B"), scrobble("A", t0 - 10), scrobble("Old", t0 - 5000)], t0 as f64 + 200.0);
        assert_eq!(track_posts(&f).len(), 2);
        let mut want = Counter::default();
        want.add("Artist - A", 1);
        want.add("Artist - B", 1);
        assert_eq!(songs(&f), want);
    }

    #[test]
    fn skipped_play_does_not_swallow_a_later_play() {
        let f = fixture("skip", |_| {});
        let t0 = 1_000_000i64;
        let old = scrobble("Old", t0 - 5000);
        f.s.process_data_at(&[playing("A"), old.clone()], t0 as f64);
        f.s.process_data_at(&[playing("B"), old.clone()], t0 as f64 + 30.0);
        let hist = [scrobble("A", t0 + 400), scrobble("B", t0 + 30), old];
        f.s.process_data_at(&cat(playing("C"), &hist), t0 as f64 + 700.0);
        assert_eq!(songs(&f).get("Artist - A"), 2);
    }

    #[test]
    fn scrobble_played_just_before_a_nowplaying_session_start_counts() {
        let f = fixture("before", |_| {});
        let t0 = 1_000_000i64;
        f.s.st.lock().unwrap().last_scrobble_ts = Some(t0 - 5000);
        f.s.process_data_at(&[playing("B"), scrobble("A", t0 - 200)], t0 as f64);
        let mut want = Counter::default();
        want.add("Artist - B", 1);
        want.add("Artist - A", 1);
        let got = songs(&f);
        assert_eq!(got.get("Artist - A"), 1);
        assert_eq!(got.get("Artist - B"), 1);
        assert_eq!(got.0.len(), want.0.len());
    }

    #[test]
    fn watermark_survives_session_end() {
        let f = fixture("mark", |_| {});
        let t0 = 1_000_000i64;
        f.s.process_data_at(&[playing("A"), scrobble("Old", t0 - 5000)], t0 as f64);
        Stalker::end_session(&f.s);
        assert_eq!(f.s.st.lock().unwrap().last_scrobble_ts, Some(t0 - 5000));
        let before = track_posts(&f).len();
        f.s.process_data_at(&[scrobble("X", t0 + 1900), scrobble("A", t0), scrobble("Old", t0 - 5000)], t0 as f64 + 2000.0);
        assert_eq!(track_posts(&f).len(), before + 1);
    }

    #[test]
    fn late_scrobble_does_not_overwrite_status() {
        let f = fixture("late", |_| {});
        let t0 = 1_000_000i64;
        f.s.st.lock().unwrap().last_scrobble_ts = Some(t0 - 5000);
        f.s.process_data_at(&[playing("B"), scrobble("A", t0 - 200)], t0 as f64);
        assert_eq!(statuses(&f), [Some("Artist - B".to_string())]);
    }

    #[test]
    fn flicker_keeps_status_until_threshold() {
        let f = fixture("flicker", |_| {});
        let t0 = 1_000_000i64;
        let hist = [scrobble("Old", t0 - 5000)];
        f.s.process_data_at(&cat(playing("A"), &hist), t0 as f64);
        f.s.process_data_at(&hist, t0 as f64 + 45.0);
        f.s.process_data_at(&hist, t0 as f64 + 90.0);
        assert!(!statuses(&f).contains(&None));
        f.s.process_data_at(&hist, t0 as f64 + 135.0);
        assert_eq!(statuses(&f).last().unwrap(), &None);
        assert_eq!(f.s.st.lock().unwrap().last_nowplaying, None);
    }

    #[test]
    fn daily_stats_roll_over_at_reset_time() {
        let f = fixture("roll", |v| {
            set_setting(v, "daily_stats_reset_time", "02:30".into());
            set_setting(v, "daily_stats_reset_enabled", true.into());
            set_setting(v, "daily_stats_reset_days", 1.into());
        });
        let at = |h, m| chrono::Utc.with_ymd_and_hms(2026, 10, 18, h, m, 0).unwrap();
        assert_eq!(f.s.stats_day_at(at(1, 0)), NaiveDate::from_ymd_opt(2026, 10, 17).unwrap());
        assert_eq!(f.s.stats_day_at(at(3, 0)), NaiveDate::from_ymd_opt(2026, 10, 18).unwrap());

        let mut st = f.s.st.lock().unwrap();
        st.daily_period_start = Some("2026-10-17".into());
        st.daily_track_count = 5;
        st.stats_day_override = Some(NaiveDate::from_ymd_opt(2026, 10, 17).unwrap());
        f.s.check_daily_reset(&mut st);
        assert_eq!(st.daily_track_count, 5);
        st.stats_day_override = Some(NaiveDate::from_ymd_opt(2026, 10, 18).unwrap());
        f.s.check_daily_reset(&mut st);
        assert_eq!(st.daily_track_count, 0);
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(f.dir.join("daily_stats.json")).unwrap()).unwrap();
        assert_eq!(saved["date"], "2026-10-18");
    }

    #[test]
    fn add_thread_to_daily_is_kept_and_deduped() {
        let f = fixture("thread", |_| {});
        let mut a = Counter::default();
        a.add("A", 2);
        let mut s = Counter::default();
        s.add("A - x", 2);
        assert!(f.s.add_thread_to_daily("1.0", &a, &s, 2));
        assert!(!f.s.add_thread_to_daily("1.0", &a, &s, 2));
        {
            let mut st = f.s.st.lock().unwrap();
            st.tracks = vec![json!({"artist": "A", "name": "y", "ts": 1})];
            st.artists = Counter::default();
            st.artists.add("A", 1);
            st.songs = Counter::default();
            st.songs.add("A - y", 1);
            f.s.accumulate_to_daily(&mut st);
        }
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(f.dir.join("daily_stats.json")).unwrap()).unwrap();
        assert_eq!(saved["track_count"], 3);
        assert_eq!(saved["processed_threads"], json!(["1.0"]));
    }

    #[test]
    fn stop_removes_stalker_from_active_list() {
        let f = fixture("stop", |_| {});
        let s: Arc<dyn Stalker> = Arc::new(LastFmStalker::with_files(f.t.app.clone(), f.dir.join("s2.json").to_str().unwrap(), f.dir.join("d2.json").to_str().unwrap()));
        track(&f.t.app, s.clone());
        assert_eq!(registry(&f.t.app).active.lock().unwrap().len(), 1);
        s.stop();
        assert!(registry(&f.t.app).active.lock().unwrap().is_empty());
    }

    #[test]
    fn fetch_data_uses_spotify_scrobbler_when_set() {
        let f = fixture("spot", |_| {});
        let limits = Arc::new(Mutex::new(vec![]));
        let l = limits.clone();
        f.t.app.globals.ext::<SpotifySource>().set(Arc::new(move |n| {
            l.lock().unwrap().push(n);
            Ok(vec![playing("Song")])
        }));
        assert_eq!(f.s.fetch_data(), Some(vec![playing("Song")]));
        assert_eq!(*limits.lock().unwrap(), [50]);
    }

    #[test]
    fn fetch_data_returns_none_on_empty_or_failing_scrobbler() {
        let f = fixture("spot2", |_| {});
        let slot = f.t.app.globals.ext::<SpotifySource>();
        slot.set(Arc::new(|_| Ok(vec![])));
        assert_eq!(f.s.fetch_data(), None);
        slot.set(Arc::new(|_| Err("spotify down".into())));
        assert_eq!(f.s.fetch_data(), None);
    }

    #[test]
    fn spotify_tracks_flow_through_a_session() {
        let f = fixture("spot3", |_| {});
        f.t.app.globals.ext::<SpotifySource>().set(Arc::new(|_| Ok(vec![playing("Song")])));
        let data = f.s.fetch_data().unwrap();
        f.s.process_data_at(&data, 1000.0);
        assert_eq!(statuses(&f).last().unwrap().as_deref(), Some("Artist - Song"));
    }

    struct FakeGet(Mutex<Vec<(String, Vec<(String, String)>)>>, Value);
    impl HttpGet for FakeGet {
        fn get(&self, url: &str, query: &[(String, String)], _a: Option<(&str, &str)>, _t: f64) -> Result<GetResponse, String> {
            self.0.lock().unwrap().push((url.to_string(), query.to_vec()));
            Ok(GetResponse { status: 200, body: self.1.to_string().into_bytes(), ..Default::default() })
        }
    }

    #[test]
    fn fetch_data_parses_the_lastfm_response() {
        let f = fixture("api", |_| {});
        let body = json!({"recenttracks": {"track": [
            {"@attr": {"nowplaying": "true"}, "artist": {"#text": "A"}, "name": "N", "album": {"#text": "Al"}, "url": "u"},
            {"artist": {"#text": "B"}, "name": "M", "album": {"#text": ""}, "url": "v", "date": {"uts": "123"}},
        ]}});
        let g = Arc::new(FakeGet(Mutex::new(vec![]), body));
        f.t.app.globals.ext::<HttpSlot>().set(g.clone());
        let tracks = f.s.fetch_data().unwrap();
        assert_eq!(tracks[0], json!({"artist": "A", "name": "N", "album": "Al", "url": "u", "nowplaying": true, "ts": null}));
        assert_eq!(tracks[1]["ts"], 123);
        let q = &g.0.lock().unwrap()[0];
        assert_eq!(q.0, "https://ws.audioscrobbler.com/2.0/");
        assert!(q.1.contains(&("method".into(), "user.getrecenttracks".into())));
        assert!(q.1.contains(&("limit".into(), "50".into())));
    }

    #[test]
    fn session_summary_is_posted_on_end_and_state_cleared() {
        let f = fixture("sum", |_| {});
        let t0 = 1_000_000i64;
        f.s.process_data_at(&[playing("A"), scrobble("Old", t0 - 5000)], t0 as f64);
        assert!(f.dir.join("lastfm_state.json").exists());
        Stalker::end_session(&f.s);
        assert!(!f.dir.join("lastfm_state.json").exists());
        let last = f.t.fake.messages().pop().unwrap();
        assert!(last.get("thread_ts").is_some());
        assert!(last["text"].as_str().unwrap().contains("open.spotify.com/search/Artist"));
        assert!(!Stalker::has_session(&f.s));
    }

    #[test]
    fn stale_saved_session_is_accumulated_on_load() {
        let dir = tmp_dir("stale");
        std::fs::write(dir.join("lastfm_state.json"), json!({"thread_ts": "1.0", "last_activity": 1.0, "tracks": [{"artist": "A", "name": "x"}], "artists": {"A": 1}, "songs": {"A - x": 1}}).to_string()).unwrap();
        let t = TestApp::with(&real_cfg(|_| {}), &[], |_| {});
        let s = LastFmStalker::with_files(t.app.clone(), dir.join("lastfm_state.json").to_str().unwrap(), dir.join("daily_stats.json").to_str().unwrap());
        assert!(!Stalker::has_session(&s));
        assert!(!dir.join("lastfm_state.json").exists());
        assert_eq!(s.st.lock().unwrap().daily_track_count, 1);
    }
}

pub(crate) const LOSTFM_URL: &str = "https://vs.izie.top/lostfm/";

/// lostfm's song page: Last.fm info plus links to listen on Spotify / Apple Music.
pub(crate) fn lostfm_track_link(artist: &str, name: &str) -> String {
    format!("{LOSTFM_URL}track/?artist={}&name={}", crate::util::query_encode(artist), crate::util::query_encode(name))
}

pub(crate) fn lostfm_artist_link(artist: &str) -> String {
    format!("{LOSTFM_URL}artist/?name={}", crate::util::query_encode(artist))
}

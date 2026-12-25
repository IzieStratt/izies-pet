//! Pushes listening stats from listens.db to the public lostfm page (`helpers/lostfm_push.py`).
use super::scrobbler::{HReq, HResp, ReqwestScrobHttp, ScrobHttp, ScrobblerSlot, SpotifyScrobbler};
use crate::framework::{Ctx, Registry};
use serde_json::{json, Value};
use std::time::Duration;

/// `build_payload(scrobbler, now)`.
pub fn build_payload(scrobbler: &SpotifyScrobbler, now: Option<i64>) -> Value {
    let mut data = scrobbler.stats(now, 50, 25, 365, true);
    let np = scrobbler.last_now_playing();
    let newest = data["recent"].get(0).and_then(|r| r["ts"].as_i64()).unwrap_or(0);
    // A track still marked "now playing" that started before the newest finished play is stale.
    let now = now.unwrap_or_else(|| super::stalkers::now_secs() as i64);
    if let Some(np) = np {
        if np.first_seen.is_some_and(|first| first.saturating_add(30) >= newest && (0..=900).contains(&now.saturating_sub(first))) {
            data["now_playing"] = json!({"artist": np.artist, "name": np.name, "album": np.album, "url": np.url, "image": np.image});
        }
    }
    data
}

pub fn push_once(scrobbler: &SpotifyScrobbler, url: &str, token: &str, http: &dyn ScrobHttp) -> Result<(), String> {
    let target = reqwest::Url::parse(url).map_err(|_| "invalid Lost.fm destination".to_string())?;
    if target.scheme() != "https" || !target.username().is_empty() || target.password().is_some() || target.host_str().is_none() {
        return Err("Lost.fm publishing requires an HTTPS destination without embedded credentials".into());
    }
    let req = HReq {
        method: "POST",
        url: url.into(),
        json: Some(build_payload(scrobbler, None)),
        headers: vec![("Authorization".into(), format!("Bearer {token}"))],
        timeout_secs: 20.0,
        ..Default::default()
    };
    let r = http.send(&req)?;
    super::scrobbler::raise_for_status(HResp { url: super::scrobbler::full_url(&req), ..r }).map(|_| ())
}

fn may_publish(app: &Ctx) -> bool {
    !app.globals.is_paused() && super::stalkers::threads(app).is_alive("lastfm")
}

pub fn register(reg: &mut Registry) {
    let app = reg.app();
    reg.task("lostfm-push", move |ctx| {
        if !app.cfg.setting_bool("lostfm_publish_enabled", true) { return; }
        let (Some(url), Some(token)) = (app.secrets.lostfm_push_url().map(str::to_owned), app.secrets.lostfm_push_token().map(str::to_owned)) else { return };
        let interval = app.cfg.i64_at("settings.lostfm_push_interval", 120).clamp(60, 3600);
        let http = ReqwestScrobHttp::new();
        let mut delay = interval;
        loop {
            if may_publish(&app) {
                if let Some(s) = app.globals.ext::<ScrobblerSlot>().get() {
                    match push_once(&s, &url, &token, &http) {
                        Ok(()) => delay = interval,
                        Err(_) => { log::warn!("Lost.fm stats push failed"); delay = (delay * 2).min(3600); }
                    }
                }
            } else {
                delay = interval;
            }
            if ctx.sleep(Duration::from_secs(delay as u64)) { return; }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::super::scrobbler::testing::*;
    use super::super::scrobbler::*;
    use super::*;
    use crate::testkit::TestApp;

    /// tests/test_scrobbler.py
    #[test]
    fn push_sends_stats_with_now_playing() {
        let cur = json!({"is_playing": true, "currently_playing_type": "track", "item": track("N", "Z")});
        let (s, _) = make("push", json!([]), Some(cur));
        s.recent_tracks(50).unwrap();
        let sent = FakeHttp::new(|_| resp(200, Value::Null));
        push_once(&s, "https://x.test/lostfm/api/stats", "tok", &*sent).unwrap();
        let log = sent.log.lock().unwrap();
        assert_eq!(log[0].headers[0].1, "Bearer tok");
        assert_eq!(log[0].json.as_ref().unwrap()["now_playing"]["name"], "N");
    }

    #[test]
    fn stale_now_playing_is_not_pushed() {
        let (s, _) = make("stale", json!([]), None);
        s.import_lastfm_rows(&[ImportRow { ts: 1000, name: "Newer".into(), artist: "A".into(), ..Default::default() }]).unwrap();
        let np = |first| NowPlaying { name: "Old".into(), artist: "B".into(), first_seen: Some(first), ..Default::default() };
        s.set_last_now_playing(Some(np(500)));
        assert!(build_payload(&s, Some(2000))["now_playing"].is_null());
        s.set_last_now_playing(Some(np(1100)));
        assert_eq!(build_payload(&s, Some(2000))["now_playing"]["name"], "Old");
    }

    #[test]
    fn publishing_stops_when_paused_or_music_is_stopped() {
        let t = TestApp::new("{}", super::register);
        let threads = super::super::stalkers::threads(&t.app);
        assert!(!may_publish(&t.app));
        threads.set_alive("lastfm", true);
        assert!(may_publish(&t.app));
        t.app.globals.start_paused();
        assert!(!may_publish(&t.app));
        t.app.globals.unpause();
        threads.set_alive("lastfm", false);
        assert!(!may_publish(&t.app));
    }

    #[test]
    fn task_registered_and_idle_without_credentials() {
        let t = TestApp::new("{}", super::register);
        assert_eq!(t.task_names(), ["lostfm-push"]);
        t.run_task_once("lostfm-push");
    }
}

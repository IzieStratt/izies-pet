//! Our own scrobbler (`helpers/scrobbler.py`): reads Spotify listening and keeps the history in a local
//! SQLite database (`listens.db`), merging plays that arrive through the lostfm inbox.
//! `recent_tracks()` returns the same shape the Last.fm parser produced.
//!
//! The stalker (package A, `stalkers`) owns the instance: it stores it in [`ScrobblerSlot`]
//! (`app.globals.ext::<ScrobblerSlot>()`), which `lostfm_push` reads (Python:
//! `shared._stalker_instances["lastfm"].scrobbler`).
use crate::framework::Registry;
use crate::secrets::Secrets;
use rusqlite::{params, params_from_iter, Connection};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub const TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
pub const API: &str = "https://api.spotify.com/v1";
pub const LASTFM_PLACEHOLDER: &str = "2a96cbd8b46e442fc41c2b86b821562f";
pub const SAME_PLAY_SECONDS: i64 = 300;
pub const ARTIST_IMAGE_RETRY: i64 = 7 * 86400;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS listens (
    started_at INTEGER NOT NULL,
    played_at TEXT NOT NULL UNIQUE,
    track_id TEXT,
    name TEXT NOT NULL,
    artist TEXT NOT NULL,
    album TEXT,
    url TEXT,
    duration_ms INTEGER,
    source TEXT NOT NULL DEFAULT 'spotify',
    image TEXT
);
CREATE INDEX IF NOT EXISTS listens_started ON listens(started_at);
CREATE TABLE IF NOT EXISTS artists (name TEXT PRIMARY KEY, image TEXT, url TEXT, fetched_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT);
";

// --- HTTP seam ------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct HReq {
    pub method: &'static str,
    pub url: String,
    pub params: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub form: Vec<(String, String)>,
    pub json: Option<Value>,
    pub timeout_secs: f64,
    /// Python made this call with `requests` (redirects followed, urllib3 error text) instead of httpx.
    pub requests_style: bool,
}

#[derive(Clone, Debug)]
pub struct HResp {
    /// The request URL with its query string (filled in by the caller for error messages).
    pub url: String,
    pub status: u16,
    /// The reason phrase of the status line.
    pub reason: String,
    pub location: Option<String>,
    /// Parsed JSON body, `Null` when empty or not JSON.
    pub body: Value,
    /// Why the body did not parse (`response.json()` raising), if it did not.
    pub json_error: Option<String>,
    /// The `Retry-After` header in seconds, when the server sent one as a number.
    pub retry_after: Option<f64>,
}

/// What the scrobbler and the lostfm push need from HTTP; faked in tests.
pub trait ScrobHttp: Send + Sync {
    fn send(&self, req: &HReq) -> Result<HResp, String>;
}

/// A blocking client with httpx's timeouts: `timeout=n` is `connect_timeout(n)` plus `read_timeout(n)` (the
/// blocking reqwest client has no per-read timeout, so each call runs the async client on a private
/// single-thread runtime; handlers and loops are plain threads, never inside a runtime).
pub struct ReqwestScrobHttp;

impl ReqwestScrobHttp {
    pub fn new() -> Self {
        ReqwestScrobHttp
    }
}
impl Default for ReqwestScrobHttp {
    fn default() -> Self {
        Self::new()
    }
}

/// `str(request.url)`: the URL with the query string percent-encoded.
pub fn full_url(req: &HReq) -> String {
    reqwest::Url::parse_with_params(&req.url, &req.params).map(|u| u.to_string()).unwrap_or_else(|_| req.url.clone())
}

impl ScrobHttp for ReqwestScrobHttp {
    fn send(&self, req: &HReq) -> Result<HResp, String> {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
        let d = std::time::Duration::from_secs_f64(req.timeout_secs.max(0.001));
        let fail = |e: &reqwest::Error| -> String {
            if req.requests_style {
                let u = reqwest::Url::parse(&req.url).ok();
                let (scheme, host, port, path) = match &u {
                    Some(u) => (u.scheme().to_string(), u.host_str().unwrap_or("").to_string(), u.port_or_known_default().unwrap_or(443), u.path().to_string()),
                    None => ("https".into(), String::new(), 443, req.url.clone()),
                };
                crate::pyhttp::requests_error(&crate::pyhttp::classify(e), &scheme, &host, port, &path, req.timeout_secs)
            } else {
                super::stalkers::py_transport_error(e)
            }
        };
        rt.block_on(async {
            let policy = if req.requests_style { reqwest::redirect::Policy::limited(30) } else { reqwest::redirect::Policy::none() };
            let c = reqwest::Client::builder().user_agent("izies-pet").redirect(policy).connect_timeout(d).read_timeout(d).build().map_err(|e| e.to_string())?;
            let mut b = if req.method == "POST" { c.post(&req.url) } else { c.get(&req.url) };
            if !req.params.is_empty() {
                b = b.query(&req.params);
            }
            for (k, v) in &req.headers {
                b = b.header(k, v);
            }
            if !req.form.is_empty() {
                b = b.form(&req.form);
            }
            if let Some(j) = &req.json {
                b = b.json(j);
            }
            let r = b.send().await.map_err(|e| fail(&e))?;
            let status = r.status().as_u16();
            let url = r.url().to_string();
            let reason = crate::pyhttp::reason_phrase(&r);
            let location = r.headers().get("location").and_then(|v| v.to_str().ok()).map(str::to_string);
            let retry_after = r.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(parse_retry_after);
            let bytes = r.bytes().await.map_err(|e| fail(&e))?;
            let (body, json_error) = match serde_json::from_slice::<Value>(&bytes) {
                Ok(v) => (v, None),
                Err(_) => (Value::Null, Some(super::stalkers::py_json_error(&String::from_utf8_lossy(&bytes)))),
            };
            Ok(HResp { url, status, reason, location, body, json_error, retry_after })
        })
    }
}

/// `Retry-After: <seconds>`; the HTTP-date form is rare enough here to fall back to our own backoff.
pub fn parse_retry_after(v: &str) -> Option<f64> {
    v.trim().parse::<f64>().ok().filter(|s| s.is_finite() && *s >= 0.0)
}

/// Errors from the Spotify API while it is rate limiting us start with this. Callers keep them out of the error
/// channel: the scrobbler logs the pause itself, once, and reports it only if it lasts (see [`SpotifyScrobbler`]).
pub const RATE_LIMITED: &str = "Spotify rate limit:";
/// Backoff when a 429 comes without `Retry-After`: 60 s, doubling for each 429 in a row.
const RATE_LIMIT_BASE: f64 = 60.0;
/// Longest single wait, whatever `Retry-After` says.
const RATE_LIMIT_MAX: f64 = 6.0 * 3600.0;
/// A rate limit that keeps going this long is reported once to the error channel.
const RATE_LIMIT_REPORT_AFTER: f64 = 3600.0;

/// The current Spotify 429 streak.
#[derive(Default)]
struct RateLimit {
    /// No Spotify API call goes out before this time.
    until: f64,
    /// 429s in a row.
    strikes: u32,
    /// When the streak began.
    since: f64,
    reported: bool,
}

/// `httpx.Response.raise_for_status()`: anything outside 2xx raises (httpx does not follow redirects).
pub fn raise_for_status(r: HResp) -> Result<HResp, String> {
    match crate::pyhttp::status_error(r.status, &r.reason, &r.url, r.location.as_deref()) {
        Some(e) => Err(e),
        None => Ok(r),
    }
}

/// `r.raise_for_status(); r.json()`.
fn json_body(r: HResp) -> Result<Value, String> {
    let r = raise_for_status(r)?;
    match r.json_error {
        Some(e) => Err(e),
        None => Ok(r.body),
    }
}

// --- helpers --------------------------------------------------------------------------------------------

/// Spotify gives e.g. "2026-11-18T20:01:02.123Z".
fn parse_played_at(s: &str) -> Result<f64, String> {
    let d = chrono::DateTime::parse_from_rfc3339(s).map_err(|e| e.to_string())?;
    Ok(d.timestamp() as f64 + f64::from(d.timestamp_subsec_nanos()) / 1e9)
}

/// Smallest image at least `want` px wide (lists are largest-first), else the first one.
pub fn pick_image(images: Option<&Value>, want: i64) -> String {
    let list: Vec<&Value> = images
        .and_then(Value::as_array)
        .map(|a| a.iter().filter(|i| i.get("url").and_then(Value::as_str).unwrap_or("").starts_with("https://")).collect())
        .unwrap_or_default();
    if list.is_empty() {
        return String::new();
    }
    let big: Vec<&&Value> = list.iter().filter(|i| i.get("width").and_then(Value::as_i64).unwrap_or(0) >= want).collect();
    let pick = big.last().map(|v| **v).unwrap_or(list[0]);
    pick["url"].as_str().unwrap_or("").to_string()
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrackFields {
    pub track_id: Option<String>,
    pub name: String,
    pub artist: String,
    pub album: String,
    pub url: String,
    pub duration_ms: i64,
    pub image: String,
}

fn s_of(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

pub fn track_fields(track: &Value) -> TrackFields {
    let artist = track
        .get("artists")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|x| s_of(x, "name")).collect::<Vec<_>>().join(", "))
        .unwrap_or_default();
    let album = track.get("album").cloned().unwrap_or(Value::Null);
    TrackFields {
        track_id: track.get("id").and_then(Value::as_str).map(str::to_string),
        name: s_of(track, "name"),
        artist,
        album: s_of(&album, "name"),
        url: track.pointer("/external_urls/spotify").and_then(Value::as_str).unwrap_or("").to_string(),
        duration_ms: track.get("duration_ms").and_then(Value::as_i64).unwrap_or(0),
        image: pick_image(album.get("images"), 300),
    }
}

/// Largest real cover from a Last.fm image list, or "".
pub fn lastfm_image(images: &Value) -> String {
    for img in images.as_array().into_iter().flatten().rev() {
        let url = img.get("#text").and_then(Value::as_str).unwrap_or("");
        if url.starts_with("https://") && !url.contains(LASTFM_PLACEHOLDER) {
            return url.to_string();
        }
    }
    String::new()
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct NowPlaying {
    pub name: String,
    pub artist: String,
    pub album: String,
    pub url: String,
    pub image: String,
    pub first_seen: Option<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Track {
    pub artist: String,
    pub name: String,
    pub album: String,
    pub url: String,
    pub nowplaying: bool,
    pub ts: Option<i64>,
}

/// One play from another source for [`SpotifyScrobbler::add_external_rows`].
#[derive(Clone, Debug, Default)]
pub struct ExtRow {
    pub ts: i64,
    pub name: String,
    pub artist: String,
    pub album: String,
    pub url: String,
    pub image: String,
    pub source: String,
    pub key: String,
}

/// A row for [`SpotifyScrobbler::import_lastfm_rows`].
#[derive(Clone, Debug, Default)]
pub struct ImportRow {
    pub ts: i64,
    pub name: String,
    pub artist: String,
    pub album: String,
    pub url: String,
    pub image: String,
}

#[derive(Default)]
struct Tokens {
    access: Option<String>,
    expires_at: f64,
    app: Option<String>,
    app_expires_at: f64,
}

pub struct SpotifyScrobbler {
    client_id: String,
    client_secret: String,
    refresh_token: Mutex<String>,
    inbox_url: String,
    inbox_token: String,
    http: Arc<dyn ScrobHttp>,
    timeout: f64,
    tokens: Mutex<Tokens>,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    last_now_playing: Mutex<Option<NowPlaying>>,
    db: Mutex<Connection>,
    limit: Mutex<RateLimit>,
}

pub fn system_clock() -> Arc<dyn Fn() -> f64 + Send + Sync> {
    Arc::new(crate::framework::globals::now_secs)
}

impl SpotifyScrobbler {
    pub fn new(
        client_id: &str,
        client_secret: &str,
        refresh_token: &str,
        db_path: &str,
        http: Arc<dyn ScrobHttp>,
        inbox_url: &str,
        inbox_token: &str,
        clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    ) -> rusqlite::Result<Self> {
        let db = Connection::open(db_path)?;
        db.execute_batch(SCHEMA)?;
        let mut cols = Vec::new();
        {
            let mut st = db.prepare("PRAGMA table_info(listens)")?;
            let rows = st.query_map([], |r| r.get::<_, String>(1))?;
            for c in rows {
                cols.push(c?);
            }
        }
        for (col, ddl) in [("source", "TEXT NOT NULL DEFAULT 'spotify'"), ("image", "TEXT")] {
            if !cols.iter().any(|c| c == col) {
                db.execute(&format!("ALTER TABLE listens ADD COLUMN {col} {ddl}"), [])?;
            }
        }
        Ok(SpotifyScrobbler {
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            refresh_token: Mutex::new(refresh_token.into()),
            inbox_url: inbox_url.into(),
            inbox_token: inbox_token.into(),
            http,
            timeout: 10.0,
            tokens: Mutex::new(Tokens::default()),
            clock,
            last_now_playing: Mutex::new(None),
            db: Mutex::new(db),
            limit: Mutex::new(RateLimit::default()),
        })
    }

    /// Built from the environment the way the stalker does (`SpotifyScrobbler()`).
    pub fn from_secrets(secrets: &Secrets, db_path: &str) -> rusqlite::Result<Self> {
        Self::new(
            secrets.spotify_client_id().unwrap_or(""),
            secrets.spotify_client_secret().unwrap_or(""),
            secrets.spotify_refresh_token().unwrap_or(""),
            db_path,
            Arc::new(ReqwestScrobHttp::new()),
            secrets.lostfm_inbox_url().unwrap_or(""),
            secrets.lostfm_inbox_token().unwrap_or(""),
            system_clock(),
        )
    }

    /// `SpotifyScrobbler.configured()`.
    pub fn configured(secrets: &Secrets) -> bool {
        secrets.spotify_client_id().is_some() && secrets.spotify_client_secret().is_some() && secrets.spotify_refresh_token().is_some()
    }

    pub fn refresh_token(&self) -> String {
        self.refresh_token.lock().unwrap().clone()
    }

    pub fn last_now_playing(&self) -> Option<NowPlaying> {
        self.last_now_playing.lock().unwrap().clone()
    }

    pub fn set_last_now_playing(&self, np: Option<NowPlaying>) {
        *self.last_now_playing.lock().unwrap() = np;
    }

    fn sendr(&self, req: &HReq) -> Result<HResp, String> {
        let mut r = self.http.send(req)?;
        r.url = full_url(req);
        Ok(r)
    }

    /// One call to Spotify (accounts or Web API). While a 429 wait is running nothing goes out; a 429 starts or
    /// lengthens the wait (`Retry-After` when given, else 60 s doubling per 429 in a row, at most 6 h) and any
    /// other answer ends the streak. Waits are logged as warnings, not errors: one 429 clears by itself. Only a
    /// streak that lasts over an hour is printed as an error, once.
    fn spotify_send(&self, req: &HReq) -> Result<HResp, String> {
        let now = (self.clock)();
        {
            let l = self.limit.lock().unwrap();
            if now < l.until {
                return Err(format!("{RATE_LIMITED} waiting {}s more", (l.until - now).ceil() as i64));
            }
        }
        let r = self.sendr(req)?;
        let mut l = self.limit.lock().unwrap();
        if r.status != 429 {
            if l.strikes > 0 {
                log::info!("[spotify] answering again after {} rate-limited call(s)", l.strikes);
                *l = RateLimit::default();
            }
            return Ok(r);
        }
        if l.strikes == 0 {
            l.since = now;
        }
        let backoff = RATE_LIMIT_BASE * 2f64.powi(l.strikes.min(16) as i32);
        let wait = r.retry_after.filter(|s| *s > 0.0).unwrap_or(backoff).clamp(1.0, RATE_LIMIT_MAX);
        l.strikes += 1;
        l.until = now + wait;
        let wait_s = wait.ceil() as i64;
        if !l.reported && now - l.since >= RATE_LIMIT_REPORT_AFTER {
            l.reported = true;
            println!("[spotify] Error: Spotify has been rate limiting the bot (429) for {} min; Spotify reads wait {wait_s}s", ((now - l.since) / 60.0) as i64);
        } else {
            log::warn!("[spotify] rate limited (429); Spotify reads wait {wait_s}s");
        }
        Err(format!("{RATE_LIMITED} 429 from Spotify, waiting {wait_s}s"))
    }

    /// `timeout=` of the httpx calls (the stalker passes `settings.lastfm_timeout`).
    pub fn with_timeout(mut self, secs: f64) -> Self {
        self.timeout = secs;
        self
    }

    // --- auth ----------------------------------------------------------------------------------------
    fn basic(&self) -> String {
        use std::fmt::Write;
        let raw = format!("{}:{}", self.client_id, self.client_secret);
        const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::from("Basic ");
        for c in raw.as_bytes().chunks(3) {
            let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
            let _ = write!(out, "{}{}", T[(n >> 18) as usize & 63] as char, T[(n >> 12) as usize & 63] as char);
            out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
            out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
        }
        out
    }

    fn token(&self) -> Result<String, String> {
        {
            let t = self.tokens.lock().unwrap();
            if let Some(a) = &t.access {
                if (self.clock)() < t.expires_at - 60.0 {
                    return Ok(a.clone());
                }
            }
        }
        let r = self.spotify_send(&HReq {
            method: "POST",
            url: TOKEN_URL.into(),
            form: vec![("grant_type".into(), "refresh_token".into()), ("refresh_token".into(), self.refresh_token())],
            headers: vec![("Authorization".into(), self.basic())],
            timeout_secs: self.timeout,
            ..Default::default()
        })?;
        let body = json_body(r)?;
        let access = body.get("access_token").and_then(Value::as_str).ok_or("no access_token")?.to_string();
        let mut t = self.tokens.lock().unwrap();
        t.access = Some(access.clone());
        t.expires_at = (self.clock)() + body.get("expires_in").and_then(Value::as_i64).unwrap_or(3600) as f64;
        if let Some(rt) = body.get("refresh_token").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            *self.refresh_token.lock().unwrap() = rt.to_string();
        }
        Ok(access)
    }

    fn get(&self, path: &str, params: Vec<(String, String)>) -> Result<Option<Value>, String> {
        let req = |tok: String| HReq {
            method: "GET",
            url: format!("{API}{path}"),
            params: params.clone(),
            headers: vec![("Authorization".into(), format!("Bearer {tok}"))],
            timeout_secs: self.timeout,
            ..Default::default()
        };
        let mut r = self.spotify_send(&req(self.token()?))?;
        if r.status == 401 {
            self.tokens.lock().unwrap().access = None;
            r = self.spotify_send(&req(self.token()?))?;
        }
        if r.status == 204 {
            return Ok(None);
        }
        Ok(Some(json_body(r)?))
    }

    // --- sync ----------------------------------------------------------------------------------------
    /// Stores Spotify's last 50 finished plays. Idempotent (played_at is unique).
    pub fn sync_history(&self) -> Result<usize, String> {
        let data = self.get("/me/player/recently-played", vec![("limit".into(), "50".into())])?.unwrap_or(Value::Null);
        let mut rows = Vec::new();
        for item in data.get("items").and_then(Value::as_array).into_iter().flatten() {
            let f = track_fields(item.get("track").unwrap_or(&Value::Null));
            let played_at = s_of(item, "played_at");
            if played_at.is_empty() || f.name.is_empty() {
                continue;
            }
            // played_at is when the play ended; Last.fm-style timestamps are start times.
            let started = (parse_played_at(&played_at)? - f.duration_ms as f64 / 1000.0) as i64;
            rows.push((started, played_at, f));
        }
        let db = self.db.lock().unwrap();
        let tx_err = |e: rusqlite::Error| e.to_string();
        let mut st = db
            .prepare(
                "INSERT INTO listens (started_at, played_at, track_id, name, artist, album, url, duration_ms, image)
                 VALUES (?,?,?,?,?,?,?,?,?) ON CONFLICT(played_at) DO UPDATE SET image = COALESCE(listens.image, excluded.image)",
            )
            .map_err(tx_err)?;
        for (started, played_at, f) in &rows {
            st.execute(params![started, played_at, f.track_id, f.name, f.artist, f.album, f.url, f.duration_ms, f.image]).map_err(tx_err)?;
        }
        Ok(rows.len())
    }

    pub fn now_playing(&self) -> Result<Option<TrackFields>, String> {
        let Some(data) = self.get("/me/player/currently-playing", vec![])? else { return Ok(None) };
        if data.is_null() || data.get("is_playing").and_then(Value::as_bool) != Some(true) || data.get("currently_playing_type").and_then(Value::as_str) != Some("track") {
            return Ok(None);
        }
        Ok(data.get("item").filter(|i| !i.is_null()).map(track_fields))
    }

    /// Fetches plays sent to the lostfm inbox; returns the inbox's now-playing track.
    pub fn pull_inbox(&self) -> Result<Option<NowPlaying>, String> {
        if self.inbox_url.is_empty() || self.inbox_token.is_empty() {
            return Ok(None);
        }
        let mut after: i64 = {
            let db = self.db.lock().unwrap();
            db.query_row("SELECT v FROM meta WHERE k = 'inbox_after'", [], |r| r.get::<_, String>(0)).ok().and_then(|v| v.parse().ok()).unwrap_or(0)
        };
        let mut np = None;
        for _ in 0..20 {
            let r = self.sendr(&HReq {
                method: "GET",
                url: self.inbox_url.clone(),
                params: vec![("after".into(), after.to_string())],
                headers: vec![("Authorization".into(), format!("Token {}", self.inbox_token))],
                timeout_secs: self.timeout,
                ..Default::default()
            })?;
            let body = json_body(r)?;
            let mut rows = Vec::new();
            for l in body.get("listens").and_then(Value::as_array).into_iter().flatten() {
                let id = l.get("id").ok_or("KeyError: id")?;
                let id = id.as_i64().map(|i| i.to_string()).or_else(|| id.as_str().map(str::to_string)).unwrap_or_default();
                rows.push(ExtRow {
                    ts: l.get("listened_at").and_then(Value::as_i64).ok_or("KeyError: listened_at")?,
                    name: l.get("track").and_then(Value::as_str).ok_or("KeyError: track")?.into(),
                    artist: l.get("artist").and_then(Value::as_str).ok_or("KeyError: artist")?.into(),
                    album: s_of(l, "album"),
                    url: s_of(l, "url"),
                    image: String::new(),
                    source: "inbox".into(),
                    key: format!("inbox:{id}"),
                });
            }
            self.add_external_rows(&rows)?;
            after = body.get("next").and_then(Value::as_i64).unwrap_or(after);
            self.db
                .lock()
                .unwrap()
                .execute("INSERT INTO meta (k, v) VALUES ('inbox_after', ?) ON CONFLICT(k) DO UPDATE SET v = excluded.v", params![after.to_string()])
                .map_err(|e| e.to_string())?;
            if let Some(p) = body.get("now_playing").filter(|p| !p.is_null() && p.as_object().map(|o| !o.is_empty()).unwrap_or(true)) {
                np = Some(NowPlaying { name: s_of(p, "track"), artist: s_of(p, "artist"), album: s_of(p, "album"), url: s_of(p, "url"), image: String::new(), first_seen: None });
            }
            if body.get("more").and_then(Value::as_bool) != Some(true) {
                break;
            }
        }
        Ok(np)
    }

    // --- read ----------------------------------------------------------------------------------------
    /// Newest first, in the Last.fm parser's shape. Errors on Spotify API failures.
    pub fn recent_tracks(&self, limit: i64) -> Result<Vec<Track>, String> {
        self.sync_history()?;
        let sp = self.now_playing()?;
        let inbox_np = match self.pull_inbox() {
            Ok(v) => v,
            Err(e) => {
                println!("[lostfm] inbox pull failed: {e}");
                None
            }
        };
        let mut np = sp.map(|f| NowPlaying { name: f.name, artist: f.artist, album: f.album, url: f.url, image: f.image, first_seen: None }).or(inbox_np);
        {
            let mut last = self.last_now_playing.lock().unwrap();
            if let Some(n) = np.as_mut() {
                let same = last.as_ref().map(|p| (&p.name, &p.artist) == (&n.name, &n.artist)).unwrap_or(false);
                n.first_seen = if same { last.as_ref().and_then(|p| p.first_seen) } else { Some((self.clock)() as i64) };
            }
            *last = np.clone();
        }
        let mut tracks = Vec::new();
        if let Some(n) = np {
            tracks.push(Track { artist: n.artist, name: n.name, album: n.album, url: n.url, nowplaying: true, ts: None });
        }
        let db = self.db.lock().unwrap();
        let mut st = db.prepare("SELECT artist, name, album, url, started_at FROM listens ORDER BY started_at DESC LIMIT ?").map_err(|e| e.to_string())?;
        let rows = st
            .query_map([limit], |r| {
                Ok(Track {
                    artist: r.get(0)?,
                    name: r.get(1)?,
                    album: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    url: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    nowplaying: false,
                    ts: Some(r.get(4)?),
                })
            })
            .map_err(|e| e.to_string())?;
        for r in rows {
            tracks.push(r.map_err(|e| e.to_string())?);
        }
        Ok(tracks)
    }

    pub fn top(&self, field: &str, since: i64, limit: i64) -> Result<Vec<(String, i64)>, String> {
        if !["artist", "name", "album"].contains(&field) {
            return Err(format!("ValueError: {field}"));
        }
        let db = self.db.lock().unwrap();
        let mut st = db
            .prepare(&format!("SELECT {field}, COUNT(*) c FROM listens WHERE started_at >= ? GROUP BY {field} ORDER BY c DESC LIMIT ?"))
            .map_err(|e| e.to_string())?;
        let rows = st.query_map(params![since, limit], |r| Ok((r.get::<_, Option<String>>(0)?.unwrap_or_default(), r.get::<_, i64>(1)?))).map_err(|e| e.to_string())?;
        rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
    }

    pub fn count(&self, since: i64) -> i64 {
        self.db.lock().unwrap().query_row("SELECT COUNT(*) FROM listens WHERE started_at >= ?", [since], |r| r.get(0)).unwrap_or(0)
    }

    /// Runs a raw query for one value (tests and tools).
    pub fn query_one_string(&self, sql: &str) -> Option<String> {
        self.db.lock().unwrap().query_row(sql, [], |r| r.get::<_, Option<String>>(0)).ok().flatten()
    }

    // --- other sources -------------------------------------------------------------------------------
    /// Skips plays another source already has (same name within 5 minutes); re-adding a row only fills a
    /// missing image. Returns how many new plays were added.
    pub fn add_external_rows(&self, rows: &[ExtRow]) -> Result<usize, String> {
        let e = |x: rusqlite::Error| x.to_string();
        let mut added = 0;
        let db = self.db.lock().unwrap();
        for r in rows {
            if r.ts == 0 || r.name.is_empty() {
                continue;
            }
            let exists: bool = db.query_row("SELECT 1 FROM listens WHERE played_at = ?", [&r.key], |_| Ok(true)).unwrap_or(false);
            if exists {
                if !r.image.is_empty() {
                    db.execute("UPDATE listens SET image = ? WHERE played_at = ? AND (image IS NULL OR image = '')", params![r.image, r.key]).map_err(e)?;
                }
                continue;
            }
            let dup: Option<i64> = db
                .query_row("SELECT rowid FROM listens WHERE source != ? AND name = ? AND ABS(started_at - ?) <= ?", params![r.source, r.name, r.ts, SAME_PLAY_SECONDS], |x| x.get(0))
                .ok();
            if let Some(rowid) = dup {
                if !r.image.is_empty() {
                    db.execute("UPDATE listens SET image = ? WHERE rowid = ? AND (image IS NULL OR image = '')", params![r.image, rowid]).map_err(e)?;
                }
                continue;
            }
            let image: Option<&str> = if r.image.is_empty() { None } else { Some(&r.image) };
            db.execute(
                "INSERT INTO listens (started_at, played_at, track_id, name, artist, album, url, duration_ms, source, image) VALUES (?,?,NULL,?,?,?,?,NULL,?,?)",
                params![r.ts, r.key, r.name, r.artist, r.album, r.url, r.source, image],
            )
            .map_err(e)?;
            added += 1;
        }
        Ok(added)
    }

    pub fn import_lastfm_rows(&self, rows: &[ImportRow]) -> Result<usize, String> {
        let ext: Vec<ExtRow> = rows
            .iter()
            .filter(|r| r.ts != 0 && !r.name.is_empty())
            .map(|r| ExtRow {
                ts: r.ts,
                name: r.name.clone(),
                artist: r.artist.clone(),
                album: r.album.clone(),
                url: r.url.clone(),
                image: r.image.clone(),
                source: "lastfm".into(),
                key: format!("lastfm:{}:{}", r.ts, r.name),
            })
            .collect();
        self.add_external_rows(&ext)
    }

    // --- artist images -------------------------------------------------------------------------------
    fn app_get(&self, path: &str, params: Vec<(String, String)>) -> Result<Value, String> {
        let token = {
            let t = self.tokens.lock().unwrap();
            match &t.app {
                Some(a) if (self.clock)() <= t.app_expires_at - 60.0 => Some(a.clone()),
                _ => None,
            }
        };
        let token = match token {
            Some(t) => t,
            None => {
                let r = self.spotify_send(&HReq {
                    method: "POST",
                    url: TOKEN_URL.into(),
                    form: vec![("grant_type".into(), "client_credentials".into())],
                    headers: vec![("Authorization".into(), self.basic())],
                    timeout_secs: self.timeout,
                    ..Default::default()
                })?;
                let body = json_body(r)?;
                let a = body.get("access_token").and_then(Value::as_str).ok_or("no access_token")?.to_string();
                let mut t = self.tokens.lock().unwrap();
                t.app = Some(a.clone());
                t.app_expires_at = (self.clock)() + body.get("expires_in").and_then(Value::as_i64).unwrap_or(3600) as f64;
                a
            }
        };
        let r = self.spotify_send(&HReq {
            method: "GET",
            url: format!("{API}{path}"),
            params,
            headers: vec![("Authorization".into(), format!("Bearer {token}"))],
            timeout_secs: self.timeout,
            ..Default::default()
        })?;
        Ok(json_body(r)?)
    }

    /// Looks up a picture for up to `budget` artists that don't have one cached yet.
    pub fn fill_artist_images(&self, names: &[String], mut budget: i32, now: Option<i64>) {
        let now = now.unwrap_or_else(|| (self.clock)() as i64);
        if names.is_empty() {
            return;
        }
        let known: HashMap<String, (Option<String>, i64)> = {
            let db = self.db.lock().unwrap();
            let sql = format!("SELECT name, image, fetched_at FROM artists WHERE name IN ({})", vec!["?"; names.len()].join(","));
            let mut st = db.prepare(&sql).unwrap();
            let rows = st.query_map(params_from_iter(names.iter()), |r| Ok((r.get::<_, String>(0)?, (r.get::<_, Option<String>>(1)?, r.get::<_, i64>(2)?)))).unwrap();
            rows.filter_map(Result::ok).collect()
        };
        for name in names {
            if budget <= 0 {
                break;
            }
            let (img, at) = known.get(name).cloned().unwrap_or((None, 0));
            if img.as_deref().map(|s| !s.is_empty()).unwrap_or(false) || (at != 0 && now - at < ARTIST_IMAGE_RETRY) {
                continue;
            }
            budget -= 1;
            let lead = name.split(", ").next().unwrap_or("").to_string();
            let found = self.app_get("/search", vec![("q".into(), lead.clone()), ("type".into(), "artist".into()), ("limit".into(), "5".into())]);
            let body = match found {
                Ok(b) => b,
                Err(e) => {
                    if !e.starts_with(RATE_LIMITED) {
                        println!("[lostfm] artist image lookup failed for {lead:?}: {e}");
                    }
                    break;
                }
            };
            let items = body.pointer("/artists/items").and_then(Value::as_array).cloned().unwrap_or_default();
            let m = items.iter().find(|a| s_of(a, "name").to_lowercase() == lead.to_lowercase());
            let image = m.map(|a| pick_image(a.get("images"), 300)).unwrap_or_default();
            let url = m.map(|a| a.pointer("/external_urls/spotify").and_then(Value::as_str).unwrap_or("").to_string()).unwrap_or_default();
            let _ = self.db.lock().unwrap().execute(
                "INSERT INTO artists (name, image, url, fetched_at) VALUES (?,?,?,?) ON CONFLICT(name) DO UPDATE SET image = excluded.image, url = excluded.url, fetched_at = excluded.fetched_at",
                params![name, image, url, now],
            );
        }
    }

    // --- public stats --------------------------------------------------------------------------------
    pub fn stats(&self, now: Option<i64>, recent: i64, top: i64, days: i64, fetch_images: bool) -> Value {
        let now = now.unwrap_or_else(|| (self.clock)() as i64);
        let periods: [(&str, Option<i64>); 4] = [("7d", Some(7)), ("30d", Some(30)), ("365d", Some(365)), ("all", None)];
        if fetch_images {
            let mut names: Vec<String> = Vec::new();
            {
                let db = self.db.lock().unwrap();
                for (_, d) in periods {
                    let since = d.map(|d| now - d * 86400).unwrap_or(0);
                    let mut st = db.prepare("SELECT artist FROM listens WHERE started_at >= ? GROUP BY artist ORDER BY COUNT(*) DESC LIMIT 12").unwrap();
                    let rows = st.query_map([since], |r| r.get::<_, String>(0)).unwrap();
                    names.extend(rows.filter_map(Result::ok));
                }
            }
            let mut seen = std::collections::HashSet::new();
            names.retain(|n| seen.insert(n.clone()));
            self.fill_artist_images(&names, 8, None);
        }
        let db = self.db.lock().unwrap();
        let (total, first): (i64, Option<i64>) = db.query_row("SELECT COUNT(*), MIN(started_at) FROM listens", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap_or((0, None));
        let artists: i64 = db.query_row("SELECT COUNT(DISTINCT artist) FROM listens", [], |r| r.get(0)).unwrap_or(0);
        let tracks: i64 = db.query_row("SELECT COUNT(*) FROM (SELECT 1 FROM listens GROUP BY name, artist)", [], |r| r.get(0)).unwrap_or(0);
        let os = |r: &rusqlite::Row, i: usize| r.get::<_, Option<String>>(i).map(|v| v.unwrap_or_default());
        let recent_rows: Vec<Value> = {
            let mut st = db
                .prepare(
                    "SELECT artist, name, album, url, started_at, COALESCE(NULLIF(image, ''), (SELECT MAX(image) FROM listens m WHERE m.name = l.name AND m.artist = l.artist)) FROM listens l ORDER BY started_at DESC LIMIT ?",
                )
                .unwrap();
            let rows = st
                .query_map([recent], |r| Ok(json!({"name": r.get::<_, String>(1)?, "artist": r.get::<_, String>(0)?, "album": os(r, 2)?, "url": os(r, 3)?, "image": os(r, 5)?, "ts": r.get::<_, i64>(4)?})))
                .unwrap();
            rows.filter_map(Result::ok).collect()
        };
        let mut daily = Map::new();
        {
            let mut st = db.prepare("SELECT date(started_at, 'unixepoch') d, COUNT(*) FROM listens WHERE started_at >= ? GROUP BY d").unwrap();
            let rows = st.query_map([now - days * 86400], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).unwrap();
            for (d, c) in rows.filter_map(Result::ok) {
                daily.insert(d, json!(c));
            }
        }
        let mut per = Map::new();
        for (label, d) in periods {
            let since = d.map(|d| now - d * 86400).unwrap_or(0);
            let plays: i64 = db.query_row("SELECT COUNT(*) FROM listens WHERE started_at >= ?", [since], |r| r.get(0)).unwrap_or(0);
            let artists_v: Vec<Value> = {
                let mut st = db.prepare("SELECT l.artist, COUNT(*) c, ar.image, ar.url FROM listens l LEFT JOIN artists ar ON ar.name = l.artist WHERE l.started_at >= ? GROUP BY l.artist ORDER BY c DESC LIMIT ?").unwrap();
                let rows = st.query_map(params![since, top], |r| Ok(json!({"name": r.get::<_, String>(0)?, "plays": r.get::<_, i64>(1)?, "image": os(r, 2)?, "url": os(r, 3)?}))).unwrap();
                rows.filter_map(Result::ok).collect()
            };
            let tracks_v: Vec<Value> = {
                let mut st = db.prepare("SELECT name, artist, COUNT(*) c, MAX(image), MAX(url) FROM listens WHERE started_at >= ? GROUP BY name, artist ORDER BY c DESC LIMIT ?").unwrap();
                let rows = st.query_map(params![since, top], |r| Ok(json!({"name": r.get::<_, String>(0)?, "artist": r.get::<_, String>(1)?, "plays": r.get::<_, i64>(2)?, "image": os(r, 3)?, "url": os(r, 4)?}))).unwrap();
                rows.filter_map(Result::ok).collect()
            };
            let albums_v: Vec<Value> = {
                let mut st = db.prepare("SELECT album, artist, COUNT(*) c, MAX(image) FROM listens WHERE started_at >= ? AND album != '' GROUP BY album, artist ORDER BY c DESC LIMIT ?").unwrap();
                let rows = st.query_map(params![since, top], |r| Ok(json!({"name": r.get::<_, String>(0)?, "artist": r.get::<_, String>(1)?, "plays": r.get::<_, i64>(2)?, "image": os(r, 3)?}))).unwrap();
                rows.filter_map(Result::ok).collect()
            };
            per.insert(label.into(), json!({"plays": plays, "artists": artists_v, "tracks": tracks_v, "albums": albums_v}));
        }
        json!({"generated_at": now, "total": total, "artists": artists, "tracks": tracks, "first": first, "periods": per, "daily": daily, "recent": recent_rows, "now_playing": Value::Null})
    }
}

/// Where the stalker publishes its scrobbler for `lostfm_push` (`shared._stalker_instances["lastfm"].scrobbler`).
#[derive(Default)]
pub struct ScrobblerSlot(Mutex<Option<Arc<SpotifyScrobbler>>>);

impl ScrobblerSlot {
    pub fn set(&self, s: Option<Arc<SpotifyScrobbler>>) {
        *self.0.lock().unwrap() = s;
    }
    pub fn get(&self) -> Option<Arc<SpotifyScrobbler>> {
        self.0.lock().unwrap().clone()
    }
}

/// Last.fm-parser shaped dict of a [`Track`] (what the stalker consumes).
pub fn track_json(t: &Track) -> Value {
    json!({"artist": t.artist, "name": t.name, "album": t.album, "url": t.url, "nowplaying": t.nowplaying, "ts": t.ts})
}

/// `LastFMStalker.__init__`: when Spotify is configured, builds the scrobbler (`settings.listens_db`,
/// `timeout=request_timeout`), publishes it in [`ScrobblerSlot`] for `lostfm_push` and makes the Last.fm
/// stalker poll it through [`SpotifySource`].
pub fn install(app: &crate::framework::Ctx, request_timeout: f64) -> Result<(), String> {
    if !SpotifyScrobbler::configured(&app.secrets) {
        return Ok(());
    }
    let db_path = app.cfg.setting("listens_db").and_then(|v| v.as_str().map(str::to_string)).unwrap_or_else(|| "listens.db".into());
    match SpotifyScrobbler::from_secrets(&app.secrets, &db_path) {
        Ok(s) => {
            let s = Arc::new(s.with_timeout(request_timeout));
            app.globals.ext::<ScrobblerSlot>().set(Some(s.clone()));
            app.globals.ext::<super::stalkers::SpotifySource>().set(Arc::new(move |limit| s.recent_tracks(limit).map(|t| t.iter().map(track_json).collect())));
        }
        // `SpotifyScrobbler(...)` raises in `LastFMStalker.__init__`.
        Err(e) => return Err(format!("sqlite3.OperationalError: {}", sqlite_message(&e))),
    }
    Ok(())
}

/// The sqlite3 error text Python's `sqlite3.OperationalError` shows (`sqlite3_errmsg`).
fn sqlite_message(e: &rusqlite::Error) -> String {
    match e {
        rusqlite::Error::SqliteFailure(f, Some(m)) if f.code == rusqlite::ErrorCode::CannotOpen => m.split(": ").next().unwrap_or(m).to_string(),
        rusqlite::Error::SqliteFailure(_, Some(m)) => m.clone(),
        rusqlite::Error::SqliteFailure(f, None) => f.to_string(),
        e => e.to_string(),
    }
}

/// No loops or commands of its own; the stalker constructs it.
pub fn register(_reg: &mut Registry) {}

#[cfg(test)]
pub mod testing {
    use super::*;

    pub type Handler = dyn Fn(&HReq) -> HResp + Send + Sync;
    pub struct FakeHttp {
        pub handler: Box<Handler>,
        pub log: Mutex<Vec<HReq>>,
    }
    impl FakeHttp {
        pub fn new(f: impl Fn(&HReq) -> HResp + Send + Sync + 'static) -> Arc<FakeHttp> {
            Arc::new(FakeHttp { handler: Box::new(f), log: Mutex::new(vec![]) })
        }
        pub fn paths(&self) -> Vec<String> {
            self.log.lock().unwrap().iter().map(|r| r.url.split_once("://").map(|x| x.1).unwrap_or(&r.url).split_once('/').map(|x| format!("/{}", x.1)).unwrap_or_default()).collect()
        }
    }
    impl ScrobHttp for FakeHttp {
        fn send(&self, req: &HReq) -> Result<HResp, String> {
            self.log.lock().unwrap().push(req.clone());
            Ok((self.handler)(req))
        }
    }
    pub fn resp(status: u16, body: Value) -> HResp {
        HResp { url: String::new(), status, reason: reqwest::StatusCode::from_u16(status).ok().and_then(|c| c.canonical_reason()).unwrap_or("").to_string(), location: None, body, json_error: None, retry_after: None }
    }
    pub fn tmp_db(tag: &str) -> String {
        let d = std::env::temp_dir().join(format!("ms-scrob-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_file(&d);
        d.to_string_lossy().into()
    }
    pub fn track(name: &str, artist: &str) -> Value {
        json!({"id": name, "name": name, "artists": [{"name": artist}],
            "external_urls": {"spotify": format!("https://open.spotify.com/track/{name}")}, "duration_ms": 200000,
            "album": {"name": "Alb", "images": [{"url": "https://i.scdn.co/a640", "width": 640},
                {"url": format!("https://i.scdn.co/{}300", name.to_lowercase()), "width": 300},
                {"url": "https://i.scdn.co/a64", "width": 64}]}})
    }
    pub fn make(tag: &str, recent: Value, current: Option<Value>) -> (SpotifyScrobbler, Arc<FakeHttp>) {
        let h = FakeHttp::new(move |r| {
            if r.url.ends_with("/api/token") {
                resp(200, json!({"access_token": "t", "expires_in": 3600}))
            } else if r.url.ends_with("recently-played") {
                resp(200, json!({"items": recent}))
            } else if r.url.ends_with("currently-playing") {
                match &current {
                    None => resp(204, Value::Null),
                    Some(c) => resp(200, c.clone()),
                }
            } else {
                resp(404, Value::Null)
            }
        });
        (SpotifyScrobbler::new("id", "secret", "rt", &tmp_db(tag), h.clone(), "", "", system_clock()).unwrap(), h)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    fn names(t: &[Track]) -> Vec<String> {
        t.iter().map(|t| t.name.clone()).collect()
    }
    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> i64 {
        chrono::NaiveDate::from_ymd_opt(y, mo, d).unwrap().and_hms_opt(h, mi, s).unwrap().and_utc().timestamp()
    }

    /// tests/test_scrobbler.py
    #[test]
    fn history_is_stored_once_with_start_times() {
        let recent = json!([{"played_at": "2026-11-18T20:03:20Z", "track": track("B", "Y")}, {"played_at": "2026-11-18T20:00:00.500Z", "track": track("A", "X")}]);
        let (s, _) = make("hist", recent, None);
        s.sync_history().unwrap();
        s.sync_history().unwrap();
        let tracks = s.recent_tracks(50).unwrap();
        assert_eq!(names(&tracks), ["B", "A"]);
        assert_eq!(tracks[0].ts, Some(at(2026, 11, 18, 20, 3, 20) - 200));
        assert_eq!(s.count(0), 2);
        assert_eq!(s.top("artist", 0, 10).unwrap()[0].1, 1);
        assert_eq!(s.query_one_string("SELECT image FROM listens WHERE name = 'A'").unwrap(), "https://i.scdn.co/a300");
    }

    #[test]
    fn now_playing_comes_first() {
        let cur = json!({"is_playing": true, "currently_playing_type": "track", "item": track("N", "Z")});
        let (s, _) = make("np", json!([]), Some(cur));
        assert_eq!(s.recent_tracks(50).unwrap(), vec![Track { artist: "Z".into(), name: "N".into(), album: "Alb".into(), url: "https://open.spotify.com/track/N".into(), nowplaying: true, ts: None }]);
    }

    #[test]
    fn paused_or_podcast_is_not_now_playing() {
        let cur = json!({"is_playing": false, "currently_playing_type": "track", "item": track("N", "Z")});
        let (s, _) = make("paused", json!([]), Some(cur));
        assert!(s.recent_tracks(50).unwrap().is_empty());
    }

    /// A 429 starts a wait: nothing goes to Spotify until `Retry-After` has passed, and the first answer after
    /// it ends the streak. Waits without `Retry-After` start at 60 s and double.
    #[test]
    fn rate_limit_waits_for_retry_after_then_resumes() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        let limited = Arc::new(AtomicBool::new(true));
        let with_header = Arc::new(AtomicBool::new(true));
        let (l2, w2) = (limited.clone(), with_header.clone());
        let h = FakeHttp::new(move |r| {
            if r.url.ends_with("/api/token") {
                return resp(200, json!({"access_token": "t", "expires_in": 1_000_000}));
            }
            if l2.load(Ordering::SeqCst) {
                let mut x = resp(429, Value::Null);
                x.retry_after = w2.load(Ordering::SeqCst).then_some(120.0);
                return x;
            }
            if r.url.ends_with("currently-playing") { resp(204, Value::Null) } else { resp(200, json!({"items": []})) }
        });
        let now = Arc::new(AtomicU64::new(1_000_000));
        let n2 = now.clone();
        let clock: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(move || n2.load(Ordering::SeqCst) as f64);
        let s = SpotifyScrobbler::new("id", "secret", "rt", &tmp_db("429"), h.clone(), "", "", clock).unwrap();
        let api_calls = || h.paths().iter().filter(|p| p.starts_with("/v1/")).count();

        let e = s.recent_tracks(50).unwrap_err();
        assert!(e.starts_with(RATE_LIMITED), "{e}");
        assert_eq!(api_calls(), 1);
        // Within the wait: no request at all.
        now.fetch_add(119, Ordering::SeqCst);
        assert!(s.recent_tracks(50).unwrap_err().starts_with(RATE_LIMITED));
        assert_eq!(api_calls(), 1);
        // After it: one try, still limited, no header -> our own backoff (2nd strike = 120 s).
        with_header.store(false, Ordering::SeqCst);
        now.fetch_add(2, Ordering::SeqCst);
        assert!(s.recent_tracks(50).is_err());
        assert_eq!(api_calls(), 2);
        now.fetch_add(119, Ordering::SeqCst);
        assert!(s.recent_tracks(50).is_err());
        assert_eq!(api_calls(), 2);
        // Spotify answers again: the poll works and the streak is over.
        limited.store(false, Ordering::SeqCst);
        now.fetch_add(2, Ordering::SeqCst);
        assert!(s.recent_tracks(50).unwrap().is_empty());
        assert_eq!(s.limit.lock().unwrap().strikes, 0);
        // The next 429 starts over at 60 s.
        limited.store(true, Ordering::SeqCst);
        assert!(s.recent_tracks(50).is_err());
        assert_eq!(s.limit.lock().unwrap().until, now.load(Ordering::SeqCst) as f64 + 60.0);
    }

    #[test]
    fn retry_after_header_parses_seconds_only() {
        assert_eq!(parse_retry_after(" 30 "), Some(30.0));
        assert_eq!(parse_retry_after("Wed, 21 Oct 2026 07:28:00 GMT"), None);
        assert_eq!(parse_retry_after("-1"), None);
    }

    #[test]
    fn token_is_reused() {
        let (s, h) = make("tok", json!([]), None);
        s.recent_tracks(50).unwrap();
        s.recent_tracks(50).unwrap();
        assert_eq!(h.paths().iter().filter(|p| *p == "/api/token").count(), 1);
    }

    #[test]
    fn expired_token_is_refreshed_on_401() {
        let rejected = Mutex::new(false);
        let tokens = Mutex::new(0);
        let h = FakeHttp::new(move |r| {
            if r.url.ends_with("/api/token") {
                *tokens.lock().unwrap() += 1;
                return resp(200, json!({"access_token": format!("t{}", tokens.lock().unwrap()), "expires_in": 3600}));
            }
            let mut rj = rejected.lock().unwrap();
            if !*rj {
                *rj = true;
                return resp(401, Value::Null);
            }
            if r.url.ends_with("currently-playing") { resp(204, Value::Null) } else { resp(200, json!({"items": []})) }
        });
        let s = SpotifyScrobbler::new("id", "secret", "rt", &tmp_db("401"), h.clone(), "", "", system_clock()).unwrap();
        assert!(s.recent_tracks(50).unwrap().is_empty());
        assert_eq!(h.paths().iter().filter(|p| *p == "/api/token").count(), 2);
    }

    #[test]
    fn rotated_refresh_token_is_kept() {
        let h = FakeHttp::new(|r| {
            if r.url.ends_with("/api/token") {
                resp(200, json!({"access_token": "t", "expires_in": 3600, "refresh_token": "new"}))
            } else if r.url.ends_with("currently-playing") {
                resp(204, Value::Null)
            } else {
                resp(200, json!({"items": []}))
            }
        });
        let s = SpotifyScrobbler::new("id", "secret", "old", &tmp_db("rot"), h, "", "", system_clock()).unwrap();
        s.recent_tracks(50).unwrap();
        assert_eq!(s.refresh_token(), "new");
    }

    #[test]
    fn history_survives_restart() {
        let recent = json!([{"played_at": "2026-11-18T20:00:00Z", "track": track("A", "X")}]);
        let (s, _) = make("restart", recent, None);
        s.sync_history().unwrap();
        drop(s);
        let (s2, _) = make("restart-keep", json!([]), None);
        drop(s2);
        let h = FakeHttp::new(|r| if r.url.ends_with("/api/token") { resp(200, json!({"access_token": "t"})) } else if r.url.ends_with("currently-playing") { resp(204, Value::Null) } else { resp(200, json!({"items": []})) });
        let s3 = SpotifyScrobbler::new("id", "secret", "rt", &tmp_db_keep("restart"), h, "", "", system_clock()).unwrap();
        assert_eq!(names(&s3.recent_tracks(50).unwrap()), ["A"]);
    }
    fn tmp_db_keep(tag: &str) -> String {
        std::env::temp_dir().join(format!("ms-scrob-{}-{tag}", std::process::id())).to_string_lossy().into()
    }

    #[test]
    fn top_rejects_unknown_field() {
        let (s, _) = make("top", json!([]), None);
        assert!(s.top("artist; DROP TABLE listens", 0, 10).is_err());
    }

    #[test]
    fn install_publishes_scrobbler_and_stalker_source() {
        let path = tmp_db("install");
        let t = crate::testkit::TestApp::with(
            &format!("settings:\n  listens_db: {path}\n"),
            &[("SPOTIFY_CLIENT_ID", "a"), ("SPOTIFY_CLIENT_SECRET", "b"), ("SPOTIFY_REFRESH_TOKEN", "c")],
            |_| {},
        );
        assert!(t.app.globals.ext::<crate::features::stalkers::SpotifySource>().get().is_none());
        install(&t.app, 7.0).unwrap();
        assert!(t.app.globals.ext::<ScrobblerSlot>().get().is_some());
        assert!(t.app.globals.ext::<crate::features::stalkers::SpotifySource>().get().is_some());
        let t2 = crate::testkit::TestApp::with("{}", &[], |_| {});
        install(&t2.app, 7.0).unwrap();
        assert!(t2.app.globals.ext::<ScrobblerSlot>().get().is_none());
        let j = track_json(&Track { artist: "A".into(), name: "N".into(), album: "".into(), url: "".into(), nowplaying: true, ts: None });
        assert_eq!(j, json!({"artist": "A", "name": "N", "album": "", "url": "", "nowplaying": true, "ts": null}));
    }

    #[test]
    fn install_fails_like_the_constructor_when_the_database_cannot_be_opened() {
        let t = crate::testkit::TestApp::with(
            "settings:\n  listens_db: /nonexistent-dir-xyz/l.db\n",
            &[("SPOTIFY_CLIENT_ID", "a"), ("SPOTIFY_CLIENT_SECRET", "b"), ("SPOTIFY_REFRESH_TOKEN", "c")],
            |_| {},
        );
        assert_eq!(install(&t.app, 7.0).unwrap_err(), "sqlite3.OperationalError: unable to open database file");
        assert!(t.app.globals.ext::<ScrobblerSlot>().get().is_none());
    }

    #[test]
    fn non_2xx_raises_like_httpx() {
        let e = raise_for_status(HResp { url: "https://x/y?a=1".into(), status: 404, reason: "Not Found".into(), location: None, body: Value::Null, json_error: None, retry_after: None }).unwrap_err();
        assert_eq!(e, "Client error '404 Not Found' for url 'https://x/y?a=1'\nFor more information check: https://developer.mozilla.org/en-US/docs/Web/HTTP/Status/404");
        assert!(raise_for_status(HResp { url: String::new(), status: 302, reason: "Found".into(), location: None, body: Value::Null, json_error: None, retry_after: None }).unwrap_err().starts_with("Redirect response '302 Found'"));
        assert!(raise_for_status(HResp { url: String::new(), status: 503, reason: "Service Unavailable".into(), location: None, body: Value::Null, json_error: None, retry_after: None }).unwrap_err().starts_with("Server error"));
        assert!(raise_for_status(HResp { url: String::new(), status: 201, reason: "Created".into(), location: None, body: Value::Null, json_error: None, retry_after: None }).is_ok());
    }

    #[test]
    fn configured_needs_all_three_keys() {
        let all = Secrets::from_pairs(&[("SPOTIFY_CLIENT_ID", "x"), ("SPOTIFY_CLIENT_SECRET", "x"), ("SPOTIFY_REFRESH_TOKEN", "x")]);
        assert!(SpotifyScrobbler::configured(&all));
        let two = Secrets::from_pairs(&[("SPOTIFY_CLIENT_ID", "x"), ("SPOTIFY_CLIENT_SECRET", "x")]);
        assert!(!SpotifyScrobbler::configured(&two));
    }

    fn imp(ts: i64, name: &str, artist: &str) -> ImportRow {
        ImportRow { ts, name: name.into(), artist: artist.into(), ..Default::default() }
    }

    #[test]
    fn lastfm_import_skips_spotify_duplicates_and_reimports() {
        let recent = json!([{"played_at": "2026-11-18T20:03:20Z", "track": track("B", "Y")}]);
        let (s, _) = make("imp", recent, None);
        s.sync_history().unwrap();
        let start = s.recent_tracks(50).unwrap()[0].ts.unwrap();
        let rows = vec![imp(start + 30, "B", "Y"), ImportRow { album: "Al".into(), ..imp(1700000000, "Old", "Z") }];
        assert_eq!(s.import_lastfm_rows(&rows).unwrap(), 1);
        assert_eq!(s.import_lastfm_rows(&rows).unwrap(), 0);
        assert_eq!(s.count(0), 2);
    }

    #[test]
    fn old_database_gets_source_column() {
        let path = tmp_db("old");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch("CREATE TABLE listens (started_at INTEGER NOT NULL, played_at TEXT NOT NULL UNIQUE, track_id TEXT, name TEXT NOT NULL, artist TEXT NOT NULL, album TEXT, url TEXT, duration_ms INTEGER); INSERT INTO listens VALUES (1,'x',NULL,'A','B','',NULL,0);").unwrap();
        }
        let h = FakeHttp::new(|_| resp(404, Value::Null));
        let s = SpotifyScrobbler::new("id", "secret", "rt", &path, h, "", "", system_clock()).unwrap();
        assert_eq!(s.query_one_string("SELECT source FROM listens").unwrap(), "spotify");
    }

    #[test]
    fn stats_periods_and_daily() {
        let (s, _) = make("stats", json!([]), None);
        let now = 1795000000;
        s.import_lastfm_rows(&[ImportRow { album: "Al".into(), ..imp(now - 3600, "A", "X") }, ImportRow { album: "Al".into(), ..imp(now - 7200, "A", "X") }, imp(now - 40 * 86400, "B", "Y")]).unwrap();
        let st = s.stats(Some(now), 50, 25, 365, false);
        assert_eq!(st["total"], 3);
        assert_eq!(st["periods"]["7d"]["plays"], 2);
        assert_eq!(st["periods"]["7d"]["artists"], json!([{"name": "X", "plays": 2, "image": "", "url": ""}]));
        assert_eq!(st["periods"]["all"]["tracks"][0], json!({"name": "A", "artist": "X", "plays": 2, "image": "", "url": ""}));
        assert_eq!(st["periods"]["all"]["albums"], json!([{"name": "Al", "artist": "X", "plays": 2, "image": ""}]));
        assert_eq!((st["artists"].as_i64(), st["tracks"].as_i64()), (Some(2), Some(2)));
        assert_eq!(st["daily"].as_object().unwrap().values().map(|v| v.as_i64().unwrap()).sum::<i64>(), 3);
        assert_eq!(st["recent"][0]["name"], "A");
    }

    #[test]
    fn reimport_fills_missing_image_only() {
        let (s, _) = make("img", json!([]), None);
        let row = imp(1700000000, "Old", "Z");
        s.import_lastfm_rows(&[row.clone()]).unwrap();
        assert_eq!(s.import_lastfm_rows(&[ImportRow { image: "https://img/1".into(), ..row.clone() }]).unwrap(), 0);
        s.import_lastfm_rows(&[ImportRow { image: "https://img/2".into(), ..row }]).unwrap();
        assert_eq!(s.query_one_string("SELECT image FROM listens").unwrap(), "https://img/1");
    }

    fn artist_server() -> Arc<FakeHttp> {
        FakeHttp::new(|r| {
            if r.url.ends_with("/api/token") {
                return resp(200, json!({"access_token": "t", "expires_in": 3600}));
            }
            if r.url.ends_with("/v1/search") {
                let q = r.params.iter().find(|(k, _)| k == "q").unwrap().1.clone();
                if q == "Boom" {
                    return resp(500, Value::Null);
                }
                let name = if q == "girl in red" { q.to_uppercase() } else { q.clone() };
                return resp(200, json!({"artists": {"items": [
                    {"name": "Someone Else", "images": [{"url": "https://i.scdn.co/wrong", "width": 640}]},
                    {"name": name, "images": [{"url": format!("https://i.scdn.co/{q}"), "width": 640}],
                     "external_urls": {"spotify": format!("https://open.spotify.com/artist/{q}")}}]}}));
            }
            resp(404, Value::Null)
        })
    }

    fn with_server(tag: &str) -> (SpotifyScrobbler, Arc<FakeHttp>) {
        let h = artist_server();
        (SpotifyScrobbler::new("id", "secret", "rt", &tmp_db(tag), h.clone(), "", "", system_clock()).unwrap(), h)
    }
    fn searches(h: &FakeHttp) -> usize {
        h.paths().iter().filter(|p| p.starts_with("/v1/search")).count()
    }
    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn artist_images_match_by_name_cache_and_budget() {
        let (s, h) = with_server("artists");
        s.fill_artist_images(&strs(&["girl in red", "FEM&M, Other", "Nobody"]), 2, Some(1000));
        let db = s.db.lock().unwrap();
        let rows: HashMap<String, String> = db.prepare("SELECT name, image FROM artists").unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().filter_map(Result::ok).collect();
        drop(db);
        assert_eq!(rows, HashMap::from([("girl in red".to_string(), "https://i.scdn.co/girl in red".to_string()), ("FEM&M, Other".to_string(), "https://i.scdn.co/FEM&M".to_string())]));
        let n = searches(&h);
        s.fill_artist_images(&strs(&["girl in red", "FEM&M, Other"]), 8, Some(2000));
        assert_eq!(searches(&h), n);
    }

    #[test]
    fn artist_image_failure_stops_lookups() {
        let (s, h) = with_server("boom");
        s.fill_artist_images(&strs(&["Boom", "After"]), 8, Some(1000));
        let n: i64 = s.db.lock().unwrap().query_row("SELECT COUNT(*) FROM artists", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
        assert!(!h.log.lock().unwrap().iter().any(|r| r.params.iter().any(|(_, v)| v == "After")));
    }

    #[test]
    fn stats_include_artist_images() {
        let (s, _) = with_server("statsimg");
        s.import_lastfm_rows(&[ImportRow { image: "https://c/1".into(), ..imp(1795000000 - 60, "T", "Mitski") }]).unwrap();
        let st = s.stats(Some(1795000000), 50, 25, 365, true);
        assert_eq!(st["periods"]["7d"]["artists"][0]["image"], "https://i.scdn.co/Mitski");
        assert_eq!(st["periods"]["7d"]["tracks"][0]["image"], "https://c/1");
        assert_eq!(st["recent"][0]["image"], "https://c/1");
    }

    fn inbox(pages: HashMap<i64, Value>, np: Value, seen: Arc<Mutex<Vec<i64>>>, status: u16) -> Arc<FakeHttp> {
        FakeHttp::new(move |r| {
            if r.url.ends_with("/api/token") {
                return resp(200, json!({"access_token": "t", "expires_in": 3600}));
            }
            if r.url.ends_with("recently-played") {
                return resp(200, json!({"items": []}));
            }
            if r.url.ends_with("currently-playing") {
                return resp(204, Value::Null);
            }
            if r.url.ends_with("/lostfm/api/inbox") {
                assert_eq!(r.headers.iter().find(|(k, _)| k == "Authorization").unwrap().1, "Token tok");
                if status != 200 {
                    return resp(status, Value::Null);
                }
                let after: i64 = r.params.iter().find(|(k, _)| k == "after").unwrap().1.parse().unwrap();
                seen.lock().unwrap().push(after);
                let mut page = pages.get(&after).cloned().unwrap_or(json!({"listens": [], "next": after}));
                page["now_playing"] = np.clone();
                return resp(200, page);
            }
            resp(404, Value::Null)
        })
    }
    fn with_inbox(path: &str, h: Arc<FakeHttp>) -> SpotifyScrobbler {
        SpotifyScrobbler::new("id", "secret", "rt", path, h, "https://x.test/lostfm/api/inbox", "tok", system_clock()).unwrap()
    }

    #[test]
    fn inbox_listens_are_merged_and_cursor_saved() {
        let pages = HashMap::from([(0, json!({"listens": [{"id": 1, "listened_at": 1700000000, "track": "Apple Song", "artist": "A", "album": "", "url": "https://music.apple.com/x"}], "next": 1, "more": false}))]);
        let seen = Arc::new(Mutex::new(vec![]));
        let path = tmp_db("inbox");
        let s = with_inbox(&path, inbox(pages.clone(), Value::Null, seen.clone(), 200));
        assert_eq!(names(&s.recent_tracks(50).unwrap()), ["Apple Song"]);
        let s2 = with_inbox(&path, inbox(pages, Value::Null, seen.clone(), 200));
        s2.recent_tracks(50).unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![0, 1]);
        assert_eq!(s.count(0), 1);
    }

    #[test]
    fn inbox_now_playing_used_when_spotify_idle() {
        let np = json!({"track": "Live", "artist": "Apple Artist", "album": "", "url": ""});
        let s = with_inbox(&tmp_db("inbox-np"), inbox(HashMap::new(), np, Arc::default(), 200));
        assert_eq!(s.recent_tracks(50).unwrap()[0], Track { artist: "Apple Artist".into(), name: "Live".into(), album: "".into(), url: "".into(), nowplaying: true, ts: None });
    }

    #[test]
    fn inbox_failure_does_not_break_spotify() {
        let s = with_inbox(&tmp_db("inbox-fail"), inbox(HashMap::new(), Value::Null, Arc::default(), 500));
        assert!(s.recent_tracks(50).unwrap().is_empty());
    }

    #[test]
    fn recent_borrows_art_from_same_track() {
        let (s, _) = make("borrow", json!([]), None);
        s.import_lastfm_rows(&[ImportRow { image: "https://c/1".into(), ..imp(1700000000, "T", "A") }, imp(1700001000, "T", "A")]).unwrap();
        let imgs: Vec<_> = s.stats(Some(1700002000), 50, 25, 365, false)["recent"].as_array().unwrap().iter().map(|r| r["image"].clone()).collect();
        assert_eq!(imgs, [json!("https://c/1"), json!("https://c/1")]);
    }

    #[test]
    fn first_seen_is_kept_while_same_track_plays() {
        let cur = json!({"is_playing": true, "currently_playing_type": "track", "item": track("N", "Z")});
        let now = Arc::new(Mutex::new(100.0));
        let c = now.clone();
        let h = FakeHttp::new(move |r| {
            if r.url.ends_with("/api/token") { resp(200, json!({"access_token": "t", "expires_in": 3600})) } else if r.url.ends_with("recently-played") { resp(200, json!({"items": []})) } else { resp(200, cur.clone()) }
        });
        let s = SpotifyScrobbler::new("id", "secret", "rt", &tmp_db("seen"), h, "", "", Arc::new(move || *c.lock().unwrap())).unwrap();
        s.recent_tracks(50).unwrap();
        *now.lock().unwrap() = 200.0;
        s.recent_tracks(50).unwrap();
        assert_eq!(s.last_now_playing().unwrap().first_seen, Some(100));
    }
}

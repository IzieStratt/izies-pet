//! `src/stalkers/stalkers.py`: the Last.fm and Steam stalkers, the Hackatime daily review, and the stalker
//! registry (`shared._active_stalkers`, `_stalker_threads`, `_stalker_instances`).
//!
//! Cross-package surface (everything is reachable through `app.globals.ext::<...>()`):
//! * [`StalkerRegistry`]: running stalker instances by name (`lastfm`, `steam`), what watchall, lostfm_push and
//!   `/iz stalkers` read.
//! * [`SpotifySource`]: set by the scrobbler module to make the Last.fm stalker read Spotify
//!   (`SpotifyScrobbler.recent_tracks`) instead of Last.fm.
//! * [`HttpSlot`]: swap the GET client (tests).
use crate::config::Config;
use crate::framework::tasks::Shutdown;
use crate::framework::stalker_hooks::{StalkerControl, StalkerThreads};
use crate::framework::Ctx;
use crate::tz::Tz;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub mod lastfm;
pub mod review;
pub mod steam;

pub use lastfm::LastFmStalker;
pub use review::DailyReviewPoster;
pub use steam::SteamStalker;

pub fn now_secs() -> f64 {
    crate::framework::globals::now_secs()
}

/// `get_central_timezone()`: the configured zone, `America/New_York` when it does not parse.
pub fn central_timezone(cfg: &Config) -> (Tz, String) {
    let name = cfg.timezone_name();
    match name.parse::<Tz>() {
        Ok(tz) => (tz, name),
        Err(_) => (Tz::new_york(), "America/New_York".into()),
    }
}

// --- HTTP GET (httpx.Client().get) ------------------------------------------------------------------------

#[derive(Default)]
pub struct GetResponse {
    pub status: u16,
    pub body: Vec<u8>,
    /// `Location` header (only needed for the 3xx `raise_for_status` text).
    pub location: Option<String>,
    /// The status line's reason phrase as the server sent it (empty: use the canonical one).
    pub reason: String,
}

impl GetResponse {
    pub fn json(&self) -> Option<Value> {
        serde_json::from_slice(&self.body).ok()
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// A blocking GET with query parameters and optional basic auth. Faked in tests.
pub trait HttpGet: Send + Sync {
    fn get(&self, url: &str, query: &[(String, String)], basic_auth: Option<(&str, &str)>, timeout_secs: f64) -> Result<GetResponse, String>;
}

/// httpx semantics: no redirects, `timeout=n` is `connect_timeout(n)` plus `read_timeout(n)` (the blocking
/// reqwest client has no per-read timeout, so each call runs the async client on a private single-thread
/// runtime; handlers and loops are plain threads, never inside a runtime).
#[derive(Default)]
pub struct ReqwestGet;

impl HttpGet for ReqwestGet {
    fn get(&self, url: &str, query: &[(String, String)], basic_auth: Option<(&str, &str)>, timeout_secs: f64) -> Result<GetResponse, String> {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
        let d = Duration::from_secs_f64(timeout_secs.max(0.001));
        rt.block_on(async {
            let client = reqwest::Client::builder().user_agent("izies-pet").redirect(reqwest::redirect::Policy::none()).connect_timeout(d).read_timeout(d).build().map_err(|e| e.to_string())?;
            let mut b = client.get(url).query(query);
            if let Some((u, p)) = basic_auth {
                b = b.basic_auth(u, Some(p));
            }
            let resp = b.send().await.map_err(|e| py_transport_error(&e))?;
            let status = resp.status().as_u16();
            let reason = crate::pyhttp::reason_phrase(&resp);
            let location = resp.headers().get("location").and_then(|v| v.to_str().ok()).map(str::to_string);
            let body = resp.bytes().await.map_err(|e| py_transport_error(&e))?.to_vec();
            Ok(GetResponse { status, body, location, reason })
        })
    }
}

/// Holds the process-wide GET client (`_get_http()`); tests install a fake with [`HttpSlot::set`].
#[derive(Default)]
pub struct HttpSlot {
    client: Mutex<Option<Arc<dyn HttpGet>>>,
    real: ReqwestGetHolder,
}

#[derive(Default)]
struct ReqwestGetHolder(std::sync::OnceLock<Arc<ReqwestGet>>);

impl HttpSlot {
    pub fn set(&self, c: Arc<dyn HttpGet>) {
        *self.client.lock().unwrap() = Some(c);
    }
    pub fn get(&self) -> Arc<dyn HttpGet> {
        if let Some(c) = self.client.lock().unwrap().clone() {
            return c;
        }
        let real: Arc<ReqwestGet> = self.real.0.get_or_init(|| Arc::new(ReqwestGet::default())).clone();
        real
    }
}

pub fn http(app: &Ctx) -> Arc<dyn HttpGet> {
    app.globals.ext::<HttpSlot>().get()
}

/// `str(exc)` of the httpx exception a Python request would have raised: see [`crate::pyhttp::httpx_text`].
pub fn py_transport_error(e: &reqwest::Error) -> String {
    crate::pyhttp::httpx_text(e)
}

/// `response.raise_for_status()`'s message for a non-2xx response (`httpx.HTTPStatusError`), with the reason
/// phrase the server sent.
pub fn py_status_error(resp: &GetResponse, url: &str) -> Option<String> {
    let reason = if resp.reason.is_empty() { reqwest::StatusCode::from_u16(resp.status).ok().and_then(|c| c.canonical_reason()).unwrap_or("").to_string() } else { resp.reason.clone() };
    crate::pyhttp::status_error(resp.status, &reason, url, resp.location.as_deref())
}

/// The URL httpx prints for a request: the base with the query string encoded (`urlencode`).
pub fn py_request_url(url: &str, query: &[(String, String)]) -> String {
    match reqwest::Url::parse_with_params(url, query) {
        Ok(u) if !query.is_empty() => u.to_string(),
        Ok(u) => u.to_string(),
        Err(_) => url.to_string(),
    }
}

/// `str(json.JSONDecodeError)` / `response.json()` failures for `text`, e.g.
/// `Expecting value: line 1 column 1 (char 0)`.
pub fn py_json_error(text: &str) -> String {
    crate::util::py_json_decode_error(text).unwrap_or_else(|| "Expecting value: line 1 column 1 (char 0)".into())
}

/// `open(path)` + `json.load`: Err carries Python's exception text. `Ok(None)` when the file does not exist.
pub fn read_json_py(path: &str) -> Result<Option<Value>, String> {
    match std::fs::read_to_string(path) {
        Ok(t) => serde_json::from_str::<Value>(&t).map(Some).map_err(|_| py_json_error(&t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(py_io_error(&e, path)),
    }
}

/// `repr(str)`.
pub fn py_repr(s: &str) -> String {
    let q = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::new();
    out.push(q);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == q => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(q);
    out
}

/// `str(OSError)`: `[Errno 13] Permission denied: 'path'`.
pub fn py_io_error(e: &std::io::Error, path: &str) -> String {
    match e.raw_os_error() {
        Some(n) => {
            let full = e.to_string();
            let reason = full.rsplit_once(" (os error").map(|(a, _)| a).unwrap_or(&full);
            format!("[Errno {n}] {reason}: '{path}'")
        }
        None => e.to_string(),
    }
}

/// Python truthiness of a YAML value (`bool(CFG.get(...))`), `default` when the key is missing.
pub fn yaml_truthy(v: Option<&serde_yaml::Value>, default: bool) -> bool {
    use serde_yaml::Value as Y;
    match v {
        None | Some(Y::Null) => default,
        Some(Y::Bool(b)) => *b,
        Some(Y::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Some(Y::String(s)) => !s.is_empty(),
        Some(Y::Sequence(a)) => !a.is_empty(),
        Some(Y::Mapping(m)) => !m.is_empty(),
        Some(_) => true,
    }
}

// --- Spotify scrobbler hook -------------------------------------------------------------------------------

pub type RecentTracksFn = Arc<dyn Fn(i64) -> Result<Vec<Value>, String> + Send + Sync>;

/// `SpotifyScrobbler.recent_tracks(limit)`. The scrobbler module fills this in when it is configured; the
/// Last.fm stalker then polls it instead of Last.fm.
#[derive(Default)]
pub struct SpotifySource(pub Mutex<Option<RecentTracksFn>>);

impl SpotifySource {
    pub fn set(&self, f: RecentTracksFn) {
        *self.0.lock().unwrap() = Some(f);
    }
    pub fn get(&self) -> Option<RecentTracksFn> {
        self.0.lock().unwrap().clone()
    }
}

/// `SpotifyScrobbler.configured()`.
pub fn spotify_configured(app: &Ctx) -> bool {
    app.secrets.spotify_client_id().is_some() && app.secrets.spotify_client_secret().is_some() && app.secrets.spotify_refresh_token().is_some()
}

// --- Counter ----------------------------------------------------------------------------------------------

/// `collections.Counter` with insertion order (`most_common` is a stable sort by count).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Counter(pub Vec<(String, i64)>);

impl Counter {
    pub fn add(&mut self, key: &str, n: i64) {
        match self.0.iter_mut().find(|(k, _)| k == key) {
            Some((_, v)) => *v += n,
            None => self.0.push((key.to_string(), n)),
        }
    }
    pub fn get(&self, key: &str) -> i64 {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| *v).unwrap_or(0)
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn most_common(&self, n: usize) -> Vec<(String, i64)> {
        let mut v = self.0.clone();
        v.sort_by(|a, b| b.1.cmp(&a.1));
        v.truncate(n);
        v
    }
    pub fn update(&mut self, other: &Counter) {
        for (k, v) in &other.0 {
            self.add(k, *v);
        }
    }
    pub fn to_json(&self) -> Value {
        Value::Object(self.0.iter().map(|(k, v)| (k.clone(), json!(v))).collect())
    }
    pub fn from_json(v: Option<&Value>) -> Counter {
        let mut c = Counter::default();
        if let Some(m) = v.and_then(Value::as_object) {
            for (k, v) in m {
                c.add(k, v.as_i64().unwrap_or(0));
            }
        }
        c
    }
}

// --- stop flag / interruptible wait ----------------------------------------------------------------------

/// `threading.Event` for `BaseStalker._stop`.
#[derive(Default)]
pub struct StopFlag {
    set: Mutex<bool>,
    cv: Condvar,
}

impl StopFlag {
    pub fn set(&self) {
        *self.set.lock().unwrap() = true;
        self.cv.notify_all();
    }
    pub fn is_set(&self) -> bool {
        *self.set.lock().unwrap()
    }
    /// `_stop.wait(secs)`, also ending on process shutdown. Returns true when the stalker should exit.
    pub fn wait(&self, secs: f64, shutdown: &Shutdown) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs_f64(secs.max(0.0));
        loop {
            if self.is_set() || shutdown.is_set() {
                return true;
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return false;
            }
            let g = self.set.lock().unwrap();
            let _ = self.cv.wait_timeout_while(g, left.min(Duration::from_millis(200)), |s| !*s).unwrap();
        }
    }
}

// --- registry ---------------------------------------------------------------------------------------------

/// What `/iz stalkers`, `/iz end`, watchall and the daily review need from a running stalker.
pub trait Stalker: Send + Sync {
    fn name(&self) -> &str;
    /// `BaseStalker.stop()`.
    fn stop(&self);
    /// `current_thread_ts is not None`.
    fn has_session(&self) -> bool;
    /// `end_session()`.
    fn end_session(&self);
    /// `_adjust_stalker_timeouts`: `last_activity = now`.
    fn reset_last_activity(&self, now: f64);
    /// The run loop; returns when stopped or on shutdown.
    fn run(&self, shutdown: &Shutdown);
    fn as_any(&self) -> &dyn std::any::Any;
    /// `(poll_interval, idle_poll_interval, warmup_poll_interval)`.
    fn intervals(&self) -> (f64, f64, f64);
    fn set_intervals(&self, poll: f64, idle: f64, warmup: f64);
}

#[derive(Default)]
pub struct StalkerRegistry {
    /// `shared._active_stalkers`.
    pub active: Mutex<Vec<Arc<dyn Stalker>>>,
    /// `shared._stalker_instances`.
    pub instances: Mutex<HashMap<String, Arc<dyn Stalker>>>,
    /// `shared._DAILY_REVIEW_POSTER`.
    pub review: Mutex<Option<Arc<DailyReviewPoster>>>,
}

impl StalkerRegistry {
    pub fn instance(&self, name: &str) -> Option<Arc<dyn Stalker>> {
        self.instances.lock().unwrap().get(name).cloned()
    }
    pub fn remove_active(&self, s: &dyn Stalker) {
        self.active.lock().unwrap().retain(|a| a.name() != s.name() || !std::ptr::eq(a.as_any() as *const _ as *const u8, s.as_any() as *const _ as *const u8));
    }
    /// The Last.fm stalker, if one is registered.
    pub fn lastfm(&self) -> Option<Arc<dyn Stalker>> {
        self.instance("lastfm")
    }
    /// `_is_music_session_active`.
    pub fn music_session_active(&self) -> bool {
        self.active.lock().unwrap().iter().any(|s| s.name() == "lastfm" && s.has_session())
    }
}

pub fn registry(app: &Ctx) -> Arc<StalkerRegistry> {
    app.globals.ext::<StalkerRegistry>()
}

/// Runs a stalker's loop on a thread named like Python's, tracked in the registry so `/iz stalkers list` can
/// tell it is alive. The caller has already put it into `instances`.
pub fn spawn_stalker(app: &Ctx, stalker: Arc<dyn Stalker>) -> std::io::Result<()> {
    let threads = threads(app);
    threads.set_alive(stalker.name(), true);
    let shutdown = app.shutdown.clone();
    let reg = registry(app);
    std::thread::Builder::new().name(format!("{}-stalker", stalker.name())).spawn(move || {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| stalker.run(&shutdown)));
        if r.is_err() {
            log::error!("{} stalker panicked", stalker.name());
        }
        clear_alive_if_current(&reg, &threads, &*stalker);
    })?;
    Ok(())
}

/// A thread that ends clears its name only when no newer instance has taken the name over.
fn clear_alive_if_current(reg: &StalkerRegistry, threads: &StalkerThreads, s: &dyn Stalker) {
    let current = reg.instance(s.name());
    let same = current.as_ref().is_none_or(|c| std::ptr::eq(c.as_any() as *const _ as *const u8, s.as_any() as *const _ as *const u8));
    if same {
        threads.set_alive(s.name(), false);
    }
}

/// `shared._stalker_threads` (foundation `StalkerThreads`).
pub fn threads(app: &Ctx) -> Arc<StalkerThreads> {
    app.globals.ext::<StalkerThreads>()
}

/// `instance = LastFMStalker() / SteamStalker(); thread = Thread(target=instance.run); ...; thread.start()`
/// (`/iz stalkers start`, `/iz config music|steam on`).
pub fn start_stalker(app: &Ctx, name: &str) -> Result<(), String> {
    let instance: Arc<dyn Stalker> = if name == "lastfm" { Arc::new(LastFmStalker::try_new(app.clone())?) } else { Arc::new(SteamStalker::new(app.clone())) };
    track(app, instance.clone());
    spawn_stalker(app, instance).map_err(|e| e.to_string())
}

/// `instance.stop(); _stalker_threads.pop(name); _stalker_instances.pop(name)`.
pub fn stop_stalker(app: &Ctx, name: &str) {
    let reg = registry(app);
    if let Some(i) = reg.instance(name) {
        i.stop();
    }
    reg.instances.lock().unwrap().remove(name);
    threads(app).set_alive(name, false);
}

struct Control {
    app: Ctx,
    name: &'static str,
}

impl StalkerControl for Control {
    fn start(&self) {
        if let Err(e) = start_stalker(&self.app, self.name) {
            println!("Error starting `{}`: {e}", self.name);
        }
    }
    fn stop(&self) {
        stop_stalker(&self.app, self.name);
    }
    fn intervals(&self) -> (f64, f64, f64) {
        registry(&self.app).instance(self.name).map(|i| i.intervals()).unwrap_or((0.0, 0.0, 0.0))
    }
    fn set_intervals(&self, poll: f64, idle: f64, warmup: f64) {
        if let Some(i) = registry(&self.app).instance(self.name) {
            i.set_intervals(poll, idle, warmup);
        }
    }
}

/// Registers a freshly built stalker (`BaseStalker.__init__` appends to `_active_stalkers`; main_loop and
/// `/iz stalkers start` fill `_stalker_instances`).
pub fn track(app: &Ctx, stalker: Arc<dyn Stalker>) {
    let reg = registry(app);
    reg.active.lock().unwrap().push(stalker.clone());
    reg.instances.lock().unwrap().insert(stalker.name().to_string(), stalker);
}

// --- shared stalker core ----------------------------------------------------------------------------------

/// The `BaseStalker` fields.
#[derive(Clone, Debug, Default)]
pub struct Core {
    pub current_thread_ts: Option<String>,
    pub root_message_ts: Option<String>,
    pub session_start: Option<i64>,
    pub last_activity: Option<f64>,
}

impl Core {
    pub fn clear(&mut self) {
        *self = Core::default();
    }
}

pub fn json_str(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_string)
}

pub fn write_json(path: &str, v: &Value) -> std::io::Result<()> {
    std::fs::write(path, serde_json::to_string(v).unwrap_or_default())
}

/// `random.choice` for small lists, without a dependency.
pub fn pick_index(len: usize) -> usize {
    if len <= 1 {
        return 0;
    }
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos() as usize).unwrap_or(0);
    n % len
}

/// The `steam_now_playing` / `steam_stopped_playing` template pick.
pub fn pick_template(cfg: &Config, key: &str, default: &str) -> String {
    match cfg.path(&format!("messages.{key}")) {
        None => default.to_string(),
        Some(serde_yaml::Value::Sequence(l)) => {
            let items: Vec<String> = l.iter().map(|v| v.as_str().map(str::to_string).unwrap_or_default()).collect();
            if items.is_empty() {
                return String::new();
            }
            if items.len() > 1 { items[pick_index(items.len())].clone() } else { items[0].clone() }
        }
        Some(serde_yaml::Value::String(s)) => s.clone(),
        Some(other) => serde_yaml::to_string(other).unwrap_or_default().trim().to_string(),
    }
}

/// What both stalkers' loops share (`BaseStalker.run`).
pub trait Polled: Stalker {
    fn app(&self) -> &Ctx;
    fn stop_flag(&self) -> &StopFlag;
    fn fetch(&self) -> Option<Value>;
    fn process(&self, data: &Value, now: f64);
    /// `check_session_timeout()` and, when it fires, `end_session()`.
    fn timeout_check(&self, now: f64);
    fn poll_interval(&self) -> f64;
    fn idle_poll_interval(&self) -> f64;
    fn warmup_duration(&self) -> f64;
    fn warmup_poll_interval(&self) -> f64;
    fn start_time(&self) -> f64;
}

pub fn run_loop<S: Polled + ?Sized>(s: &S, shutdown: &Shutdown) {
    let name = s.name().to_string();
    println!("Starting {name} stalker...");
    let mut last_mode: Option<&str> = None;
    let mut last_interval = 0.0;
    let gov_ctx = crate::framework::tasks::TaskCtx { name: format!("stalker_{name}").to_lowercase(), shutdown: shutdown.clone(), globals: s.app().globals.clone() };
    while !s.stop_flag().is_set() && !shutdown.is_set() {
        crate::features::groundskeeper::governor::checkpoint_ctx(&gov_ctx, "izies_pet::features::stalkers", &format!("stalker_{name}").to_lowercase(), &format!("the {name} stalker"), true);
        if !s.app().globals.is_paused() {
            if let Some(data) = s.fetch() {
                if !data.is_null() && data != json!([]) {
                    s.process(&data, now_secs());
                }
            }
            s.timeout_check(now_secs());
        }
        let (mode, reason, interval) = if s.has_session() {
            ("active_session", "session is active", s.poll_interval())
        } else if now_secs() - s.start_time() < s.warmup_duration() {
            ("warmup", "within startup warmup window", s.warmup_poll_interval())
        } else {
            ("idle", "no active session and warmup ended", s.idle_poll_interval())
        };
        if last_mode != Some(mode) {
            match last_mode {
                None => println!("[poll-speed] [{name}] Initial mode -> {mode}: polling every {}s ({reason})", fmt_num(interval)),
                Some(prev) => println!("[poll-speed] [{name}] Switch {prev} -> {mode}: {}s -> {}s ({reason})", fmt_num(last_interval), fmt_num(interval)),
            }
            last_mode = Some(mode);
            last_interval = interval;
        }
        if s.stop_flag().wait(interval, shutdown) {
            break;
        }
    }
    println!("[{name}] stalker exited run loop");
}

/// Python prints ints without a decimal point.
pub fn fmt_num(v: f64) -> String {
    if v.fract() == 0.0 { format!("{}", v as i64) } else { format!("{v}") }
}

/// `BaseStalker.check_session_timeout()`.
pub fn session_timed_out(app: &Ctx, last_activity: Option<f64>, session_timeout: f64, now: f64) -> bool {
    if app.globals.is_paused() {
        return false;
    }
    let Some(last) = last_activity else { return false };
    if last == 0.0 {
        return false;
    }
    let timeout = if app.globals.unpause_warmup() { crate::framework::globals::UNPAUSE_WARMUP_TIMEOUT_SECS as f64 } else { session_timeout };
    if now - last > timeout {
        app.globals.set_unpause_warmup(false);
        return true;
    }
    false
}

/// Drops a trailing `.0` style difference: Python's `int(x)`.
pub fn py_int(v: f64) -> i64 {
    v as i64
}

/// Status writes shared by the stalkers: `users.profile.get` then `users.profile.set` with the user token.
pub fn current_status(app: &Ctx, user: &str) -> (String, String) {
    use crate::slack::api::SlackApiExt;
    match app.api.user_form("users.profile.get", json!({"user": user})) {
        Ok(r) => {
            let p = r.get("profile").cloned().unwrap_or(Value::Null);
            let g = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            (g("status_text"), g("status_emoji"))
        }
        Err(e) => {
            println!("Error getting Slack status: {e}");
            (String::new(), String::new())
        }
    }
}

/// Slack rejects a `status_text` longer than this with `too_long`.
pub const STATUS_TEXT_MAX_CHARS: usize = 100;

/// Cuts `text` to Slack's status length on a char boundary (never mid-codepoint).
pub fn clamp_status_text(text: &str) -> String {
    match text.char_indices().nth(STATUS_TEXT_MAX_CHARS) {
        Some((idx, _)) => text[..idx].to_string(),
        None => text.to_string(),
    }
}

pub fn profile_set(app: &Ctx, user: &str, text: &str, emoji: &str) -> Result<(), crate::slack::api::SlackError> {
    use crate::slack::api::SlackApiExt;
    let text = clamp_status_text(text);
    app.api.user_form("users.profile.set", json!({"user": user, "profile": {"status_text": text, "status_emoji": emoji}})).map(|_| ())
}

#[cfg(test)]
mod status_text_tests {
    use super::*;

    #[test]
    fn clamps_to_slack_limit_on_char_boundaries() {
        assert_eq!(clamp_status_text("short"), "short");
        let long: String = "é".repeat(150);
        let clamped = clamp_status_text(&long);
        assert_eq!(clamped.chars().count(), STATUS_TEXT_MAX_CHARS);
        assert!(long.starts_with(&clamped));
        let exact: String = "a".repeat(STATUS_TEXT_MAX_CHARS);
        assert_eq!(clamp_status_text(&exact), exact);
    }
}

// --- registration -----------------------------------------------------------------------------------------

use crate::framework::Registry;

pub fn register(reg: &mut Registry) {
    let app = reg.app();
    // `_adjust_stalker_timeouts`: on unpause every stalker's last_activity restarts now.
    {
        let a = app.clone();
        app.globals.on_unpause(move || {
            let now = now_secs();
            for s in registry(&a).active.lock().unwrap().iter() {
                s.reset_last_activity(now);
            }
        });
    }

    for name in ["lastfm", "steam"] {
        threads(&app).register_control(name, Arc::new(Control { app: app.clone(), name }));
    }

    // main_loop.main(): which stalkers start.
    let stalker_cfg_lastfm = app.cfg.bool_at("stalkers.lastfm", true);
    let stalker_cfg_steam = app.cfg.bool_at("stalkers.steam", true);
    if stalker_cfg_lastfm && app.cfg.str_at("slack.lastfm_user").is_some() && (app.secrets.lastfm_api_key().is_some() || spotify_configured(&app)) {
        // Python's main() does not catch a constructor failure: the exception ends the process (exit status 1).
        match LastFmStalker::try_new(app.clone()) {
            Ok(s) => {
                let s = Arc::new(s);
                track(&app, s.clone());
                registry(&app).instances.lock().unwrap().insert("lastfm".into(), s.clone());
                start_on_boot(reg, &app, s);
            }
            Err(e) => {
                eprintln!("Traceback (most recent call last):\n{e}");
                std::process::exit(1);
            }
        }
    }
    if stalker_cfg_steam && app.cfg.str_at("slack.steam_id").is_some() && app.secrets.steam_api_key().is_some() {
        let s = Arc::new(SteamStalker::new(app.clone()));
        track(&app, s.clone());
        registry(&app).instances.lock().unwrap().insert("steam".into(), s.clone());
        start_on_boot(reg, &app, s);
    }

    let review = Arc::new(DailyReviewPoster::new(app.clone()));
    *registry(&app).review.lock().unwrap() = Some(review.clone());
    {
        let a = app.clone();
        reg.task("daily-review", move |ctx| review.run(&a, &ctx.shutdown));
    }
}

fn start_on_boot(reg: &mut Registry, app: &Ctx, s: Arc<dyn Stalker>) {
    let name = format!("{}-stalker", s.name());
    let app = app.clone();
    reg.task(&name, move |ctx| {
        let th = threads(&app);
        th.set_alive(s.name(), true);
        s.run(&ctx.shutdown);
        clear_alive_if_current(&registry(&app), &th, &*s);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_errors_read_like_python() {
        assert_eq!(py_json_error(""), "Expecting value: line 1 column 1 (char 0)");
        assert_eq!(py_json_error("<html>"), "Expecting value: line 1 column 1 (char 0)");
        assert_eq!(py_json_error("  "), "Expecting value: line 1 column 3 (char 2)");
        assert_eq!(py_json_error("[1,]"), "Illegal trailing comma before end of array: line 1 column 3 (char 2)");
        assert_eq!(py_json_error("{\"a\": 1"), "Expecting ',' delimiter: line 1 column 8 (char 7)");
        assert_eq!(py_json_error("{\"a\":1} x"), "Extra data: line 1 column 9 (char 8)");
        assert_eq!(py_json_error("{a:1}"), "Expecting property name enclosed in double quotes: line 1 column 2 (char 1)");
        assert_eq!(py_json_error("{\"a\" 1}"), "Expecting ':' delimiter: line 1 column 6 (char 5)");
        assert_eq!(py_json_error("{\"a\":\n"), "Expecting value: line 2 column 1 (char 6)");
    }

    #[test]
    fn status_errors_read_like_httpx() {
        let r = GetResponse { status: 404, ..Default::default() };
        assert_eq!(py_status_error(&r, "https://h/x?a=1").unwrap(), "Client error '404 Not Found' for url 'https://h/x?a=1'\nFor more information check: https://developer.mozilla.org/en-US/docs/Web/HTTP/Status/404");
        let r = GetResponse { status: 503, reason: "Service Temporarily Unavailable".into(), ..Default::default() };
        assert!(py_status_error(&r, "u").unwrap().starts_with("Server error '503 Service Temporarily Unavailable' for url 'u'"));
        let r = GetResponse { status: 301, location: Some("https://n/".into()), ..Default::default() };
        assert!(py_status_error(&r, "u").unwrap().contains("Redirect response '301 Moved Permanently' for url 'u'\nRedirect location: 'https://n/'\nFor more"));
        assert!(py_status_error(&GetResponse { status: 204, ..Default::default() }, "u").is_none());
        assert_eq!(py_request_url("https://h/summary", &[("start".into(), "2026-10-18".into()), ("user".into(), "a b".into())]), "https://h/summary?start=2026-10-18&user=a+b");
    }

    #[test]
    fn controls_expose_intervals_and_stop_for_watchall() {
        use crate::features::stalkers::lastfm::tests::{real_cfg, tmp_dir};
        let t = crate::testkit::TestApp::with(&real_cfg(|_| {}), &[], |reg| register(reg));
        let th = threads(&t.app);
        assert!(!th.is_alive("lastfm") && th.control("lastfm").is_some() && th.control("steam").is_some());
        let dir = tmp_dir("ctl");
        let s: Arc<dyn Stalker> = Arc::new(SteamStalker::with_file(t.app.clone(), dir.join("s.json").to_str().unwrap()));
        track(&t.app, s.clone());
        th.set_alive("steam", true);
        let (names, c) = (th.instances().into_iter().map(|(n, _)| n).collect::<Vec<_>>(), th.control("steam").unwrap());
        assert_eq!(names, ["steam"]);
        assert_eq!(c.intervals(), (t.app.cfg.setting_f64("poll_interval", 60.0), t.app.cfg.setting_f64("idle_poll_interval", 300.0), 30.0));
        c.set_intervals(45.0, 300.0, 30.0);
        assert_eq!(s.intervals(), (45.0, 300.0, 30.0));
        c.stop();
        assert!(!th.is_alive("steam") && registry(&t.app).instance("steam").is_none());
    }

    #[test]
    fn a_dying_old_thread_does_not_clear_a_newer_instance() {
        use crate::features::stalkers::lastfm::tests::{real_cfg, tmp_dir};
        let t = crate::testkit::TestApp::with(&real_cfg(|_| {}), &[], |_| {});
        let dir = tmp_dir("ctl2");
        let old: Arc<dyn Stalker> = Arc::new(SteamStalker::with_file(t.app.clone(), dir.join("a.json").to_str().unwrap()));
        let new: Arc<dyn Stalker> = Arc::new(SteamStalker::with_file(t.app.clone(), dir.join("b.json").to_str().unwrap()));
        track(&t.app, new.clone());
        threads(&t.app).set_alive("steam", true);
        clear_alive_if_current(&registry(&t.app), &threads(&t.app), &*old);
        assert!(threads(&t.app).is_alive("steam"));
        clear_alive_if_current(&registry(&t.app), &threads(&t.app), &*new);
        assert!(!threads(&t.app).is_alive("steam"));
    }

    #[test]
    fn repr_and_io_errors() {
        assert_eq!(py_repr("<html>it's"), "\"<html>it's\"");
        assert_eq!(py_repr("a\nb'\""), "'a\\nb\\'\"'");
        let e = std::fs::read_to_string("/nonexistent/zz").unwrap_err();
        assert_eq!(py_io_error(&e, "/nonexistent/zz"), "[Errno 2] No such file or directory: '/nonexistent/zz'");
    }
}

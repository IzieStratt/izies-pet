//! Slack Web API client.
//!
//! Everything is synchronous, like the Python bot (Bolt runs listeners on worker threads, the loops are
//! daemon threads). The feature code only ever sees the [`SlackApi`] trait, so tests swap in
//! `testkit::FakeSlack`; the real [`SlackClient`] is built on a small [`Http`] trait so retries, auth
//! headers and the upload flow are tested with a scripted HTTP fake and no network.
//!
//! Call sites normally use the [`SlackApiExt`] helpers: `api.bot("chat.postMessage", json!({...}))`,
//! `api.user(...)`, `paginate_items(...)`, `api.upload_file(...)`.
use serde_json::{json, Map, Value};
use std::sync::Arc;
use std::time::Duration;

/// Pseudo-header read (and removed) by [`ReqwestHttp`]: the per-request timeout in seconds.
pub const TIMEOUT_HEADER: &str = "x-ms-timeout-secs";

pub const DEFAULT_BASE: &str = "https://slack.com/api";

/// Which credential a call is made with.
#[derive(Clone, PartialEq)]
pub enum Auth {
    /// `SLACK_BOT_TOKEN` (xoxb).
    Bot,
    /// `SLACK_USER_TOKEN` (xoxp).
    User,
    /// `SLACK_APP_TOKEN` (xapp), only `apps.connections.open`.
    App,
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Bot => "Bot",
            Self::User => "User",
            Self::App => "App",
        })
    }
}

/// One file part of a multipart body.
#[derive(Clone, Debug, PartialEq)]
pub struct FilePart {
    pub field: String,
    pub filename: String,
    pub content_type: String,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Multipart {
    pub fields: Vec<(String, String)>,
    pub files: Vec<FilePart>,
}

/// The request body of a Web API call.
#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    /// `application/json` (bot/user tokens only; session methods need a form).
    Json(Value),
    /// `application/x-www-form-urlencoded`; non-string values are JSON-encoded like slack_sdk does.
    Form(Value),
    Multipart(Multipart),
}

#[derive(Clone, Debug, PartialEq)]
pub enum SlackError {
    /// `{"ok": false, "error": ...}`; `response` is the whole body (`e.response` in slack_sdk).
    Api { error: String, response: Value },
    /// Transport failure or an unparsable response.
    Http(String),
    /// Still 429 after the retries; carries the last Retry-After.
    RateLimited { retry_after: u64 },
    /// Missing credential and similar.
    Config(String),
}

impl SlackError {
    /// `e.response.get("error")`: the Slack error code for API errors, a short tag otherwise.
    pub fn code(&self) -> &str {
        match self {
            SlackError::Api { error, .. } => error,
            SlackError::Http(_) => "http_error",
            SlackError::RateLimited { .. } => "ratelimited",
            SlackError::Config(_) => "config_error",
        }
    }
    pub fn is(&self, code: &str) -> bool {
        matches!(self, SlackError::Api { error, .. } if error == code)
    }
}

impl std::fmt::Display for SlackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SlackError::Api { error, .. } => write!(f, "The request to the Slack API failed. The server responded with: {{'ok': False, 'error': '{error}'}}"),
            SlackError::Http(e) => write!(f, "{e}"),
            SlackError::RateLimited { retry_after } => write!(f, "ratelimited (Retry-After {retry_after}s)"),
            SlackError::Config(e) => write!(f, "{e}"),
        }
    }
}
impl std::error::Error for SlackError {}

pub type SlackResult = Result<Value, SlackError>;

/// One file to send through `files_upload_v2`.
#[derive(Clone, Debug, Default)]
pub struct UploadFile {
    pub filename: String,
    pub title: Option<String>,
    pub data: Vec<u8>,
    pub alt_txt: Option<String>,
    pub snippet_type: Option<String>,
}

/// `files_upload_v2` arguments: where to share (all optional, as in slack_sdk) and the files.
#[derive(Clone, Debug, Default)]
pub struct FileUpload {
    pub channel: Option<String>,
    pub thread_ts: Option<String>,
    pub initial_comment: Option<String>,
    pub files: Vec<UploadFile>,
}

/// What features program against. Implemented by [`SlackClient`] and by `testkit::FakeSlack`.
pub trait SlackApi: Send + Sync {
    /// One Web API call. 429s are retried inside the real client.
    fn call(&self, auth: &Auth, method: &str, body: Body) -> SlackResult;
    /// The three-step `files_upload_v2` flow; returns the `files.completeUploadExternal` response.
    fn upload(&self, auth: &Auth, upload: &FileUpload) -> SlackResult;
    /// `SLACK_USER_TOKEN` configured? (`shared._user_client` is None otherwise.)
    fn has_user_token(&self) -> bool;
    /// [`SlackApi::call`] with per-request options (extra headers, a retry override). The default ignores them.
    fn call_with(&self, auth: &Auth, method: &str, body: Body, _opts: &CallOpts) -> SlackResult {
        self.call(auth, method, body)
    }
    /// OAuth scopes of the token (`auth.test` response header `x-oauth-scopes`, `shared._token_scopes`).
    fn token_scopes(&self, _auth: &Auth) -> Result<Vec<String>, SlackError> {
        Err(SlackError::Config("token scopes not available".into()))
    }
}

/// The Python bot's 429 policy per credential: the bot `WebClient` has no retry handler (0 retries), the user
/// client has `RateLimitErrorRetryHandler` (1 retry, sleeping `Retry-After`).
pub fn default_retries(auth: &Auth) -> u32 {
    match auth {
        Auth::User => 1,
        Auth::Bot | Auth::App => 0,
    }
}

/// `RateLimited::retry_after` when the 429 had no usable `Retry-After` header (only from calls with
/// `CallOpts::max_retries`).
pub const RETRY_AFTER_MISSING: u64 = u64::MAX;

/// Per-request options for [`SlackApi::call_with`].
#[derive(Clone, Debug, Default)]
pub struct CallOpts {
    /// Extra request headers (they override the client defaults such as `User-Agent`).
    pub headers: Vec<(String, String)>,
    /// Retries on HTTP 429 (default: the client's own). With `Some(n)` an exhausted call returns
    /// `RateLimited { retry_after }` (or [`RETRY_AFTER_MISSING`]).
    pub max_retries: Option<u32>,
    /// Per-request timeout in seconds (`httpx` `timeout=`); the client default is 30 s (`WebClient(timeout=30)`).
    pub timeout_secs: Option<f64>,
}

/// Convenience wrappers; implemented for every `SlackApi` including `dyn SlackApi` and `Arc<dyn SlackApi>`.
pub trait SlackApiExt: SlackApi {
    /// JSON call with the bot token.
    fn bot(&self, method: &str, params: Value) -> SlackResult {
        self.call(&Auth::Bot, method, Body::Json(params))
    }
    /// JSON call with the user token.
    fn user(&self, method: &str, params: Value) -> SlackResult {
        self.call(&Auth::User, method, Body::Json(params))
    }
    /// Form call (`Body::Form`) with the given auth.
    fn form(&self, auth: &Auth, method: &str, params: Value) -> SlackResult {
        self.call(auth, method, Body::Form(params))
    }
    /// Form call with the bot token (a few Slack methods only accept forms).
    fn bot_form(&self, method: &str, params: Value) -> SlackResult {
        self.call(&Auth::Bot, method, Body::Form(params))
    }
    fn user_form(&self, method: &str, params: Value) -> SlackResult {
        self.call(&Auth::User, method, Body::Form(params))
    }
    fn upload_file(&self, auth: &Auth, upload: &FileUpload) -> SlackResult {
        self.upload(auth, upload)
    }
}
impl<T: SlackApi + ?Sized> SlackApiExt for T {}

/// Cursor pagination (`response_metadata.next_cursor`). Calls `method` with `params` (+ `cursor`), collects
/// `items_key` from every page and stops at an empty cursor, `max_pages`, or when `stop` returns true for a page.
pub fn paginate_items(api: &dyn SlackApi, auth: &Auth, method: &str, params: Value, items_key: &str, max_pages: Option<usize>) -> Result<Vec<Value>, SlackError> {
    let mut out = Vec::new();
    paginate_pages(api, auth, method, params, max_pages, |page| {
        if let Some(items) = page.get(items_key).and_then(Value::as_array) {
            out.extend(items.iter().cloned());
        }
        true
    })?;
    Ok(out)
}

/// Like [`paginate_items`] but hands each page to `f`; return false from `f` to stop early.
pub fn paginate_pages(api: &dyn SlackApi, auth: &Auth, method: &str, params: Value, max_pages: Option<usize>, mut f: impl FnMut(&Value) -> bool) -> Result<usize, SlackError> {
    let mut cursor: Option<String> = None;
    let mut pages = 0usize;
    loop {
        let mut p = params.clone();
        if let (Some(c), Some(obj)) = (&cursor, p.as_object_mut()) {
            obj.insert("cursor".into(), json!(c));
        }
        let page = api.call(auth, method, Body::Json(p))?;
        pages += 1;
        let keep_going = f(&page);
        let next = page.pointer("/response_metadata/next_cursor").and_then(Value::as_str).unwrap_or("").to_string();
        if !keep_going || next.is_empty() || max_pages.is_some_and(|m| pages >= m) {
            return Ok(pages);
        }
        cursor = Some(next);
    }
}

// ---------------------------------------------------------------------------------------------------------
// HTTP layer

#[derive(Clone, Debug, PartialEq)]
pub enum HttpBody {
    Json(Value),
    Form(Vec<(String, String)>),
    Multipart(Multipart),
    Raw { content_type: String, bytes: Vec<u8> },
}

#[derive(Clone, Debug, PartialEq)]
pub struct HttpRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: HttpBody,
}

#[derive(Clone, Debug, Default)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

pub trait Http: Send + Sync {
    fn send(&self, req: &HttpRequest) -> Result<HttpResponse, String>;
}

/// The real transport: `reqwest::blocking` over rustls. Must be first used from a plain thread (handlers and
/// loops are), not from inside an async task.
pub struct ReqwestHttp {
    client: std::sync::OnceLock<reqwest::blocking::Client>,
}

impl ReqwestHttp {
    pub fn new() -> Self {
        ReqwestHttp { client: std::sync::OnceLock::new() }
    }
}
impl Default for ReqwestHttp {
    fn default() -> Self {
        Self::new()
    }
}

impl Http for ReqwestHttp {
    fn send(&self, req: &HttpRequest) -> Result<HttpResponse, String> {
        let client = self.client.get_or_init(|| {
            reqwest::blocking::Client::builder().user_agent("izies-pet").timeout(Duration::from_secs(30)).build().expect("http client")
        });
        let mut b = client.post(&req.url);
        for (k, v) in &req.headers {
            if k == TIMEOUT_HEADER {
                if let Ok(t) = v.parse::<f64>() {
                    b = b.timeout(Duration::from_secs_f64(t));
                }
                continue;
            }
            b = b.header(k, v);
        }
        b = match &req.body {
            HttpBody::Json(v) => b.json(v),
            HttpBody::Form(f) => b.form(f),
            HttpBody::Raw { content_type, bytes } => b.header("Content-Type", content_type).body(bytes.clone()),
            HttpBody::Multipart(m) => {
                let mut form = reqwest::blocking::multipart::Form::new();
                for (k, v) in &m.fields {
                    form = form.text(k.clone(), v.clone());
                }
                for f in &m.files {
                    let part = reqwest::blocking::multipart::Part::bytes(f.data.clone())
                        .file_name(f.filename.clone())
                        .mime_str(&f.content_type)
                        .map_err(|e| e.to_string())?;
                    form = form.part(f.field.clone(), part);
                }
                b.multipart(form)
            }
        };
        let resp = b.send().map_err(|e| format!("{}: {}", httpx_exception_name(&e), crate::pyhttp::httpx_text(&e)))?;
        let status = resp.status().as_u16();
        let headers = resp.headers().iter().map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string())).collect();
        let body = resp.bytes().map_err(|e| format!("{}: {}", httpx_exception_name(&e), crate::pyhttp::httpx_text(&e)))?.to_vec();
        Ok(HttpResponse { status, headers, body })
    }
}

pub use crate::pyhttp::httpx_exception_name;

/// The httpx class name at the start of a transport error string (`SlackError::Http`), if any.
pub fn http_error_class(message: &str) -> Option<&str> {
    let (name, _) = message.split_once(": ")?;
    const KNOWN: [&str; 12] = ["ConnectError", "ConnectTimeout", "ReadTimeout", "WriteTimeout", "PoolTimeout", "ReadError", "WriteError", "RemoteProtocolError", "InvalidURL", "TooManyRedirects", "RequestError", "CloseError"];
    KNOWN.contains(&name).then_some(name)
}

/// The tokens a [`SlackClient`] can use.
#[derive(Clone, Default)]
pub struct Tokens {
    pub bot: Option<String>,
    pub user: Option<String>,
    pub app: Option<String>,
}

impl std::fmt::Debug for Tokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Tokens([redacted])")
    }
}

pub struct SlackClient {
    http: Arc<dyn Http>,
    tokens: Tokens,
    base: String,
    /// `None` = the Python SDK policy per credential ([`default_retries`]); `Some(n)` overrides it.
    max_retries: Option<u32>,
    sleep: Arc<dyn Fn(Duration) + Send + Sync>,
}

impl SlackClient {
    pub fn new(http: Arc<dyn Http>, tokens: Tokens) -> Self {
        SlackClient { http, tokens, base: DEFAULT_BASE.into(), max_retries: None, sleep: Arc::new(std::thread::sleep) }
    }
    pub fn with_base(mut self, base: &str) -> Self {
        self.base = base.trim_end_matches('/').to_string();
        self
    }
    pub fn with_max_retries(mut self, n: u32) -> Self {
        self.max_retries = Some(n);
        self
    }
    /// Replace the 429 sleeper (tests).
    pub fn with_sleep(mut self, f: Arc<dyn Fn(Duration) + Send + Sync>) -> Self {
        self.sleep = f;
        self
    }

    fn build(&self, auth: &Auth, method: &str, body: Body) -> Result<HttpRequest, SlackError> {
        let (token, name) = match auth {
            Auth::Bot => (&self.tokens.bot, "SLACK_BOT_TOKEN"),
            Auth::User => (&self.tokens.user, "SLACK_USER_TOKEN"),
            Auth::App => (&self.tokens.app, "SLACK_APP_TOKEN"),
        };
        let token = token.as_deref().ok_or_else(|| SlackError::Config(format!("{name} not set")))?;
        let url = format!("{}/{method}", self.base);
        let headers = vec![("Authorization".to_string(), format!("Bearer {token}"))];
        let body = match body {
            Body::Json(v) => {
                if reads_ignore_json(method) {
                    HttpBody::Form(form_fields(&v))
                } else {
                    HttpBody::Json(v)
                }
            }
            Body::Form(v) => {
                HttpBody::Form(form_fields(&v))
            }
            Body::Multipart(m) => HttpBody::Multipart(m),
        };
        Ok(HttpRequest { url, headers, body })
    }

    fn send_with_retry(&self, req: &HttpRequest, auth: &Auth) -> Result<HttpResponse, SlackError> {
        self.send_with_retry_n(req, self.max_retries.unwrap_or_else(|| default_retries(auth)), false)
    }

    fn send_with_retry_n(&self, req: &HttpRequest, max_retries: u32, mark_missing: bool) -> Result<HttpResponse, SlackError> {
        let mut attempt = 0u32;
        loop {
            let resp = self.http.send(req).map_err(SlackError::Http)?;
            if resp.status == 429 {
                let parsed = resp.header("Retry-After").and_then(|v| v.trim().parse::<u64>().ok());
                let wait = parsed.unwrap_or(1);
                if attempt >= max_retries {
                    return Err(SlackError::RateLimited { retry_after: if mark_missing { parsed.unwrap_or(RETRY_AFTER_MISSING) } else { wait } });
                }
                attempt += 1;
                (self.sleep)(Duration::from_secs(wait));
                continue;
            }
            return Ok(resp);
        }
    }
}

/// Slack's read methods (`*.get`, `*.list`, `*.info`, `conversations.history/replies/members`, ...) ignore a JSON
/// body: `reactions.get` answers `no_item_specified` and `usergroups.users.list` `invalid_arguments`. They are sent
/// as a form (what slack_sdk does for them); the write methods (`chat.*`, `views.*`, ...) keep JSON.
pub fn reads_ignore_json(method: &str) -> bool {
    let last = method.rsplit('.').next().unwrap_or(method);
    matches!(last, "get" | "list" | "info" | "history" | "replies" | "members" | "conversations" | "getPermalink" | "lookupByEmail" | "getPresence" | "read")
}

/// slack_sdk form encoding: strings as is, bools lower-case, numbers plain, arrays/objects as JSON, null skipped.
pub fn form_fields(v: &Value) -> Vec<(String, String)> {
    let empty = Map::new();
    v.as_object().unwrap_or(&empty).iter().filter_map(|(k, v)| {
        let s = match v {
            Value::Null => return None,
            Value::String(s) => s.clone(),
            Value::Bool(b) => b.to_string(),
            Value::Number(n) => n.to_string(),
            other => other.to_string(),
        };
        Some((k.clone(), s))
    }).collect()
}

fn parse_slack(resp: &HttpResponse) -> SlackResult {
    let v: Value = serde_json::from_slice(&resp.body).map_err(|e| SlackError::Http(format!("bad response (HTTP {}): {}", resp.status, String::from_utf8(resp.body.clone()).ok().and_then(|t| crate::util::py_json_decode_error(&t)).unwrap_or_else(|| e.to_string()))))?;
    if v.get("ok").and_then(Value::as_bool) == Some(false) {
        let error = v.get("error").and_then(Value::as_str).unwrap_or("unknown_error").to_string();
        return Err(SlackError::Api { error, response: v });
    }
    Ok(v)
}

/// Slack errors that only mean the bot's own code is wrong: a method Slack doesn't have or has retired. No retry or
/// fallback fixes them, so they are printed in the error watch's format even when the caller just shows the person
/// the error.
pub const CODE_BUG_ERRORS: [&str; 3] = ["unknown_method", "method_deprecated", "deprecated_endpoint"];

/// The log line for a call that failed with one of [`CODE_BUG_ERRORS`], or `None` for any other result.
pub fn code_bug_line(method: &str, result: &SlackResult) -> Option<String> {
    match result {
        Err(SlackError::Api { error, .. }) if CODE_BUG_ERRORS.contains(&error.as_str()) => {
            let method = method.split('?').next().unwrap_or(method);
            Some(format!("[slack] {method} failed: Slack answered {error}, so this call in the bot's code needs fixing"))
        }
        _ => None,
    }
}

fn flag_code_bug(method: &str, result: SlackResult) -> SlackResult {
    if let Some(line) = code_bug_line(method, &result) {
        println!("{line}");
    }
    result
}

impl SlackApi for SlackClient {
    fn call(&self, auth: &Auth, method: &str, body: Body) -> SlackResult {
        let req = self.build(auth, method, body)?;
        let resp = self.send_with_retry(&req, auth)?;
        flag_code_bug(method, parse_slack(&resp))
    }

    fn call_with(&self, auth: &Auth, method: &str, body: Body, opts: &CallOpts) -> SlackResult {
        let mut req = self.build(auth, method, body)?;
        for (k, v) in &opts.headers {
            req.headers.retain(|(h, _)| !h.eq_ignore_ascii_case(k));
            req.headers.push((k.clone(), v.clone()));
        }
        if let Some(t) = opts.timeout_secs {
            req.headers.push((TIMEOUT_HEADER.to_string(), t.to_string()));
        }
        let resp = match opts.max_retries {
            Some(n) => self.send_with_retry_n(&req, n, true)?,
            None => self.send_with_retry(&req, auth)?,
        };
        flag_code_bug(method, parse_slack(&resp))
    }

    fn token_scopes(&self, auth: &Auth) -> Result<Vec<String>, SlackError> {
        let req = self.build(auth, "auth.test", Body::Json(json!({})))?;
        let resp = self.send_with_retry(&req, auth)?;
        parse_slack(&resp)?;
        Ok(resp.header("x-oauth-scopes").unwrap_or("").split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect())
    }

    fn upload(&self, auth: &Auth, up: &FileUpload) -> SlackResult {
        let mut ids = Vec::new();
        for f in &up.files {
            let mut params = json!({"filename": f.filename, "length": f.data.len()});
            if let Some(a) = &f.alt_txt {
                params["alt_txt"] = json!(a);
            }
            if let Some(s) = &f.snippet_type {
                params["snippet_type"] = json!(s);
            }
            let r = self.call(auth, "files.getUploadURLExternal", Body::Form(params))?;
            let url = r.get("upload_url").and_then(Value::as_str).ok_or_else(|| SlackError::Http("files.getUploadURLExternal: no upload_url".into()))?.to_string();
            let id = r.get("file_id").and_then(Value::as_str).ok_or_else(|| SlackError::Http("files.getUploadURLExternal: no file_id".into()))?.to_string();
            let put = HttpRequest { url, headers: vec![], body: HttpBody::Raw { content_type: "application/octet-stream".into(), bytes: f.data.clone() } };
            let resp = self.send_with_retry(&put, auth)?;
            if resp.status != 200 {
                return Err(SlackError::Http(format!("file upload to Slack storage failed: HTTP {}", resp.status)));
            }
            ids.push(json!({"id": id, "title": f.title.clone().unwrap_or_else(|| f.filename.clone())}));
        }
        let mut params = json!({"files": Value::Array(ids)});
        if let Some(c) = &up.channel {
            params["channel_id"] = json!(c);
        }
        if let Some(t) = &up.thread_ts {
            params["thread_ts"] = json!(t);
        }
        if let Some(c) = &up.initial_comment {
            params["initial_comment"] = json!(c);
        }
        self.call(auth, "files.completeUploadExternal", Body::Form(params))
    }

    fn has_user_token(&self) -> bool {
        self.tokens.user.is_some()
    }
}

#[cfg(test)]
mod code_bug_tests {
    use super::*;
    use crate::features::groundskeeper::health_monitor::errors::LineParser;

    /// A call to a method Slack doesn't have prints a line the error watch picks up; ordinary errors don't.
    #[test]
    fn unknown_method_is_printed_for_the_error_watch() {
        let err = |e: &str| -> SlackResult { Err(SlackError::Api { error: e.into(), response: json!({"ok": false, "error": e}) }) };
        let line = code_bug_line("usergroups.info", &err("unknown_method")).unwrap();
        assert!(line.contains("usergroups.info") && line.contains("unknown_method"));
        assert!(code_bug_line("chat.postMessage?x=1", &err("method_deprecated")).unwrap().starts_with("[slack] chat.postMessage failed"));
        assert!(code_bug_line("usergroups.update", &err("missing_scope")).is_none());
        assert!(code_bug_line("x.y", &Ok(json!({"ok": true}))).is_none());
        let mut p = LineParser::default();
        let mut found = Vec::new();
        p.feed(&format!("{line}\nnext line\n"), &mut found);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].2, "slack");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeHttp {
        sent: Mutex<Vec<HttpRequest>>,
        replies: Mutex<VecDeque<HttpResponse>>,
    }
    impl FakeHttp {
        fn reply(&self, status: u16, headers: &[(&str, &str)], body: Value) {
            self.replies.lock().unwrap().push_back(HttpResponse {
                status,
                headers: headers.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(),
                body: body.to_string().into_bytes(),
            });
        }
    }
    impl Http for FakeHttp {
        fn send(&self, req: &HttpRequest) -> Result<HttpResponse, String> {
            self.sent.lock().unwrap().push(req.clone());
            self.replies.lock().unwrap().pop_front().ok_or_else(|| "no reply scripted".to_string())
        }
    }

    fn client(http: &Arc<FakeHttp>, sleeps: &Arc<Mutex<Vec<Duration>>>) -> SlackClient {
        let s = sleeps.clone();
        let tokens = Tokens {
            bot: Some("xoxb-1".into()),
            user: Some("xoxp-1".into()),
            app: Some("xapp-1".into()),
        };
        SlackClient::new(http.clone(), tokens).with_sleep(Arc::new(move |d| s.lock().unwrap().push(d)))
    }

    #[test]
    fn bot_and_user_json_calls_carry_bearer_tokens() {
        let http = Arc::new(FakeHttp::default());
        let c = client(&http, &Arc::default());
        http.reply(200, &[], json!({"ok": true, "ts": "1.0"}));
        http.reply(200, &[], json!({"ok": true}));
        assert_eq!(c.bot("chat.postMessage", json!({"channel": "C1"})).unwrap()["ts"], "1.0");
        c.user("chat.delete", json!({"channel": "C1"})).unwrap();
        let sent = http.sent.lock().unwrap();
        assert_eq!(sent[0].url, "https://slack.com/api/chat.postMessage");
        assert_eq!(sent[0].headers, [("Authorization".to_string(), "Bearer xoxb-1".to_string())]);
        assert_eq!(sent[0].body, HttpBody::Json(json!({"channel": "C1"})));
        assert_eq!(sent[1].headers[0].1, "Bearer xoxp-1");
    }

    #[test]
    fn read_methods_are_sent_as_forms_and_writes_as_json() {
        for m in ["reactions.get", "usergroups.users.list", "conversations.history", "conversations.replies", "users.info", "users.conversations", "chat.getPermalink", "files.info", "bots.info", "conversations.info"] {
            assert!(reads_ignore_json(m), "{m}");
        }
        for m in ["chat.postMessage", "chat.update", "chat.delete", "views.open", "reactions.add", "conversations.invite", "conversations.join", "conversations.open", "usergroups.users.update", "auth.test"] {
            assert!(!reads_ignore_json(m), "{m}");
        }
        let http = Arc::new(FakeHttp::default());
        let c = client(&http, &Arc::default());
        http.reply(200, &[], json!({"ok": true}));
        c.bot("reactions.get", json!({"channel": "C1", "timestamp": "1.2", "full": true})).unwrap();
        assert_eq!(http.sent.lock().unwrap()[0].body, HttpBody::Form(vec![("channel".into(), "C1".into()), ("timestamp".into(), "1.2".into()), ("full".into(), "true".into())]));
    }

    #[test]
    fn default_429_policy_matches_the_python_sdk() {
        // bot: no retries, user: one retry (Retry-After)
        let http = Arc::new(FakeHttp::default());
        let sleeps = Arc::new(Mutex::new(vec![]));
        let c = client(&http, &sleeps);
        http.reply(429, &[("Retry-After", "4")], json!({}));
        assert_eq!(c.bot("x", json!({})).unwrap_err(), SlackError::RateLimited { retry_after: 4 });
        assert_eq!(http.sent.lock().unwrap().len(), 1);
        assert!(sleeps.lock().unwrap().is_empty());
        http.reply(429, &[("Retry-After", "2")], json!({}));
        http.reply(200, &[], json!({"ok": true}));
        c.user("x", json!({})).unwrap();
        assert_eq!(*sleeps.lock().unwrap(), [Duration::from_secs(2)]);
        http.reply(429, &[("Retry-After", "2")], json!({}));
        http.reply(429, &[("Retry-After", "3")], json!({}));
        assert_eq!(c.user("x", json!({})).unwrap_err(), SlackError::RateLimited { retry_after: 3 });
        assert_eq!((default_retries(&Auth::Bot), default_retries(&Auth::User)), (0, 1));
    }

    #[test]
    fn transport_error_names_are_found_in_error_strings() {
        assert_eq!(http_error_class("ConnectError: dns error"), Some("ConnectError"));
        assert_eq!(http_error_class("ReadTimeout: timed out"), Some("ReadTimeout"));
        assert_eq!(http_error_class("bad response (HTTP 200): x"), None);
    }

    #[test]
    fn call_with_sends_extra_headers_and_overrides_the_retry_count() {
        let http = Arc::new(FakeHttp::default());
        let sleeps = Arc::new(Mutex::new(vec![]));
        let c = client(&http, &sleeps);
        http.reply(200, &[], json!({"ok": true}));
        let opts = CallOpts { headers: vec![("Origin".into(), "https://app.slack.com".into()), ("User-Agent".into(), "ua".into())], max_retries: None, timeout_secs: None };
        c.call_with(&Auth::Bot, "some.method?x=1", Body::Form(json!({"a": "b"})), &opts).unwrap();
        {
            let sent = http.sent.lock().unwrap();
            assert_eq!(sent[0].url, "https://slack.com/api/some.method?x=1");
            assert!(sent[0].headers.contains(&("Origin".to_string(), "https://app.slack.com".to_string())));
            assert!(sent[0].headers.contains(&("User-Agent".to_string(), "ua".to_string())));
        }
        // zero retries: the first 429 is returned, with the header value or the missing marker
        http.reply(429, &[("Retry-After", "7")], json!({}));
        let e = c.call_with(&Auth::Bot, "x", Body::Json(json!({})), &CallOpts { max_retries: Some(0), ..Default::default() }).unwrap_err();
        assert_eq!(e, SlackError::RateLimited { retry_after: 7 });
        http.reply(429, &[], json!({}));
        let e = c.call_with(&Auth::Bot, "x", Body::Json(json!({})), &CallOpts { max_retries: Some(0), ..Default::default() }).unwrap_err();
        assert_eq!(e, SlackError::RateLimited { retry_after: RETRY_AFTER_MISSING });
        // one retry: sleeps the Retry-After once, then gives up
        http.reply(429, &[("Retry-After", "2")], json!({}));
        http.reply(429, &[("Retry-After", "3")], json!({}));
        let e = c.call_with(&Auth::User, "x", Body::Json(json!({})), &CallOpts { max_retries: Some(1), ..Default::default() }).unwrap_err();
        assert_eq!(e, SlackError::RateLimited { retry_after: 3 });
        assert_eq!(sleeps.lock().unwrap().as_slice(), [Duration::from_secs(2)]);
    }

    #[test]
    fn token_scopes_come_from_the_auth_test_header() {
        let http = Arc::new(FakeHttp::default());
        let c = client(&http, &Arc::default());
        http.reply(200, &[("X-OAuth-Scopes", "pins:read, pins:write,chat:write")], json!({"ok": true}));
        assert_eq!(c.token_scopes(&Auth::User).unwrap(), ["pins:read", "pins:write", "chat:write"]);
        assert_eq!(http.sent.lock().unwrap()[0].url, "https://slack.com/api/auth.test");
    }

    #[test]
    fn api_errors_expose_the_slack_error_code() {
        let http = Arc::new(FakeHttp::default());
        let c = client(&http, &Arc::default());
        http.reply(200, &[], json!({"ok": false, "error": "already_reacted"}));
        let e = c.bot("reactions.add", json!({})).unwrap_err();
        assert!(e.is("already_reacted"));
        assert_eq!(e.code(), "already_reacted");
    }

    #[test]
    fn form_bodies_encode_like_slack_sdk() {
        let f = form_fields(&json!({"a": "x", "n": 3, "b": true, "l": ["U1", "U2"], "skip": null}));
        assert_eq!(f, [("a".into(), "x".into()), ("n".into(), "3".into()), ("b".into(), "true".into()), ("l".into(), "[\"U1\",\"U2\"]".into())]);
    }

    #[test]
    fn rate_limit_waits_retry_after_then_retries_then_gives_up() {
        let http = Arc::new(FakeHttp::default());
        let sleeps = Arc::new(Mutex::new(Vec::new()));
        let c = client(&http, &sleeps).with_max_retries(2);
        http.reply(429, &[("Retry-After", "7")], json!({}));
        http.reply(429, &[("retry-after", "2")], json!({}));
        http.reply(200, &[], json!({"ok": true}));
        c.bot("chat.update", json!({})).unwrap();
        assert_eq!(*sleeps.lock().unwrap(), [Duration::from_secs(7), Duration::from_secs(2)]);

        let http = Arc::new(FakeHttp::default());
        let c = client(&http, &Arc::default()).with_max_retries(1);
        for _ in 0..3 {
            http.reply(429, &[("Retry-After", "5")], json!({}));
        }
        assert_eq!(c.bot("x", json!({})).unwrap_err(), SlackError::RateLimited { retry_after: 5 });
        assert_eq!(http.sent.lock().unwrap().len(), 2);
    }

    #[test]
    fn missing_token_is_a_config_error() {
        let http = Arc::new(FakeHttp::default());
        let c = SlackClient::new(http, Tokens::default());
        assert_eq!(c.bot("x", json!({})).unwrap_err().code(), "config_error");
    }

    #[test]
    fn files_upload_v2_runs_the_three_steps() {
        let http = Arc::new(FakeHttp::default());
        let c = client(&http, &Arc::default());
        http.reply(200, &[], json!({"ok": true, "upload_url": "https://files.slack.com/upload/v1/abc", "file_id": "F1"}));
        http.reply(200, &[], json!("OK - 4"));
        http.reply(200, &[], json!({"ok": true, "files": [{"id": "F1"}]}));
        let up = FileUpload {
            channel: Some("C1".into()),
            thread_ts: Some("1.0".into()),
            initial_comment: Some("hi".into()),
            files: vec![UploadFile { filename: "a.png".into(), title: Some("A".into()), data: vec![9, 9, 9, 9], ..Default::default() }],
        };
        let r = c.upload_file(&Auth::Bot, &up).unwrap();
        assert_eq!(r["files"][0]["id"], "F1");
        let sent = http.sent.lock().unwrap();
        assert_eq!(sent[0].url, "https://slack.com/api/files.getUploadURLExternal");
        assert_eq!(sent[0].body, HttpBody::Form(vec![("filename".into(), "a.png".into()), ("length".into(), "4".into())]));
        assert_eq!(sent[1].url, "https://files.slack.com/upload/v1/abc");
        assert_eq!(sent[1].body, HttpBody::Raw { content_type: "application/octet-stream".into(), bytes: vec![9; 4] });
        assert!(sent[1].headers.is_empty());
        assert_eq!(sent[2].url, "https://slack.com/api/files.completeUploadExternal");
        match &sent[2].body {
            HttpBody::Form(f) => {
                assert!(f.contains(&("files".into(), "[{\"id\":\"F1\",\"title\":\"A\"}]".into())));
                assert!(f.contains(&("channel_id".into(), "C1".into())));
                assert!(f.contains(&("thread_ts".into(), "1.0".into())));
                assert!(f.contains(&("initial_comment".into(), "hi".into())));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn upload_storage_failure_is_reported() {
        let http = Arc::new(FakeHttp::default());
        let c = client(&http, &Arc::default());
        http.reply(200, &[], json!({"ok": true, "upload_url": "https://u", "file_id": "F1"}));
        http.reply(500, &[], json!({}));
        let up = FileUpload { files: vec![UploadFile { filename: "a".into(), ..Default::default() }], ..Default::default() };
        assert_eq!(c.upload(&Auth::Bot, &up).unwrap_err().code(), "http_error");
    }

    #[test]
    fn pagination_follows_next_cursor() {
        let http = Arc::new(FakeHttp::default());
        let c = client(&http, &Arc::default());
        http.reply(200, &[], json!({"ok": true, "members": ["U1", "U2"], "response_metadata": {"next_cursor": "c2"}}));
        http.reply(200, &[], json!({"ok": true, "members": ["U3"], "response_metadata": {"next_cursor": ""}}));
        let all = paginate_items(&c, &Auth::Bot, "conversations.members", json!({"channel": "C1", "limit": 2}), "members", None).unwrap();
        assert_eq!(all, [json!("U1"), json!("U2"), json!("U3")]);
        let sent = http.sent.lock().unwrap();
        let form = |extra: &[(&str, &str)]| HttpBody::Form([("channel", "C1"), ("limit", "2")].iter().chain(extra).map(|(k, v)| (k.to_string(), v.to_string())).collect());
        assert_eq!(sent[0].body, form(&[]));
        assert_eq!(sent[1].body, form(&[("cursor", "c2")]));
    }

    #[test]
    fn pagination_respects_max_pages_and_early_stop() {
        let http = Arc::new(FakeHttp::default());
        let c = client(&http, &Arc::default());
        for _ in 0..5 {
            http.reply(200, &[], json!({"ok": true, "x": [1], "response_metadata": {"next_cursor": "n"}}));
        }
        assert_eq!(paginate_items(&c, &Auth::Bot, "m", json!({}), "x", Some(2)).unwrap().len(), 2);
        let mut seen = 0;
        paginate_pages(&c, &Auth::Bot, "m", json!({}), None, |_| { seen += 1; false }).unwrap();
        assert_eq!(seen, 1);
    }
}

#[cfg(test)]
#[test]
fn slack_auth_debug_does_not_include_credentials() {
    let tokens = Tokens { bot: Some("fake-bot-token".into()), ..Tokens::default() };
    assert_eq!(format!("{tokens:?}"), "Tokens([redacted])");
}

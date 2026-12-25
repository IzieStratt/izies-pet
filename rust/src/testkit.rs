//! Test kit for features: a fake Slack client that records calls, a fake `respond` webhook, and a [`TestApp`]
//! that builds a registry from your `register` function and feeds it events, actions, views, shortcuts and
//! slash commands synchronously (handlers run inline, in registration order).
//!
//! ```ignore
//! let t = TestApp::new("slack:\n  userid: UADMIN\n", my_feature::register);
//! t.fake.reply("conversations.members", json!({"ok": true, "members": ["U1"]}));
//! t.message(json!({"channel": "C1", "user": "U2", "text": "hi", "ts": "1.0"}));
//! assert_eq!(t.fake.calls_to("chat.postMessage").len(), 1);
//! ```
use crate::config::Config;
use crate::framework::dispatch::{Dispatcher, RunMode};
use crate::framework::tasks::{Shutdown, TaskCtx, TaskFn};
use crate::framework::{App, Ctx, Registry, Webhook};
use crate::secrets::Secrets;
use crate::slack::api::{Auth, Body, FileUpload, SlackApi, SlackError, SlackResult};
use crate::slack::socket::{Connection};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

/// One recorded Web API call.
#[derive(Clone, Debug)]
pub struct Call {
    pub auth: Auth,
    pub method: String,
    /// The `?query` part of the method, when a caller rides parameters on it.
    pub query: String,
    /// The JSON/form params (multipart fields become an object too).
    pub params: Value,
    pub body: Body,
    /// Extra headers / retry override passed through `call_with`.
    pub opts: crate::slack::api::CallOpts,
}

type ReplyFn = Box<dyn Fn(&Value) -> SlackResult + Send + Sync>;

#[derive(Default)]
struct FakeState {
    calls: Vec<Call>,
    uploads: Vec<FileUpload>,
    queued: HashMap<String, VecDeque<SlackResult>>,
    prefix_queued: HashMap<String, VecDeque<SlackResult>>,
    handlers: HashMap<String, ReplyFn>,
    scopes: HashMap<String, Result<Vec<String>, SlackError>>,
}

/// Records every call and answers with scripted replies; unscripted methods return `{"ok": true}`.
/// Precedence per method: queued replies (FIFO), then a [`FakeSlack::reply_with`] handler, then the default.
pub struct FakeSlack {
    state: Mutex<FakeState>,
    user_token: bool,
}

impl Default for FakeSlack {
    fn default() -> Self {
        FakeSlack { state: Mutex::default(), user_token: true }
    }
}

impl FakeSlack {
    pub fn new() -> Arc<FakeSlack> {
        Arc::new(FakeSlack::default())
    }
    /// A fake with no user token (to test the "not configured" paths).
    pub fn without_credentials() -> Arc<FakeSlack> {
        Arc::new(FakeSlack { state: Mutex::default(), user_token: false })
    }

    /// Queues one successful response for `method`.
    pub fn reply(&self, method: &str, response: Value) {
        self.state.lock().unwrap().queued.entry(method.into()).or_default().push_back(Ok(response));
    }
    /// Queues one `{"ok": false, "error": code}` failure.
    pub fn fail(&self, method: &str, error: &str) {
        let e = SlackError::Api { error: error.into(), response: json!({"ok": false, "error": error}) };
        self.state.lock().unwrap().queued.entry(method.into()).or_default().push_back(Err(e));
    }
    /// Queues one arbitrary error (e.g. `SlackError::RateLimited`).
    pub fn fail_with(&self, method: &str, error: SlackError) {
        self.state.lock().unwrap().queued.entry(method.into()).or_default().push_back(Err(error));
    }
    /// Like [`FakeSlack::fail_with`] for a method whose name carries a query string: matches on the part before `?`.
    pub fn fail_with_prefix(&self, method_prefix: &str, error: SlackError) {
        self.state.lock().unwrap().prefix_queued.entry(method_prefix.into()).or_default().push_back(Err(error));
    }
    /// Answers every call to `method` (after the queue is drained) with `f(params)`.
    pub fn reply_with(&self, method: &str, f: impl Fn(&Value) -> SlackResult + Send + Sync + 'static) {
        self.state.lock().unwrap().handlers.insert(method.into(), Box::new(f));
    }

    /// Scripts the `auth.test` scopes for "Bot" or "User" (default: pins:read, pins:write, chat:write).
    pub fn set_scopes(&self, which: &str, scopes: Result<Vec<&str>, &str>) {
        let r = scopes.map(|v| v.into_iter().map(String::from).collect()).map_err(|e| SlackError::Api { error: e.into(), response: json!({"ok": false, "error": e}) });
        self.state.lock().unwrap().scopes.insert(which.into(), r);
    }

    pub fn calls(&self) -> Vec<Call> {
        self.state.lock().unwrap().calls.clone()
    }
    /// The params of every call to `method`, in order.
    pub fn calls_to(&self, method: &str) -> Vec<Value> {
        self.state.lock().unwrap().calls.iter().filter(|c| c.method == method || c.method.split('?').next() == Some(method)).map(|c| c.params.clone()).collect()
    }
    /// Every call to `method` including its auth.
    pub fn full_calls_to(&self, method: &str) -> Vec<Call> {
        self.state.lock().unwrap().calls.iter().filter(|c| c.method == method || c.method.split('?').next() == Some(method)).cloned().collect()
    }
    pub fn methods(&self) -> Vec<String> {
        self.state.lock().unwrap().calls.iter().map(|c| c.method.clone()).collect()
    }
    /// `FakeSlackClient.messages`: the params of every `chat.postMessage`.
    pub fn messages(&self) -> Vec<Value> {
        self.calls_to("chat.postMessage")
    }
    pub fn uploads(&self) -> Vec<FileUpload> {
        self.state.lock().unwrap().uploads.clone()
    }
    pub fn clear(&self) {
        self.state.lock().unwrap().calls.clear();
    }
}

fn params_of(body: &Body) -> Value {
    match body {
        Body::Json(v) | Body::Form(v) => v.clone(),
        Body::Multipart(m) => Value::Object(m.fields.iter().map(|(k, v)| (k.clone(), json!(v))).collect()),
    }
}

/// Web API methods Slack doesn't have (it answers `unknown_method`).
pub const NO_SUCH_METHOD: &[&str] = &["usergroups.info"];

impl SlackApi for FakeSlack {
    fn call(&self, auth: &Auth, method: &str, body: Body) -> SlackResult {
        self.call_with(auth, method, body, &crate::slack::api::CallOpts::default())
    }

    fn token_scopes(&self, auth: &Auth) -> Result<Vec<String>, SlackError> {
        let key = format!("{auth:?}");
        let key = key.split(|c: char| !c.is_alphanumeric()).next().unwrap_or("").to_string();
        let mut st = self.state.lock().unwrap();
        st.calls.push(Call { auth: auth.clone(), method: "auth.test".into(), query: String::new(), params: json!({}), body: Body::Json(json!({})), opts: Default::default() });
        match st.scopes.get(&key) {
            Some(r) => r.clone(),
            None => Ok(vec!["pins:read".into(), "pins:write".into(), "chat:write".into()]),
        }
    }

    fn call_with(&self, auth: &Auth, method: &str, body: Body, opts: &crate::slack::api::CallOpts) -> SlackResult {
        let params = params_of(&body);
        let full_method = method;
        let (method, query) = method.split_once('?').unwrap_or((method, ""));
        let mut st = self.state.lock().unwrap();
        // Methods the real Slack API doesn't have answer like Slack does, so a test can't fake one into working.
        if NO_SUCH_METHOD.contains(&method) {
            st.calls.push(Call { auth: auth.clone(), method: full_method.into(), query: query.into(), params, body, opts: opts.clone() });
            return Err(SlackError::Api { error: "unknown_method".into(), response: json!({"ok": false, "error": "unknown_method"}) });
        }
        // `method` keeps its `?query` as recorded (package C's tests match on it); calls_to matches the base too.
        st.calls.push(Call { auth: auth.clone(), method: full_method.into(), query: query.into(), params: params.clone(), body, opts: opts.clone() });
        if let Some(r) = st.prefix_queued.get_mut(method).and_then(VecDeque::pop_front) {
            return r;
        }
        if let Some(r) = st.queued.get_mut(method).and_then(VecDeque::pop_front) {
            return r;
        }
        match st.handlers.get(method) {
            Some(h) => h(&params),
            None => Ok(json!({"ok": true})),
        }
    }

    fn upload(&self, auth: &Auth, upload: &FileUpload) -> SlackResult {
        self.state.lock().unwrap().uploads.push(upload.clone());
        self.call(auth, "files.completeUploadExternal", Body::Form(json!({"channel_id": upload.channel, "thread_ts": upload.thread_ts, "initial_comment": upload.initial_comment, "files": upload.files.iter().map(|f| json!({"title": f.title.clone().unwrap_or_else(|| f.filename.clone())})).collect::<Vec<_>>()})))
    }

    fn has_user_token(&self) -> bool {
        self.user_token
    }
}

/// Records `respond(...)` bodies posted to a response_url.
#[derive(Default)]
pub struct FakeWebhook {
    pub posts: Mutex<Vec<(String, Value)>>,
}

impl Webhook for FakeWebhook {
    fn post(&self, url: &str, body: &Value) {
        self.posts.lock().unwrap().push((url.to_string(), body.clone()));
    }
}

/// What a slash command answered.
pub struct Responses(pub Vec<Value>);

impl Responses {
    /// The `text` of every `respond("...")`.
    pub fn texts(&self) -> Vec<String> {
        self.0.iter().filter_map(|b| b.get("text").and_then(Value::as_str).map(str::to_owned)).collect()
    }
    /// The mrkdwn text of every block of every `respond(blocks=...)`.
    pub fn block_texts(&self) -> Vec<String> {
        self.0.iter().filter_map(|b| b.get("blocks").and_then(Value::as_array)).flatten().filter_map(|b| b.pointer("/text/text").and_then(Value::as_str).map(str::to_owned)).collect()
    }
}

pub struct TestApp {
    pub app: Ctx,
    pub fake: Arc<FakeSlack>,
    pub webhook: Arc<FakeWebhook>,
    pub dispatcher: Arc<Dispatcher>,
    tasks: Mutex<Vec<(String, Option<TaskFn>)>>,
}

impl TestApp {
    /// `cfg_yaml` is the config.yaml text; `register` is the feature's `register` function.
    pub fn new(cfg_yaml: &str, register: fn(&mut Registry)) -> TestApp {
        Self::with(cfg_yaml, &[], |reg| register(reg))
    }

    /// Like `new` with secrets (`[("LASTFM_API_KEY", "k")]`) and an arbitrary registration closure
    /// (register several modules, or add test-only handlers).
    pub fn with(cfg_yaml: &str, secrets: &[(&str, &str)], register: impl FnOnce(&mut Registry)) -> TestApp {
        Self::with_fake(cfg_yaml, secrets, FakeSlack::new(), register)
    }

    /// Like `with` over a given fake (e.g. `FakeSlack::without_credentials()` for the no-user-token paths).
    pub fn with_fake(cfg_yaml: &str, secrets: &[(&str, &str)], fake: Arc<FakeSlack>, register: impl FnOnce(&mut Registry)) -> TestApp {
        let webhook = Arc::new(FakeWebhook::default());
        let cfg = Arc::new(Config::from_str(cfg_yaml).expect("test config.yaml"));
        let app: Ctx = Arc::new(App::new(cfg, Arc::new(Secrets::from_pairs(secrets)), fake.clone(), webhook.clone()));
        let mut reg = Registry::new(app.clone());
        register(&mut reg);
        let (dispatcher, tasks) = reg.build(RunMode::Inline);
        let tasks = tasks.into_iter().map(|t| (t.name, Some(t.f))).collect();
        TestApp { app, fake, webhook, dispatcher, tasks: Mutex::new(tasks) }
    }

    pub fn iz_names(&self) -> Vec<String> {
        // the registry is frozen into the dispatcher; names are observable through `/iz help`
        let r = self.slash(&self.app.admin_user(), "C0", "help");
        r.block_texts().iter().skip(1).filter_map(|l| l.strip_prefix("• `").and_then(|s| s.split('`').next()).map(str::to_owned)).collect()
    }

    // --- feeding events -----------------------------------------------------------------------------

    /// An `events_api` callback with the given inner event (`{"type": ..., ...}`).
    pub fn event(&self, event: Value) {
        self.dispatcher.dispatch_event(&json!({"type": "event_callback", "team_id": "T1", "authorizations": [{"is_bot":true,"user_id":"UBOT","team_id":"T1"}], "event": event}));
    }

    /// A `message` event; `fields` are merged over `{"type": "message"}`.
    pub fn message(&self, fields: Value) {
        let mut e = json!({"type": "message"});
        if let (Some(m), Some(f)) = (e.as_object_mut(), fields.as_object()) {
            m.extend(f.clone());
        }
        self.event(e);
    }

    /// `/iz <text>` from `user` in `channel`; returns what was `respond`ed.
    pub fn slash(&self, user: &str, channel: &str, text: &str) -> Responses {
        let url = format!("https://hooks.test/{}", self.webhook.posts.lock().unwrap().len());
        let before = self.webhook.posts.lock().unwrap().len();
        self.dispatcher.dispatch_slash(&json!({"command": "/iz", "user_id": user, "channel_id": channel, "text": text, "response_url": url, "trigger_id": "trig"}));
        Responses(self.webhook.posts.lock().unwrap()[before..].iter().map(|(_, b)| b.clone()).collect())
    }

    /// A `block_actions` click on `action_id` with `value`.
    pub fn action(&self, action_id: &str, user: &str, value: &str) {
        self.action_payload(json!({
            "type": "block_actions", "user": {"id": user}, "trigger_id": "trig", "response_url": "https://hooks.test/action",
            "channel": {"id": "C1"}, "message": {"ts": "1.0"},
            "actions": [{"action_id": action_id, "value": value}],
        }));
    }

    pub fn action_payload(&self, payload: Value) {
        self.dispatcher.dispatch_interactive(&payload, false);
    }

    /// A `view_submission`; returns the ack payload the handler produced (`response_action` errors etc).
    pub fn view_submit(&self, callback_id: &str, user: &str, private_metadata: &str, state_values: Value) -> Option<Value> {
        self.dispatcher.dispatch_interactive(&json!({
            "type": "view_submission", "user": {"id": user},
            "view": {"callback_id": callback_id, "private_metadata": private_metadata, "state": {"values": state_values}},
        }), true)
    }

    /// A global or message shortcut.
    pub fn shortcut(&self, callback_id: &str, payload_fields: Value) {
        let mut p = json!({"type": "message_action", "callback_id": callback_id, "user": {"id": "U1"}, "trigger_id": "trig"});
        if let (Some(m), Some(f)) = (p.as_object_mut(), payload_fields.as_object()) {
            m.extend(f.clone());
        }
        self.dispatcher.dispatch_interactive(&p, false);
    }

    /// Pushes raw Socket Mode frames through the real `socket::session` (acks included) and returns the acks
    /// the session sent. Use this to test the envelope plumbing end to end.
    pub fn socket_frames(&self, frames: &[&str]) -> Vec<String> {
        struct Conn {
            incoming: VecDeque<String>,
            sent: Arc<Mutex<Vec<String>>>,
        }
        impl Connection for Conn {
            async fn recv(&mut self) -> Option<Result<String, String>> {
                self.incoming.pop_front().map(Ok)
            }
            async fn send(&mut self, text: String) -> Result<(), String> {
                self.sent.lock().unwrap().push(text);
                Ok(())
            }
        }
        let sent = Arc::new(Mutex::new(Vec::new()));
        let conn = Conn { incoming: frames.iter().map(|s| s.to_string()).collect(), sent: sent.clone() };
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(crate::slack::socket::session(conn, &*self.dispatcher)).expect("session");
        let acks = sent.lock().unwrap().clone();
        acks
    }

    // --- background tasks ---------------------------------------------------------------------------

    pub fn task_names(&self) -> Vec<String> {
        self.tasks.lock().unwrap().iter().map(|(n, _)| n.clone()).collect()
    }

    /// Runs the named task on its own thread with a live shutdown signal until `done()` is true (3 s at most),
    /// then requests shutdown and joins: for hand-written loops that check `stopping()` before their first pass.
    pub fn run_task_until(&self, name: &str, done: impl Fn() -> bool) {
        let _gov = crate::framework::governor::test_support::lock();
        let f = self.tasks.lock().unwrap().iter_mut().find(|(n, _)| n == name).and_then(|(_, f)| f.take()).unwrap_or_else(|| panic!("no task {name} (or already run)"));
        let shutdown = Shutdown::new();
        let ctx = TaskCtx { name: name.into(), shutdown: shutdown.clone(), globals: self.app.globals.clone() };
        let h = std::thread::spawn(move || f(ctx));
        let start = std::time::Instant::now();
        while !done() && start.elapsed() < std::time::Duration::from_secs(3) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        shutdown.trigger();
        let _ = h.join();
    }

    /// Runs the named task function on this thread with shutdown already requested. `interval_task`s with
    /// `run_first = true` therefore execute their body exactly once; hand-written loops see `stopping()`.
    pub fn run_task_once(&self, name: &str) {
        let _gov = crate::framework::governor::test_support::lock();
        let f = self.tasks.lock().unwrap().iter_mut().find(|(n, _)| n == name).and_then(|(_, f)| f.take()).unwrap_or_else(|| panic!("no task {name} (or already run)"));
        let shutdown = Shutdown::new();
        shutdown.trigger();
        f(TaskCtx { name: name.into(), shutdown, globals: self.app.globals.clone() });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framework::{IzAccess, Interaction};
    use crate::slack::api::SlackApiExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn fake_slack_records_and_scripts_replies() {
        let f = FakeSlack::new();
        f.reply("chat.postMessage", json!({"ok": true, "ts": "9.0"}));
        f.fail("chat.delete", "message_not_found");
        f.reply_with("users.info", |p| Ok(json!({"ok": true, "user": {"id": p["user"]}})));
        assert_eq!(f.bot("chat.postMessage", json!({"channel": "C1"})).unwrap()["ts"], "9.0");
        assert_eq!(f.bot("chat.postMessage", json!({})).unwrap(), json!({"ok": true}));
        assert!(f.user("chat.delete", json!({})).unwrap_err().is("message_not_found"));
        assert_eq!(f.bot("users.info", json!({"user": "U1"})).unwrap()["user"]["id"], "U1");
        assert_eq!(f.messages().len(), 2);
        assert_eq!(f.full_calls_to("chat.delete")[0].auth, Auth::User);
        assert_eq!(f.methods(), ["chat.postMessage", "chat.postMessage", "chat.delete", "users.info"]);
        let none = FakeSlack::without_credentials();
        assert!(!none.has_user_token());
    }

    /// tests/test_event_observers.py: all observers run even when a Bolt listener consumed the event.
    #[test]
    fn all_observers_run_even_when_an_earlier_listener_consumes_the_event() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (s1, s2) = (seen.clone(), seen.clone());
        let t = TestApp::with("{}", &[], |reg| {
            reg.event("message", |_, _, _| {}); // an earlier Bolt listener that would starve a second listener
            reg.on_event("message", move |_, e, _| s1.lock().unwrap().push(("first", e["ts"].as_str().unwrap().to_string())));
            reg.on_event("message", move |_, e, _| s2.lock().unwrap().push(("second", e["ts"].as_str().unwrap().to_string())));
        });
        t.message(json!({"ts": "1.0"}));
        assert_eq!(*seen.lock().unwrap(), [("first", "1.0".to_string()), ("second", "1.0".to_string())]);
    }

    /// Bolt runs only the first listener for an event type.
    #[test]
    fn only_the_first_bolt_listener_handles_an_event() {
        let n = Arc::new(AtomicUsize::new(0));
        let (a, b) = (n.clone(), n.clone());
        let t = TestApp::with("{}", &[], |reg| {
            reg.event("reaction_added", move |_, _, _| { a.fetch_add(1, Ordering::SeqCst); });
            reg.event("reaction_added", move |_, _, _| { b.fetch_add(10, Ordering::SeqCst); });
        });
        t.event(json!({"type": "reaction_added"}));
        assert_eq!(n.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn failing_observer_does_not_stop_the_others() {
        let ran = Arc::new(AtomicUsize::new(0));
        let r = ran.clone();
        let t = TestApp::with("{}", &[], |reg| {
            reg.on_event("message", |_, _, _| panic!("boom"));
            reg.on_event("message", move |_, _, _| { r.fetch_add(1, Ordering::SeqCst); });
        });
        t.message(json!({"ts": "1.0"}));
        assert_eq!(ran.load(Ordering::SeqCst), 1);
    }

    /// An observer only declares what it needs; here it reaches the client through the context.
    #[test]
    fn observer_gets_the_client_and_the_event_body() {
        let t = TestApp::with("{}", &[], |reg| {
            reg.on_event("member_left_channel", |app, e, body| {
                assert_eq!(body["team_id"], "T1");
                let _ = app.api.bot("conversations.info", json!({"channel": e["channel"]}));
            });
        });
        t.event(json!({"type": "member_left_channel", "channel": "C1", "user": "U1"}));
        assert_eq!(t.fake.calls_to("conversations.info"), [json!({"channel": "C1"})]);
    }

    #[test]
    fn observers_only_run_for_their_event_type() {
        let called = Arc::new(AtomicUsize::new(0));
        let c = called.clone();
        let t = TestApp::with("{}", &[], |reg| reg.on_event("member_left_channel", move |_, _, _| { c.fetch_add(1, Ordering::SeqCst); }));
        t.message(json!({"ts": "1.0"}));
        assert_eq!(called.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn actions_match_by_id_and_by_regex_and_first_match_wins() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let (a, b, c) = (log.clone(), log.clone(), log.clone());
        let t = TestApp::with("{}", &[], |reg| {
            reg.action("eepy_confirm", move |_, i: &Interaction| a.lock().unwrap().push(format!("exact {} {}", i.user_id(), i.action_value())));
            reg.action_regex(regex::Regex::new(r"^feed_row_(\d+)$").unwrap(), move |_, i| b.lock().unwrap().push(format!("re {}", i.action_id())));
            reg.action_regex(regex::Regex::new(r"^feed_").unwrap(), move |_, _| c.lock().unwrap().push("second".into()));
        });
        t.action("eepy_confirm", "U1", "yes");
        t.action("feed_row_42", "U1", "");
        t.action("other", "U1", "");
        assert_eq!(*log.lock().unwrap(), ["exact U1 yes", "re feed_row_42"]);
    }

    #[test]
    fn view_handlers_return_the_ack_payload() {
        let t = TestApp::with("{}", &[], |reg| {
            reg.view("kick_confirm_modal", |_, i| {
                (i.private_metadata() == "bad").then(|| json!({"response_action": "errors", "errors": {"block": "no"}}))
            });
        });
        assert_eq!(t.view_submit("kick_confirm_modal", "U1", "bad", json!({})).unwrap()["response_action"], "errors");
        assert!(t.view_submit("kick_confirm_modal", "U1", "ok", json!({})).is_none());
        assert!(t.view_submit("unknown", "U1", "", json!({})).is_none());
    }

    #[test]
    fn view_ack_payload_travels_in_the_socket_ack() {
        let t = TestApp::with("{}", &[], |reg| reg.view("cb", |_, _| Some(json!({"response_action": "clear"}))));
        let acks = t.socket_frames(&[r#"{"type":"interactive","envelope_id":"i1","payload":{"type":"view_submission","view":{"callback_id":"cb"}}}"#]);
        assert_eq!(acks, [r#"{"envelope_id":"i1","payload":{"response_action":"clear"}}"#]);
    }

    #[test]
    fn shortcuts_route_by_callback_id() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        let t = TestApp::with("{}", &[], |reg| reg.shortcut("create_quote", move |_, i| s.lock().unwrap().push((i.user_id().to_string(), i.trigger_id().to_string()))));
        t.shortcut("create_quote", json!({"user": {"id": "U7"}}));
        t.shortcut("other", json!({}));
        assert_eq!(*seen.lock().unwrap(), [("U7".to_string(), "trig".to_string())]);
    }

    #[test]
    fn iz_commands_respect_access_levels() {
        let t = TestApp::with("slack:\n  userid: UADMIN\n", &[], |reg| {
            reg.iz_command("random", "pick one", IzAccess::Anyone, |app, _c, args, r| {
                let _ = app.api.bot("chat.postMessage", json!({"text": args}));
                r.text("ok");
            });
            reg.iz_command("kick", "kick someone", IzAccess::Admin, |_, _, _, r| r.text("kicked"));
        });
        assert_eq!(t.slash("U1", "C1", "random hello there").texts(), ["ok"]);
        assert_eq!(t.fake.messages()[0]["text"], "hello there");
        assert_eq!(t.slash("U1", "C1", "kick").texts(), ["nuh uh :stuck_out_tongue:"]);
        assert_eq!(t.slash("UADMIN", "C1", "kick").texts(), ["kicked"]);
        assert_eq!(t.iz_names(), ["random", "kick"]);
    }

    #[test]
    fn tasks_register_and_run_once_in_tests() {
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        let t = TestApp::with("{}", &[], |reg| {
            reg.interval_task("poller", std::time::Duration::from_secs(3600), true, false, move |_| { n2.fetch_add(1, Ordering::SeqCst); });
        });
        assert_eq!(t.task_names(), ["poller"]);
        t.run_task_once("poller");
        assert_eq!(n.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn slash_envelope_through_the_socket_session_is_acked_and_answered() {
        let t = TestApp::with("slack:\n  userid: UADMIN\n", &[], |reg| reg.iz_command("random", "r", IzAccess::Anyone, |_, _, _, r| r.text("pong")));
        let acks = t.socket_frames(&[r#"{"type":"hello"}"#, r#"{"type":"slash_commands","envelope_id":"s1","payload":{"command":"/iz","user_id":"U1","channel_id":"C1","text":"random","response_url":"https://hooks.test/x"}}"#]);
        assert_eq!(acks, [r#"{"envelope_id":"s1"}"#]);
        assert_eq!(t.webhook.posts.lock().unwrap()[0], ("https://hooks.test/x".to_string(), json!({"text": "pong"})));
    }

    #[test]
    fn unpause_flow_is_visible_to_features_through_globals() {
        let t = TestApp::with("settings:\n  autostart: false\n", &[], |_| {});
        assert!(!t.app.globals.is_paused()); // main() applies settings.autostart, not the kit
        t.app.globals.start_paused();
        assert!(t.app.globals.is_paused());
    }
}

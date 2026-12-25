//! The feature framework: [`App`] (shared services), [`Registry`] (what features register into) and the
//! [`dispatch::Dispatcher`] that routes Socket Mode envelopes to the registered handlers.
//!
//! This mirrors Bolt plus `shared.on_event`:
//!
//! | Python | Rust |
//! |---|---|
//! | `@app.event("x")` (first listener wins) | `reg.event("x", f)` |
//! | `@shared.on_event("x")` (all run, own thread, failures isolated) | `reg.on_event("x", f)` |
//! | `@app.action("id")` / `@app.action(re.compile(...))` | `reg.action("id", f)` / `reg.action_regex(re, f)` |
//! | `@app.view("cb")` (ack payload = `ack({...})`) | `reg.view("cb", f)` returning `Option<Value>` |
//! | `@app.shortcut("cb")` | `reg.shortcut("cb", f)` |
//! | `@IzCommands.register(...)` | `reg.iz_command(name, help, access, f)` |
//! | `threading.Thread(target=loop, daemon=True)` | `reg.task(name, f)` / `reg.interval_task(...)` |
pub mod dispatch;
pub mod globals;
pub mod handoff;
pub mod overlap;
pub mod governor;
pub mod stalker_hooks;
pub mod tasks;
pub mod uncaught;

use crate::config::Config;
use crate::secrets::Secrets;
use crate::slack::api::SlackApi;
use crate::slack::iz::{Command, Handler, IzCommands, Perm, Responder};
use globals::Globals;
use regex::Regex;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tasks::{Shutdown, TaskCtx, TaskSpec};

/// Posts a JSON body to a `response_url` (Bolt's `respond`). Faked in tests.
pub trait Webhook: Send + Sync {
    fn post(&self, url: &str, body: &Value);
    /// Like `post`, returning the HTTP status (`respond(...)`'s return value). Fakes answer 200.
    fn post_status(&self, url: &str, body: &Value) -> u16 {
        self.post(url, body);
        200
    }
}

/// The real [`Webhook`], over the blocking HTTP client.
pub struct HttpWebhook(pub Arc<dyn crate::slack::api::Http>);

impl Webhook for HttpWebhook {
    fn post(&self, url: &str, body: &Value) {
        self.post_status(url, body);
    }
    fn post_status(&self, url: &str, body: &Value) -> u16 {
        let req = crate::slack::api::HttpRequest { url: url.to_string(), headers: vec![], body: crate::slack::api::HttpBody::Json(body.clone()) };
        match self.0.send(&req) {
            Ok(r) => r.status,
            Err(e) => {
                log::warn!("respond failed: {e}");
                0
            }
        }
    }
}

/// Shared services every handler gets. Cheap to clone as `Ctx`.
pub struct App {
    pub cfg: Arc<Config>,
    pub secrets: Arc<Secrets>,
    pub api: Arc<dyn SlackApi>,
    pub globals: Arc<Globals>,
    pub shutdown: Shutdown,
    pub webhook: Arc<dyn Webhook>,
    /// `auth.test` user id of the bot, filled at startup (`None` in tests unless set).
    pub bot_user_id: std::sync::Mutex<Option<String>>,
}

pub type Ctx = Arc<App>;

impl App {
    pub fn new(cfg: Arc<Config>, secrets: Arc<Secrets>, api: Arc<dyn SlackApi>, webhook: Arc<dyn Webhook>) -> App {
        let globals = Arc::new(Globals::new(globals::Toggles::from_config(&cfg)));
        App { cfg, secrets, api, globals, shutdown: Shutdown::new(), webhook, bot_user_id: Default::default() }
    }

    /// `shared.ADMIN_USER`.
    pub fn admin_user(&self) -> String {
        self.cfg.admin_user()
    }

    /// Whether `user` has admin rights (`slack.admin_user` or one of `slack.admin_users`). Use this for permission
    /// checks; `admin_user` is the one who gets the notifications.
    pub fn is_admin(&self, user: &str) -> bool {
        self.cfg.is_admin(user)
    }

    /// An `/iz config` admin switch: what was last set there, else `slack.<name>`, else off.
    pub fn admin_switch(&self, name: &str) -> bool {
        crate::state::load_json(self.admin_state_file()).and_then(|v| v.get(name).and_then(Value::as_bool)).unwrap_or_else(|| self.cfg.bool_at(&format!("slack.{name}"), false))
    }

    pub fn set_admin_switch(&self, name: &str, on: bool) -> std::io::Result<()> {
        let mut state = crate::state::load_json(self.admin_state_file()).filter(Value::is_object).unwrap_or_else(|| serde_json::json!({}));
        state[name] = Value::Bool(on);
        crate::state::save_json_atomic(self.admin_state_file(), &state)
    }

    /// A text setting the admin changed at runtime.
    pub fn admin_setting(&self, name: &str) -> Option<String> {
        crate::state::load_json(self.admin_state_file()).and_then(|v| v.get(name).and_then(Value::as_str).map(str::to_string))
    }

    pub fn set_admin_setting(&self, name: &str, value: &str) -> std::io::Result<()> {
        let mut state = crate::state::load_json(self.admin_state_file()).filter(Value::is_object).unwrap_or_else(|| serde_json::json!({}));
        state[name] = Value::String(value.to_string());
        crate::state::save_json_atomic(self.admin_state_file(), &state)
    }

    fn admin_state_file(&self) -> String {
        self.cfg.string_or("slack.admin_state_file", "admin_state.json")
    }

    /// Who gets DMed about joins, leaves and alerts: the main admin, or every admin with `admins_get_alerts` on.
    pub fn alert_admins(&self) -> Vec<String> {
        if self.admin_switch("admins_get_alerts") {
            return self.cfg.admin_users();
        }
        Some(self.admin_user()).filter(|a| !a.is_empty()).into_iter().collect()
    }

    /// Whether the tools for the main admin's own messages ("purge messages", the content guard's clean-up) cover
    /// `user`: the main admin, or any admin with `admins_share_own_tools` on.
    pub fn has_own_tools(&self, user: &str) -> bool {
        !user.is_empty() && (user == self.admin_user() || (self.admin_switch("admins_share_own_tools") && self.is_admin(user)))
    }
}

/// The interaction payload handed to action, view and shortcut handlers.
#[derive(Clone, Debug)]
pub struct Interaction {
    /// The whole Socket Mode payload (`body` in Bolt).
    pub payload: Value,
    /// For actions: the matched `actions[]` element; `Value::Null` otherwise.
    pub action: Value,
}

impl Interaction {
    fn s(&self, ptr: &str) -> &str {
        self.payload.pointer(ptr).and_then(Value::as_str).unwrap_or("")
    }
    pub fn user_id(&self) -> &str {
        self.s("/user/id")
    }
    pub fn channel_id(&self) -> &str {
        let c = self.s("/channel/id");
        if c.is_empty() { self.s("/container/channel_id") } else { c }
    }
    pub fn trigger_id(&self) -> &str {
        self.s("/trigger_id")
    }
    pub fn response_url(&self) -> &str {
        self.s("/response_url")
    }
    pub fn message_ts(&self) -> &str {
        let t = self.s("/message/ts");
        if t.is_empty() { self.s("/container/message_ts") } else { t }
    }
    pub fn action_id(&self) -> &str {
        self.action.get("action_id").and_then(Value::as_str).unwrap_or("")
    }
    /// `action["value"]` (buttons) or the selected option's value (selects).
    pub fn action_value(&self) -> &str {
        self.action.get("value").and_then(Value::as_str).or_else(|| self.action.pointer("/selected_option/value").and_then(Value::as_str)).unwrap_or("")
    }
    pub fn view(&self) -> &Value {
        self.payload.get("view").unwrap_or(&Value::Null)
    }
    /// `view.private_metadata`.
    pub fn private_metadata(&self) -> &str {
        self.s("/view/private_metadata")
    }
}

pub type EventFn = Arc<dyn Fn(&Ctx, &Value, &Value) + Send + Sync>;
pub(crate) type EventGuard = Arc<dyn Fn(&Value, &Value) -> bool + Send + Sync>;
pub type ActionFn = Arc<dyn Fn(&Ctx, &Interaction) + Send + Sync>;
pub type ViewFn = Arc<dyn Fn(&Ctx, &Interaction) -> Option<Value> + Send + Sync>;
pub type ShortcutFn = Arc<dyn Fn(&Ctx, &Interaction) + Send + Sync>;
/// `block_suggestion` (external select search): returns the ack payload, `{"options": [...]}`.
pub type SuggestFn = Arc<dyn Fn(&Ctx, &Interaction) -> Option<Value> + Send + Sync>;

pub enum ActionMatch {
    Id(String),
    Regex(Regex),
}

impl ActionMatch {
    pub fn matches(&self, id: &str) -> bool {
        match self {
            ActionMatch::Id(s) => s == id,
            ActionMatch::Regex(r) => r.is_match(id),
        }
    }
}

/// Who may run an `/iz` subcommand.
pub enum IzAccess {
    /// Everyone (`is_admin=False`).
    Anyone,
    /// `@admin_only` plus `is_admin=True`: hidden from the help of other users.
    Admin,
    /// `is_admin=True` with a `perm=` callback `(user_id, channel_id) -> bool` that decides help visibility;
    /// the handler itself enforces the permission.
    Gated(Perm),
}

pub(crate) struct Listener<F> {
    pub key: String,
    pub module: String,
    pub f: F,
}

/// Everything features register. Built per process by `features::register_all`.
pub struct Registry {
    app: Ctx,
    module: String,
    pub(crate) iz: IzCommands,
    pub(crate) events: Vec<Listener<EventFn>>,
    pub(crate) observers: Vec<Listener<EventFn>>,
    pub(crate) owner_message_observers: Vec<Listener<(EventGuard, EventFn)>>,
    pub(crate) actions: Vec<(ActionMatch, String, ActionFn)>,
    pub(crate) views: Vec<Listener<ViewFn>>,
    pub(crate) view_closes: Vec<Listener<ActionFn>>,
    pub(crate) shortcuts: Vec<Listener<ShortcutFn>>,
    pub(crate) suggestions: Vec<Listener<SuggestFn>>,
    pub(crate) tasks: Vec<TaskSpec>,
}

impl Registry {
    pub fn new(app: Ctx) -> Registry {
        let iz = IzCommands::from_config(&app.cfg);
        Registry { app, module: "core".into(), iz, events: vec![], observers: vec![], owner_message_observers: vec![], actions: vec![], views: vec![], view_closes: vec![], shortcuts: vec![], suggestions: vec![], tasks: vec![] }
    }

    /// The shared services; clone this into handler closures.
    pub fn app(&self) -> Ctx {
        self.app.clone()
    }

    /// Names the module being registered (shown in the `[event-observer] ... failed` log line). Set by
    /// `features::register_all`; tests may call it directly.
    pub fn set_module(&mut self, name: &str) {
        self.module = name.to_string();
    }

    /// `@app.event(type)`: Bolt runs only the first listener registered for a type.
    pub fn event(&mut self, event_type: &str, f: impl Fn(&Ctx, &Value, &Value) + Send + Sync + 'static) {
        self.events.push(Listener { key: event_type.into(), module: self.module.clone(), f: Arc::new(f) });
    }

    /// `@shared.on_event(type)`: every observer runs for every matching event, each on its own thread.
    /// `f(ctx, event, body)`; `event` is `body["event"]`.
    pub fn on_event(&mut self, event_type: &str, f: impl Fn(&Ctx, &Value, &Value) + Send + Sync + 'static) {
        self.observers.push(Listener { key: event_type.into(), module: self.module.clone(), f: Arc::new(f) });
    }

    /// Shorthand for `on_event("message", ...)`: the message observers (resub, anchors, autojoin, ...).
    pub fn on_message(&mut self, f: impl Fn(&Ctx, &Value, &Value) + Send + Sync + 'static) {
        self.on_event("message", f);
    }

    /// Delivers user-authorized /me callbacks without exposing other messages to features.
    pub fn on_owner_message(&mut self, allow: impl Fn(&Value, &Value) -> bool + Send + Sync + 'static,
                            f: impl Fn(&Ctx, &Value, &Value) + Send + Sync + 'static) {
        self.owner_message_observers.push(Listener { key: "message".into(), module: self.module.clone(), f: (Arc::new(allow), Arc::new(f)) });
    }

    /// `@app.action("action_id")`.
    pub fn action(&mut self, action_id: &str, f: impl Fn(&Ctx, &Interaction) + Send + Sync + 'static) {
        self.actions.push((ActionMatch::Id(action_id.into()), self.module.clone(), Arc::new(f)));
    }

    /// `@app.action(re.compile(...))`: matches with `is_match` (unanchored, like `re.search`).
    pub fn action_regex(&mut self, pattern: Regex, f: impl Fn(&Ctx, &Interaction) + Send + Sync + 'static) {
        self.actions.push((ActionMatch::Regex(pattern), self.module.clone(), Arc::new(f)));
    }

    /// `@app.view("callback_id")`. The return value is the ack payload (`ack({"response_action": ...})`);
    /// `None` is a plain `ack()`. View handlers run before the ack, so keep them quick (Slack gives 3 s).
    pub fn view(&mut self, callback_id: &str, f: impl Fn(&Ctx, &Interaction) -> Option<Value> + Send + Sync + 'static) {
        self.views.push(Listener { key: callback_id.into(), module: self.module.clone(), f: Arc::new(f) });
    }

    /// Notification from a modal with `notify_on_close`, handled after the ack.
    pub fn view_close(&mut self, callback_id: &str, f: impl Fn(&Ctx, &Interaction) + Send + Sync + 'static) {
        self.view_closes.push(Listener { key: callback_id.into(), module: self.module.clone(), f: Arc::new(f) });
    }

    /// `@app.options("action_id")`: answers an external select's search. The return value is the ack payload
    /// (`{"options": [...]}`); it runs before the ack, so keep it quick (Slack gives 3 s).
    pub fn suggestion(&mut self, action_id: &str, f: impl Fn(&Ctx, &Interaction) -> Option<Value> + Send + Sync + 'static) {
        self.suggestions.push(Listener { key: action_id.into(), module: self.module.clone(), f: Arc::new(f) });
    }

    /// `@app.shortcut("callback_id")` (global shortcuts and message shortcuts).
    pub fn shortcut(&mut self, callback_id: &str, f: impl Fn(&Ctx, &Interaction) + Send + Sync + 'static) {
        self.shortcuts.push(Listener { key: callback_id.into(), module: self.module.clone(), f: Arc::new(f) });
    }

    /// `@IzCommands.register(name, help, is_admin, perm)`: `f(ctx, command, args, respond)`.
    /// With [`IzAccess::Admin`] the handler is wrapped in `admin_only`.
    pub fn iz_command(&mut self, name: &str, help: &str, access: IzAccess, f: impl Fn(&Ctx, &Command, &str, &dyn Responder) + Send + Sync + 'static) {
        let app = self.app.clone();
        let handler: Handler = Arc::new(move |c, a, r| f(&app, c, a, r));
        match access {
            IzAccess::Anyone => self.iz.register(name, help, false, None, handler),
            IzAccess::Admin => {
                let h = self.iz.admin_only(handler);
                self.iz.register(name, help, true, None, h)
            }
            IzAccess::Gated(perm) => self.iz.register(name, help, true, Some(perm), handler),
        }
    }

    /// Escape hatch for code that already has a plain [`Handler`] (e.g. `slack::commands`).
    pub fn iz_mut(&mut self) -> &mut IzCommands {
        &mut self.iz
    }

    /// A background loop (`threading.Thread(target=..., daemon=True).start()`).
    pub fn task(&mut self, name: &str, f: impl FnOnce(TaskCtx) + Send + 'static) {
        self.tasks.push(TaskSpec { name: name.into(), f: Box::new(f) });
    }

    /// A loop that calls `f` every `interval` until shutdown (see `tasks::interval_loop`).
    pub fn interval_task(&mut self, name: &str, interval: Duration, run_first: bool, skip_when_paused: bool, f: impl FnMut(&TaskCtx) + Send + 'static) {
        self.task(name, move |ctx| tasks::interval_loop(&ctx, interval, run_first, skip_when_paused, f));
    }

    pub fn task_names(&self) -> Vec<&str> {
        self.tasks.iter().map(|t| t.name.as_str()).collect()
    }

    pub fn iz_names(&self) -> Vec<&str> {
        self.iz.names()
    }

    /// Freezes the registry into the dispatcher and the loops to start.
    pub fn build(self, mode: dispatch::RunMode) -> (Arc<dispatch::Dispatcher>, Vec<TaskSpec>) {
        let d = dispatch::Dispatcher {
            app: self.app,
            iz: Arc::new(self.iz),
            events: self.events,
            observers: self.observers,
            owner_message_observers: self.owner_message_observers,
            actions: self.actions,
            views: self.views,
            view_closes: self.view_closes,
            shortcuts: self.shortcuts,
            suggestions: self.suggestions,
            mode,
            handle: tokio::runtime::Handle::try_current().ok(),
        };
        (Arc::new(d), self.tasks)
    }
}

#[cfg(test)]
mod audit_inventory;

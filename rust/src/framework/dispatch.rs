//! Routes Socket Mode envelopes to registered handlers (the Bolt `App.dispatch` + `_dispatch_event_observers`).
use super::{ActionMatch, App, Ctx, EventFn, EventGuard, Interaction, Listener, ShortcutFn, SuggestFn, ViewFn};
use crate::slack::iz::{Command, IzCommands, ResponseUrl, Responder};
use crate::slack::socket::{Envelope, EnvelopeHandler};
use serde_json::Value;
use std::sync::{Arc, Mutex};

/// How many recent `event_id`s are remembered for spotting repeat deliveries (Slack retries within minutes).
pub const SEEN_EVENTS: usize = 5000;

/// The `event_id`s handled most recently, oldest first.
#[derive(Default)]
pub struct SeenEvents(Mutex<(std::collections::HashSet<String>, std::collections::VecDeque<String>)>);

impl SeenEvents {
    pub fn contains(&self, id: &str) -> bool {
        self.0.lock().unwrap().0.contains(id)
    }

    /// True the first time an id is seen; false for a repeat.
    pub fn first_time(&self, id: &str) -> bool {
        let mut g = self.0.lock().unwrap();
        let (set, order) = &mut *g;
        if !set.insert(id.to_string()) {
            return false;
        }
        order.push_back(id.to_string());
        while order.len() > SEEN_EVENTS {
            if let Some(old) = order.pop_front() {
                set.remove(&old);
            }
        }
        true
    }

    /// The remembered ids, oldest first (handed to the process that takes over, see `framework::overlap`).
    pub fn export(&self) -> Vec<String> {
        self.0.lock().unwrap().1.iter().cloned().collect()
    }

    /// Remembers `ids` (oldest first) as seen, so a repeat delivery of an event the previous process handled is
    /// skipped here too.
    pub fn import(&self, ids: &[String]) {
        for id in ids {
            self.first_time(id);
        }
    }
}

/// How handlers are run.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RunMode {
    /// One thread per handler call (production, like Bolt's listener pool and `on_event`).
    Threads,
    /// On the calling thread, in registration order (tests).
    Inline,
}

pub struct Dispatcher {
    pub(crate) app: Ctx,
    pub(crate) iz: Arc<IzCommands>,
    pub(crate) events: Vec<Listener<EventFn>>,
    pub(crate) observers: Vec<Listener<EventFn>>,
    pub(crate) owner_message_observers: Vec<Listener<(EventGuard, EventFn)>>,
    pub(crate) actions: Vec<(ActionMatch, String, super::ActionFn)>,
    pub(crate) views: Vec<Listener<ViewFn>>,
    pub(crate) view_closes: Vec<Listener<super::ActionFn>>,
    pub(crate) shortcuts: Vec<Listener<ShortcutFn>>,
    pub(crate) suggestions: Vec<Listener<SuggestFn>>,
    pub(crate) mode: RunMode,
    pub(crate) handle: Option<tokio::runtime::Handle>,
}

/// Runs `f`, logging a panic instead of propagating it (`[event-observer] module.name failed: ...`). A
/// [`PyException`](super::uncaught::PyException) is logged the way Python does: the observer line for an
/// observer, Bolt's listener-failure line and traceback for the others.
fn guarded(label: String, f: impl FnOnce()) {
    if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        use super::uncaught::{self, Where};
        let reported = match label.strip_prefix("[event-observer] ") {
            Some(module) => uncaught::report(&*e, Where::Observer(module)),
            None => uncaught::report(&*e, Where::Bolt),
        };
        if !reported {
            let msg = e.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| e.downcast_ref::<String>().cloned()).unwrap_or_default();
            eprintln!("{label} failed: {msg}");
        }
    }
}

impl Dispatcher {
    pub fn app(&self) -> &Ctx {
        &self.app
    }

    fn run(&self, label: String, f: impl FnOnce() + Send + 'static) {
        match self.mode {
            RunMode::Inline => guarded(label, f),
            RunMode::Threads => {
                // counted so a restart can let it finish first (see `handoff`)
                let busy = super::handoff::Busy::start();
                std::thread::spawn(move || {
                    let _busy = busy;
                    guarded(label, f)
                });
            }
        }
    }

    /// An `events_api` payload: `body` is the whole callback (`{"type": "event_callback", "event": {...}}`).
    /// Slack sends an event again when it thinks the first delivery wasn't acked (after a dropped connection,
    /// say); a repeat of an `event_id` already handled is skipped, so a handler never runs twice for one event.
    pub fn dispatch_event(&self, body: &Value) {
        let event = &body["event"];
        let ty = event["type"].as_str().unwrap_or("");
        let auth = body["authorizations"].as_array();
        let has_authorization = |is_bot: bool| auth.is_some_and(|a| a.iter().any(|x| {
            x["is_bot"].as_bool() == Some(is_bot)
                && x["user_id"].as_str().is_some_and(|id| !id.is_empty())
        }));
        let bot = has_authorization(true);
        let user = has_authorization(false);
        let id = body.get("event_id").and_then(Value::as_str).filter(|s| !s.is_empty());
        // Filter the exact owner, app, workspace and eligible /me before cloning a payload or
        // creating a worker. The owner lane does not consume the legacy event ID.
        if ty == "message" && user && id.is_some() {
            for o in &self.owner_message_observers {
                if !(o.f.0)(event, body) { continue; }
                let (f, app, ev, b) = (o.f.1.clone(), self.app.clone(), event.clone(), body.clone());
                self.run(format!("[owner-event] {}", o.module), move || f(&app, &ev, &b));
            }
        }
        // This privacy gate does not depend on /me being configured. An explicitly user-only
        // event never goes to ordinary observers; real message callbacks also fail closed if
        // their authorization metadata is missing or malformed.
        if !bot && (user || ty == "message") { return; }
        if id.is_some_and(|id| !self.app.globals.ext::<SeenEvents>().first_time(id)) { return; }
        let event = event.clone();
        // observers are middleware: they run for every matching bot event and never consume it
        for o in self.observers.iter().filter(|o| o.key == ty) {
            let (f, app, ev, b) = (o.f.clone(), self.app.clone(), event.clone(), body.clone());
            self.run(format!("[event-observer] {}", o.module), move || f(&app, &ev, &b));
        }
        // Bolt: only the first matching listener handles the event
        if let Some(l) = self.events.iter().find(|l| l.key == ty) {
            let (f, app, ev, b) = (l.f.clone(), self.app.clone(), event, body.clone());
            self.run(format!("[event] {}", l.module), move || f(&app, &ev, &b));
        }
    }

    pub fn dispatch_slash(&self, payload: &Value) {
        let Some(cmd) = Command::from_slash(payload) else { return };
        let iz = self.iz.clone();
        match (&self.handle, self.mode) {
            (Some(h), RunMode::Threads) => {
                let responder = ResponseUrl { url: cmd.response_url.clone(), handle: h.clone() };
                // a restart/shutdown must not block the socket loop
                self.run("[iz]".into(), move || iz.dispatch(&cmd, &responder));
            }
            _ => {
                let responder = WebhookResponder { app: self.app.clone(), url: cmd.response_url.clone() };
                self.run("[iz]".into(), move || iz.dispatch(&cmd, &responder));
            }
        }
    }

    /// `block_actions`, `shortcut`/`message_action`, `view_submission`, `view_closed` payloads.
    /// Returns the ack payload for `view_submission` (the handler runs here, before the ack).
    pub fn dispatch_interactive(&self, payload: &Value, ack_phase: bool) -> Option<Value> {
        let ty = payload.get("type").and_then(Value::as_str).unwrap_or("");
        match ty {
            "block_actions" if !ack_phase => {
                let actions = payload.get("actions").and_then(Value::as_array).cloned().unwrap_or_default();
                for action in actions {
                    let id = action.get("action_id").and_then(Value::as_str).unwrap_or("").to_string();
                    if let Some((_, module, f)) = self.actions.iter().find(|(m, _, _)| m.matches(&id)) {
                        let (f, app) = (f.clone(), self.app.clone());
                        let i = Interaction { payload: payload.clone(), action };
                        self.run(format!("[action {id}] {module}"), move || f(&app, &i));
                    }
                }
                None
            }
            "shortcut" | "message_action" if !ack_phase => {
                let cb = payload.get("callback_id").and_then(Value::as_str).unwrap_or("");
                if let Some(l) = self.shortcuts.iter().find(|l| l.key == cb) {
                    let (f, app) = (l.f.clone(), self.app.clone());
                    let i = Interaction { payload: payload.clone(), action: Value::Null };
                    self.run(format!("[shortcut {cb}] {}", l.module), move || f(&app, &i));
                }
                None
            }
            "block_suggestion" if ack_phase => {
                let id = payload.get("action_id").and_then(Value::as_str).unwrap_or("");
                let l = self.suggestions.iter().find(|l| l.key == id)?;
                let i = Interaction { payload: payload.clone(), action: Value::Null };
                let out = Mutex::new(None);
                let (f, app) = (l.f.clone(), self.app.clone());
                guarded(format!("[options {id}] {}", l.module), || *out.lock().unwrap() = f(&app, &i));
                out.into_inner().unwrap()
            }
            "view_closed" if !ack_phase => {
                let cb = payload.pointer("/view/callback_id").and_then(Value::as_str).unwrap_or("");
                if let Some(l) = self.view_closes.iter().find(|l| l.key == cb) {
                    let (f, app) = (l.f.clone(), self.app.clone());
                    let i = Interaction { payload: payload.clone(), action: Value::Null };
                    self.run(format!("[view closed {cb}] {}", l.module), move || f(&app, &i));
                }
                None
            }
            "view_submission" if ack_phase => {
                let cb = payload.pointer("/view/callback_id").and_then(Value::as_str).unwrap_or("");
                let l = self.views.iter().find(|l| l.key == cb)?;
                let i = Interaction { payload: payload.clone(), action: Value::Null };
                let out = Mutex::new(None);
                let (f, app) = (l.f.clone(), self.app.clone());
                guarded(format!("[view {cb}] {}", l.module), || *out.lock().unwrap() = f(&app, &i));
                out.into_inner().unwrap()
            }
            _ => None,
        }
    }
}

/// `respond(...)` through the app's [`super::Webhook`] (inline mode and tests).
pub struct WebhookResponder {
    pub app: Ctx,
    pub url: String,
}

impl Responder for WebhookResponder {
    fn text(&self, text: &str) {
        self.app.webhook.post(&self.url, &crate::slack::iz::respond_body_text(text));
    }
    fn blocks(&self, blocks: Vec<Value>) {
        self.app.webhook.post(&self.url, &crate::slack::iz::respond_body_blocks(blocks));
    }
}

impl EnvelopeHandler for Dispatcher {
    fn ack_payload(&self, env: &Envelope) -> Option<Value> {
        match env {
            Envelope::Interactive { payload, .. } => self.dispatch_interactive(payload, true),
            _ => None,
        }
    }

    fn on_envelope(&self, env: &Envelope) {
        match env {
            Envelope::EventsApi { payload, .. } => self.dispatch_event(payload),
            Envelope::SlashCommand { payload, .. } => self.dispatch_slash(payload),
            Envelope::Interactive { payload, .. } => {
                self.dispatch_interactive(payload, false);
            }
            _ => {}
        }
    }
}

impl std::fmt::Debug for App {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "App")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seen_events_spots_repeats_and_forgets_the_oldest() {
        let seen = SeenEvents::default();
        assert!(seen.first_time("Ev1"));
        assert!(!seen.first_time("Ev1"));
        for i in 0..SEEN_EVENTS {
            assert!(seen.first_time(&format!("X{i}")));
        }
        // Ev1 has been pushed out by then
        assert!(seen.first_time("Ev1"));
    }

    #[test]
    fn seen_events_carry_over_to_the_next_process() {
        let old = SeenEvents::default();
        assert!(old.first_time("Ev1"));
        assert!(old.first_time("Ev2"));
        let new = SeenEvents::default();
        new.import(&old.export());
        assert_eq!(new.export(), ["Ev1", "Ev2"]);
        assert!(!new.first_time("Ev2"));
        assert!(new.first_time("Ev3"));
    }
}

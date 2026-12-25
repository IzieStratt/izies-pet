//! Socket Mode: envelope parsing, acks and the reconnect loop (`main_loop.main`, `_log_socket_mode_disconnect`).
//!
//! The wire is behind [`Transport`]/[`Connection`] so the loop is tested without a network; the websocket
//! implementation (tokio-tungstenite) lives in `ws.rs`. WebSocket fragment reassembly
//! (`_defrag_receive_messages`) is done by the websocket library, so only the payload-level logic lives here.
use super::iz::{Command, IzCommands, ResponseUrl};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

/// `time.sleep(10)` after an error in the Python loop.
pub const RETRY_DELAY: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq)]
pub enum Envelope {
    Hello,
    Disconnect { reason: String },
    EventsApi { id: String, payload: Value },
    SlashCommand { id: String, payload: Value },
    Interactive { id: String, payload: Value },
    Other,
}

impl Envelope {
    pub fn parse(text: &str) -> Result<Envelope, String> {
        let v: Value = serde_json::from_str(text).map_err(|e| format!("bad envelope: {e}"))?;
        let ty = v.get("type").and_then(Value::as_str).unwrap_or("");
        let id = v.get("envelope_id").and_then(Value::as_str).unwrap_or("").to_string();
        let payload = v.get("payload").cloned().unwrap_or(Value::Null);
        Ok(match ty {
            "hello" => Envelope::Hello,
            "disconnect" => Envelope::Disconnect { reason: v.get("reason").and_then(Value::as_str).unwrap_or("").to_string() },
            "events_api" => Envelope::EventsApi { id, payload },
            "slash_commands" => Envelope::SlashCommand { id, payload },
            "interactive" => Envelope::Interactive { id, payload },
            _ => Envelope::Other,
        })
    }

    /// The text to send back right away (`{"envelope_id": ...}`), for the kinds Slack wants acknowledged.
    pub fn ack(&self) -> Option<String> {
        match self {
            Envelope::EventsApi { id, .. } | Envelope::SlashCommand { id, .. } | Envelope::Interactive { id, .. } => Some(ack_message(id, None)),
            _ => None,
        }
    }
}

pub fn ack_message(envelope_id: &str, payload: Option<Value>) -> String {
    match payload {
        Some(p) => json!({"envelope_id": envelope_id, "payload": p}).to_string(),
        None => json!({"envelope_id": envelope_id}).to_string(),
    }
}

/// `_log_socket_mode_disconnect`: the line printed for Slack's `disconnect` message, or None for anything else.
pub fn disconnect_log_line(message: &str) -> Option<String> {
    let v: Value = serde_json::from_str(message).ok()?;
    (v.get("type").and_then(Value::as_str) == Some("disconnect")).then(|| format!("[socket-mode] Slack disconnect: {}", python_dict_repr(&v)))
}

/// `print(f"{payload}")` of a decoded JSON object, i.e. the Python dict repr.
fn python_dict_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => {
            if s.contains('\'') && !s.contains('"') {
                format!("\"{s}\"")
            } else {
                format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
            }
        }
        Value::Array(a) => format!("[{}]", a.iter().map(python_dict_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(o) => format!("{{{}}}", o.iter().map(|(k, v)| format!("{}: {}", python_dict_repr(&Value::String(k.clone())), python_dict_repr(v))).collect::<Vec<_>>().join(", ")),
    }
}

/// `apps.connections.open` response -> the wss URL.
pub fn parse_open_response(v: &Value) -> Result<String, String> {
    if v.get("ok").and_then(Value::as_bool) == Some(true) {
        v.get("url").and_then(Value::as_str).map(str::to_owned).ok_or_else(|| "apps.connections.open: no url".into())
    } else {
        Err(format!("apps.connections.open: {}", v.get("error").and_then(Value::as_str).unwrap_or("unknown_error")))
    }
}

/// POSTs `apps.connections.open` with the app-level token (`SLACK_APP_TOKEN`). `base` is `https://slack.com/api`.
pub async fn open_connection_url(client: &reqwest::Client, base: &str, app_token: &str) -> Result<String, String> {
    let resp = client
        .post(format!("{base}/apps.connections.open"))
        // Bearer header only: Slack answers `invalid_auth` when the same xapp token also arrives as a form field.
        .bearer_auth(app_token)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let v: Value = resp.json().await.map_err(|e| e.to_string())?;
    parse_open_response(&v)
}

#[allow(async_fn_in_trait)]
pub trait Connection {
    /// Next text frame: None when the peer closed, Err on a socket error.
    async fn recv(&mut self) -> Option<Result<String, String>>;
    async fn send(&mut self, text: String) -> Result<(), String>;
}

#[allow(async_fn_in_trait)]
pub trait Transport {
    type Conn: Connection;
    async fn connect(&self) -> Result<Self::Conn, String>;
}

pub trait EnvelopeHandler: Send + Sync {
    fn on_envelope(&self, env: &Envelope);
    /// A payload to put in the envelope ack (`ack({...})` of a `view_submission`); the handler runs before the
    /// ack in that case. The default is a plain ack.
    fn ack_payload(&self, _env: &Envelope) -> Option<Value> {
        None
    }
    /// Whether to ack an envelope now, `held_for` after it arrived. [`HeldAck::Wait`] keeps it unacked and asks
    /// again shortly; [`HeldAck::Drop`] never acks or handles it (Slack sends an unacked event again). Only a
    /// process taking over from another one holds envelopes (`framework::overlap`); the default acks at once.
    fn held_ack(&self, env: &Envelope, _held_for: Duration) -> HeldAck {
        HeldAck::Send(self.ack_payload(env))
    }
}

/// What [`EnvelopeHandler::held_ack`] decided.
#[derive(Clone, Debug, PartialEq)]
pub enum HeldAck {
    Wait,
    /// Ack now, with this payload, then hand the envelope to [`EnvelopeHandler::on_envelope`].
    Send(Option<Value>),
    Drop,
}

/// How often held envelopes are looked at again.
const HELD_POLL: Duration = Duration::from_millis(50);

/// The ack text for `env`, with the handler's payload when it gave one.
fn ack_text(env: &Envelope, payload: Option<Value>) -> Option<String> {
    match (payload, env) {
        (Some(p), Envelope::EventsApi { id, .. } | Envelope::SlashCommand { id, .. } | Envelope::Interactive { id, .. }) => Some(ack_message(id, Some(p))),
        _ => env.ack(),
    }
}

/// Acks and hands on every held envelope the handler is ready for, in the order they arrived.
async fn release<C: Connection, H: EnvelopeHandler>(conn: &mut C, handler: &H, held: &mut std::collections::VecDeque<(Envelope, tokio::time::Instant)>) -> Result<(), String> {
    let mut keep = std::collections::VecDeque::new();
    while let Some((env, at)) = held.pop_front() {
        match handler.held_ack(&env, at.elapsed()) {
            HeldAck::Wait => keep.push_back((env, at)),
            HeldAck::Drop => println!("[socket-mode] Left a {} unacked so Slack sends it again", kind(&env)),
            HeldAck::Send(p) => {
                if let Some(ack) = ack_text(&env, p) {
                    if let Err(e) = conn.send(ack).await {
                        held.push_front((env, at));
                        held.extend(keep);
                        return Err(e);
                    }
                }
                handler.on_envelope(&env);
            }
        }
    }
    *held = keep;
    Ok(())
}

fn kind(env: &Envelope) -> &'static str {
    match env {
        Envelope::EventsApi { .. } => "event",
        Envelope::SlashCommand { .. } => "slash command",
        Envelope::Interactive { .. } => "interaction",
        _ => "message",
    }
}

/// One connection: ack every envelope that needs it, then hand it to the handler. Returns when the peer
/// closes or Slack asks us to reconnect (`disconnect`, except the `warning` heads-up).
pub async fn session<C: Connection, H: EnvelopeHandler>(conn: C, handler: &H) -> Result<(), String> {
    let mut served = false;
    serve(conn, handler, &mut served).await
}

/// [`session`], also noting in `served` whether the connection got as far as a frame from Slack (the `hello`),
/// so [`run`] can tell a dropped live connection from one that never came up.
async fn serve<C: Connection, H: EnvelopeHandler>(mut conn: C, handler: &H, served: &mut bool) -> Result<(), String> {
    // envelopes the handler wants left unacked for now (only while a new process is taking over)
    let mut held = std::collections::VecDeque::new();
    loop {
        let frame = if held.is_empty() {
            conn.recv().await
        } else {
            tokio::select! {
                f = conn.recv() => f,
                _ = tokio::time::sleep(HELD_POLL) => {
                    release(&mut conn, handler, &mut held).await?;
                    continue;
                }
            }
        };
        let Some(frame) = frame else { break };
        let text = frame?;
        *served = true;
        if let Some(line) = disconnect_log_line(&text) {
            println!("{line}");
        }
        let env = match Envelope::parse(&text) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("[socket-mode] {e}");
                continue;
            }
        };
        match &env {
            Envelope::Hello => {
                crate::framework::handoff::mark_connected();
                continue;
            }
            Envelope::Other => continue,
            Envelope::Disconnect { reason } if reason == "warning" => continue,
            Envelope::Disconnect { .. } => break,
            _ => {}
        }
        held.push_back((env, tokio::time::Instant::now()));
        release(&mut conn, handler, &mut held).await?;
    }
    if !held.is_empty() {
        println!("[socket-mode] Connection closed with {} envelope(s) left unacked, so Slack sends them again", held.len());
    }
    Ok(())
}

/// How many failed attempts in a row (a connect that fails, or a connection that drops before Slack says hello)
/// it takes before a socket error is printed as one: Slack resets Socket Mode connections now and then, and the
/// next attempt nearly always works, so a single drop is only logged as a warning, which the health monitor skips.
pub const FAILURES_BEFORE_ERROR: u32 = 3;

/// What [`run`] prints for a failed attempt, given how many attempts in a row have now failed.
pub fn failure_log(e: &str, failures_in_a_row: u32, retry: Duration) -> Vec<String> {
    if failures_in_a_row >= FAILURES_BEFORE_ERROR {
        vec![format!("Socket Mode error: {e} ({failures_in_a_row} failed attempts in a row)"), format!("Retrying in {} seconds...", retry.as_secs())]
    } else {
        vec![format!("Socket Mode connection lost ({e}), reconnecting in {} seconds", retry.as_secs())]
    }
}

/// The outer loop of `main()`: connect, serve until the connection ends, repeat. A failure to connect or a
/// socket error waits `retry` and tries again; it is logged as a warning until [`FAILURES_BEFORE_ERROR`]
/// attempts in a row have failed, and as an error from then on. A connection that got its `hello` resets the
/// count. `max_sessions` stops after that many connections (tests; the bot passes None and never returns).
pub async fn run<T: Transport, H: EnvelopeHandler>(transport: &T, handler: &H, retry: Duration, max_sessions: Option<usize>) {
    let mut done = 0usize;
    let mut failures = 0u32;
    loop {
        let mut served = false;
        let result = match transport.connect().await {
            Ok(conn) => serve(conn, handler, &mut served).await,
            Err(e) => Err(e),
        };
        if served {
            failures = 0;
        }
        if let Err(e) = result {
            failures += 1;
            let lines = failure_log(&e, failures, retry);
            if failures >= FAILURES_BEFORE_ERROR {
                lines.iter().for_each(|l| println!("{l}"));
            } else {
                lines.iter().for_each(|l| log::warn!(target: "socket-mode", "{l}"));
            }
            tokio::time::sleep(retry).await;
        }
        done += 1;
        if max_sessions.is_some_and(|m| done >= m) {
            return;
        }
    }
}

/// Routes `/iz` slash commands to the registry and ignores everything else for now (events and actions are not
/// ported yet; they are acked by [`session`] so Slack does not retry them).
pub struct IzSlashHandler {
    pub iz: Arc<IzCommands>,
    pub handle: tokio::runtime::Handle,
}

impl EnvelopeHandler for IzSlashHandler {
    fn on_envelope(&self, env: &Envelope) {
        if let Envelope::SlashCommand { payload, .. } = env {
            if let Some(cmd) = Command::from_slash(payload) {
                let responder = ResponseUrl { url: cmd.response_url.clone(), handle: self.handle.clone() };
                let iz = self.iz.clone();
                // Bolt runs listeners on a worker thread; a restart/shutdown must not block the socket loop.
                std::thread::spawn(move || iz.dispatch(&cmd, &responder));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    struct FakeConn {
        incoming: VecDeque<Option<Result<String, String>>>,
        sent: Arc<Mutex<Vec<String>>>,
    }
    impl Connection for FakeConn {
        async fn recv(&mut self) -> Option<Result<String, String>> {
            self.incoming.pop_front().flatten()
        }
        async fn send(&mut self, text: String) -> Result<(), String> {
            self.sent.lock().unwrap().push(text);
            Ok(())
        }
    }

    #[derive(Default)]
    struct Seen(Mutex<Vec<Envelope>>);
    impl EnvelopeHandler for Seen {
        fn on_envelope(&self, e: &Envelope) {
            self.0.lock().unwrap().push(e.clone());
        }
    }

    struct Scripted {
        plans: Mutex<VecDeque<Result<Vec<&'static str>, String>>>,
        sent: Arc<Mutex<Vec<String>>>,
        connects: Mutex<usize>,
    }
    impl Transport for Scripted {
        type Conn = FakeConn;
        async fn connect(&self) -> Result<FakeConn, String> {
            *self.connects.lock().unwrap() += 1;
            match self.plans.lock().unwrap().pop_front().unwrap_or(Err("no more".into())) {
                Ok(frames) => Ok(FakeConn { incoming: frames.into_iter().map(|f| Some(Ok(f.to_string()))).collect(), sent: self.sent.clone() }),
                Err(e) => Err(e),
            }
        }
    }

    const HELLO: &str = r#"{"type":"hello","num_connections":1}"#;
    const EVENT: &str = r#"{"type":"events_api","envelope_id":"e1","payload":{"event":{"type":"message"}}}"#;
    const SLASH: &str = r#"{"type":"slash_commands","envelope_id":"s1","payload":{"command":"/iz","user_id":"U1","channel_id":"C1","text":"help","response_url":"http://x"}}"#;

    #[test]
    fn parses_and_acks_envelopes() {
        assert_eq!(Envelope::parse(HELLO).unwrap(), Envelope::Hello);
        let e = Envelope::parse(EVENT).unwrap();
        assert_eq!(e.ack().unwrap(), r#"{"envelope_id":"e1"}"#);
        assert!(Envelope::Hello.ack().is_none());
        assert!(Envelope::parse("not json").is_err());
        assert_eq!(ack_message("x", Some(json!({"a": 1}))), r#"{"envelope_id":"x","payload":{"a":1}}"#);
    }

    #[test]
    fn disconnect_line_matches_python_print() {
        let line = disconnect_log_line(r#"{"type":"disconnect","reason":"refresh_requested","debug_info":{"host":"applink-1"}}"#).unwrap();
        assert_eq!(line, "[socket-mode] Slack disconnect: {'type': 'disconnect', 'reason': 'refresh_requested', 'debug_info': {'host': 'applink-1'}}");
        assert!(disconnect_log_line(HELLO).is_none());
        assert!(disconnect_log_line("junk").is_none());
    }

    #[test]
    fn open_response_parsing() {
        assert_eq!(parse_open_response(&json!({"ok": true, "url": "wss://x"})).unwrap(), "wss://x");
        assert_eq!(parse_open_response(&json!({"ok": false, "error": "invalid_auth"})).unwrap_err(), "apps.connections.open: invalid_auth");
    }

    #[tokio::test]
    async fn session_acks_before_handling_and_reconnects_on_disconnect() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let t = Scripted {
            plans: Mutex::new(VecDeque::from([
                Ok(vec![HELLO, EVENT, r#"{"type":"disconnect","reason":"warning"}"#, SLASH, r#"{"type":"disconnect","reason":"refresh_requested"}"#, EVENT]),
                Ok(vec![HELLO, EVENT]),
            ])),
            sent: sent.clone(),
            connects: Mutex::new(0),
        };
        let seen = Seen::default();
        run(&t, &seen, Duration::from_millis(1), Some(2)).await;
        assert_eq!(*t.connects.lock().unwrap(), 2);
        // first session stops at refresh_requested (the trailing EVENT is never read), second handles one event
        assert_eq!(sent.lock().unwrap().as_slice(), [r#"{"envelope_id":"e1"}"#, r#"{"envelope_id":"s1"}"#, r#"{"envelope_id":"e1"}"#]);
        assert_eq!(seen.0.lock().unwrap().len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn connect_failure_waits_ten_seconds_then_retries() {
        let t = Scripted { plans: Mutex::new(VecDeque::from([Err("boom".into()), Ok(vec![HELLO])])), sent: Arc::default(), connects: Mutex::new(0) };
        let seen = Seen::default();
        let start = tokio::time::Instant::now();
        run(&t, &seen, RETRY_DELAY, Some(2)).await;
        assert_eq!(*t.connects.lock().unwrap(), 2);
        assert!(start.elapsed() >= Duration::from_secs(10));
    }

    #[test]
    fn a_dropped_connection_is_a_warning_until_it_keeps_failing() {
        use crate::features::groundskeeper::health_monitor::errors::print_error_matches;
        let e = "IO error: Connection reset by peer (os error 104)";
        for n in 1..FAILURES_BEFORE_ERROR {
            let lines = failure_log(e, n, RETRY_DELAY);
            assert_eq!(lines, [format!("Socket Mode connection lost ({e}), reconnecting in 10 seconds")]);
            // logged through log::warn!, whose "WARNING [" line the health monitor skips
            assert_eq!(crate::logging::format_line("t", log::Level::Warn, "socket-mode", &lines[0]), format!("t WARNING [socket-mode] {}", lines[0]));
        }
        let lines = failure_log(e, FAILURES_BEFORE_ERROR, RETRY_DELAY);
        assert_eq!(lines[0], format!("Socket Mode error: {e} (3 failed attempts in a row)"));
        assert!(print_error_matches(&lines[0]));
    }

    struct Failing {
        /// per attempt: Ok(frames before the socket error) or Err (connect fails)
        plans: Mutex<VecDeque<Result<Vec<&'static str>, String>>>,
        connects: Mutex<usize>,
    }
    impl Transport for Failing {
        type Conn = FakeConn;
        async fn connect(&self) -> Result<FakeConn, String> {
            *self.connects.lock().unwrap() += 1;
            match self.plans.lock().unwrap().pop_front().unwrap_or(Err("no more".into())) {
                Ok(frames) => {
                    let mut incoming: VecDeque<_> = frames.into_iter().map(|f| Some(Ok(f.to_string()))).collect();
                    incoming.push_back(Some(Err("reset".into())));
                    Ok(FakeConn { incoming, sent: Arc::default() })
                }
                Err(e) => Err(e),
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reconnects_after_a_reset_and_keeps_serving() {
        // a live connection drops, the next connect fails, the third serves an event: all handled, no hang
        let t = Failing { plans: Mutex::new(VecDeque::from([Ok(vec![HELLO, EVENT]), Err("down".into()), Ok(vec![HELLO, EVENT])])), connects: Mutex::new(0) };
        let seen = Seen::default();
        run(&t, &seen, RETRY_DELAY, Some(3)).await;
        assert_eq!(*t.connects.lock().unwrap(), 3);
        assert_eq!(seen.0.lock().unwrap().len(), 2);
    }

    /// Frames, then nothing more until the test ends it (a live connection with no traffic).
    struct QuietConn {
        incoming: VecDeque<String>,
        sent: Arc<Mutex<Vec<String>>>,
    }
    impl Connection for QuietConn {
        async fn recv(&mut self) -> Option<Result<String, String>> {
            match self.incoming.pop_front() {
                Some(f) => Some(Ok(f)),
                None => std::future::pending().await,
            }
        }
        async fn send(&mut self, text: String) -> Result<(), String> {
            self.sent.lock().unwrap().push(text);
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn held_envelopes_are_acked_only_once_the_handler_is_ready() {
        use crate::framework::overlap::{Gate, HOLD_LIMIT};
        let sent = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(Gate::new());
        let seen = Arc::new(Seen::default());
        let conn = QuietConn { incoming: VecDeque::from([HELLO.to_string(), EVENT.to_string(), SLASH.to_string()]), sent: sent.clone() };
        let g = gate.clone();
        let (s2, seen2) = (sent.clone(), seen.clone());
        let steps = async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            // held, not acked, before the go-ahead
            assert!(s2.lock().unwrap().is_empty());
            g.commit();
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(s2.lock().unwrap().as_slice(), [r#"{"envelope_id":"e1"}"#, r#"{"envelope_id":"s1"}"#]);
            // acked but only buffered until the app is there
            assert!(seen2.0.lock().unwrap().is_empty());
            assert_eq!(g.go_live(seen2.clone()), 2);
            assert_eq!(seen2.0.lock().unwrap().len(), 2);
        };
        tokio::select! {
            _ = session(conn, &*gate) => panic!("the connection ended"),
            _ = steps => {}
        }
        // a second connection: never committed, so it is left unacked once it's too old to ack
        let sent = Arc::new(Mutex::new(Vec::new()));
        let gate = Gate::new();
        let conn = QuietConn { incoming: VecDeque::from([HELLO.to_string(), EVENT.to_string()]), sent: sent.clone() };
        let steps = async {
            tokio::time::sleep(HOLD_LIMIT + Duration::from_millis(500)).await;
            // too late: the event was left for Slack to send again, so the go-ahead acks nothing
            gate.commit();
            tokio::time::sleep(Duration::from_millis(300)).await;
        };
        tokio::select! {
            _ = session(conn, &gate) => panic!("the connection ended"),
            _ = steps => {}
        }
        assert!(sent.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn iz_slash_handler_dispatches_help() {
        let mut iz = IzCommands::new("UA", "no");
        iz.register("random", "pick", false, None, Arc::new(|_c, _a, r: &dyn crate::slack::iz::Responder| r.text("ok")));
        // the handler posts to response_url over HTTP; here we only check that a non-/iz command is ignored
        let h = IzSlashHandler { iz: Arc::new(iz), handle: tokio::runtime::Handle::current() };
        h.on_envelope(&Envelope::SlashCommand { id: "1".into(), payload: json!({"command": "/other", "text": "random"}) });
    }
}

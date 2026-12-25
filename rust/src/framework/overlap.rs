//! Gapless restarts: start the new binary next to the running one, let it connect to Slack, hand systemd over to
//! it, and only then stop the old one.
//!
//! The in-place restart ([`super::handoff`]) closes the Slack connection before the new binary connects, so for a
//! second or two nothing is connected. Here the old process (the bot that was asked to restart) starts the new
//! binary as its child, with one end of a socket pair on fd 3, and keeps serving while the child connects:
//!
//! 1. The child validates its config, connects to Slack and writes `connected`. Until it is told `commit` it acks
//!    nothing: Slack sends an event it leaves unacked again, to either connection, so if the handover is called off
//!    no event was taken from the old process. Slash commands and interactions aren't sent again: the child holds
//!    them up to [`HOLD_LIMIT`] for `commit`, and one it was holding when the handover is called off is lost (the
//!    user sees Slack's error and tries again).
//! 2. The old process sends systemd `MAINPID=<child>` (this needs `NotifyAccess=all` in the unit) and checks with
//!    `systemctl show` that systemd now tracks the child. If it can't confirm that, or the child stops before it
//!    is told `commit`, it takes the main pid back, stops the child and carries on as before (the bot keeps
//!    running the old binary and says so). Taking the main pid back works even when the child has already died,
//!    which is why `all` and not `main`: with `main` only the (dead) child could move it.
//! 3. It writes `commit`, closes its own Slack connection, lets running work finish, writes the event ids it has
//!    seen (so a repeat delivery isn't handled twice) and exits. The child acks from `commit` on but only buffers
//!    what arrives.
//! 4. Once the old process is gone (the socket pair reads end of file, which only happens when the whole process
//!    has exited, so none of its threads can still write a state file), the child loads config and state,
//!    starts its loops and handles what it buffered, in order.
//! 5. The child makes systemd look at it again ([`settle_main_pid`]), so a later `systemctl restart` sends SIGTERM
//!    and waits instead of killing it at once.
//!
//! Without `NotifyAccess=all` (with no NotifyAccess systemd doesn't give the bot a notify socket; with `main` the
//! main pid can't be taken back from a child that died), outside systemd, or with
//! `settings.gapless_update: false`, restarts stay in place as before.
use crate::slack::socket::{EnvelopeHandler, Envelope, HeldAck};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Set on the new process: the fd of its end of the socket pair.
pub const HANDOVER_FD_VAR: &str = "IZIES_PET_HANDOVER_FD";
const CHILD_FD: i32 = 3;

/// How long the old process waits for the new one to connect to Slack.
pub const CONNECT_LIMIT: Duration = Duration::from_secs(30);
/// How long the new process waits for `commit` after it started: past the old process's worst case (connect 30 s,
/// then the systemd handover and taking it back, about 40 s more), so the new one never gives up while the old one
/// may still tell it to go ahead.
pub const COMMIT_LIMIT: Duration = Duration::from_secs(90);
/// How long the new process waits for the old one to exit after `commit` before it ends it (well past the old
/// process's own drain limit).
pub const OLD_EXIT_LIMIT: Duration = Duration::from_secs(60);
/// The longest an envelope is held unacked. Slack shows the user an error for a slash command or a form that isn't
/// acked within 3 s, so anything older is left unacked (Slack sends an unacked event again) rather than acked late.
pub const HOLD_LIMIT: Duration = Duration::from_millis(2500);
/// How long systemd gets to read a notification.
#[cfg(target_os = "linux")]
const NOTIFY_LIMIT: Duration = Duration::from_secs(5);

// --- systemd ---------------------------------------------------------------------------------------------------

/// The systemd unit running this process, once it is known that a handover can work.
#[derive(Clone, Debug)]
pub struct Unit(pub String);

/// The unit to hand over in, or why a gapless restart isn't possible here.
pub fn check_unit() -> Result<Unit, String> {
    if std::env::var_os("NOTIFY_SOCKET").is_none() {
        return Err("this process wasn't started with `NotifyAccess=all` in the service file (add it, then restart the unit once), so systemd can't be told about the new process".into());
    }
    let name = format!("{}.service", crate::host::service_name());
    let props = systemctl_show(&name, &["NotifyAccess", "MainPID"])?;
    let access = props.iter().find(|(k, _)| k == "NotifyAccess").map(|(_, v)| v.as_str()).unwrap_or("");
    // `main` isn't enough: if the child dies after becoming the main process, only `all` lets this one take it back
    if access != "all" {
        return Err(format!("{name} has NotifyAccess={access}, not all"));
    }
    let main = props.iter().find(|(k, _)| k == "MainPID").and_then(|(_, v)| v.parse::<u32>().ok());
    if main != Some(std::process::id()) {
        return Err(format!("systemd's main process for {name} is {main:?}, not this one"));
    }
    Ok(Unit(name))
}

/// `systemctl show <unit> -p a -p b`: the `key=value` pairs.
fn systemctl_show(unit: &str, props: &[&str]) -> Result<Vec<(String, String)>, String> {
    let mut cmd = std::process::Command::new("systemctl");
    cmd.arg("show").arg(unit);
    for p in props {
        cmd.arg("-p").arg(p);
    }
    let out = run_with_timeout(cmd, Duration::from_secs(10)).map_err(|e| format!("systemctl show: {e}"))?;
    if !out.status.success() {
        return Err(format!("systemctl show: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect())
}

fn run_with_timeout(mut cmd: std::process::Command, limit: Duration) -> std::io::Result<std::process::Output> {
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn()?;
    let until = std::time::Instant::now() + limit;
    loop {
        if child.try_wait()?.is_some() {
            return child.wait_with_output();
        }
        if std::time::Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The pid systemd tracks as the unit's main process.
pub fn main_pid(unit: &Unit) -> Result<u32, String> {
    let props = systemctl_show(&unit.0, &["MainPID"])?;
    props.iter().find(|(k, _)| k == "MainPID").and_then(|(_, v)| v.parse().ok()).ok_or_else(|| "systemctl show: no MainPID".into())
}

/// Makes `pid` the unit's main process and checks with systemctl that systemd took it.
/// Make this process systemd's main process again (after a handover that didn't go through) and check it took.
pub fn take_back(unit: &Unit) -> Result<(), String> {
    let me = std::process::id();
    notify(&format!("MAINPID={me}")).map_err(|e| format!("notifying systemd: {e}"))?;
    match main_pid(unit)? {
        p if p == me => Ok(()),
        p => Err(format!("systemd still has pid {p} as the main process")),
    }
}

pub fn hand_over(unit: &Unit, pid: u32) -> Result<(), String> {
    notify(&format!("MAINPID={pid}")).map_err(|e| format!("notifying systemd: {e}"))?;
    match main_pid(unit)? {
        p if p == pid => Ok(()),
        p => Err(format!("systemd still has pid {p} as the main process")),
    }
}

/// The new process, once the old one is gone: makes systemd treat it as its own child, so stopping the unit drains.
///
/// systemd checks whether the main process is its child only when `MAINPID=` changes it. During a handover the new
/// process is still the old one's child, so systemd marks it "not our child" and keeps that mark after the old
/// process has exited and pid 1 has become the parent. On a stop it doesn't wait for such a process: unless the unit
/// has another process, SIGKILL follows SIGTERM within a millisecond (systemd 257, `unit_kill_context_one` and
/// `service_enter_signal`). Naming the same pid again is ignored, so this names a helper process and then this one.
///
/// Ok(false): this process isn't the unit's main one, so there was nothing to do. Blocks; run it on its own thread.
#[cfg(unix)]
pub fn settle_main_pid(old_pid: u32) -> Result<bool, String> {
    let unit = Unit(format!("{}.service", crate::host::service_name()));
    settle(old_pid, std::os::unix::process::parent_id, || main_pid(&unit), notify)
}

#[cfg(not(unix))]
pub fn settle_main_pid(_old_pid: u32) -> Result<bool, String> {
    Err("unix only".into())
}

/// How long the old process may take to disappear after its end of the link closed.
const ADOPT_LIMIT: Duration = Duration::from_secs(10);

fn settle(
    old_pid: u32,
    parent: impl Fn() -> u32,
    main: impl Fn() -> Result<u32, String>,
    notify: impl Fn(&str) -> std::io::Result<()>,
) -> Result<bool, String> {
    let me = std::process::id();
    // an exiting process closes its files before its children get their new parent
    let until = std::time::Instant::now() + ADOPT_LIMIT;
    while parent() == old_pid {
        if std::time::Instant::now() >= until {
            return Err(format!("the old process (pid {old_pid}) is still the parent"));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    if main()? != me {
        return Ok(false);
    }
    let null = std::process::Stdio::null;
    let mut helper = std::process::Command::new("sleep")
        .arg("60")
        .stdin(null())
        .stdout(null())
        .stderr(null())
        .spawn()
        .map_err(|e| format!("starting the helper process: {e}"))?;
    // even if this one reports an error systemd may have taken it, so this process is always named again
    let named = notify(&format!("MAINPID={}", helper.id()));
    let mut back = Err(String::new());
    for _ in 0..3 {
        back = notify(&format!("MAINPID={me}")).map_err(|e| format!("notifying systemd: {e}")).and_then(|_| match main()? {
            p if p == me => Ok(()),
            p => Err(format!("systemd has pid {p} as the main process")),
        });
        if back.is_ok() {
            break;
        }
    }
    // the helper is only ended here, when systemd no longer has it as the main process (or can't be told)
    let _ = helper.kill();
    let _ = helper.wait();
    back?;
    named.map_err(|e| format!("notifying systemd: {e}"))?;
    Ok(true)
}

/// Sends systemd `msg` on `$NOTIFY_SOCKET`, then waits until systemd has read it (`sd_notify_barrier`), so a
/// `systemctl show` afterwards sees its effect.
#[cfg(target_os = "linux")]
pub fn notify(msg: &str) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixDatagram;
    let path = std::env::var_os("NOTIFY_SOCKET").ok_or_else(|| std::io::Error::other("NOTIFY_SOCKET is not set"))?;
    let path = path.to_string_lossy().into_owned();
    let sock = UnixDatagram::unbound()?;
    if let Some(name) = path.strip_prefix('@') {
        use std::os::linux::net::SocketAddrExt;
        sock.connect_addr(&std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())?)?;
    } else {
        sock.connect(&path)?;
    }
    sock.send(msg.as_bytes())?;
    // the barrier: systemd closes the fd sent with BARRIER=1 once it has handled everything before it
    let mut fds = [0i32; 2];
    // SAFETY: pipe creation into a local array; both ends are closed below on every path.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let (read_end, write_end) = (fds[0], fds[1]);
    let sent = send_with_fd(sock.as_raw_fd(), b"BARRIER=1", write_end);
    // SAFETY: our copy of the write end; systemd holds its own until it has read the message
    unsafe { libc::close(write_end) };
    let result = sent.and_then(|_| {
        let deadline = std::time::Instant::now() + NOTIFY_LIMIT;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let mut p = libc::pollfd { fd: read_end, events: 0, revents: 0 };
            // SAFETY: poll on one local pollfd
            let n = unsafe { libc::poll(&mut p, 1, left.as_millis() as i32) };
            match n {
                1 => return Ok(()),
                0 => return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "systemd didn't confirm the notification")),
                _ => {
                    let e = std::io::Error::last_os_error();
                    // a signal (the bot gets SIGCHLD, SIGTERM...) cuts the wait short: wait out the rest
                    if e.kind() != std::io::ErrorKind::Interrupted {
                        return Err(e);
                    }
                }
            }
        }
    });
    // SAFETY: closing our read end
    unsafe { libc::close(read_end) };
    result
}

#[cfg(not(target_os = "linux"))]
pub fn notify(_msg: &str) -> std::io::Result<()> {
    Err(std::io::Error::other("systemd notifications are Linux only"))
}

/// `sendmsg` of `data` with `fd` attached (SCM_RIGHTS) on a connected socket.
#[cfg(target_os = "linux")]
fn send_with_fd(sock: i32, data: &[u8], fd: i32) -> std::io::Result<()> {
    let mut iov = libc::iovec { iov_base: data.as_ptr() as *mut libc::c_void, iov_len: data.len() };
    // SAFETY: CMSG_SPACE only computes a size
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<i32>() as u32) } as usize;
    let mut control = vec![0u8; space];
    // SAFETY: msghdr is plain data; every field used is set below
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = space as _;
    // SAFETY: the control buffer is CMSG_SPACE(int) bytes, so the first header and its int fit
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<i32>() as u32) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(cmsg) as *mut i32, fd);
    }
    // SAFETY: msg points at live local buffers
    let n = unsafe { libc::sendmsg(sock, &msg, libc::MSG_NOSIGNAL) };
    if n < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

// --- the old process ---------------------------------------------------------------------------------------

/// The new process, started by [`spawn_new`].
pub struct Spawned {
    pub child: std::process::Child,
    /// The old process's end of the socket pair.
    pub link: std::os::unix::net::UnixStream,
}

/// Starts the installed binary next to this process, with the same arguments, the environment this process
/// started with (`.env` is read again over it), its real stdout/stderr, and its end of a socket pair on fd 3.
#[cfg(unix)]
pub fn spawn_new() -> std::io::Result<Spawned> {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let exe = super::handoff::exe();
    if exe.as_os_str().is_empty() {
        return Err(std::io::Error::other("the executable path is unknown"));
    }
    // both ends close on exec; the child's end is put on fd 3 (without close-on-exec) in the child only
    let (link, child_end) = std::os::unix::net::UnixStream::pair()?;
    let child_fd = child_end.as_raw_fd();
    let (out, err) = (super::handoff::original_stdio(1), super::handoff::original_stdio(2));
    let mut cmd = std::process::Command::new(exe);
    cmd.args(std::env::args_os().skip(1))
        .env_clear()
        .envs(super::handoff::startup_env().iter().map(|(k, v)| (k, v)))
        .env(super::handoff::HANDOFF_VAR, "1")
        .env(HANDOVER_FD_VAR, CHILD_FD.to_string());
    // SAFETY: only dup2/fcntl between fork and exec, which are async-signal-safe
    unsafe {
        cmd.pre_exec(move || {
            // the health monitor's pipes end with this process: give the child the streams they lead to
            if out != 1 && libc::dup2(out, 1) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if err != 2 && libc::dup2(err, 2) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if child_fd == CHILD_FD {
                let flags = libc::fcntl(CHILD_FD, libc::F_GETFD);
                if flags < 0 || libc::fcntl(CHILD_FD, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            } else if libc::dup2(child_fd, CHILD_FD) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn()?;
    // only the child keeps its end, so the old process reads end of file as soon as the child is gone
    drop(child_end);
    Ok(Spawned { child, link })
}

#[cfg(not(unix))]
pub fn spawn_new() -> std::io::Result<Spawned> {
    Err(std::io::Error::other("unix only"))
}

/// Ends a child that is not taking over.
pub fn stop_child(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// The `seen` line: the event ids the old process handled, oldest first.
pub fn seen_line(ids: &[String]) -> String {
    format!("seen {}\n", serde_json::Value::from(ids.to_vec()))
}

// --- the new process ---------------------------------------------------------------------------------------

/// The socket pair end this process was started with when it is taking over from a running bot. Call once,
/// during single-threaded startup.
#[cfg(unix)]
pub fn take_handover_fd() -> Option<std::os::unix::net::UnixStream> {
    use std::os::fd::FromRawFd;
    let v = std::env::var(HANDOVER_FD_VAR).ok();
    std::env::remove_var(HANDOVER_FD_VAR);
    let fd: i32 = v?.trim().parse().ok().filter(|fd| *fd > 2)?;
    // SAFETY: fcntl on an fd number only reads its flags; a closed fd fails and is ignored
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags < 0 {
            return None;
        }
        // not passed on to anything this process starts
        libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        Some(std::os::unix::net::UnixStream::from_raw_fd(fd))
    }
}

#[cfg(not(unix))]
pub fn take_handover_fd() -> Option<std::os::unix::net::UnixStream> {
    None
}

/// Parses the old process's `seen` line.
pub fn parse_seen(line: &str) -> Option<Vec<String>> {
    serde_json::from_str(line.strip_prefix("seen ")?).ok()
}

/// What the new process does with envelopes before it has its app: nothing is acked until `commit`; from then on
/// they are acked and buffered, except the two kinds whose ack carries the handler's answer (a form submission, a
/// search in a picker), which wait for the app until [`HOLD_LIMIT`]; once [`Gate::go_live`] has run, everything
/// goes to the real handler.
#[derive(Default)]
pub struct Gate {
    inner: Mutex<GateInner>,
}

#[derive(Default)]
struct GateInner {
    committed: bool,
    live: Option<Arc<dyn EnvelopeHandler>>,
    buffer: Vec<Envelope>,
}

impl Gate {
    pub fn new() -> Gate {
        Gate::default()
    }

    /// The old process has handed over: ack from now on.
    pub fn commit(&self) {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).committed = true;
    }

    /// Hands everything to `handler` from now on, starting with what was buffered, in the order it arrived.
    /// Returns how many buffered envelopes were handed on.
    pub fn go_live(&self, handler: Arc<dyn EnvelopeHandler>) -> usize {
        let buffered = {
            let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            g.live = Some(handler.clone());
            g.committed = true;
            std::mem::take(&mut g.buffer)
        };
        for env in &buffered {
            handler.on_envelope(env);
        }
        buffered.len()
    }

    fn live(&self) -> Option<Arc<dyn EnvelopeHandler>> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).live.clone()
    }
}

/// A form submission or a picker search: Slack takes the handler's answer in the ack.
fn answer_in_ack(env: &Envelope) -> bool {
    matches!(env, Envelope::Interactive { payload, .. } if matches!(payload.get("type").and_then(|t| t.as_str()), Some("view_submission" | "block_suggestion")))
}

impl EnvelopeHandler for Gate {
    fn on_envelope(&self, env: &Envelope) {
        let live = {
            let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            match g.live.clone() {
                Some(h) => h,
                None => {
                    g.buffer.push(env.clone());
                    return;
                }
            }
        };
        live.on_envelope(env);
    }

    fn ack_payload(&self, env: &Envelope) -> Option<serde_json::Value> {
        self.live().and_then(|h| h.ack_payload(env))
    }

    fn held_ack(&self, env: &Envelope, held_for: Duration) -> HeldAck {
        let committed = {
            let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(h) = g.live.clone() {
                drop(g);
                return HeldAck::Send(h.ack_payload(env));
            }
            g.committed
        };
        if held_for >= HOLD_LIMIT {
            return HeldAck::Drop;
        }
        if !committed || answer_in_ack(env) {
            return HeldAck::Wait;
        }
        HeldAck::Send(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Default)]
    struct Seen(Mutex<Vec<String>>);
    impl EnvelopeHandler for Seen {
        fn on_envelope(&self, env: &Envelope) {
            if let Envelope::EventsApi { id, .. } | Envelope::SlashCommand { id, .. } | Envelope::Interactive { id, .. } = env {
                self.0.lock().unwrap().push(id.clone());
            }
        }
        fn ack_payload(&self, env: &Envelope) -> Option<serde_json::Value> {
            answer_in_ack(env).then(|| json!({"response_action": "clear"}))
        }
    }

    fn event(id: &str) -> Envelope {
        Envelope::EventsApi { id: id.into(), payload: json!({}) }
    }

    fn form(id: &str) -> Envelope {
        Envelope::Interactive { id: id.into(), payload: json!({"type": "view_submission"}) }
    }

    #[test]
    fn nothing_is_acked_before_commit() {
        let g = Gate::new();
        assert_eq!(g.held_ack(&event("e1"), Duration::ZERO), HeldAck::Wait);
        assert_eq!(g.held_ack(&event("e1"), Duration::from_secs(2)), HeldAck::Wait);
        // too old to ack without the user seeing an error: left for Slack to send again
        assert_eq!(g.held_ack(&event("e1"), HOLD_LIMIT), HeldAck::Drop);
    }

    #[test]
    fn after_commit_events_are_acked_and_buffered_until_live() {
        let g = Gate::new();
        g.commit();
        assert_eq!(g.held_ack(&event("e1"), Duration::ZERO), HeldAck::Send(None));
        g.on_envelope(&event("e1"));
        g.on_envelope(&event("e2"));
        // a form waits for the app, since its answer goes in the ack
        assert_eq!(g.held_ack(&form("f1"), Duration::ZERO), HeldAck::Wait);
        assert_eq!(g.held_ack(&form("f1"), HOLD_LIMIT), HeldAck::Drop);
        let h = Arc::new(Seen::default());
        assert_eq!(g.go_live(h.clone()), 2);
        assert_eq!(*h.0.lock().unwrap(), ["e1", "e2"]);
        // live: straight through, with the handler's ack payload
        assert_eq!(g.held_ack(&form("f2"), Duration::ZERO), HeldAck::Send(Some(json!({"response_action": "clear"}))));
        g.on_envelope(&event("e3"));
        assert_eq!(*h.0.lock().unwrap(), ["e1", "e2", "e3"]);
    }

    #[test]
    fn seen_line_round_trips() {
        let ids = vec!["Ev1".to_string(), "Ev\"2".to_string()];
        let line = seen_line(&ids);
        assert!(line.ends_with('\n'));
        assert_eq!(parse_seen(line.trim_end()).unwrap(), ids);
        assert!(parse_seen("seen nope").is_none());
        assert!(parse_seen("other").is_none());
    }

    #[test]
    fn settling_names_a_live_helper_then_this_process_again() {
        let me = std::process::id();
        let (polls, sent) = (std::cell::Cell::new(0), std::cell::RefCell::new(Vec::new()));
        // the old process (pid 77) stays the parent for a moment after its files closed
        let parent = || {
            polls.set(polls.get() + 1);
            if polls.get() < 3 { 77 } else { 1 }
        };
        let main = std::cell::Cell::new(me);
        let r = settle(77, parent, || Ok(main.get()), |m| {
            assert!(polls.get() >= 3, "systemd was told before pid 1 was the parent");
            let pid: u32 = m.strip_prefix("MAINPID=").unwrap().parse().unwrap();
            // SAFETY: signal 0 only checks that the process exists
            assert_eq!(unsafe { libc::kill(pid as i32, 0) }, 0, "pid {pid} must be running when systemd is told");
            main.set(pid);
            sent.borrow_mut().push(pid);
            Ok(())
        });
        assert_eq!(r, Ok(true));
        let sent = sent.into_inner();
        assert_eq!(sent.len(), 2);
        assert_ne!(sent[0], me);
        assert_eq!(sent[1], me);
    }

    #[test]
    fn settling_leaves_systemd_alone_when_another_process_is_the_main_one() {
        let r = settle(77, || 1, || Ok(4242), |m| panic!("sent {m}"));
        assert_eq!(r, Ok(false));
    }

    #[test]
    fn settling_retries_until_this_process_is_the_main_one_again() {
        let me = std::process::id();
        let (main, tries) = (std::cell::Cell::new(me), std::cell::Cell::new(0));
        let r = settle(77, || 1, || Ok(main.get()), |m| {
            tries.set(tries.get() + 1);
            if tries.get() == 2 {
                return Err(std::io::Error::other("busy"));
            }
            main.set(m["MAINPID=".len()..].parse().unwrap());
            Ok(())
        });
        assert_eq!((r, main.get(), tries.get()), (Ok(true), me, 3));
    }

    #[test]
    fn no_handover_fd_without_the_variable() {
        std::env::remove_var(HANDOVER_FD_VAR);
        assert!(take_handover_fd().is_none());
    }
}

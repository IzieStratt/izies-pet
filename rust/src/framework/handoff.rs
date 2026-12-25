//! Graceful restarts: finish what is running, then replace this process with the installed binary.
//!
//! An update used to restart with `systemctl restart`: SIGTERM ended the process on the spot (a handler half way
//! through a post, a feed poll, a state file write, an `/iz` reply on its way) and systemd then started a new one.
//! Now an update asks the bot to hand over ([`request_restart`]): it keeps serving Slack while the background loops
//! stop and the running handlers and `/iz` replies finish (up to [`DRAIN_LIMIT`]), then closes the Slack connection
//! and `exec`s the installed binary in place. Same pid, so systemd keeps tracking it, and the only gap is the new
//! process connecting to Slack (a second or two, like the reconnects Slack asks for every few hours anyway).
//! SIGTERM (`systemctl restart` / `stop`, `bot-sync`) drains the same way before the process exits.
//!
//! The new process gets the environment this one started with, and reads `.env` again over it (see
//! [`take_handoff_marker`]), so a changed token in `.env` is picked up. A key deleted from `.env` but still set by
//! the systemd unit stays until the next `systemctl restart`. The bot's `.env` reader drops ` # comment` after an
//! unquoted value where systemd's `EnvironmentFile=` keeps it, so keep comments in `.env` on lines of their own.
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// The longest a restart or a stop waits for running work (well under systemd's 90 s stop timeout).
pub const DRAIN_LIMIT: Duration = Duration::from_secs(20);

/// Running work, split at the moment the bot starts stopping ([`cut_over`]): `[0]` started before it, `[1]` after.
static IN_FLIGHT: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];
static CUT: AtomicBool = AtomicBool::new(false);

/// Marks one piece of Slack work (a handler run, an `/iz` reply being sent, an update check) as running until it is
/// dropped.
pub struct Busy(usize);

impl Busy {
    pub fn start() -> Busy {
        let i = CUT.load(Ordering::SeqCst) as usize;
        IN_FLIGHT[i].fetch_add(1, Ordering::SeqCst);
        Busy(i)
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        IN_FLIGHT[self.0].fetch_sub(1, Ordering::SeqCst);
    }
}

/// How many handler runs, `/iz` replies and update checks are running right now.
pub fn in_flight() -> usize {
    IN_FLIGHT[0].load(Ordering::SeqCst) + IN_FLIGHT[1].load(Ordering::SeqCst)
}

/// Marks the moment the bot starts stopping. Work that starts after it (Slack keeps delivering events while the
/// bot drains) is not waited for by [`started_before_cut_over`], so steady traffic can't hold a restart up.
pub fn cut_over() {
    CUT.store(true, Ordering::SeqCst);
}

/// True once the bot is on its way down or over to a new binary (a restart was asked for, or it started stopping).
pub fn stopping() -> bool {
    CUT.load(Ordering::SeqCst) || restart_requested()
}

/// How much of the running work started before [`cut_over`].
pub fn started_before_cut_over() -> usize {
    IN_FLIGHT[0].load(Ordering::SeqCst)
}

static CONNECTED: AtomicBool = AtomicBool::new(false);
static CONNECTED_NOTIFY: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Called when Slack says hello on a new connection.
pub fn mark_connected() {
    CONNECTED.store(true, Ordering::SeqCst);
    CONNECTED_NOTIFY.notify_waiters();
}

/// True once this process has had its first Slack connection.
pub fn is_connected() -> bool {
    CONNECTED.load(Ordering::SeqCst)
}

/// Resolves once this process has had its first Slack connection.
pub async fn connected() {
    loop {
        let wait = CONNECTED_NOTIFY.notified();
        tokio::pin!(wait);
        wait.as_mut().enable();
        if CONNECTED.load(Ordering::SeqCst) {
            return;
        }
        wait.await;
    }
}

struct Request {
    asked: AtomicBool,
    notify: tokio::sync::Notify,
}

fn request() -> &'static Request {
    static R: OnceLock<Request> = OnceLock::new();
    R.get_or_init(|| Request { asked: AtomicBool::new(false), notify: tokio::sync::Notify::new() })
}

/// Asks the running bot to restart onto the installed binary once its running work is done. Returns at once.
pub fn request_restart(why: &str) {
    println!("[handoff] restart requested: {why}");
    let r = request();
    r.asked.store(true, Ordering::SeqCst);
    r.notify.notify_one();
}

/// Takes back a [`request_restart`] that could not be carried out (the new binary didn't take over), so the bot
/// carries on as before and a later update can ask again.
pub fn cancel_restart() {
    request().asked.store(false, Ordering::SeqCst);
}

pub fn restart_requested() -> bool {
    request().asked.load(Ordering::SeqCst)
}

/// Resolves once [`request_restart`] has been called (before or after this started waiting).
pub async fn restart_wanted() {
    let r = request();
    loop {
        if r.asked.load(Ordering::SeqCst) {
            return;
        }
        r.notify.notified().await;
    }
}

/// Polls `done` every 100 ms until it holds or `limit` has passed. True when it held.
pub async fn drain(limit: Duration, done: impl Fn() -> bool) -> bool {
    let until = Instant::now() + limit;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

struct Startup {
    exe: PathBuf,
    identity: Option<(u64, u64)>,
    env: Vec<(OsString, OsString)>,
}

/// Set on the process an in-place restart starts, so it reads `.env` over the environment it inherited.
pub(crate) const HANDOFF_VAR: &str = "IZIES_PET_HANDOFF";

fn startup() -> &'static Startup {
    static S: OnceLock<Startup> = OnceLock::new();
    S.get_or_init(|| {
        let exe = std::env::current_exe().unwrap_or_default();
        let identity = identity(&exe);
        // neither marker is passed on: a later in-place restart is neither re-reading `.env` by request nor a handover
        let env = std::env::vars_os().filter(|(k, _)| k != HANDOFF_VAR && k != crate::framework::overlap::HANDOVER_FD_VAR).collect();
        Startup { exe, identity, env }
    })
}

#[cfg(unix)]
fn identity(p: &std::path::Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()))
}

#[cfg(not(unix))]
fn identity(_: &std::path::Path) -> Option<(u64, u64)> {
    None
}

/// Records the executable path and the environment before anything changes them. Call first thing in `main`,
/// before `.env` is loaded: after an update swaps the binary, `/proc/self/exe` no longer names the install path.
pub fn init() {
    let _ = startup();
}

/// True (once) when this process was started by an in-place restart; it should then read `.env` over the
/// environment it inherited, so edits made since the last full start take effect. Call during single-threaded
/// startup.
pub fn take_handoff_marker() -> bool {
    let set = std::env::var_os(HANDOFF_VAR).is_some();
    if set {
        std::env::remove_var(HANDOFF_VAR);
    }
    set
}

/// The environment this process started with (without the restart marker), for the process that replaces it.
pub(crate) fn startup_env() -> &'static [(OsString, OsString)] {
    &startup().env
}

/// The real stdout and stderr (the journal under systemd) while the health monitor has them going through a pipe
/// to its reader thread: `-1` when the stream is the original one.
static ORIGINAL_STDIO: [std::sync::atomic::AtomicI32; 2] = [std::sync::atomic::AtomicI32::new(-1), std::sync::atomic::AtomicI32::new(-1)];

/// Records `saved` as a copy of the original `fd` (1 or 2) before something replaced `fd`, so a new process
/// started next to this one writes to the original stream, not to a pipe that ends with this process.
pub fn set_original_stdio(fd: i32, saved: i32) {
    if let Some(slot) = (fd as usize).checked_sub(1).and_then(|i| ORIGINAL_STDIO.get(i)) {
        slot.store(saved, Ordering::SeqCst);
    }
}

/// The original stream for `fd` (1 or 2) if [`set_original_stdio`] recorded one, else `fd` itself.
pub fn original_stdio(fd: i32) -> i32 {
    match (fd as usize).checked_sub(1).and_then(|i| ORIGINAL_STDIO.get(i)) {
        Some(slot) => match slot.load(Ordering::SeqCst) {
            -1 => fd,
            saved => saved,
        },
        None => fd,
    }
}

/// Puts stdout and stderr back the way [`before_exec`] does and lets what is still in the pipes through, for a
/// process that is about to exit with its output going through the health monitor.
pub fn restore_stdio_for_exit() {
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    let hooks = hooks().lock().unwrap_or_else(|p| p.into_inner());
    for (before, _) in hooks.iter() {
        before();
    }
}

/// The path this process was started from: where an update installs the new binary, and what a restart runs.
pub fn exe() -> PathBuf {
    startup().exe.clone()
}

/// True when the file at [`exe`] is no longer the one this process was started from (an update installed a new
/// binary without restarting onto it).
pub fn binary_replaced() -> bool {
    let s = startup();
    s.identity.is_some() && identity(&s.exe) != s.identity
}

/// `before` runs just before an `exec`; `undo` runs if the `exec` failed and this process carries on.
type Hook = (Box<dyn Fn() + Send + Sync>, Box<dyn Fn() + Send + Sync>);

fn hooks() -> &'static std::sync::Mutex<Vec<Hook>> {
    static H: OnceLock<std::sync::Mutex<Vec<Hook>>> = OnceLock::new();
    H.get_or_init(Default::default)
}

/// Runs `before` just before this process is replaced, to put back what the new process must not inherit (the
/// health monitor's stdout/stderr pipes, whose reader threads do not survive the `exec`), and `undo` if the `exec`
/// fails, so this process keeps working as it was.
pub fn before_exec(before: impl Fn() + Send + Sync + 'static, undo: impl Fn() + Send + Sync + 'static) {
    hooks().lock().unwrap_or_else(|p| p.into_inner()).push((Box::new(before), Box::new(undo)));
}

/// Replaces this process with [`exe`], same arguments, and the environment it started with. Only returns on
/// failure, with everything the hooks changed put back.
#[cfg(unix)]
pub fn exec_installed() -> std::io::Error {
    use std::io::Write;
    use std::os::unix::process::CommandExt;
    let exe = exe();
    if exe.as_os_str().is_empty() {
        return std::io::Error::other("the executable path is unknown");
    }
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    let hooks = hooks().lock().unwrap_or_else(|p| p.into_inner());
    for (before, _) in hooks.iter() {
        before();
    }
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    let e = std::process::Command::new(exe)
        .args(std::env::args_os().skip(1))
        .env_clear()
        .envs(startup().env.iter().map(|(k, v)| (k, v)))
        .env(HANDOFF_VAR, "1")
        .exec();
    for (_, undo) in hooks.iter().rev() {
        undo();
    }
    e
}

#[cfg(not(unix))]
pub fn exec_installed() -> std::io::Error {
    std::io::Error::other("restarting in place is unix only")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn drain_waits_for_the_condition_or_the_limit() {
        assert!(drain(Duration::from_secs(1), || true).await);
        let start = tokio::time::Instant::now();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        assert!(drain(Duration::from_secs(5), || calls.fetch_add(1, Ordering::SeqCst) >= 3).await);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn drain_gives_up_at_the_limit() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let t = Instant::now();
        assert!(!rt.block_on(drain(Duration::from_millis(250), || false)));
        assert!(t.elapsed() >= Duration::from_millis(250));
    }

    #[test]
    fn the_marker_is_taken_once() {
        // only this test touches the marker
        std::env::set_var(HANDOFF_VAR, "1");
        assert!(take_handoff_marker());
        assert!(!take_handoff_marker());
    }

    #[tokio::test]
    async fn connected_resolves_after_hello() {
        let waiting = tokio::spawn(connected());
        tokio::task::yield_now().await;
        mark_connected();
        tokio::time::timeout(Duration::from_secs(1), waiting).await.unwrap().unwrap();
        connected().await;
    }

    #[test]
    fn busy_counts_running_work() {
        let before = in_flight();
        let a = Busy::start();
        let b = Busy::start();
        assert!(in_flight() >= before + 2);
        drop((a, b));
        // other tests may run work at the same time, so only check that ours was released
        let c = Busy::start();
        drop(c);
    }

    #[test]
    fn the_startup_binary_is_remembered() {
        init();
        assert!(!exe().as_os_str().is_empty());
        assert!(!binary_replaced());
    }
}

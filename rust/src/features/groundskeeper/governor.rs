//! Per-part throttle (`helpers/governor.py`). The bot is made of parts (the RSS poller, the stalkers,
//! check-emoji renders, ...); each one says where it is with a one-line call, and the health monitor can slow
//! down or pause just the part that is eating the CPU or memory instead of touching the whole bot.
//!
//! * A background loop calls `checkpoint(...)` at the top of every pass. Normally that returns at once.
//!   Slowed, it waits three more passes' worth of time first; paused, it waits until the part is resumed.
//! * Work that starts from a Slack event checks `allowed(name)` before starting and runs inside a
//!   `work(name)` guard, which lets one job through at a time while the part is slowed.
//! * Both also note which thread belongs to which part, which is how the monitor attributes CPU.
//!
//! Nothing here imports the rest of the bot, so any module can use it. The API mirrors the Python module:
//! `declare`/`register_part`, `checkpoint`/`checkpoint_ctx`, `allowed`, `slowed`, `work`, `adopt`, `set_level`, `limited`,
//! `part_for_thread`, `part_for_module`, `part_for_command`.
use crate::framework::tasks::TaskCtx;
use crate::framework::Registry;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

pub const NORMAL: u8 = 0;
pub const SLOWED: u8 = 1;
pub const PAUSED: u8 = 2;
pub const LEVELS: [&str; 3] = ["normal", "slowed", "paused"];
/// Extra passes' worth of waiting per pass while slowed.
pub const SLOW_PASSES: f64 = 3.0;
pub const SLOW_MIN: f64 = 5.0;
pub const SLOW_MAX: f64 = 600.0;
/// A part that behaved this long starts again with a clean record.
pub const TRIP_MEMORY: f64 = 6.0 * 3600.0;

/// `part.relieve`: an optional narrower fix, `fn(reason) -> text`.
pub type Relieve = Arc<dyn Fn(&str) -> String + Send + Sync>;

#[derive(Clone, Debug, Default)]
pub struct PartState {
    pub level: u8,
    pub since: f64,
    pub reason: String,
    pub trips: u32,
    /// Seconds one pass of its loop takes.
    pub period: f64,
    last: Option<f64>,
}

pub struct Part {
    pub name: String,
    pub label: String,
    /// Module prefixes whose code belongs to this part.
    pub modules: Vec<String>,
    /// Substrings of the command lines of its child processes.
    pub children: Vec<String>,
    /// Forked copies of the bot process belong to this part.
    pub forks: bool,
    pub pausable: bool,
    state: Mutex<PartState>,
    /// One job at a time while slowed (a binary semaphore so the guard can be owned).
    turn: (Mutex<bool>, Condvar),
    pub relieve: Mutex<Option<Relieve>>,
}

impl Part {
    pub fn level(&self) -> u8 {
        self.state.lock().unwrap().level
    }
    pub fn snapshot(&self) -> PartState {
        self.state.lock().unwrap().clone()
    }
    fn take_turn(&self) {
        let (m, cv) = &self.turn;
        let mut busy = m.lock().unwrap();
        while *busy {
            busy = cv.wait(busy).unwrap();
        }
        *busy = true;
    }
    fn release_turn(&self) {
        let (m, cv) = &self.turn;
        *m.lock().unwrap() = false;
        cv.notify_one();
    }
}

#[derive(Default)]
struct Registryz {
    /// Insertion ordered like the Python `PARTS` dict.
    parts: Vec<Arc<Part>>,
    threads: HashMap<ThreadId, String>,
    /// Kernel thread id of every thread that ever registered (the health monitor reads CPU per kernel thread).
    tids: HashMap<ThreadId, u64>,
}

fn reg() -> &'static Mutex<Registryz> {
    static R: OnceLock<Mutex<Registryz>> = OnceLock::new();
    R.get_or_init(Default::default)
}

fn start() -> Instant {
    static S: OnceLock<Instant> = OnceLock::new();
    *S.get_or_init(Instant::now)
}

/// `time.monotonic()`.
fn monotonic() -> f64 {
    start().elapsed().as_secs_f64()
}

fn wall() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub fn get(name: &str) -> Option<Arc<Part>> {
    reg().lock().unwrap().parts.iter().find(|p| p.name == name).cloned()
}

/// `governor.register(name, label, modules=, children=, forks=, pausable=)`: first registration wins.
pub fn register_part(name: &str, label: Option<&str>, modules: &[&str], children: &[&str], forks: bool, pausable: bool) -> Arc<Part> {
    let mut r = reg().lock().unwrap();
    if let Some(p) = r.parts.iter().find(|p| p.name == name) {
        return p.clone();
    }
    let part = Arc::new(Part {
        name: name.to_string(),
        label: label.map(str::to_string).unwrap_or_else(|| name.replace('_', " ")),
        modules: modules.iter().filter(|m| !m.is_empty()).map(|m| m.to_string()).collect(),
        children: children.iter().map(|c| c.to_string()).collect(),
        forks,
        pausable,
        state: Mutex::new(PartState::default()),
        turn: (Mutex::new(false), Condvar::new()),
        relieve: Mutex::new(None),
    });
    r.parts.push(part.clone());
    part
}

/// `governor.register(name, label, modules=..., children=...)` with the common arguments.
pub fn declare(name: &str, label: &str, modules: &[&str], children: &[&str]) -> Arc<Part> {
    register_part(name, Some(label), modules, children, false, true)
}

fn checkpoint_inner(module: &str, name: &str, label: Option<&str>, pausable: bool, sleep: &dyn Fn(f64) -> bool) {
    let part = get(name).unwrap_or_else(|| register_part(name, label, &[module], &[], false, pausable));
    note_tid();
    reg().lock().unwrap().threads.insert(std::thread::current().id(), name.to_string());
    let now = monotonic();
    {
        let mut s = part.state.lock().unwrap();
        if let Some(last) = s.last {
            s.period = now - last;
        }
    }
    while part.level() == PAUSED {
        if sleep(1.0) {
            return;
        }
    }
    if part.level() == SLOWED {
        let period = part.snapshot().period;
        let until = monotonic() + SLOW_MAX.min(SLOW_MIN.max(SLOW_PASSES * period));
        while part.level() == SLOWED && monotonic() < until {
            if sleep(1.0) {
                return;
            }
        }
        while part.level() == PAUSED {
            if sleep(1.0) {
                return;
            }
        }
    }
    part.state.lock().unwrap().last = Some(monotonic());
}

/// `checkpoint(name, label=None, pausable=True)` with every option. `module` is what Python reads from the
/// caller's frame (`sys._getframe(1).f_globals["__name__"]`): pass the Python module name the loop lived in
/// (`"src.main_loop"`, `"src.stalkers.eepy"`, ...) so `part_for_module` keeps attributing it the same way.
/// With a `ctx` the waits wake on shutdown.
pub fn checkpoint_with(ctx: Option<&TaskCtx>, module: &str, name: &str, label: Option<&str>, pausable: bool) {
    match ctx {
        Some(c) => checkpoint_inner(module, name, label, pausable, &|s| c.sleep_secs(s)),
        None => checkpoint_inner(module, name, label, pausable, &|s| {
            std::thread::sleep(Duration::from_secs_f64(s));
            false
        }),
    }
}

/// Call at the top of every pass of a background loop. `module` is the module that owns the loop (Python
/// reads it from the caller's frame), used when the part is not registered yet.
pub fn checkpoint(module: &str, name: &str, label: &str) {
    checkpoint_inner(module, name, Some(label), true, &|s| {
        std::thread::sleep(Duration::from_secs_f64(s));
        false
    });
}

/// `checkpoint` for a loop that has a [`TaskCtx`]: the waits wake on shutdown. Returns early on shutdown.
pub fn checkpoint_ctx(ctx: &TaskCtx, module: &str, name: &str, label: &str, pausable: bool) {
    checkpoint_inner(module, name, Some(label), pausable, &|s| ctx.sleep_secs(s));
}

/// False while the part is paused: don't start new work for it.
pub fn allowed(name: &str) -> bool {
    get(name).map_or(true, |p| p.level() != PAUSED)
}

pub fn slowed(name: &str) -> bool {
    get(name).is_some_and(|p| p.level() >= SLOWED)
}

/// Guard returned by [`work`] and [`adopt`]: restores the thread's previous part on drop.
pub struct WorkGuard {
    ident: ThreadId,
    before: Option<String>,
    turn_of: Option<Arc<Part>>,
}

impl Drop for WorkGuard {
    fn drop(&mut self) {
        if let Some(p) = &self.turn_of {
            p.release_turn();
        }
        let mut r = reg().lock().unwrap();
        match self.before.take() {
            Some(b) => {
                r.threads.insert(self.ident, b);
            }
            None => {
                r.threads.remove(&self.ident);
            }
        }
    }
}

/// `with work(name):` wraps one job of an event-driven part; one at a time while the part is slowed.
pub fn work(name: &str) -> WorkGuard {
    let part = get(name).unwrap_or_else(|| register_part(name, None, &[], &[], false, true));
    let ident = std::thread::current().id();
    note_tid();
    let before = reg().lock().unwrap().threads.insert(ident, name.to_string());
    let turn_of = if part.level() >= SLOWED {
        part.take_turn();
        Some(part)
    } else {
        None
    };
    WorkGuard { ident, before, turn_of }
}

/// Marks this (helper) thread as working for `name` without taking its turn.
pub fn adopt(name: &str) -> WorkGuard {
    let ident = std::thread::current().id();
    note_tid();
    let before = reg().lock().unwrap().threads.insert(ident, name.to_string());
    WorkGuard { ident, before, turn_of: None }
}

/// Sets a part's level; returns the part. `None` when the part is not registered (Python raises KeyError).
pub fn set_level(name: &str, level: u8, reason: &str) -> Option<Arc<Part>> {
    let part = get(name)?;
    let _g = reg().lock().unwrap();
    let now = wall();
    let mut s = part.state.lock().unwrap();
    if level > s.level && s.level == NORMAL {
        if now - s.since > TRIP_MEMORY {
            s.trips = 0;
        }
        s.trips += 1;
    }
    s.level = level;
    s.since = now;
    s.reason = reason.to_string();
    drop(s);
    Some(part)
}

/// Every part that is not at its normal level.
pub fn limited() -> Vec<Arc<Part>> {
    reg().lock().unwrap().parts.iter().filter(|p| p.level() != NORMAL).cloned().collect()
}

pub fn parts() -> Vec<Arc<Part>> {
    reg().lock().unwrap().parts.clone()
}

/// The calling thread's kernel thread id (Linux `gettid`); 0 where there is none.
pub fn native_tid() -> u64 {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: gettid has no preconditions.
        return unsafe { libc::syscall(libc::SYS_gettid) as u64 };
    }
    #[allow(unreachable_code)]
    0
}

fn note_tid() {
    let (id, tid) = (std::thread::current().id(), native_tid());
    reg().lock().unwrap().tids.insert(id, tid);
}

/// The part registered for the thread with this kernel thread id.
pub fn part_for_tid(tid: u64) -> Option<String> {
    let r = reg().lock().unwrap();
    let id = r.tids.iter().find(|(_, t)| **t == tid && tid != 0)?.0;
    r.threads.get(id).cloned()
}

pub fn part_for_thread(ident: ThreadId) -> Option<String> {
    reg().lock().unwrap().threads.get(&ident).cloned()
}

/// The part whose code lives in this module (longest matching prefix).
pub fn part_for_module(module: &str) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for part in parts() {
        for prefix in &part.modules {
            if (module == prefix || module.starts_with(&format!("{prefix}."))) && best.as_ref().map_or(true, |b| prefix.len() > b.0) {
                best = Some((prefix.len(), part.name.clone()));
            }
        }
    }
    best.map(|b| b.1)
}

/// The part a child process with this command line belongs to.
pub fn part_for_command(command: &str, is_fork: bool) -> Option<String> {
    parts().into_iter().find(|p| p.children.iter().any(|c| command.contains(c.as_str())) || (is_fork && p.forks)).map(|p| p.name.clone())
}

/// The Python module whose code calls `governor.checkpoint(name, ...)`, i.e. what `sys._getframe(1)` yields.
/// Loops ported to Rust call without a module; the part is attributed to the Python module it came from.
pub fn python_module_of(name: &str) -> &'static str {
    match name {
        "daily_review" => "src.stalkers.stalkers",
        n if n.starts_with("stalker_") => "src.stalkers.stalkers",
        "eepy" => "src.stalkers.eepy",
        _ => "",
    }
}

/// The real governor behind `framework::governor::{checkpoint, allowed, slowed}`. Waits wake on shutdown
/// (Python's loops are daemon threads that die with the process; ours are joined).
pub struct RealGovernor {
    shutdown: crate::framework::tasks::Shutdown,
}

impl crate::framework::governor::Governor for RealGovernor {
    fn checkpoint(&self, name: &str, label: &str, pausable: bool) {
        let sd = &self.shutdown;
        checkpoint_inner(python_module_of(name), name, Some(label), pausable, &|s| sd.sleep(Duration::from_secs_f64(s)));
    }
    fn allowed(&self, name: &str) -> bool {
        allowed(name)
    }
    fn slowed(&self, name: &str) -> bool {
        slowed(name)
    }
}

/// Installs the real governor for the framework hook.
pub fn register(reg: &mut Registry) {
    crate::framework::governor::install_if_none(Arc::new(RealGovernor { shutdown: reg.app().shutdown.clone() }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_part_is_allowed_and_checkpoint_returns() {
        checkpoint("gov.t1", "gov_t1", "t1");
        checkpoint("gov.t1", "gov_t1", "t1");
        assert!(allowed("gov_t1") && !slowed("gov_t1"));
        assert_eq!(part_for_module("gov.t1.sub").as_deref(), Some("gov_t1"));
        assert_eq!(part_for_module("gov.t10"), None);
        assert_eq!(get("gov_t1").unwrap().label, "t1");
    }

    #[test]
    fn levels_and_trips() {
        declare("gov_t2", "t2", &["gov.t2"], &["zzgov-child"]);
        set_level("gov_t2", SLOWED, "cpu").unwrap();
        assert!(slowed("gov_t2") && allowed("gov_t2"));
        assert_eq!(get("gov_t2").unwrap().snapshot().trips, 1);
        set_level("gov_t2", PAUSED, "mem").unwrap();
        assert!(!allowed("gov_t2"));
        assert_eq!(get("gov_t2").unwrap().snapshot().trips, 1);
        assert!(limited().iter().any(|p| p.name == "gov_t2"));
        set_level("gov_t2", NORMAL, "").unwrap();
        set_level("gov_t2", SLOWED, "again").unwrap();
        assert_eq!(get("gov_t2").unwrap().snapshot().trips, 2);
        assert_eq!(part_for_command("/bin/zzgov-child -m", false).as_deref(), Some("gov_t2"));
        assert!(set_level("gov_nope", PAUSED, "").is_none());
    }

    #[test]
    fn work_tracks_the_thread_and_serialises_while_slowed() {
        declare("gov_t3", "t3", &[], &[]);
        let me = std::thread::current().id();
        {
            let _w = work("gov_t3");
            assert_eq!(part_for_thread(me).as_deref(), Some("gov_t3"));
            let _a = adopt("gov_t3_helper");
        }
        assert_eq!(part_for_thread(me), None);
        set_level("gov_t3", SLOWED, "x").unwrap();
        let g = work("gov_t3");
        let t = std::thread::spawn(|| {
            let _w = work("gov_t3");
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(!t.is_finished());
        drop(g);
        t.join().unwrap();
    }

    #[test]
    fn framework_hook_drives_the_real_governor() {
        use crate::framework::governor as hook;
        let _g = hook::test_support::LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sd = crate::framework::tasks::Shutdown::new();
        hook::install(Some(Arc::new(RealGovernor { shutdown: sd.clone() })));
        hook::checkpoint("eepy", "eepy");
        assert_eq!(get("eepy").unwrap().label, "eepy");
        assert_eq!(part_for_module("src.stalkers.eepy").as_deref(), Some("eepy"));
        set_level("eepy", PAUSED, "x").unwrap();
        assert!(!hook::allowed("eepy"));
        sd.trigger();
        hook::checkpoint("eepy", "eepy"); // returns on shutdown instead of waiting for a resume
        set_level("eepy", SLOWED, "x").unwrap();
        assert!(hook::slowed("eepy") && hook::allowed("eepy"));
        set_level("eepy", NORMAL, "").unwrap();
        hook::install(None);
    }

    #[test]
    fn paused_checkpoint_wakes_on_shutdown() {
        declare("gov_t4", "t4", &[], &[]);
        set_level("gov_t4", PAUSED, "x").unwrap();
        let sd = crate::framework::tasks::Shutdown::new();
        sd.trigger();
        let ctx = TaskCtx { name: "x".into(), shutdown: sd, globals: Arc::new(crate::framework::globals::Globals::default()) };
        checkpoint_ctx(&ctx, "m", "gov_t4", "t4", true);
    }
}

//! Background loops (Python's daemon threads): named threads with a shutdown signal and a paused flag.
use super::globals::Globals;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// A shutdown flag that sleeping loops wake up on immediately.
#[derive(Clone, Default)]
pub struct Shutdown {
    inner: Arc<(Mutex<bool>, Condvar)>,
}

impl Shutdown {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn trigger(&self) {
        *self.inner.0.lock().unwrap() = true;
        self.inner.1.notify_all();
    }
    pub fn is_set(&self) -> bool {
        *self.inner.0.lock().unwrap()
    }
    /// `time.sleep(d)` that ends early on shutdown. Returns true when shutdown was requested.
    pub fn sleep(&self, d: Duration) -> bool {
        let (lock, cv) = &*self.inner;
        let guard = lock.lock().unwrap();
        let (guard, _) = cv.wait_timeout_while(guard, d, |stop| !*stop).unwrap();
        *guard
    }
}

/// What a loop receives.
#[derive(Clone)]
pub struct TaskCtx {
    pub name: String,
    pub shutdown: Shutdown,
    pub globals: Arc<Globals>,
}

impl TaskCtx {
    /// Interruptible sleep: true means "stop now".
    pub fn sleep(&self, d: Duration) -> bool {
        self.shutdown.sleep(d)
    }
    pub fn sleep_secs(&self, s: f64) -> bool {
        self.shutdown.sleep(Duration::from_secs_f64(s.max(0.0)))
    }
    pub fn stopping(&self) -> bool {
        self.shutdown.is_set()
    }
    /// `shared.PAUSED`.
    pub fn paused(&self) -> bool {
        self.globals.is_paused()
    }
    /// Blocks (polling every `poll`) while paused. Returns true when shutdown was requested meanwhile.
    pub fn wait_unpaused(&self, poll: Duration) -> bool {
        while self.paused() {
            if self.sleep(poll) {
                return true;
            }
        }
        self.stopping()
    }
}

pub type TaskFn = Box<dyn FnOnce(TaskCtx) + Send>;

pub struct TaskSpec {
    pub name: String,
    pub f: TaskFn,
}

/// The running loops.
#[derive(Default)]
pub struct TaskSet {
    handles: Vec<(String, std::thread::JoinHandle<()>)>,
}

impl TaskSet {
    /// Spawns every spec as a named thread. A panic is caught and logged, never taking the process down.
    pub fn start(specs: Vec<TaskSpec>, shutdown: &Shutdown, globals: &Arc<Globals>) -> TaskSet {
        let mut set = TaskSet::default();
        for spec in specs {
            let ctx = TaskCtx { name: spec.name.clone(), shutdown: shutdown.clone(), globals: globals.clone() };
            let name = spec.name.clone();
            let f = spec.f;
            let handle = std::thread::Builder::new()
                .name(name.clone())
                .spawn(move || {
                    let n = ctx.name.clone();
                    if let Err(p) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || f(ctx))) {
                        // an uncaught Python exception ends the thread with `Exception in thread NAME:`
                        if !super::uncaught::report(&*p, super::uncaught::Where::Thread(&n)) {
                            log::error!("[task] {n} panicked");
                        }
                    }
                })
                .expect("spawn task thread");
            set.handles.push((name, handle));
        }
        set
    }

    pub fn names(&self) -> Vec<&str> {
        self.handles.iter().map(|(n, _)| n.as_str()).collect()
    }

    /// The loops that have not returned yet.
    pub fn running(&self) -> Vec<&str> {
        self.handles.iter().filter(|(_, h)| !h.is_finished()).map(|(n, _)| n.as_str()).collect()
    }

    /// Waits for every loop to return (they all watch the shutdown flag).
    pub fn join(self) {
        for (_, h) in self.handles {
            let _ = h.join();
        }
    }
}

/// Runs `f` every `interval` until shutdown. `skip_when_paused` makes it skip ticks while `PAUSED`.
/// The first run happens after one interval, like the Python `while True: ...; time.sleep(interval)` loops
/// that sleep first; pass `run_first = true` for loops that work first.
pub fn interval_loop(ctx: &TaskCtx, interval: Duration, run_first: bool, skip_when_paused: bool, mut f: impl FnMut(&TaskCtx)) {
    if !run_first && ctx.sleep(interval) {
        return;
    }
    let mut first = run_first;
    loop {
        // `run_first` guarantees one tick even if shutdown is already set (the test kit relies on it)
        if ctx.stopping() && !first {
            return;
        }
        first = false;
        if !(skip_when_paused && ctx.paused()) {
            if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(ctx))) {
                let msg = super::uncaught::message_of(&*e);
                log::error!("[{}] tick failed: {msg}", ctx.name);
            }
        }
        if ctx.sleep(interval) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    fn ctx() -> TaskCtx {
        TaskCtx { name: "t".into(), shutdown: Shutdown::new(), globals: Arc::new(Globals::default()) }
    }

    #[test]
    fn shutdown_wakes_a_long_sleep() {
        let s = Shutdown::new();
        let s2 = s.clone();
        let t = std::thread::spawn(move || {
            let start = Instant::now();
            let stopped = s2.sleep(Duration::from_secs(30));
            (stopped, start.elapsed())
        });
        std::thread::sleep(Duration::from_millis(50));
        s.trigger();
        let (stopped, took) = t.join().unwrap();
        assert!(stopped && took < Duration::from_secs(5));
        assert!(s.is_set());
        assert!(s.sleep(Duration::from_secs(30))); // already set: returns immediately
    }

    #[test]
    fn sleep_times_out_without_shutdown() {
        assert!(!Shutdown::new().sleep(Duration::from_millis(10)));
    }

    #[test]
    fn tasks_run_named_and_stop_on_shutdown() {
        let shutdown = Shutdown::new();
        let globals = Arc::new(Globals::default());
        let ticks = Arc::new(AtomicUsize::new(0));
        let t2 = ticks.clone();
        let specs = vec![
            TaskSpec { name: "ticker".into(), f: Box::new(move |c| interval_loop(&c, Duration::from_millis(5), true, false, |_| { t2.fetch_add(1, Ordering::SeqCst); })) },
            TaskSpec { name: "crasher".into(), f: Box::new(|_| panic!("boom")) },
        ];
        let set = TaskSet::start(specs, &shutdown, &globals);
        assert_eq!(set.names(), ["ticker", "crasher"]);
        std::thread::sleep(Duration::from_millis(60));
        shutdown.trigger();
        set.join();
        assert!(ticks.load(Ordering::SeqCst) >= 2);
    }

    #[test]
    fn paused_ticks_are_skipped_and_wait_unpaused_blocks() {
        let c = ctx();
        c.globals.start_paused();
        let ran = AtomicUsize::new(0);
        let c2 = c.clone();
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            c2.shutdown.trigger();
        });
        interval_loop(&c, Duration::from_millis(5), true, true, |_| { ran.fetch_add(1, Ordering::SeqCst); });
        stopper.join().unwrap();
        assert_eq!(ran.load(Ordering::SeqCst), 0);
        // wait_unpaused returns true on shutdown while paused, false when unpaused
        assert!(c.wait_unpaused(Duration::from_millis(5)));
        let c = ctx();
        assert!(!c.wait_unpaused(Duration::from_millis(5)));
    }

    #[test]
    fn a_panicking_tick_does_not_end_the_loop() {
        let c = ctx();
        let n = AtomicUsize::new(0);
        let c2 = c.clone();
        interval_loop(&c, Duration::from_millis(1), true, false, |_| {
            if n.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("first tick fails");
            }
            if n.load(Ordering::SeqCst) >= 3 {
                c2.shutdown.trigger();
            }
        });
        assert!(n.load(Ordering::SeqCst) >= 3);
    }
}

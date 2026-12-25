//! Hook for `src/helpers/governor.py` (package A makes it real). Background loops call
//! `governor::checkpoint("eepy", "eepy")` at the top of every pass, exactly where Python calls
//! `governor.checkpoint(...)`; event-driven parts ask `allowed(name)` / `slowed(name)`. With no governor
//! installed everything is a no-op (checkpoint returns at once, parts are allowed and not slowed).
use std::sync::{Arc, RwLock};

/// Implemented by package A's governor and installed once with [`install`].
pub trait Governor: Send + Sync {
    /// `governor.checkpoint(name, label, pausable)`: returns at once when normal, waits while slowed or paused.
    fn checkpoint(&self, _name: &str, _label: &str, _pausable: bool) {}
    /// `governor.allowed(name)`: false while the part is paused.
    fn allowed(&self, _name: &str) -> bool {
        true
    }
    /// `governor.slowed(name)`.
    fn slowed(&self, _name: &str) -> bool {
        false
    }
}

static GOVERNOR: RwLock<Option<Arc<dyn Governor>>> = RwLock::new(None);

/// Installs (or, with `None`, removes) the process-wide governor.
pub fn install(g: Option<Arc<dyn Governor>>) {
    *GOVERNOR.write().unwrap() = g;
}

/// Installs `g` only when none is installed yet (feature registration must not displace a test's recorder).
pub fn install_if_none(g: Arc<dyn Governor>) {
    let mut w = GOVERNOR.write().unwrap();
    if w.is_none() {
        *w = Some(g);
    }
}

fn current() -> Option<Arc<dyn Governor>> {
    GOVERNOR.read().unwrap().clone()
}

/// `governor.checkpoint(name, label)` (pausable).
pub fn checkpoint(name: &str, label: &str) {
    if let Some(g) = current() {
        g.checkpoint(name, label, true);
    }
}

/// `governor.checkpoint(name, label, pausable=...)`.
pub fn checkpoint_with(name: &str, label: &str, pausable: bool) {
    if let Some(g) = current() {
        g.checkpoint(name, label, pausable);
    }
}

pub fn allowed(name: &str) -> bool {
    current().is_none_or(|g| g.allowed(name))
}

pub fn slowed(name: &str) -> bool {
    current().is_some_and(|g| g.slowed(name))
}

/// Test support, compiled always because the public `testkit` runners take [`test_support::lock`].
pub mod test_support {
    use super::*;
    use std::sync::Mutex;

    /// Serialises tests that install a governor (it is process-wide) and every test that runs a background loop
    /// (a loop's checkpoint reaches whichever governor is installed). Use [`lock`], which is re-entrant on a
    /// thread, rather than locking this directly.
    pub static LOCK: Mutex<()> = Mutex::new(());

    thread_local! {
        static DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// Guard of [`lock`].
    pub struct Guard {
        _held: Option<std::sync::MutexGuard<'static, ()>>,
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            DEPTH.with(|d| d.set(d.get() - 1));
        }
    }

    /// The shared test mutex for the process-wide governor; a thread that already holds it gets another guard
    /// at once (the testkit's task runners take it too, inside tests that already hold it).
    pub fn lock() -> Guard {
        let held = DEPTH.with(|d| d.get()) > 0;
        let g = if held { None } else { Some(LOCK.lock().unwrap_or_else(|e| e.into_inner())) };
        DEPTH.with(|d| d.set(d.get() + 1));
        Guard { _held: g }
    }
    #[derive(Default)]
    pub struct Recorder(pub Mutex<Vec<String>>);
    impl Governor for Recorder {
        fn checkpoint(&self, name: &str, label: &str, _pausable: bool) {
            self.0.lock().unwrap().push(format!("{name}|{label}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    #[test]
    fn no_governor_is_a_no_op_and_an_installed_one_sees_checkpoints() {
        let _g = lock();
        install(None);
        checkpoint("x", "y");
        assert!(allowed("x") && !slowed("x"));
        let r = Arc::new(Recorder::default());
        install(Some(r.clone()));
        checkpoint("eepy", "eepy");
        assert_eq!(*r.0.lock().unwrap(), ["eepy|eepy"]);
        install(None);
    }
}

//! Cross-package hooks that package A (stalkers, eepy) fills in and package C reads (`/iz config`, `cycles`,
//! `stalkers`), plus the GitHub stalker start/stop hooks that `features::ping_group` installs. They live in the
//! foundation so neither package imports the other: `app.globals.ext::<StalkerThreads>()` and
//! `app.globals.ext::<GithubStalkerHooks>()`.
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

/// What `shared._stalker_threads`, `_stalker_instances` and `_EEPY_POSTER` held in Python. Package A calls
/// `set_alive("lastfm" | "steam", bool)`, `register_control(name, Arc<dyn StalkerControl>)` and `set_eepy(...)`.
#[derive(Default)]
pub struct StalkerThreads {
    alive: Mutex<HashSet<String>>,
    controls: Mutex<Vec<(String, Arc<dyn StalkerControl>)>>,
    pub eepy: Mutex<Option<EepyInfo>>,
}

/// A running stalker instance (`LastFMStalker` / `SteamStalker`).
pub trait StalkerControl: Send + Sync {
    /// `threading.Thread(target=instance.run).start()` (must mark the name alive via `StalkerThreads::set_alive`).
    fn start(&self) {}
    /// `instance.stop()`.
    fn stop(&self) {}
    /// `(poll_interval, idle_poll_interval, warmup_poll_interval)`.
    fn intervals(&self) -> (f64, f64, f64);
    fn set_intervals(&self, poll: f64, idle: f64, warmup: f64);
}

/// The eepy poster fields `/iz config` shows.
#[derive(Clone, Debug, Default)]
pub struct EepyInfo {
    pub eepy_time: String,
    pub auto_status_time: String,
    pub auto_status_enabled: bool,
}

impl StalkerThreads {
    pub fn is_alive(&self, name: &str) -> bool {
        self.alive.lock().unwrap().contains(name)
    }
    pub fn set_alive(&self, name: &str, alive: bool) {
        let mut a = self.alive.lock().unwrap();
        if alive {
            a.insert(name.to_string());
        } else {
            a.remove(name);
        }
    }
    pub fn register_control(&self, name: &str, c: Arc<dyn StalkerControl>) {
        let mut v = self.controls.lock().unwrap();
        v.retain(|(n, _)| n != name);
        v.push((name.to_string(), c));
    }
    pub fn control(&self, name: &str) -> Option<Arc<dyn StalkerControl>> {
        self.controls.lock().unwrap().iter().find(|(n, _)| n == name).map(|(_, c)| c.clone())
    }
    pub fn set_eepy(&self, info: Option<EepyInfo>) {
        *self.eepy.lock().unwrap() = info;
    }
    pub fn instances(&self) -> Vec<(String, Arc<dyn StalkerControl>)> {
        let alive = self.alive.lock().unwrap().clone();
        self.controls.lock().unwrap().iter().filter(|(n, _)| alive.contains(n)).cloned().collect()
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    struct S;
    impl StalkerControl for S {
        fn intervals(&self) -> (f64, f64, f64) {
            (1.0, 2.0, 3.0)
        }
        fn set_intervals(&self, _: f64, _: f64, _: f64) {}
    }

    #[test]
    fn stalker_threads_track_alive_controls_and_eepy() {
        let t = StalkerThreads::default();
        assert!(!t.is_alive("lastfm"));
        t.register_control("lastfm", Arc::new(S));
        assert!(t.instances().is_empty());
        t.set_alive("lastfm", true);
        assert_eq!(t.instances().len(), 1);
        assert!(t.control("lastfm").is_some() && t.control("steam").is_none());
        t.set_alive("lastfm", false);
        assert!(!t.is_alive("lastfm"));
        t.set_eepy(Some(EepyInfo::default()));
    }

}

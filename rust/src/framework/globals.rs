//! Process-wide mutable state: what `src/shared.py` keeps in module globals (PAUSED, toggles, cooldowns,
//! pending purge/kick tokens). Feature-private state does NOT belong here: use [`Globals::ext`], a typed
//! slot per feature, so adding a feature never edits this file.
use serde_json::{json, Value};
use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub fn now_secs() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// `UNPAUSE_WARMUP_TIMEOUT`.
pub const UNPAUSE_WARMUP_TIMEOUT_SECS: u64 = 30;
pub const TOGGLE_STATE_FILE: &str = "toggles.json";

/// The persisted switches (`save_toggles` / `load_toggles` write exactly these keys to `toggles.json`).
#[derive(Clone, Debug, PartialEq)]
pub struct Toggles {
    pub status_enabled: bool,
    pub steam_status_enabled: bool,
    pub daily_stats_enabled: bool,
    pub daily_review_poster_enabled: bool,
    pub eepy_poster_enabled: bool,
}

impl Default for Toggles {
    fn default() -> Self {
        Toggles { status_enabled: true, steam_status_enabled: true, daily_stats_enabled: true, daily_review_poster_enabled: true, eepy_poster_enabled: true }
    }
}

impl Toggles {
    /// Starting values from config.yaml (`status.enabled`, `steam_status.enabled`).
    pub fn from_config(cfg: &crate::config::Config) -> Self {
        Toggles { status_enabled: cfg.bool_at("status.enabled", true), steam_status_enabled: cfg.bool_at("steam_status.enabled", true), ..Default::default() }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "status_enabled": self.status_enabled,
            "steam_status_enabled": self.steam_status_enabled,
            "daily_stats_enabled": self.daily_stats_enabled,
            "daily_review_poster_enabled": self.daily_review_poster_enabled,
            "eepy_poster_enabled": self.eepy_poster_enabled,
        })
    }

    /// Every key defaults to true when absent, like `state.get(key, True)`.
    pub fn apply_json(&mut self, v: &Value) {
        let b = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(true);
        self.status_enabled = b("status_enabled");
        self.steam_status_enabled = b("steam_status_enabled");
        self.daily_stats_enabled = b("daily_stats_enabled");
        self.daily_review_poster_enabled = b("daily_review_poster_enabled");
        self.eepy_poster_enabled = b("eepy_poster_enabled");
    }
}

type Hook = Box<dyn Fn() + Send + Sync>;

#[derive(Default)]
pub struct Globals {
    paused: AtomicBool,
    paused_at: Mutex<Option<f64>>,
    unpause_warmup: AtomicBool,
    toggles: Mutex<Toggles>,
    cooldowns: Mutex<HashMap<String, f64>>,
    unpause_hooks: Mutex<Vec<Hook>>,
    ext: Mutex<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>,
}

impl Globals {
    pub fn new(toggles: Toggles) -> Self {
        Globals { toggles: Mutex::new(toggles), ..Default::default() }
    }

    // --- PAUSED -------------------------------------------------------------------------------------

    /// `shared.is_paused()`.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// `PAUSED_AT`: epoch seconds of the last pause, if paused through [`Globals::pause`].
    pub fn paused_at(&self) -> Option<f64> {
        *self.paused_at.lock().unwrap()
    }

    /// `/iz paws`: `PAUSED = True; PAUSED_AT = time.time()`.
    pub fn pause(&self) {
        *self.paused_at.lock().unwrap() = Some(now_secs());
        self.paused.store(true, Ordering::SeqCst);
    }

    /// `/iz unpaws`: `PAUSED = False`, then `_adjust_stalker_timeouts` (warm-up flag on, hooks run so stalkers
    /// reset their `last_activity`).
    pub fn unpause(&self) {
        self.paused.store(false, Ordering::SeqCst);
        *self.paused_at.lock().unwrap() = None;
        self.unpause_warmup.store(true, Ordering::SeqCst);
        for h in self.unpause_hooks.lock().unwrap().iter() {
            h();
        }
    }

    /// `settings.autostart: false` at startup: `PAUSED = True` (no PAUSED_AT, no warm-up).
    pub fn start_paused(&self) {
        self.paused.store(true, Ordering::SeqCst);
    }

    /// Stalkers register a hook that resets their `last_activity` on unpause.
    pub fn on_unpause(&self, f: impl Fn() + Send + Sync + 'static) {
        self.unpause_hooks.lock().unwrap().push(Box::new(f));
    }

    pub fn unpause_warmup(&self) -> bool {
        self.unpause_warmup.load(Ordering::SeqCst)
    }
    pub fn set_unpause_warmup(&self, v: bool) {
        self.unpause_warmup.store(v, Ordering::SeqCst);
    }

    // --- toggles ------------------------------------------------------------------------------------

    pub fn toggles(&self) -> Toggles {
        self.toggles.lock().unwrap().clone()
    }

    pub fn update_toggles(&self, f: impl FnOnce(&mut Toggles)) {
        f(&mut self.toggles.lock().unwrap());
    }

    /// `save_toggles()`; errors are logged, never raised.
    pub fn save_toggles(&self, path: &str) {
        let body = serde_json::to_string_pretty(&self.toggles().to_json()).unwrap_or_default();
        if let Err(e) = std::fs::write(path, body) {
            log::error!("Failed to save toggle state: {e}");
        }
    }

    /// `load_toggles()`: a missing file is a no-op; a bad one is logged and ignored.
    pub fn load_toggles(&self, path: &str) {
        let Ok(text) = std::fs::read_to_string(path) else { return };
        match serde_json::from_str::<Value>(&text) {
            Ok(v) => self.update_toggles(|t| t.apply_json(&v)),
            Err(e) => log::error!("Failed to load toggle state: {e}"),
        }
    }

    // --- cooldowns / pending tokens -----------------------------------------------------------------

    /// Rough bytes CPython would hold for `COOLDOWNS` (for the health monitor).
    pub fn held_bytes(&self) -> usize {
        use crate::features::groundskeeper::health_monitor::probe::pysize as py;
        let cd = self.cooldowns.lock().unwrap();
        let n = py::dict(cd.len()) + cd.keys().map(|k| py::string(k.len()) + py::FLOAT).sum::<usize>();
        n
    }

    /// `_cleanup_cooldowns`: drops entries older than an hour.
    pub fn cleanup_cooldowns(&self, now: f64) {
        self.cooldowns.lock().unwrap().retain(|_, t| now - *t <= 3600.0);
    }

    /// The `@cooldown(seconds)` decorator: `Err(message)` when the user is still cooling down, otherwise the
    /// cooldown is armed and `Ok(())` returned.
    pub fn check_cooldown(&self, user_id: &str, seconds: f64, now: f64) -> Result<(), String> {
        self.cleanup_cooldowns(now);
        let mut c = self.cooldowns.lock().unwrap();
        if let Some(prev) = c.get(user_id) {
            let elapsed = now - prev;
            if elapsed < seconds {
                return Err(format!("hey, you, SLOW DOWN!! try again in {}s.", (seconds - elapsed) as i64));
            }
        }
        c.insert(user_id.to_string(), now);
        Ok(())
    }

    // --- per-feature state --------------------------------------------------------------------------

    /// A typed slot owned by one feature: `app.globals.ext::<MyState>()` creates `MyState::default()` on
    /// first use and returns the same `Arc` afterwards. Put interior mutability (`Mutex`, atomics) inside.
    pub fn ext<T: Default + Send + Sync + 'static>(&self) -> Arc<T> {
        let mut m = self.ext.lock().unwrap();
        let any = m.entry(TypeId::of::<T>()).or_insert_with(|| Arc::new(T::default()) as Arc<dyn Any + Send + Sync>).clone();
        any.downcast::<T>().expect("ext slot type")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn pause_and_unpause_flow() {
        let g = Globals::default();
        assert!(!g.is_paused());
        g.start_paused();
        assert!(g.is_paused() && g.paused_at().is_none());
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        g.on_unpause(move || {
            n2.fetch_add(1, Ordering::SeqCst);
        });
        g.pause();
        assert!(g.paused_at().is_some());
        g.unpause();
        assert!(!g.is_paused() && g.paused_at().is_none());
        assert!(g.unpause_warmup());
        assert_eq!(n.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn toggles_roundtrip_like_test_state_py() {
        let dir = std::env::temp_dir().join(format!("ms-toggles-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("toggles.json");
        let path = path.to_str().unwrap();
        let g = Globals::default();
        g.update_toggles(|t| {
            t.daily_stats_enabled = false;
        });
        g.save_toggles(path);
        let g2 = Globals::default();
        g2.load_toggles(path);
        let t = g2.toggles();
        assert!(!t.daily_stats_enabled && t.status_enabled);
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(saved["eepy_poster_enabled"], true);
        assert_eq!(saved.as_object().unwrap().len(), 5);
    }

    #[test]
    fn missing_or_corrupt_toggle_file_is_a_noop() {
        let g = Globals::default();
        g.load_toggles("/nonexistent/toggles.json");
        assert_eq!(g.toggles(), Toggles::default());
        let p = std::env::temp_dir().join(format!("ms-bad-toggles-{}.json", std::process::id()));
        std::fs::write(&p, "not json").unwrap();
        g.load_toggles(p.to_str().unwrap());
        assert_eq!(g.toggles(), Toggles::default());
    }

    #[test]
    fn cooldown_blocks_then_expires() {
        let g = Globals::default();
        assert!(g.check_cooldown("U1", 5.0, 100.0).is_ok());
        assert_eq!(g.check_cooldown("U1", 5.0, 102.0).unwrap_err(), "hey, you, SLOW DOWN!! try again in 3s.");
        assert!(g.check_cooldown("U2", 5.0, 102.0).is_ok());
        assert!(g.check_cooldown("U1", 5.0, 105.0).is_ok());
        g.cleanup_cooldowns(100.0 + 4000.0);
        assert!(g.check_cooldown("U1", 5.0, 4101.0).is_ok());
    }

    #[test]
    fn ext_slots_are_typed_and_shared() {
        #[derive(Default)]
        struct A(Mutex<i32>);
        #[derive(Default)]
        struct B(Mutex<i32>);
        let g = Globals::default();
        *g.ext::<A>().0.lock().unwrap() = 7;
        assert_eq!(*g.ext::<A>().0.lock().unwrap(), 7);
        assert_eq!(*g.ext::<B>().0.lock().unwrap(), 0);
    }

    #[test]
    fn toggles_start_from_config() {
        let cfg = crate::config::Config::from_str("status:\n  enabled: false\n").unwrap();
        let t = Toggles::from_config(&cfg);
        assert!(!t.status_enabled && t.steam_status_enabled);
    }
}

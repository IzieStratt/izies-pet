//! Package C shared state: what `src/shared.py` keeps in module globals for the channel features
//! (known ping-group members) plus the
//! `shared.py` helpers those features use. One `ChanState` lives in `Globals::ext`; get it with [`chan`].
use crate::framework::App;
use crate::slack::api::{paginate_items, Auth, SlackError};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

#[derive(Default)]
pub struct OnceLockInit(std::sync::OnceLock<()>);

pub fn now() -> f64 {
    crate::framework::globals::now_secs()
}

// --- config-derived constants ---------------------------------------------------------------------------

/// `IGNORE_BOTS_IN_AUTOJOIN`.
pub const IGNORE_BOTS_IN_AUTOJOIN: &[&str] = &["cobalt", "izies pet", "at-channel", "clicker", "junya", "ByteAtATime"];

// --- known ping-group members ------------------------------------------------------------------------------

pub type KnownMembers = HashMap<String, BTreeSet<String>>;

pub fn ping_group_state_path(app: &App) -> String {
    app.cfg.string_or("autojoin.ping_group_state_file", "ping_group_state.json")
}

/// `_load_known_ping_group_members` (None when missing/invalid; legacy flat list maps to PING_GROUP_ID).
pub fn load_known_ping_group_members(app: &App) -> Option<KnownMembers> {
    let path = ping_group_state_path(app);
    if !std::path::Path::new(&path).exists() {
        return None;
    }
    let text = std::fs::read_to_string(&path).map_err(|e| e.to_string());
    let payload: Value = match text.and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string())) {
        Ok(p) => p,
        Err(e) => {
            println!("[ping-group-monitor] Failed to load state from {path}: {e}");
            return None;
        }
    };
    let ids = |v: &Value| -> BTreeSet<String> { v.as_array().map(|a| a.iter().map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string())).collect()).unwrap_or_default() };
    match payload.get("known_ping_group_members") {
        Some(Value::Object(o)) => Some(o.iter().map(|(g, m)| (g.clone(), ids(m))).collect()),
        Some(Value::Array(_)) => Some(HashMap::from([(app.cfg.ping_group_id(), ids(&payload["known_ping_group_members"]))])),
        _ => None,
    }
}

/// `_save_known_ping_group_members`.
pub fn save_known_ping_group_members(app: &App, members: &KnownMembers) {
    let path = ping_group_state_path(app);
    let mut keys: Vec<&String> = members.keys().collect();
    keys.sort();
    let mut m = Map::new();
    for k in keys {
        m.insert(k.clone(), json!(members[k].iter().collect::<Vec<_>>()));
    }
    if let Err(e) = crate::state::save_json_atomic(&path, &json!({"known_ping_group_members": Value::Object(m)})) {
        println!("[ping-group-monitor] Failed to save state to {path}: {e}");
    }
}

/// A scheduled one-shot (a `threading.Timer`): cancelled by bumping/setting the flag.
#[derive(Clone, Default)]
pub struct TimerHandle(pub std::sync::Arc<AtomicBool>);

impl TimerHandle {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
    pub fn cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Default)]
pub struct ChanState {
    init: OnceLockInit,
    /// `shared._known_ping_group_members` (None until loaded).
    pub known_members: Mutex<Option<KnownMembers>>,
    /// `PING_GROUP_STATE`-style flag mirrored from `shared.GITHUB_STALKER_ENABLED` lives in `Globals`.
    pub _reserved: (),
}

/// The package C state, initialised from config on first use (Python did this at import time).
pub fn chan(app: &App) -> std::sync::Arc<ChanState> {
    let st = app.globals.ext::<ChanState>();
    st.init.0.get_or_init(|| {
    });
    st
}

// --- shared.py helpers ---------------------------------------------------------------------------------------

/// The client for reads that should use the user token when set (`shared.read_client()`).
pub fn read_auth(app: &App) -> Auth {
    if app.api.has_user_token() { Auth::User } else { Auth::Bot }
}

/// `shared._fetch_thread_messages`.
pub fn fetch_thread_messages(app: &App, auth: &Auth, channel_id: &str, thread_ts: &str) -> Result<Vec<Value>, SlackError> {
    paginate_items(&*app.api, auth, "conversations.replies", json!({"channel": channel_id, "ts": thread_ts, "limit": 200}), "messages", None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::TestApp;

    fn tmp(name: &str) -> String {
        let d = std::env::temp_dir().join(format!("ms-chan-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&d);
        d.to_str().unwrap().to_string()
    }

    #[test]
    fn known_members_legacy_list_maps_to_ping_group_id() {
        let p = tmp("pg.json");
        std::fs::write(&p, r#"{"known_ping_group_members": ["U2", "U1"]}"#).unwrap();
        let t = TestApp::new(&format!("slack:\n  hack-cuddle-ping_pinggroup_id: S1\nautojoin:\n  ping_group_state_file: {p}\n"), |_| {});
        let m = load_known_ping_group_members(&t.app).unwrap();
        assert_eq!(m["S1"].iter().cloned().collect::<Vec<_>>(), ["U1", "U2"]);
        save_known_ping_group_members(&t.app, &m);
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(raw["known_ping_group_members"]["S1"], json!(["U1", "U2"]));
    }
}

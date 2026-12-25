//! The ONE list of feature modules. Adding a feature = create `src/features/<name>.rs` (or a `<name>/mod.rs`)
//! exposing `pub fn register(reg: &mut Registry)`, then add one `pub mod` line and one `MODULES` line below.
use crate::framework::Registry;

pub mod core;
pub mod stalkers;
pub mod eepy;
pub mod scrobbler;
pub mod lostfm_push;
pub mod groundskeeper;
pub mod stalker_commands;
pub mod usergroup_lookup;
pub mod autojoin;
pub mod basic_commands;
pub mod chan_shared;
pub mod event_fallbacks;
pub mod removal_notification;
pub mod watchall;

pub type RegisterFn = fn(&mut Registry);

/// Registration order is the `/iz help` order and the order observers are started, so keep the Python
/// import order from `src/main_loop.py` when it matters.
pub const MODULES: &[(&str, RegisterFn)] = &[
    ("core", core::register),
    ("removal_notification", removal_notification::register),
    ("autojoin", autojoin::register),
    ("basic_commands", basic_commands::register),
    ("watchall", watchall::register),
    ("stalkers", stalkers::register),
    ("eepy", eepy::register),
    // modules without Python import-time registrations (main_loop / health monitor)
    ("scrobbler", scrobbler::register),
    ("lostfm_push", lostfm_push::register),
    ("governor", groundskeeper::governor::register),
    ("stalker_commands", stalker_commands::register),
    // main.py: event_fallbacks must stay last of the registering imports; health_monitor is imported after it
    ("event_fallbacks", event_fallbacks::register),
    ("health_monitor", groundskeeper::health_monitor::register),
];

/// Runs every module's `register` (what importing the Python modules did for their decorators).
pub fn register_all(reg: &mut Registry) {
    for (name, register) in MODULES {
        reg.set_module(name);
        register(reg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_names_are_unique() {
        let mut names: Vec<_> = MODULES.iter().map(|(n, _)| *n).collect();
        names.sort();
        let len = names.len();
        names.dedup();
        assert_eq!(names.len(), len);
    }
}

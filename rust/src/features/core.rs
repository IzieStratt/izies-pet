//! Process-level `/iz` commands that need nothing else: `restart` and `shutdown` (`commands/basic.py`).
use crate::framework::Registry;
use crate::framework::handoff;
use crate::slack::commands::register_host_commands;
use std::sync::Arc;

pub fn register(reg: &mut Registry) {
    register_host_commands(
        reg.iz_mut(),
        Arc::new(|| handoff::request_restart("/iz restart")),
        // SAFETY: signals only this process; `main` stops cleanly on SIGTERM.
        Arc::new(|| unsafe {
            libc::kill(libc::getpid(), libc::SIGTERM);
        }),
    );
    let globals = reg.app().globals.clone();
    crate::features::groundskeeper::health_monitor::probe::register_held_arc("src.shared", &globals, |g| g.held_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::TestApp;

    #[test]
    fn registers_restart_and_shutdown_for_the_admin() {
        let t = TestApp::new("slack:\n  userid: UADMIN\n", register);
        assert_eq!(t.iz_names(), ["restart", "shutdown"]);
        // a non-admin gets the denied message and nothing runs
        let r = t.slash("UOTHER", "C1", "restart");
        assert_eq!(r.texts(), ["nuh uh :stuck_out_tongue:"]);
    }
}

//! Restarting the bot itself: through its systemd unit when there is one, else by replacing the process.
//! Nothing here reboots or powers off the machine.
//!
//! All process spawning goes through [`CommandRunner`] so tests never touch the host.
use std::process::Command;

pub const SERVICE_NAME: &str = "izies-pet";

/// Exit code used for a deliberate "please start me again" exit. Non-zero so that `Restart=on-failure`
/// restarts it (the Rust unit has no `| logger` pipe, so systemd sees the real exit status).
pub const EXIT_RESTART: i32 = 75; // EX_TEMPFAIL

pub trait CommandRunner: Send + Sync {
    /// Runs `argv` and returns its exit code (None when killed by a signal), or Err when it could not spawn.
    fn run(&self, argv: &[&str]) -> std::io::Result<Option<i32>>;
    /// Replaces the current process image. Only returns on failure.
    fn exec_self(&self) -> std::io::Error;
}

pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run(&self, argv: &[&str]) -> std::io::Result<Option<i32>> {
        let (prog, args) = argv.split_first().ok_or_else(|| std::io::Error::other("empty command"))?;
        Ok(Command::new(prog).args(args).status()?.code())
    }

    #[cfg(unix)]
    fn exec_self(&self) -> std::io::Error {
        // the path recorded at start-up: once an update has swapped the binary, `current_exe()` names the old file
        crate::framework::handoff::exec_installed()
    }

    #[cfg(not(unix))]
    fn exec_self(&self) -> std::io::Error {
        std::io::Error::other("self-exec is unix only")
    }
}

/// The systemd unit this process runs under: `MS_SERVICE_NAME`, else the `*.service` name in
/// `/proc/self/cgroup` (so a `izies-pet-rust` unit restarts itself, not a plain `izies-pet`),
/// else [`SERVICE_NAME`].
pub fn service_name() -> String {
    if let Ok(n) = std::env::var("MS_SERVICE_NAME") {
        if !n.trim().is_empty() {
            return n.trim().trim_end_matches(".service").to_string();
        }
    }
    let cg = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    unit_from_cgroup(&cg).unwrap_or_else(|| SERVICE_NAME.to_string())
}

/// The `foo` of the last `.../foo.service` path component in a cgroup listing.
pub fn unit_from_cgroup(cgroup: &str) -> Option<String> {
    cgroup.lines().find_map(|l| {
        let path = l.rsplit(':').next()?;
        let last = path.rsplit('/').find(|c| c.ends_with(".service"))?;
        let name = last.trim_end_matches(".service");
        (!name.is_empty() && !name.contains('@')).then(|| name.to_string())
    })
}

/// The restart commands to try, in order.
pub fn service_restart_attempts() -> Vec<Vec<String>> {
    let n = service_name();
    let v = |a: &[&str]| a.iter().map(|s| s.to_string()).chain([n.clone()]).collect::<Vec<_>>();
    vec![v(&["sudo", "-n", "systemctl", "restart"]), v(&["sudo", "systemctl", "restart"])]
}

/// Restart the systemd unit. Returns Ok(true) when one of the attempts exited 0.
pub fn restart_service(r: &dyn CommandRunner) -> bool {
    for attempt in service_restart_attempts() {
        let argv: Vec<&str> = attempt.iter().map(String::as_str).collect();
        match r.run(&argv) {
            Ok(Some(0)) => return true,
            Ok(code) => eprintln!("[restart] attempt {argv:?} failed: {code:?}"),
            Err(e) => eprintln!("[restart] attempt {argv:?} errored: {e}"),
        }
    }
    false
}

/// True when running under systemd (`INVOCATION_ID` is set for every unit process).
pub fn under_systemd() -> bool {
    std::env::var_os("INVOCATION_ID").is_some() || std::env::var_os("SYSTEMD_EXECPID").is_some()
}

#[derive(Debug, PartialEq, Eq)]
pub enum RestartOutcome {
    /// systemctl restarted the unit; this process is about to be killed by systemd.
    ServiceRestarted,
    /// Caller should `std::process::exit(code)`; systemd `Restart=` brings it back.
    ExitWith(i32),
    /// exec failed (carries the error text) and there was no systemd to fall back on.
    Failed(String),
}

/// Restart the bot itself, working with or without systemctl.
///
/// Order: under systemd, `systemctl restart` ; if that fails, or we are not
/// under systemd, `exec` the current executable in place (same as health_monitor `_restart_bot`; same pid, so a
/// unit keeps tracking it). If exec fails too and we are under systemd, ask the caller to exit with
/// [`EXIT_RESTART`] so `Restart=on-failure` handles it.
pub fn restart_self(r: &dyn CommandRunner, systemd: bool) -> RestartOutcome {
    if systemd && restart_service(r) {
        return RestartOutcome::ServiceRestarted;
    }
    let err = r.exec_self();
    if systemd {
        RestartOutcome::ExitWith(EXIT_RESTART)
    } else {
        RestartOutcome::Failed(err.to_string())
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    pub struct Fake {
        pub calls: Mutex<Vec<Vec<String>>>,
        pub codes: Mutex<Vec<Option<i32>>>,
        pub execs: Mutex<u32>,
    }
    impl CommandRunner for Fake {
        fn run(&self, argv: &[&str]) -> std::io::Result<Option<i32>> {
            self.calls.lock().unwrap().push(argv.iter().map(|s| s.to_string()).collect());
            let mut c = self.codes.lock().unwrap();
            Ok(if c.is_empty() { Some(0) } else { c.remove(0) })
        }
        fn exec_self(&self) -> std::io::Error {
            *self.execs.lock().unwrap() += 1;
            std::io::Error::other("fake exec")
        }
    }

    #[test]
    fn service_restart_falls_through_attempts() {
        let f = Fake::default();
        *f.codes.lock().unwrap() = vec![Some(1), Some(0)];
        assert!(restart_service(&f));
        let calls = f.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0], ["sudo", "-n", "systemctl", "restart", "izies-pet"]);
        assert_eq!(calls[1], ["sudo", "systemctl", "restart", "izies-pet"]);
    }

    #[test]
    fn unit_name_comes_from_the_cgroup() {
        assert_eq!(unit_from_cgroup("0::/system.slice/izies-pet-rust.service\n").as_deref(), Some("izies-pet-rust"));
        assert_eq!(unit_from_cgroup("0::/user.slice/user-1000.slice/session-3.scope\n"), None);
        assert_eq!(unit_from_cgroup("0::/\n"), None);
        assert_eq!(unit_from_cgroup("0::/system.slice/getty@tty1.service\n"), None);
    }

    #[test]
    fn service_restart_stops_at_first_success() {
        let f = Fake::default();
        assert!(restart_service(&f));
        assert_eq!(f.calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn service_restart_all_fail() {
        let f = Fake::default();
        *f.codes.lock().unwrap() = vec![Some(1), None, Some(5)];
        assert!(!restart_service(&f));
    }

    #[test]
    fn restart_self_prefers_systemctl_under_systemd() {
        let f = Fake::default();
        assert_eq!(restart_self(&f, true), RestartOutcome::ServiceRestarted);
        assert_eq!(*f.execs.lock().unwrap(), 0);
    }

    #[test]
    fn restart_self_without_systemd_execs() {
        let f = Fake::default();
        assert!(matches!(restart_self(&f, false), RestartOutcome::Failed(_)));
        assert_eq!(*f.execs.lock().unwrap(), 1);
        assert!(f.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn restart_self_exit_code_when_everything_fails_under_systemd() {
        let f = Fake::default();
        *f.codes.lock().unwrap() = vec![Some(1), Some(1), Some(1)];
        assert_eq!(restart_self(&f, true), RestartOutcome::ExitWith(EXIT_RESTART));
        assert_eq!(*f.execs.lock().unwrap(), 1);
    }

}

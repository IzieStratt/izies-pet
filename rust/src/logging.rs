//! Logging in Python's format: `%(asctime)s %(levelname)s [%(name)s] %(message)s` with
//! `datefmt="%Y-%m-%d %H:%M:%S"`, INFO and above, to stderr. Features log with
//! `log::info!(target: "izies-pet", ...)` (or plain `log::info!`, whose target is the module path);
//! the logger name printed is the target. Chatty HTTP crates are held at WARNING unless under systemd
//! (shared.py does the same for httpx/httpcore).
use log::{Level, LevelFilter, Log, Metadata, Record};

/// The default logger name (`logging.getLogger("izies-pet")`).
pub const LOGGER_NAME: &str = "izies-pet";

pub fn level_name(l: Level) -> &'static str {
    match l {
        Level::Error => "ERROR",
        Level::Warn => "WARNING",
        Level::Info => "INFO",
        Level::Debug | Level::Trace => "DEBUG",
    }
}

/// One formatted line without the trailing newline.
pub fn format_line(asctime: &str, level: Level, name: &str, message: &str) -> String {
    format!("{asctime} {} [{name}] {message}", level_name(level))
}

pub fn asctime_now() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

pub struct PyLogger {
    quiet_http: bool,
}

impl Log for PyLogger {
    fn enabled(&self, m: &Metadata) -> bool {
        if self.quiet_http {
            let t = m.target();
            if (t.starts_with("reqwest") || t.starts_with("hyper") || t.starts_with("rustls") || t.starts_with("tungstenite") || t.starts_with("tokio_tungstenite")) && m.level() > Level::Warn {
                return false;
            }
        }
        m.level() <= Level::Info
    }
    fn log(&self, r: &Record) {
        if self.enabled(r.metadata()) {
            eprintln!("{}", format_line(&asctime_now(), r.level(), r.target(), &r.args().to_string()));
        }
    }
    fn flush(&self) {}
}

/// Installs the logger (idempotent: a second call is ignored).
pub fn init(under_systemd: bool) {
    let _ = log::set_boxed_logger(Box::new(PyLogger { quiet_http: !under_systemd }));
    log::set_max_level(LevelFilter::Info);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_matches_the_python_format() {
        assert_eq!(format_line("2026-01-02 03:04:05", Level::Warn, "izies-pet", "hi"), "2026-01-02 03:04:05 WARNING [izies-pet] hi");
        assert_eq!(format_line("t", Level::Info, "x", "m"), "t INFO [x] m");
        assert_eq!(format_line("t", Level::Error, "x", "m"), "t ERROR [x] m");
    }

    #[test]
    fn asctime_shape() {
        let s = asctime_now();
        assert_eq!(s.len(), 19);
        assert_eq!(&s[4..5], "-");
        assert_eq!(&s[13..14], ":");
    }

    #[test]
    fn debug_is_filtered_and_http_chatter_is_quiet_off_systemd() {
        let l = PyLogger { quiet_http: true };
        let m = |lvl, t| Metadata::builder().level(lvl).target(t).build();
        assert!(l.enabled(&m(Level::Info, "izies-pet")));
        assert!(!l.enabled(&m(Level::Debug, "izies-pet")));
        assert!(!l.enabled(&m(Level::Info, "reqwest::connect")));
        assert!(l.enabled(&m(Level::Warn, "reqwest::connect")));
        assert!(PyLogger { quiet_http: false }.enabled(&m(Level::Info, "reqwest::connect")));
    }
}

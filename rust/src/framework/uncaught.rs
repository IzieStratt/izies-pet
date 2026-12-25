//! Python exceptions that nothing in the bot catches. Where Python raises one (an `AttributeError` on a tokens
//! file that is not an object, a `TypeError`, ...) the Rust port unwinds with a [`PyException`] payload, so the
//! same things happen as in Python:
//!
//! * every `except (A, B)` that does not list the class is skipped (Rust code reports ordinary failures through
//!   `Result`, so only callers whose Python has a broad `except Exception` call [`catch`]);
//! * the listener, observer or thread that was running ends, and its failure line is the one Python prints:
//!   Bolt's `Failed to run listener function (error: ...)` plus a traceback for `/iz`, actions, views, shortcuts
//!   and events, `[event-observer] module.name failed: ...` for observers, and `Exception in thread NAME:` for a
//!   thread (see [`report`]);
//! * a traceback ends with `Class: message`, the line the health monitor reads (frames are given by the raiser
//!   for the innermost call only: Python's outer frames cannot be reproduced).
use std::any::Any;
use std::panic::UnwindSafe;
use std::sync::Once;

/// What `raise X(msg)` carries.
#[derive(Clone, Debug, PartialEq)]
pub struct PyException {
    pub class: &'static str,
    /// `str(exception)`.
    pub message: String,
    /// The innermost traceback frame: (file, line, function, source line).
    pub frame: Option<(&'static str, u32, &'static str, &'static str)>,
}

impl PyException {
    pub fn new(class: &'static str, message: impl Into<String>) -> PyException {
        PyException { class, message: message.into(), frame: None }
    }
    pub fn at(mut self, file: &'static str, line: u32, func: &'static str, code: &'static str) -> PyException {
        self.frame = Some((file, line, func, code));
        self
    }
    /// The `Traceback (most recent call last):` block as Python prints it.
    pub fn traceback(&self) -> String {
        let mut out = String::from("Traceback (most recent call last):\n");
        if let Some((file, line, func, code)) = self.frame {
            out.push_str(&format!("  File \"{file}\", line {line}, in {func}\n    {code}\n"));
        }
        out.push_str(&format!("{}: {}", self.class, self.message));
        out
    }
}

static HOOK: Once = Once::new();

/// Keeps the default panic message (`thread '..' panicked at ...`) off the log for a [`PyException`]: Python
/// prints a traceback instead, which [`report`] writes.
fn install_hook() {
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if info.payload().downcast_ref::<PyException>().is_none() {
                previous(info);
            }
        }));
    });
}

/// `raise` an uncaught exception: unwinds up to whatever [`report`]s or [`catch`]es it.
pub fn raise(e: PyException) -> ! {
    install_hook();
    std::panic::panic_any(e)
}

/// The exception inside a caught panic payload, if it is one of ours.
pub fn of(payload: &(dyn Any + Send)) -> Option<&PyException> {
    payload.downcast_ref::<PyException>()
}

/// `str(error)` of a panic payload: the exception's message, or the panic text for a bug of ours.
pub fn message_of(payload: &(dyn Any + Send)) -> String {
    match of(payload) {
        Some(e) => e.message.clone(),
        None => payload.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| payload.downcast_ref::<String>().cloned()).unwrap_or_default(),
    }
}

/// Python's `try: f() except Exception as error:`: `Err(str(error))` when `f` raised a [`PyException`]; any other
/// panic (a bug in this port) keeps unwinding.
pub fn catch<T>(f: impl FnOnce() -> T + UnwindSafe) -> Result<T, String> {
    match std::panic::catch_unwind(f) {
        Ok(v) => Ok(v),
        Err(p) => match of(&*p) {
            Some(e) => Err(e.message.clone()),
            None => std::panic::resume_unwind(p),
        },
    }
}

/// How the framework logs an exception that ended a listener (`bolt`) or a thread.
pub enum Where<'a> {
    /// A Bolt listener (`/iz`, action, view, shortcut, event): `slack_bolt.App` logs the failure with a traceback.
    Bolt,
    /// A `shared.on_event` observer: `print(f"[event-observer] {module}.{name} failed: {error}")`.
    Observer(&'a str),
    /// A `threading.Thread`: `threading.excepthook` prints `Exception in thread NAME:` and the traceback.
    Thread(&'a str),
}

/// Writes what Python logs for `e` ending a listener or thread. Returns false for a payload that is not a
/// [`PyException`] (the caller keeps its own message for those).
pub fn report(payload: &(dyn Any + Send), at: Where) -> bool {
    let Some(e) = of(payload) else { return false };
    match at {
        Where::Bolt => log::error!("[slack_bolt.App] Failed to run listener function (error: {})\n{}", e.message, e.traceback()),
        Where::Observer(label) => println!("[event-observer] {label} failed: {}", e.message),
        Where::Thread(name) => eprintln!("Exception in thread {name}:\n{}", e.traceback()),
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catch_gives_str_of_the_exception_and_lets_other_panics_through() {
        let r = catch(|| raise(PyException::new("AttributeError", "'list' object has no attribute 'get'")));
        assert_eq!(r, Err("'list' object has no attribute 'get'".to_string()));
        assert_eq!(catch(|| 5), Ok(5));
        let bug = std::panic::catch_unwind(|| {
            let _ = catch(|| -> () { panic!("bug") });
        });
        assert!(bug.is_err());
    }

    #[test]
    fn traceback_ends_with_the_class_and_message() {
        let e = PyException::new("TypeError", "'int' object is not iterable").at("src/helpers/emoji_admin.py", 59, "_credentials", "for team in tokens.get(\"teams\") or []:");
        assert_eq!(e.traceback(), "Traceback (most recent call last):\n  File \"src/helpers/emoji_admin.py\", line 59, in _credentials\n    for team in tokens.get(\"teams\") or []:\nTypeError: 'int' object is not iterable");
    }
}

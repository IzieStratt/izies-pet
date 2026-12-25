//! Entry point: `.env`, logging, config, startup actions, feature registration, background loops, then the
//! Socket Mode loop until SIGINT (Python's `main_loop.main`).
use izies_pet::bootstrap;
use izies_pet::config::Config;
use izies_pet::framework::dispatch::{Dispatcher, RunMode, SeenEvents};
use izies_pet::framework::tasks::{TaskSet, TaskSpec};
use izies_pet::framework::{handoff, overlap, Ctx};
use izies_pet::secrets::{self, Secrets};
use izies_pet::slack::{socket, ws::WsTransport};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

fn main() {
    // before anything can swap the binary: a restart runs the install path, not whatever /proc/self/exe names later
    handoff::init();
    if std::env::args().nth(1).as_deref().is_some_and(|a| a == "--version" || a == "-V") {
        println!("{}", concat!("izies-pet ", env!("CARGO_PKG_VERSION")));
        return;
    }
    // load_dotenv() before anything reads the environment
    secrets::load_dotenv_with(".env", handoff::take_handoff_marker());
    izies_pet::memtrim::init();
    let secrets = Secrets::from_env();
    izies_pet::logging::init(secrets.under_systemd());
    // started by a running bot to take over from it side by side (see `framework::overlap`)
    let handover = overlap::take_handover_fd();
    let path = std::env::args().nth(1).unwrap_or_else(|| "config.yaml".to_string());
    // when taking over, this is only a check: config is read again once the old process has exited
    let cfg = match Config::load(&path) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("config error: {e}");
            std::process::exit(1);
        }
    };
    log::info!("loaded {path}: timezone={}", cfg.timezone_name());
    for s in cfg.unknown_sections() {
        log::warn!("config.yaml section `{s}` has no consumer in the Rust port");
    }
    let Some(app_token) = secrets.slack_app_token().map(str::to_owned) else {
        eprintln!("SLACK_APP_TOKEN is not set. Put it in .env (see AGENTS.md)");
        std::process::exit(1);
    };
    if secrets.slack_bot_token().is_none() {
        eprintln!("SLACK_BOT_TOKEN is not set. Put it in .env (see AGENTS.md)");
        std::process::exit(1);
    }
    if cfg.admin_user().is_empty() {
        log::warn!("slack.admin_user and slack.userid are empty in {path}: nobody can use the admin commands");
    }

    // One current-thread runtime, driven by this thread: it only runs the socket loop, the `/iz` responders and the DNS
    // lookups on a small blocking pool whose threads exit a second after use (the feature loops are their own threads).
    let rt = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(2)
        .thread_keep_alive(std::time::Duration::from_secs(1))
        .enable_all()
        .build()
        .expect("tokio runtime");
    let _guard = rt.enter();
    let transport = WsTransport::new(app_token);
    let ending = match handover {
        Some(link) => take_over(&rt, &transport, link, path, secrets),
        None => {
            let started = match start_app(cfg, secrets) {
                Ok(s) => s,
                Err(code) => std::process::exit(code),
            };
            let live = go(&rt, started, &[]);
            println!("Starting Slack bot...");
            rt.block_on(async {
                let mut signals = Signals::new();
                let socket: SocketFut<'_> = Box::pin(socket::run(&transport, &*live.dispatcher, socket::RETRY_DELAY, None));
                serve_until_stop(socket, &mut signals, &live, None).await
            })
        }
    };
    match ending {
        Ending::Exit => {}
        Ending::Exec => {
            println!("[handoff] starting {}", handoff::exe().display());
            let e = handoff::exec_installed();
            eprintln!("[handoff] could not start the new binary: {e}");
            // under systemd, a failure exit makes `Restart=on-failure` start the unit again
            std::process::exit(if izies_pet::host::under_systemd() { izies_pet::host::EXIT_RESTART } else { 1 });
        }
        Ending::HandedOver(link) => {
            println!("[handover] this process is done; the new one carries on");
            handoff::restore_stdio_for_exit();
            // the new process starts loading state when this closes, which only happens once the whole process
            // (every thread that could still write a file) has exited
            let _open_until_exit = link;
            // systemd ignores how a process that isn't the main one exits, so this is a plain exit normally; but if
            // a late MAINPID message made this process the main one again, a failure exit restarts the unit (a clean
            // exit of the main process would stop it, and the new process with it)
            std::process::exit(izies_pet::host::EXIT_RESTART);
        }
    }
}

/// The app, built but not started.
struct Started {
    app: Ctx,
    dispatcher: Arc<Dispatcher>,
    specs: Vec<TaskSpec>,
}

/// The running app.
struct Live {
    app: Ctx,
    dispatcher: Arc<Dispatcher>,
    tasks: TaskSet,
}

/// Builds the app from `cfg`. Must run inside the runtime context. Err: the exit code.
fn start_app(cfg: Config, secrets: Secrets) -> Result<Started, i32> {
    let app = bootstrap::build_app(cfg, secrets);
    bootstrap::apply_autostart(&app);
    // Python defines load_toggles()/save_toggles() but never calls them, so toggles.json is not read at startup.
    let (dispatcher, specs) = bootstrap::assemble(&app, RunMode::Threads);
    Ok(Started { app, dispatcher, specs })
}

/// Starts the loops. `seen`: event ids the previous process handled (a handover), so repeats are skipped.
fn go(rt: &tokio::runtime::Runtime, s: Started, seen: &[String]) -> Live {
    s.app.globals.ext::<SeenEvents>().import(seen);
    let tasks = TaskSet::start(s.specs, &s.app.shutdown, &s.app.globals);
    // idle housekeeping: return free heap and unmap untouched code pages once startup has settled, then every 2 s
    rt.spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        loop {
            izies_pet::memtrim::release();
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    });
    Live { app: s.app, dispatcher: s.dispatcher, tasks }
}

type SocketFut<'a> = Pin<Box<dyn Future<Output = ()> + 'a>>;

/// How the process ends.
enum Ending {
    Exit,
    /// Replace this process with the installed binary (an in-place restart).
    Exec,
    /// A new process has taken over: exit, keeping the link to it open until then.
    HandedOver(std::os::unix::net::UnixStream),
}

/// Runs `fut` while still serving Slack on `socket`.
async fn serving<T>(socket: &mut SocketFut<'_>, socket_live: &mut bool, fut: impl Future<Output = T>) -> T {
    tokio::pin!(fut);
    loop {
        tokio::select! {
            _ = socket.as_mut(), if *socket_live => *socket_live = false,
            v = &mut fut => return v,
        }
    }
}

/// Runs `f` on a thread of its own (inside the runtime context), so the runtime keeps serving Slack meanwhile.
async fn on_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let handle = tokio::runtime::Handle::current();
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _g = handle.enter();
        let _ = tx.send(f());
    });
    rx.await.expect("the worker thread ended without an answer")
}

/// Serves Slack until a stop, a restart or a handover; `preset`: a signal that already arrived.
async fn serve_until_stop(mut socket: SocketFut<'_>, signals: &mut Signals, live: &Live, preset: Option<&'static str>) -> Ending {
    let mut socket_live = true;
    let mut stop = match preset {
        Some(s) => Stop::Signal(s),
        None => loop {
            let s = tokio::select! {
                _ = socket.as_mut(), if socket_live => { socket_live = false; Stop::SocketEnded }
                s = signals.next() => Stop::Signal(s),
                _ = handoff::restart_wanted() => Stop::Restart,
            };
            if s == Stop::Restart && live.app.cfg.setting_bool("gapless_update", true) {
                match try_handover(&mut socket, &mut socket_live, signals).await {
                    Handover::Done(link) => return finish_handover(socket, signals, live, link).await,
                    Handover::Failed(why) => {
                        println!("[handover] the new binary didn't take over, so this one carries on: {why}");
                        handoff::cancel_restart();
                        continue;
                    }
                    Handover::Unavailable(why) => {
                        println!("[handover] restarting in place instead of side by side: {why}");
                        break Stop::Restart;
                    }
                    Handover::Signal(s) => break Stop::Signal(s),
                }
            }
            break s;
        },
    };
    // Keep serving Slack while the background loops stop and running work finishes, so nothing is cut off.
    // Only work that started before this point is waited for: events keep arriving while the bot drains.
    println!("[handoff] {}: finishing running work first (up to {} s)", stop.label(), handoff::DRAIN_LIMIT.as_secs());
    handoff::cut_over();
    live.app.shutdown.trigger();
    let all_done = || live.tasks.running().is_empty() && handoff::started_before_cut_over() == 0;
    let drain = handoff::drain(handoff::DRAIN_LIMIT, all_done);
    tokio::pin!(drain);
    let mut hurry = false;
    let finished = loop {
        tokio::select! {
            _ = socket.as_mut(), if socket_live => socket_live = false,
            d = &mut drain => break d,
            s = signals.next() => {
                // a stop during a restart's drain wins: systemd asked the bot to stop, not to start again
                if stop == Stop::Restart {
                    println!("[handoff] {s} while restarting: stopping instead");
                    stop = Stop::Signal(s);
                } else {
                    // a second signal means stop now
                    hurry = true;
                    break false;
                }
            }
        }
    };
    if !finished {
        println!(
            "[handoff] stopping with work still running: loops {:?}, {} handler run(s), replies or update checks",
            live.tasks.running(),
            handoff::started_before_cut_over()
        );
    }
    // Close the Slack connection, then let replies and handlers that were already on their way finish, still
    // watching for a stop: a signal here means the bot stops instead of starting the new binary.
    drop(socket);
    if !hurry {
        tokio::select! {
            _ = handoff::drain(std::time::Duration::from_secs(5), || handoff::in_flight() == 0) => {}
            s = signals.next() => {
                if stop == Stop::Restart {
                    println!("[handoff] {s} while restarting: stopping instead");
                    stop = Stop::Signal(s);
                }
            }
        }
    }
    if stop == Stop::Restart {
        Ending::Exec
    } else {
        Ending::Exit
    }
}

enum Handover {
    /// The new process is systemd's main process and has been told to go ahead.
    Done(std::os::unix::net::UnixStream),
    /// It didn't take over; it has been stopped and this process is still the main one.
    Failed(String),
    /// Side by side isn't possible here (no `NotifyAccess=all`, not under systemd...).
    Unavailable(String),
    /// A stop arrived first; the new process has been stopped.
    Signal(&'static str),
}

/// The old process's side of a gapless restart (see `framework::overlap`): start the new binary, keep serving
/// until it has connected, make it systemd's main process, then tell it to go ahead.
async fn try_handover(socket: &mut SocketFut<'_>, socket_live: &mut bool, signals: &mut Signals) -> Handover {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let unit = match serving(socket, socket_live, on_thread(overlap::check_unit)).await {
        Ok(u) => u,
        Err(e) => return Handover::Unavailable(e),
    };
    let spawned = match overlap::spawn_new() {
        Ok(s) => s,
        Err(e) => return Handover::Failed(format!("it couldn't be started: {e}")),
    };
    let mut child = spawned.child;
    let pid = child.id();
    let me = std::process::id();
    let stream = spawned.link.set_nonblocking(true).and_then(|_| tokio::net::UnixStream::from_std(spawned.link));
    let mut stream = match stream {
        Ok(s) => s,
        Err(e) => {
            overlap::stop_child(&mut child);
            return Handover::Failed(format!("couldn't talk to it: {e}"));
        }
    };
    println!("[handover] started the new binary as pid {pid}; this one keeps serving until it has connected to Slack (up to {} s)", overlap::CONNECT_LIMIT.as_secs());
    enum Step {
        Go,
        Fail(String),
        Sig(&'static str),
    }
    let step = {
        let (r, mut w) = stream.split();
        let mut lines = tokio::io::BufReader::new(r).lines();
        // 1. wait for it to connect, still serving
        let deadline = tokio::time::sleep(overlap::CONNECT_LIMIT);
        tokio::pin!(deadline);
        let connected = loop {
            tokio::select! {
                _ = socket.as_mut(), if *socket_live => *socket_live = false,
                s = signals.next() => break Step::Sig(s),
                _ = &mut deadline => break Step::Fail(format!("it didn't connect to Slack within {} s", overlap::CONNECT_LIMIT.as_secs())),
                l = lines.next_line() => match l {
                    Ok(Some(t)) if t == "connected" => break Step::Go,
                    Ok(Some(_)) => {}
                    _ => break Step::Fail("it exited before connecting to Slack (its error is in the log just above)".into()),
                },
            }
        };
        match connected {
            Step::Go => {
                // 2. make it systemd's main process, confirmed with systemctl
                let u = unit.clone();
                match serving(socket, socket_live, on_thread(move || overlap::hand_over(&u, pid))).await {
                    Ok(()) => Step::Go,
                    Err(why) => {
                        // systemd may have taken the new pid after all: whichever is the main process now gives
                        // it back to this one (the other's message is ignored), then check again
                        let mut back = false;
                        if w.write_all(format!("reclaim {me}\n").as_bytes()).await.is_ok() {
                            let wait = tokio::time::timeout(std::time::Duration::from_secs(8), async {
                                loop {
                                    match lines.next_line().await {
                                        Ok(Some(t)) if t == "reclaimed" => return true,
                                        Ok(Some(_)) => {}
                                        _ => return false,
                                    }
                                }
                            });
                            back = serving(socket, socket_live, wait).await.unwrap_or(false);
                        }
                        let u = unit.clone();
                        let now = serving(socket, socket_live, on_thread(move || {
                            let _ = overlap::notify(&format!("MAINPID={me}"));
                            overlap::main_pid(&u)
                        }))
                        .await;
                        match now {
                            Ok(p) if p == me => Step::Fail(format!("systemd didn't take it as the service's main process ({why})")),
                            // it did switch, just late: go ahead
                            Ok(p) if p == pid => Step::Go,
                            other => Step::Fail(format!("systemd didn't confirm it as the main process ({why}), and then {}", match other {
                                Ok(p) => format!("reported pid {p} as the main process"),
                                Err(e) => format!("couldn't be asked again: {e}"),
                            } + if back { "" } else { " (it didn't answer)" })),
                        }
                    }
                }
            }
            other => other,
        }
    };
    let step = match step {
        // 3. tell it to go ahead
        Step::Go => match stream.write_all(b"commit\n").await {
            Ok(()) => Step::Go,
            Err(e) => {
                // systemd already tracks the child, which is gone: make this process the main one again
                let u = unit.clone();
                let back = serving(socket, socket_live, on_thread(move || overlap::take_back(&u))).await;
                Step::Fail(format!("it stopped just as it was taking over ({e}){}", match back {
                    Ok(()) => String::new(),
                    Err(w) => format!(", and systemd couldn't be given this process back as the main one: {w}"),
                }))
            }
        },
        other => other,
    };
    match step {
        Step::Go => match keep_open(&stream) {
            Ok(link) => Handover::Done(link),
            // the new process has been told to go ahead and starts loading state when the link closes, which it
            // does when this function returns: exit now, so nothing here can write a file after that (never expected)
            Err(e) => {
                println!("[handover] could not keep the link to the new process ({e}): exiting at once");
                handoff::restore_stdio_for_exit();
                std::process::exit(0);
            }
        },
        Step::Fail(why) => {
            overlap::stop_child(&mut child);
            Handover::Failed(why)
        }
        Step::Sig(s) => {
            overlap::stop_child(&mut child);
            Handover::Signal(s)
        }
    }
}

/// After a handover: close the Slack connection (the new process gets everything from now on), let running work
/// finish, pass on the event ids this process has seen, and exit.
async fn finish_handover(socket: SocketFut<'_>, signals: &mut Signals, live: &Live, link: std::os::unix::net::UnixStream) -> Ending {
    use tokio::io::AsyncWriteExt;
    let limit = handoff::DRAIN_LIMIT + std::time::Duration::from_secs(5);
    println!("[handover] the new process has taken over: closing this Slack connection and finishing running work (up to {} s)", limit.as_secs());
    handoff::cut_over();
    live.app.shutdown.trigger();
    drop(socket);
    let drain = handoff::drain(limit, || live.tasks.running().is_empty() && handoff::in_flight() == 0);
    tokio::pin!(drain);
    let mut signalled = false;
    loop {
        tokio::select! {
            d = &mut drain => {
                if !d {
                    println!("[handover] exiting with work still running: loops {:?}, {} handler run(s) or replies", live.tasks.running(), handoff::in_flight());
                }
                break;
            }
            s = signals.next() => {
                if signalled {
                    println!("[handover] {s} again: exiting now");
                    break;
                }
                signalled = true;
                println!("[handover] {s}: finishing running work, then exiting");
            }
        }
    }
    let line = overlap::seen_line(&live.app.globals.ext::<SeenEvents>().export());
    // a copy that stays open until the process exits (the new process takes the end of file as the go-ahead)
    let keep = match link.try_clone() {
        Ok(k) => k,
        Err(e) => {
            println!("[handover] couldn't pass on the event ids: {e}");
            return Ending::HandedOver(link);
        }
    };
    match link.set_nonblocking(true).and_then(|_| tokio::net::UnixStream::from_std(link)) {
        Ok(mut s) => {
            if tokio::time::timeout(std::time::Duration::from_secs(5), s.write_all(line.as_bytes())).await.is_err() {
                println!("[handover] couldn't pass on the event ids in time");
            }
        }
        Err(e) => println!("[handover] couldn't pass on the event ids: {e}"),
    }
    Ending::HandedOver(keep)
}

/// A copy of the link that stays open after `stream` is dropped.
fn keep_open(stream: &tokio::net::UnixStream) -> std::io::Result<std::os::unix::net::UnixStream> {
    use std::os::fd::AsFd;
    Ok(std::os::unix::net::UnixStream::from(stream.as_fd().try_clone_to_owned()?))
}

/// The new process's side of a gapless restart: connect to Slack, hold or buffer what arrives until the old
/// process has handed over and exited, then load config and state, start, and handle what was buffered.
fn take_over(rt: &tokio::runtime::Runtime, transport: &WsTransport, link: std::os::unix::net::UnixStream, path: String, secrets: Secrets) -> Ending {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    #[cfg(unix)]
    let old_pid = std::os::unix::process::parent_id();
    #[cfg(not(unix))]
    let old_pid = 0;
    println!("[handover] taking over from pid {old_pid}: connecting to Slack next to it");
    let gate = Arc::new(overlap::Gate::new());
    rt.block_on(async {
        let mut signals = Signals::new();
        let mut socket: SocketFut<'_> = Box::pin(socket::run(transport, &*gate, socket::RETRY_DELAY, None));
        let mut socket_live = true;
        let stream = link.set_nonblocking(true).and_then(|_| tokio::net::UnixStream::from_std(link));
        let Ok(mut stream) = stream else {
            println!("[handover] couldn't talk to the old process: exiting, nothing was acked");
            std::process::exit(1);
        };
        let mut seen = Vec::new();
        let mut stop_after = None;
        {
            let (r, mut w) = stream.split();
            let mut lines = tokio::io::BufReader::new(r).lines();
            let mut told = false;
            let mut committed = false;
            let mut deadline = Some(tokio::time::Instant::now() + overlap::COMMIT_LIMIT);
            loop {
                let until = async {
                    match deadline {
                        Some(d) => tokio::time::sleep_until(d).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    _ = socket.as_mut(), if socket_live => socket_live = false,
                    _ = handoff::connected(), if !told => {
                        told = true;
                        let _ = w.write_all(b"connected\n").await;
                    }
                    l = lines.next_line() => match l {
                        Ok(Some(t)) if t == "commit" => {
                            gate.commit();
                            committed = true;
                            deadline = Some(tokio::time::Instant::now() + overlap::OLD_EXIT_LIMIT);
                            println!("[handover] the old process handed over: acking from now on, handling once it has exited");
                        }
                        Ok(Some(t)) if t.starts_with("seen ") => seen = overlap::parse_seen(&t).unwrap_or_default(),
                        Ok(Some(t)) if t.starts_with("reclaim ") => {
                            if let Ok(p) = t["reclaim ".len()..].trim().parse::<u32>() {
                                // accepted only if systemd made this process the main one
                                let _ = on_thread(move || overlap::notify(&format!("MAINPID={p}"))).await;
                            }
                            let _ = w.write_all(b"reclaimed\n").await;
                        }
                        Ok(Some(_)) => {}
                        // the old process has exited (its end only closes when the whole process is gone)
                        _ => {
                            if !committed {
                                println!("[handover] the old process exited before handing over: taking over now");
                                gate.commit();
                            }
                            break;
                        }
                    },
                    s = signals.next() => {
                        if !committed {
                            println!("[handover] {s} before the handover finished: exiting, nothing was acked");
                            std::process::exit(0);
                        }
                        println!("[handover] {s}: stopping once the old process has exited and what arrived meanwhile is handled");
                        stop_after = Some(s);
                    }
                    _ = until => {
                        if !committed {
                            println!("[handover] no go-ahead from the old process within {} s: exiting, nothing was acked", overlap::COMMIT_LIMIT.as_secs());
                            std::process::exit(1);
                        }
                        // it should have exited long ago; end it so its state writes can't race this process's
                        #[cfg(unix)]
                        if std::os::unix::process::parent_id() == old_pid {
                            println!("[handover] the old process is still running after {} s: ending it", overlap::OLD_EXIT_LIMIT.as_secs());
                            // SAFETY: a plain kill(2) of our parent, checked just above to still be the old process
                            unsafe { libc::kill(old_pid as i32, libc::SIGKILL) };
                        }
                        deadline = None;
                    }
                }
            }
        }
        drop(stream);
        // the old process is gone: nothing can write its state files any more
        println!("[handover] the old process has exited: loading config and state");
        // on its own thread: what arrived during the handover shouldn't wait for it
        std::thread::spawn(move || {
            if let Err(e) = overlap::settle_main_pid(old_pid) {
                println!("[handover] couldn't make systemd see this process as its own child ({e}): the next stop of the unit may kill it without letting work finish");
            }
        });
        let started = serving(&mut socket, &mut socket_live, on_thread(move || match Config::load(&path) {
            Ok(cfg) => start_app(cfg, secrets),
            Err(e) => {
                eprintln!("config error: {e}");
                Err(1)
            }
        }))
        .await;
        let started = match started {
            Ok(s) => s,
            Err(code) => std::process::exit(code),
        };
        let live = go(rt, started, &seen);
        let n = gate.go_live(live.dispatcher.clone());
        println!("[handover] running: handled {n} envelope(s) that arrived during the handover");
        serve_until_stop(socket, &mut signals, &live, stop_after).await
    })
}

#[derive(Clone, Copy, PartialEq)]
enum Stop {
    SocketEnded,
    Signal(&'static str),
    Restart,
}

impl Stop {
    fn label(self) -> &'static str {
        match self {
            Stop::SocketEnded => "Slack connection ended",
            Stop::Signal(s) => s,
            Stop::Restart => "restarting",
        }
    }
}

/// SIGTERM (`systemctl stop` / `restart`) and SIGINT (Ctrl-C), each with one listener kept for the whole run.
struct Signals {
    #[cfg(unix)]
    term: Option<tokio::signal::unix::Signal>,
}

impl Signals {
    fn new() -> Signals {
        Signals {
            #[cfg(unix)]
            term: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok(),
        }
    }

    /// The next SIGTERM or SIGINT.
    async fn next(&mut self) -> &'static str {
        #[cfg(unix)]
        let term = async {
            match self.term.as_mut() {
                Some(s) => {
                    s.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        #[cfg(not(unix))]
        let term = std::future::pending::<()>();
        tokio::select! {
            _ = term => "SIGTERM",
            _ = tokio::signal::ctrl_c() => "SIGINT",
        }
    }
}

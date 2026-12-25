//! `install()`'s stdout/stderr `_Tee` for a process whose output is not a Python object: fds 1 and 2 are replaced
//! by pipes, a pump thread per stream redacts what is written, passes it on to the original fd and feeds a
//! per-stream line parser (`_Tee.write`). Covers `println!`, `eprintln!`, the `log` crate and panic messages.
use super::Monitor;
use std::sync::Arc;

/// Pumps bytes from `read_fd` to `write_fd` until EOF. `on_chunk(text)` returns what to write for each chunk of
/// output and is also where the caller feeds its parser. Incomplete UTF-8 at a read boundary waits for the next read.
#[cfg(unix)]
pub fn pump(read_fd: i32, write_fd: i32, mut on_chunk: impl FnMut(&str) -> String) {
    let mut pending: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        // SAFETY: plain read(2) into our own buffer.
        let n = unsafe { libc::read(read_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if n <= 0 {
            break;
        }
        pending.extend_from_slice(&buf[..n as usize]);
        let valid = match std::str::from_utf8(&pending) {
            Ok(_) => pending.len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => pending.len(),
        };
        let chunk: Vec<u8> = pending.drain(..valid).collect();
        let text = String::from_utf8_lossy(&chunk).to_string();
        let out = on_chunk(&text);
        write_all(write_fd, out.as_bytes());
    }
    if !pending.is_empty() {
        let text = String::from_utf8_lossy(&pending).to_string();
        write_all(write_fd, on_chunk(&text).as_bytes());
    }
}

#[cfg(unix)]
fn write_all(fd: i32, mut data: &[u8]) {
    while !data.is_empty() {
        // SAFETY: plain write(2) from our own buffer.
        let n = unsafe { libc::write(fd, data.as_ptr() as *const libc::c_void, data.len()) };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        data = &data[n as usize..];
    }
}

/// The installed tee: the saved original descriptors and the pump threads.
pub struct Tee {
    #[cfg(unix)]
    saved: Vec<(i32, i32)>,
    handles: Vec<std::thread::JoinHandle<()>>,
}

impl Tee {
    /// Puts the original descriptors back (closing the pipes' write ends) and waits for the pumps to drain, so no
    /// output written just before shutdown is lost.
    pub fn uninstall(self) {
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        #[cfg(unix)]
        for (fd, saved) in &self.saved {
            // SAFETY: restoring descriptors this module saved.
            unsafe {
                libc::dup2(*saved, *fd);
            }
        }
        for h in self.handles {
            let _ = h.join();
        }
    }
}

/// A pipe whose ends stay out of an `exec`ed process.
#[cfg(unix)]
fn cloexec_pipe() -> Option<[i32; 2]> {
    let mut fds = [0i32; 2];
    // SAFETY: plain pipe creation into our own array.
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd"))]
    unsafe {
        if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
            return None;
        }
    }
    // SAFETY: as above; no other thread spawns processes this early in startup.
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd")))]
    unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return None;
        }
        libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
    }
    Some(fds)
}

/// Replaces `fd` (1 or 2) with a pipe and starts the pump thread.
#[cfg(unix)]
fn tee_fd(fd: i32, stream: usize, m: Arc<Monitor>, feed: bool) -> Option<((i32, i32), std::thread::JoinHandle<()>)> {
    // SAFETY: standard pipe/dup/dup2 sequence on descriptors we own. The saved original and the read end are
    // close-on-exec from the start, so an `exec`ed process never inherits them (see `handoff::before_exec`).
    let (saved, read_fd) = unsafe {
        let saved = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3);
        if saved < 0 {
            return None;
        }
        let Some(fds) = cloexec_pipe() else {
            libc::close(saved);
            return None;
        };
        // dup2 leaves the new fd 1/2 inheritable, as stdout/stderr should be
        if libc::dup2(fds[1], fd) < 0 {
            libc::close(fds[0]);
            libc::close(fds[1]);
            libc::close(saved);
            return None;
        }
        libc::close(fds[1]);
        (saved, fds[0])
    };
    let handle = std::thread::Builder::new().name(format!("health-tee-{fd}")).spawn(move || {
        pump(read_fd, saved, |text| {
            let out = m.redact(text);
            if feed {
                m.capture_stream(stream, text);
            }
            out
        });
    });
    let handle = match handle {
        Ok(h) => h,
        Err(_) => {
            // no reader: put the original stream back rather than leave a pipe that fills up and blocks
            // SAFETY: restoring and closing descriptors this function set up.
            unsafe {
                libc::dup2(saved, fd);
                libc::close(read_fd);
            }
            return None;
        }
    };
    {
        // An `exec` (a restart onto a new binary) ends the pump thread, so the new process must get the original
        // stream back, not a pipe that nobody reads any more (its output would block once the pipe filled up). If
        // the `exec` fails, the pipe goes back in, so this process keeps its redacted, monitored output.
        let spare = Arc::new(std::sync::atomic::AtomicI32::new(-1));
        let keep = spare.clone();
        crate::framework::handoff::before_exec(
            move || {
                // SAFETY: duplicating and restoring descriptors this function set up.
                unsafe {
                    keep.store(libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3), std::sync::atomic::Ordering::SeqCst);
                    libc::dup2(saved, fd);
                }
                // let the pump pass on what is still in the pipe (the last lines before the restart), briefly
                let until = std::time::Instant::now() + std::time::Duration::from_millis(200);
                loop {
                    let mut queued: libc::c_int = 0;
                    // SAFETY: FIONREAD into a local int on our own pipe.
                    let ok = unsafe { libc::ioctl(read_fd, libc::FIONREAD, &mut queued) } == 0;
                    if !ok || queued == 0 || std::time::Instant::now() >= until {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            },
            move || {
                let pipe_end = spare.swap(-1, std::sync::atomic::Ordering::SeqCst);
                if pipe_end >= 0 {
                    // SAFETY: putting back the pipe end saved just above.
                    unsafe {
                        libc::dup2(pipe_end, fd);
                        libc::close(pipe_end);
                    }
                }
            },
        );
    }
    crate::framework::handoff::set_original_stdio(fd, saved);
    Some(((fd, saved), handle))
}

/// `sys.stdout, sys.stderr = _Tee(sys.stdout), _Tee(sys.stderr)`; `feed` false only redacts (monitor disabled).
#[cfg(unix)]
pub fn install(m: &Arc<Monitor>, feed: bool) -> Option<Tee> {
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    let (a, b) = (tee_fd(1, 0, m.clone(), feed)?, tee_fd(2, 1, m.clone(), feed)?);
    Some(Tee { saved: vec![a.0, b.0], handles: vec![a.1, b.1] })
}

#[cfg(not(unix))]
pub fn install(_m: &Arc<Monitor>, _feed: bool) -> Option<Tee> {
    None
}

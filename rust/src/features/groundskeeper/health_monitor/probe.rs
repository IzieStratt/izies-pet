//! System probes (psutil in the Python) and the governor view, both behind traits so tests fake them.
use std::collections::HashMap;

/// The numbers one sample holds (`sample()`'s dict): bot_mb, cpu, sys_cpu, free_pct, free_mb, total_mb, disk_pct,
/// disk_free_gb, load, children, threads, uptime.
pub type Values = HashMap<String, f64>;

/// A direct child of the bot with its descendants (one entry of `_child_groups`).
#[derive(Clone, Debug, Default)]
pub struct ChildFamily {
    pub command: String,
    pub pids: Vec<u32>,
}

pub trait Probe: Send + Sync {
    /// `sample()`: the bot (itself plus every descendant) and the machine.
    fn sample(&self) -> Values;
    /// The bot's own command line (to recognise forked copies of itself).
    fn own_command(&self) -> String;
    /// Direct children, each with its own descendants.
    fn child_families(&self) -> Vec<ChildFamily>;
    /// `(cpu seconds, rss MB)` of one process; `None` when it is gone.
    fn process_usage(&self, pid: u32) -> Option<(f64, f64)>;
    /// `(native thread id, cpu seconds)` of the bot's own threads; empty where the OS can't say.
    fn thread_cpu(&self) -> Vec<(u64, f64)>;
    /// The name of a kernel thread (`/proc/self/task/<tid>/comm`: the `std::thread` name, cut to 15 bytes).
    fn thread_name(&self, _tid: u64) -> Option<String> {
        None
    }
    /// `terminate`, wait up to 3 s, then `kill` what is left.
    fn stop_processes(&self, pids: &[u32]);
    /// `_held_by_module`: rough MB held by each module's own long-lived data. Python-specific (module globals),
    /// so the real probe has nothing to report.
    fn held_by_module(&self) -> Vec<(String, f64)> {
        vec![]
    }
    /// `_restart_bot`: replace this process with a fresh copy of itself.
    fn restart_self(&self);
}

/// Data a feature holds long-term, reported like `_held_by_module` (module name, MB). Features call
/// [`register_held`] with the Python module name their data belonged to and a size estimate in MB.
static HELD: std::sync::Mutex<Vec<(String, Box<dyn Fn() -> f64 + Send + Sync>)>> = std::sync::Mutex::new(Vec::new());

pub fn register_held(module: &str, size_mb: impl Fn() -> f64 + Send + Sync + 'static) {
    HELD.lock().unwrap().push((module.to_string(), Box::new(size_mb)));
}

/// [`register_held`] for state owned by an `Arc`: the size is read through a `Weak`, so state that is dropped
/// (a test app, a rebuilt app) stops being reported instead of being kept alive by the registry.
pub fn register_held_arc<T: Send + Sync + 'static>(module: &str, state: &std::sync::Arc<T>, size_bytes: impl Fn(&T) -> usize + Send + Sync + 'static) {
    let weak = std::sync::Arc::downgrade(state);
    register_held(module, move || weak.upgrade().map_or(0.0, |s| mb(size_bytes(&s))));
}

/// Bytes to MB, as `_held_by_module` prints them.
pub fn mb(bytes: usize) -> f64 {
    bytes as f64 / 1024.0 / 1024.0
}

/// `sys.getsizeof` of the CPython 64-bit objects the Python scan summed (containers plus their items), so a
/// registered estimate reads like Python's number.
pub mod pysize {
    use serde_json::Value;

    /// `sys.getsizeof("x" * n)` for an ASCII string (non-ASCII is wider; the estimate counts one byte per char).
    pub fn string(n: usize) -> usize {
        41 + n
    }
    pub fn bytes(n: usize) -> usize {
        33 + n
    }
    pub const INT: usize = 28;
    pub const FLOAT: usize = 24;
    pub fn tuple(n: usize) -> usize {
        40 + 8 * n
    }
    pub fn list(n: usize) -> usize {
        56 + 8 * n
    }
    pub fn set(n: usize) -> usize {
        if n < 5 { 216 } else { 216 + n.next_power_of_two() * 4 * 16 }
    }
    /// A dict of `n` items (its table, not its keys and values).
    pub fn dict(n: usize) -> usize {
        if n == 0 {
            return 64;
        }
        let cap = (n * 3 / 2 + 1).next_power_of_two().max(8);
        64 + cap + cap * 2 / 3 * 24
    }
    /// A `json.load`ed value (booleans and `None` are singletons: free).
    pub fn json(v: &Value) -> usize {
        match v {
            Value::Null | Value::Bool(_) => 0,
            Value::Number(n) => if n.is_f64() { FLOAT } else { INT },
            Value::String(s) => string(s.chars().count()),
            Value::Array(a) => list(a.len()) + a.iter().map(json).sum::<usize>(),
            Value::Object(o) => dict(o.len()) + o.iter().map(|(k, v)| string(k.chars().count()) + json(v)).sum::<usize>(),
        }
    }
}

/// How features report long-lived data to the monitor (Python's `_held_by_module` found module-level containers
/// by itself; Rust cannot, so each feature that keeps a big cache or history says so once at registration):
///
/// ```ignore
/// health_monitor::probe::register_held("src.helpers.rss_feed", move || state.lock().unwrap().estimated_mb());
/// ```
///
/// `module` is the Python module name the data lived in (it picks the governor part, so the row is labelled like
/// Python's), `size_mb` an estimate of what `sys.getsizeof` would have summed (containers plus their items).
/// Only values of at least 1 MB are reported, like Python.
///
/// Registered sizes of at least 1 MB, `src.shared` first and the rest by name like the Python scan.
pub fn held_snapshot() -> Vec<(String, f64)> {
    let mut sums: Vec<(String, f64)> = Vec::new();
    for (m, f) in HELD.lock().unwrap().iter() {
        let mb = f();
        match sums.iter_mut().find(|(n, _)| n == m) {
            Some(e) => e.1 += mb,
            None => sums.push((m.clone(), mb)),
        }
    }
    let mut out: Vec<(String, f64)> = sums.into_iter().filter(|(_, mb)| *mb >= 1.0).collect();
    out.sort_by(|a, b| (a.0 != "src.shared", &a.0).cmp(&(b.0 != "src.shared", &b.0)));
    out
}

pub const NORMAL: u8 = 0;
pub const SLOWED: u8 = 1;
pub const PAUSED: u8 = 2;
pub const LEVELS: [&str; 3] = ["normal", "slowed", "paused"];

/// A snapshot of one `governor.Part`.
#[derive(Clone, Debug, Default)]
pub struct PartInfo {
    pub name: String,
    pub label: String,
    pub level: u8,
    pub since: f64,
    pub reason: String,
    pub trips: u32,
    pub pausable: bool,
}

/// What health_monitor needs from `governor.py` (implemented by `features::groundskeeper::governor`; see `set_governor`).
pub trait GovernorApi: Send + Sync {
    /// Every registered part (`governor.PARTS.values()`), in registration order.
    fn parts(&self) -> Vec<PartInfo>;
    fn part(&self, name: &str) -> Option<PartInfo> {
        self.parts().into_iter().find(|p| p.name == name)
    }
    /// `governor.limited()`.
    fn limited(&self) -> Vec<PartInfo> {
        self.parts().into_iter().filter(|p| p.level != NORMAL).collect()
    }
    fn set_level(&self, name: &str, level: u8, reason: &str);
    fn part_for_command(&self, command: &str, is_fork: bool) -> Option<String>;
    /// The part a native thread id was registered for (`_threads`).
    fn part_for_thread(&self, tid: u64) -> Option<String>;
    fn part_for_module(&self, module: &str) -> Option<String>;
    /// `part.relieve(reason)`: a narrower fix the part can try (check-emoji bans the one flooding it).
    fn relieve(&self, name: &str, reason: &str) -> Result<Option<String>, String>;
}

/// No parts at all (used until a governor is installed).
pub struct NoGovernor;

impl GovernorApi for NoGovernor {
    fn parts(&self) -> Vec<PartInfo> {
        vec![]
    }
    fn set_level(&self, _: &str, _: u8, _: &str) {}
    fn part_for_command(&self, _: &str, _: bool) -> Option<String> {
        None
    }
    fn part_for_thread(&self, _: u64) -> Option<String> {
        None
    }
    fn part_for_module(&self, _: &str) -> Option<String> {
        None
    }
    fn relieve(&self, _: &str, _: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
}

/// `_cpu_percent`: CPU % (of one core) a set of processes used since the last call; the first call returns 0.
#[derive(Default)]
pub struct CpuMeter {
    seen: HashMap<u32, f64>,
    at: Option<f64>,
}

impl CpuMeter {
    pub fn percent(&mut self, now: f64, totals: &[(u32, f64)]) -> f64 {
        let used: f64 = totals.iter().map(|(pid, t)| (t - self.seen.get(pid).copied().unwrap_or(0.0)).max(0.0)).sum();
        let previous = self.at;
        self.seen = totals.iter().copied().collect();
        self.at = Some(now);
        match previous {
            Some(p) if now > p => used / (now - p) * 100.0,
            _ => 0.0,
        }
    }
}

// --- the real probe: /proc on Linux ------------------------------------------------------------------------

/// `(utime + stime seconds, ppid, num_threads, starttime ticks)` from the text of `/proc/<pid>/stat`.
pub fn parse_stat(text: &str, ticks: f64) -> Option<(f64, u32, u64, u64)> {
    let rest = &text[text.rfind(')')? + 1..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    // f[0] state, f[1] ppid, ... f[11] utime, f[12] stime, ... f[17] num_threads, ... f[19] starttime
    let num = |i: usize| f.get(i).and_then(|s| s.parse::<u64>().ok());
    Some(((num(11)? + num(12)?) as f64 / ticks, num(1)? as u32, num(17)?, num(19)?))
}

pub fn parse_meminfo(text: &str) -> Option<(f64, f64)> {
    let kb = |key: &str| text.lines().find(|l| l.starts_with(key)).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse::<f64>().ok());
    Some((kb("MemTotal:")? * 1024.0, kb("MemAvailable:")? * 1024.0))
}

pub fn parse_cpu_line(text: &str) -> Option<(f64, f64)> {
    let line = text.lines().next()?;
    let v: Vec<f64> = line.split_whitespace().skip(1).filter_map(|s| s.parse().ok()).collect();
    if v.len() < 4 {
        return None;
    }
    let idle = v[3] + v.get(4).copied().unwrap_or(0.0);
    Some((v.iter().take(8).sum::<f64>(), idle))
}

/// `usage_usec` from the text of the cgroup's `cpu.stat`.
pub fn parse_usage_usec(text: &str) -> Option<u64> {
    text.lines().find_map(|l| l.strip_prefix("usage_usec ")?.trim().parse().ok())
}

/// How many CPUs the container may use: `cpu.max`'s quota/period, else the count in `cpuset.cpus.effective`, else the
/// machine's `os.cpu_count`.
pub fn cgroup_cpus(cpu_max: Option<&str>, cpuset: Option<&str>) -> f64 {
    let q: Vec<&str> = cpu_max.unwrap_or("").split_whitespace().collect();
    if let [quota, period] = q[..] {
        if let (Ok(a), Ok(b)) = (quota.parse::<f64>(), period.parse::<f64>()) {
            if a > 0.0 && b > 0.0 {
                return a / b;
            }
        }
    }
    let mut count = 0u64;
    for part in cpuset.unwrap_or("").trim().split(',') {
        let (lo, hi) = part.split_once('-').unwrap_or((part, part));
        if let (Ok(lo), Ok(hi)) = (lo.trim().parse::<u64>(), hi.trim().parse::<u64>()) {
            if hi >= lo {
                count += hi - lo + 1;
            }
        }
    }
    if count > 0 {
        return count as f64;
    }
    std::thread::available_parallelism().map(|n| n.get() as f64).unwrap_or(1.0)
}

/// Whether the text of a `/proc/<pid>/task/<tid>/stat` says the thread is running (state `R`).
pub fn is_running(stat: &str) -> bool {
    stat.rfind(')').map(|i| stat[i + 1..].split_whitespace().next() == Some("R")).unwrap_or(false)
}

pub struct ProcFs {
    meter: std::sync::Mutex<CpuMeter>,
    sys_prev: std::sync::Mutex<Option<(f64, f64)>>,
    /// `(seconds since start, usage_usec)` at the last sample.
    cg_prev: std::sync::Mutex<Option<(f64, u64)>>,
    cgroup: String,
    start: std::time::Instant,
}

impl Default for ProcFs {
    fn default() -> Self {
        ProcFs::with_cgroup("/sys/fs/cgroup")
    }
}

impl ProcFs {
    pub fn with_cgroup(path: &str) -> Self {
        ProcFs { meter: Default::default(), sys_prev: Default::default(), cg_prev: Default::default(), cgroup: path.into(), start: std::time::Instant::now() }
    }

    /// `_container_cpu`: % of all this container's CPUs used since the last call (cgroup `usage_usec` over wall
    /// time; the first call is 0); `None` where there is no cgroup `cpu.stat`.
    pub fn container_cpu(&self) -> Option<f64> {
        let usage = parse_usage_usec(&read(&format!("{}/cpu.stat", self.cgroup))?)?;
        let now = self.start.elapsed().as_secs_f64();
        let prev = self.cg_prev.lock().unwrap().replace((now, usage));
        Some(match prev {
            Some((t, u)) if now > t && usage >= u => {
                let cpus = cgroup_cpus(read(&format!("{}/cpu.max", self.cgroup)).as_deref(), read(&format!("{}/cpuset.cpus.effective", self.cgroup)).as_deref());
                ((usage - u) as f64 / 1e6 / (now - t) / cpus * 100.0).min(100.0)
            }
            _ => 0.0,
        })
    }

    /// `_runnable`: threads of this container in state R (the sampler itself not counted), from `cgroup.procs`;
    /// `None` where there is no cgroup.
    pub fn runnable(&self) -> Option<f64> {
        let procs = read(&format!("{}/cgroup.procs", self.cgroup))?;
        let mut running = 0u64;
        for pid in procs.split_whitespace() {
            let Ok(dir) = std::fs::read_dir(format!("/proc/{pid}/task")) else { continue };
            for tid in dir.flatten() {
                if read(&format!("/proc/{pid}/task/{}/stat", tid.file_name().to_string_lossy())).is_some_and(|s| is_running(&s)) {
                    running += 1;
                }
            }
        }
        Some(running.saturating_sub(1) as f64)
    }
}

fn ticks() -> f64 {
    // SAFETY: sysconf has no preconditions.
    let t = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if t > 0 { t as f64 } else { 100.0 }
}
fn page() -> f64 {
    // SAFETY: sysconf has no preconditions.
    let t = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if t > 0 { t as f64 } else { 4096.0 }
}

fn read(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

impl ProcFs {
    fn pids() -> Vec<(u32, u32)> {
        let Ok(dir) = std::fs::read_dir("/proc") else { return vec![] };
        dir.filter_map(|e| e.ok()).filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok()).filter_map(|pid| {
            let (_, ppid, _, _) = parse_stat(&read(&format!("/proc/{pid}/stat"))?, ticks())?;
            Some((pid, ppid))
        }).collect()
    }

    fn descendants(root: u32, all: &[(u32, u32)]) -> Vec<u32> {
        let mut out = vec![];
        let mut stack = vec![root];
        while let Some(p) = stack.pop() {
            for (pid, ppid) in all {
                if *ppid == p {
                    out.push(*pid);
                    stack.push(*pid);
                }
            }
        }
        out
    }

    fn rss_mb(pid: u32) -> Option<f64> {
        let s = read(&format!("/proc/{pid}/statm"))?;
        Some(s.split_whitespace().nth(1)?.parse::<f64>().ok()? * page() / 1024.0 / 1024.0)
    }

    fn command(pid: u32) -> String {
        read(&format!("/proc/{pid}/cmdline")).map(|s| s.trim_end_matches('\0').replace('\0', " ")).unwrap_or_default()
    }
}

impl Probe for ProcFs {
    fn sample(&self) -> Values {
        let me = std::process::id();
        let all = Self::pids();
        let mut pids = vec![me];
        pids.extend(Self::descendants(me, &all));
        let mut rss = 0.0;
        let mut totals = vec![];
        for pid in &pids {
            if let Some(mb) = Self::rss_mb(*pid) {
                rss += mb;
            }
            if let Some((t, ..)) = read(&format!("/proc/{pid}/stat")).and_then(|s| parse_stat(&s, ticks())) {
                totals.push((*pid, t));
            }
        }
        let now = self.start.elapsed().as_secs_f64();
        let cpu = self.meter.lock().unwrap().percent(now, &totals);
        let (total, avail) = read("/proc/meminfo").and_then(|t| parse_meminfo(&t)).unwrap_or((1.0, 1.0));
        // the previous reading is taken out first: a guard in the `match` head would still be held in the arm below,
        // which locks the same mutex again (a deadlock that froze the monitor on hosts without cgroup CPU stats)
        let sys_cpu = if let Some(c) = self.container_cpu() { c } else { let prev = self.sys_prev.lock().unwrap().take(); match (read("/proc/stat").and_then(|t| parse_cpu_line(&t)), prev) {
            (Some(now_), prev) => {
                *self.sys_prev.lock().unwrap() = Some(now_);
                match prev {
                    Some((pt, pi)) if now_.0 > pt => (1.0 - (now_.1 - pi) / (now_.0 - pt)) * 100.0,
                    _ => 0.0,
                }
            }
            _ => 0.0,
        } };
        let (disk_pct, disk_free_gb) = disk_usage();
        let load = self.runnable().unwrap_or_else(|| read("/proc/loadavg").and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok()).unwrap_or(0.0));
        let me_stat = read("/proc/self/stat").and_then(|s| parse_stat(&s, ticks()));
        let threads = me_stat.map(|s| s.2).unwrap_or(1) as f64;
        let uptime = match (me_stat, read("/proc/uptime").and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())) {
            (Some(s), Some(up)) => (up - s.3 as f64 / ticks()).max(0.0),
            _ => self.start.elapsed().as_secs_f64(),
        };
        let mut v = Values::new();
        for (k, x) in [
            ("bot_mb", rss), ("cpu", cpu), ("sys_cpu", sys_cpu), ("free_pct", avail / total * 100.0), ("free_mb", avail / 1024.0 / 1024.0),
            ("total_mb", total / 1024.0 / 1024.0), ("disk_pct", disk_pct), ("disk_free_gb", disk_free_gb), ("load", load),
            ("children", (pids.len() - 1) as f64), ("threads", threads), ("uptime", uptime),
        ] {
            v.insert(k.to_string(), x);
        }
        v
    }

    fn held_by_module(&self) -> Vec<(String, f64)> {
        held_snapshot()
    }

    fn own_command(&self) -> String {
        Self::command(std::process::id())
    }

    fn child_families(&self) -> Vec<ChildFamily> {
        let me = std::process::id();
        let all = Self::pids();
        all.iter().filter(|(_, ppid)| *ppid == me).map(|(pid, _)| {
            let mut pids = vec![*pid];
            pids.extend(Self::descendants(*pid, &all));
            ChildFamily { command: Self::command(*pid), pids }
        }).collect()
    }

    fn process_usage(&self, pid: u32) -> Option<(f64, f64)> {
        let (t, ..) = parse_stat(&read(&format!("/proc/{pid}/stat"))?, ticks())?;
        Some((t, Self::rss_mb(pid)?))
    }

    fn thread_name(&self, tid: u64) -> Option<String> {
        let n = read(&format!("/proc/self/task/{tid}/comm"))?;
        Some(n.trim_end().to_string())
    }

    fn thread_cpu(&self) -> Vec<(u64, f64)> {
        let Ok(dir) = std::fs::read_dir("/proc/self/task") else { return vec![] };
        dir.filter_map(|e| e.ok()).filter_map(|e| {
            let tid = e.file_name().to_str()?.parse::<u64>().ok()?;
            let (t, ..) = parse_stat(&read(&format!("/proc/self/task/{tid}/stat"))?, ticks())?;
            Some((tid, t))
        }).collect()
    }

    fn stop_processes(&self, pids: &[u32]) {
        let run = |sig: &str| {
            for p in pids {
                let _ = std::process::Command::new("kill").args([sig, &p.to_string()]).output();
            }
        };
        run("-TERM");
        let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < until && pids.iter().any(|p| std::path::Path::new(&format!("/proc/{p}")).exists()) {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        run("-KILL");
    }

    fn restart_self(&self) {
        // `os.execv(sys.executable, [sys.executable, "-u", *sys.argv])`: same pid, same service, same log pipe
        use crate::host::CommandRunner;
        let e = crate::host::SystemRunner.exec_self();
        println!("{} auto-recovery failed: {e}", super::TAG);
    }
}

fn disk_usage() -> (f64, f64) {
    let out = std::process::Command::new("df").args(["-Pk", "/"]).output().ok();
    let text = out.map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default();
    let line = text.lines().nth(1).unwrap_or("");
    let f: Vec<&str> = line.split_whitespace().collect();
    let kb = |i: usize| f.get(i).and_then(|s| s.parse::<f64>().ok());
    match (kb(1), kb(2), kb(3)) {
        (Some(_), Some(used), Some(avail)) if used + avail > 0.0 => (super::round_to(used / (used + avail) * 100.0, 1), avail / 1024.0 / 1024.0),
        (Some(total), _, Some(avail)) if total > 0.0 => (super::round_to((total - avail) / total * 100.0, 1), avail / 1024.0 / 1024.0),
        _ => (0.0, 0.0),
    }
}

/// [`GovernorApi`] over the process-wide `features::groundskeeper::governor` registry.
pub struct RealGovernor;

fn info(p: &crate::features::groundskeeper::governor::Part) -> PartInfo {
    let s = p.snapshot();
    PartInfo { name: p.name.clone(), label: p.label.clone(), level: s.level, since: s.since, reason: s.reason, trips: s.trips, pausable: p.pausable }
}

impl GovernorApi for RealGovernor {
    fn parts(&self) -> Vec<PartInfo> {
        crate::features::groundskeeper::governor::parts().iter().map(|p| info(p)).collect()
    }
    fn part(&self, name: &str) -> Option<PartInfo> {
        crate::features::groundskeeper::governor::get(name).map(|p| info(&p))
    }
    fn set_level(&self, name: &str, level: u8, reason: &str) {
        crate::features::groundskeeper::governor::set_level(name, level, reason);
    }
    fn part_for_command(&self, command: &str, is_fork: bool) -> Option<String> {
        crate::features::groundskeeper::governor::part_for_command(command, is_fork)
    }
    fn part_for_thread(&self, tid: u64) -> Option<String> {
        crate::features::groundskeeper::governor::part_for_tid(tid)
    }
    fn part_for_module(&self, module: &str) -> Option<String> {
        crate::features::groundskeeper::governor::part_for_module(module)
    }
    fn relieve(&self, name: &str, reason: &str) -> Result<Option<String>, String> {
        let Some(part) = crate::features::groundskeeper::governor::get(name) else { return Ok(None) };
        let f = part.relieve.lock().unwrap().clone();
        let Some(f) = f else { return Ok(None) };
        let reason = reason.to_string();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&reason))) {
            Ok(text) if !text.is_empty() => Ok(Some(text)),
            Ok(_) => Ok(None),
            Err(_) => Err("relief panicked".into()),
        }
    }
}

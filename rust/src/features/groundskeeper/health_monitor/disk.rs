//! Disk care: the groundskeeper looks after the bot's disk use as well as its CPU and memory.
//!
//! * Features hand it a cleaner with [`add_cleaner`] (check-emoji's pfp pictures folder, for one). The monitor's own
//!   cleaner, [`leftovers`], deletes files the bot leaves behind when it stops mid-write: `*.tmp` state writes,
//!   `quote_*.png` renders and a staged `<binary>.new` update, older than an hour, in the bot's folder and the
//!   binary's folder (plus `health_monitor.cleanup_dirs`). Under disk pressure it also deletes `*.corrupt` state
//!   backups older than a week. The rollback binary (`<binary>.prev`) and everything else are never touched.
//! * Every hour the cleaners run quietly.
//! * When the disk stays over `disk_percent` for `recover_after` samples and auto-recovery is on, they run "urgent"
//!   (each frees what it can, the pictures folder down to half its limit), and the health channel hears what was
//!   freed and how full the disk is now. If it is still over, the post lists the biggest things in the bot's folder,
//!   since the rest is for a person to decide. It tries again every 30 minutes while the disk stays over.
use super::probe::Values;
use super::recovery::RecoveryState;
use super::{blocks::v, Monitor, TAG};
use crate::framework::Ctx;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

/// Minutes between the quiet hourly cleanups, and between urgent ones while the disk stays full.
pub const ROUTINE_SECONDS: f64 = 3600.0;
pub const URGENT_SECONDS: f64 = 1800.0;
/// A leftover has to be this old before it counts as left behind.
const LEFTOVER_AGE: Duration = Duration::from_secs(3600);
const CORRUPT_AGE: Duration = Duration::from_secs(7 * 86400);
const MB: f64 = 1024.0 * 1024.0;

/// What a cleaner deleted.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Freed {
    pub files: usize,
    pub bytes: u64,
}

type CleanFn = Arc<dyn Fn(&Ctx, bool) -> Freed + Send + Sync>;

#[derive(Default)]
pub struct Cleaners(Mutex<Vec<(String, CleanFn)>>);

/// Extra folders the leftovers cleaner looks in; empty = the bot's folder and its binary's folder.
#[derive(Default)]
pub struct CleanupDirs(pub Mutex<Vec<PathBuf>>);

/// Lets the groundskeeper free disk space held by a feature. `clean(app, urgent)` deletes what that feature can do
/// without, more of it when `urgent` (the disk is over its limit), and says what it freed.
pub fn add_cleaner(app: &Ctx, label: &str, clean: impl Fn(&Ctx, bool) -> Freed + Send + Sync + 'static) {
    let c = app.globals.ext::<Cleaners>();
    let mut list = c.0.lock().unwrap();
    list.retain(|(l, _)| l != label);
    list.push((label.to_string(), Arc::new(clean)));
}

/// Runs every cleaner, the leftovers one first: (label, freed) for each.
pub fn run_cleaners(app: &Ctx, urgent: bool) -> Vec<(String, Freed)> {
    let mut out = vec![("leftover files".to_string(), leftovers(app, urgent))];
    let list: Vec<(String, CleanFn)> = app.globals.ext::<Cleaners>().0.lock().unwrap().clone();
    for (label, clean) in list {
        let freed = crate::framework::uncaught::catch(std::panic::AssertUnwindSafe(|| clean(app, urgent))).unwrap_or_else(|e| {
            println!("{TAG} disk cleaner {label} failed: {e}");
            Freed::default()
        });
        out.push((label, freed));
    }
    out
}

fn cleanup_dirs(app: &Ctx) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = app.globals.ext::<CleanupDirs>().0.lock().unwrap().clone();
    if dirs.is_empty() {
        dirs.push(PathBuf::from("."));
        if let Some(d) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
            dirs.push(d);
        }
        dirs.extend(app.cfg.str_list_at("health_monitor.cleanup_dirs").into_iter().filter(|d| !d.trim().is_empty()).map(PathBuf::from));
    }
    dirs
}

/// Whether `name` is a file the bot leaves behind (and how old it must be before it goes).
fn leftover_age(name: &str, exe_name: &str, urgent: bool) -> Option<Duration> {
    let quote = name.starts_with("quote_") && name.ends_with(".png") && name["quote_".len()..name.len() - 4].bytes().all(|b| b.is_ascii_digit() || b == b'.');
    let staged = !exe_name.is_empty() && name == format!("{exe_name}.new");
    if name.ends_with(".tmp") || quote || staged {
        Some(LEFTOVER_AGE)
    } else if urgent && name.ends_with(".corrupt") {
        Some(CORRUPT_AGE)
    } else {
        None
    }
}

/// The monitor's own cleaner: files the bot left behind (see the module notes). Only looks in the folders
/// themselves, not below them.
pub fn leftovers(app: &Ctx, urgent: bool) -> Freed {
    let exe_name = std::env::current_exe().ok().and_then(|e| e.file_name().map(|n| n.to_string_lossy().to_string())).unwrap_or_default();
    let now = SystemTime::now();
    let mut freed = Freed::default();
    let mut seen = std::collections::HashSet::new();
    for dir in cleanup_dirs(app) {
        let key = std::fs::canonicalize(&dir).unwrap_or(dir.clone());
        if !seen.insert(key) {
            continue;
        }
        for f in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = f.file_name().to_string_lossy().to_string();
            let Some(age) = leftover_age(&name, &exe_name, urgent) else { continue };
            let Ok(meta) = f.metadata() else { continue }; // does not follow symlinks
            let old = meta.modified().ok().and_then(|m| now.duration_since(m).ok()).map_or(false, |d| d >= age);
            if meta.is_file() && old && std::fs::remove_file(f.path()).is_ok() {
                freed.files += 1;
                freed.bytes += meta.len();
                println!("{TAG} deleted leftover {}", f.path().display());
            }
        }
    }
    freed
}

/// Total size of `path` (files below it, symlinks not followed), giving up after `budget` entries.
fn size_of(path: &Path, budget: &mut usize) -> u64 {
    let Ok(meta) = path.symlink_metadata() else { return 0 };
    if !meta.is_dir() {
        return meta.len();
    }
    let mut total = 0;
    for e in std::fs::read_dir(path).into_iter().flatten().flatten() {
        if *budget == 0 {
            break;
        }
        *budget -= 1;
        total += size_of(&e.path(), budget);
    }
    total
}

/// The `n` biggest things in `dir` (name, bytes), biggest first.
pub fn biggest(dir: &Path, n: usize) -> Vec<(String, u64)> {
    let mut budget = 200_000;
    let mut rows: Vec<(String, u64)> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| (e.file_name().to_string_lossy().to_string(), size_of(&e.path(), &mut budget))).collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1));
    rows.truncate(n);
    rows
}

fn mb(bytes: u64) -> String {
    let m = bytes as f64 / MB;
    if m >= 1024.0 { format!("{:.1} GB", m / 1024.0) } else { format!("{m:.1} MB") }
}

impl Monitor {
    /// The groundskeeper's disk care, after each sample: the quiet hourly cleanup, and the urgent one while the disk is
    /// over its limit (auto-recovery on). `at` is now, in seconds.
    pub fn care_for_disk(&self, values: &Values, problems: &[(String, String)], at: f64) {
        let full = problems.iter().any(|(k, _)| k == "disk_pct");
        let (auto, recover_after, threshold) = {
            let st = self.state.lock().unwrap();
            (st.settings.switch("auto_recover"), st.settings.num("recover_after"), st.settings.num("disk_percent"))
        };
        let urgent = {
            let mut st = self.state.lock().unwrap();
            let r: &mut RecoveryState = &mut st.recovery;
            if !full {
                r.disk_over = 0;
                r.disk_acted_at = 0.0;
                false
            } else {
                r.disk_over += 1;
                let due = r.disk_acted_at == 0.0 || at - r.disk_acted_at >= URGENT_SECONDS;
                let go = auto && (r.disk_over as f64) >= recover_after && due;
                if go {
                    r.disk_acted_at = at;
                    r.disk_routine_at = at;
                }
                go
            }
        };
        if urgent {
            return self.clean_disk_now(values, threshold);
        }
        let routine = {
            let mut st = self.state.lock().unwrap();
            let due = at - st.recovery.disk_routine_at >= ROUTINE_SECONDS;
            if due {
                st.recovery.disk_routine_at = at;
            }
            due
        };
        if routine {
            let freed: Vec<(String, Freed)> = run_cleaners(&self.app, false).into_iter().filter(|(_, f)| f.files > 0).collect();
            if !freed.is_empty() {
                println!("{TAG} hourly disk cleanup: {}", freed.iter().map(|(l, f)| format!("{l} {} ({} files)", mb(f.bytes), f.files)).collect::<Vec<_>>().join(", "));
            }
        }
    }

    /// Runs every cleaner as urgent and tells the health channel what came of it.
    fn clean_disk_now(&self, values: &Values, threshold: f64) {
        let before = v(values, "disk_pct");
        let results = run_cleaners(&self.app, true);
        let total: u64 = results.iter().map(|(_, f)| f.bytes).sum();
        let after_values = self.sample();
        let after = v(&after_values, "disk_pct");
        let parts: Vec<String> = results.iter().filter(|(_, f)| f.files > 0).map(|(l, f)| format!("{l} {} ({} files)", mb(f.bytes), f.files)).collect();
        let mut line = if parts.is_empty() {
            format!("*Auto-recovery:* the disk is {before:.0}% full (limit {threshold:.0}%), and I found nothing of mine to clean up")
        } else {
            format!("*Auto-recovery:* the disk was {before:.0}% full (limit {threshold:.0}%), so I cleaned up {}: {}. It's {after:.0}% full now", mb(total), parts.join(", "))
        };
        if after > threshold {
            let big = biggest(Path::new("."), 5);
            if !big.is_empty() {
                line.push_str(&format!(".\nStill over. The biggest things in the bot's folder: {}", big.iter().map(|(n, b)| format!("`{n}` {}", mb(*b))).collect::<Vec<_>>().join(", ")));
            }
        }
        self.record("disk", &format!("freed {}", mb(total)), None);
        self.announce(&line, &after_values, "", None);
    }
}

#[cfg(test)]
pub fn set_dirs(app: &Ctx, dirs: Vec<PathBuf>) {
    *app.globals.ext::<CleanupDirs>().0.lock().unwrap() = dirs;
}

//! Keeping the idle resident set small (Linux/glibc; a no-op elsewhere).
//!
//! * [`init`] (call first thing in `main`) caps glibc at one malloc arena, so the dozens of loop and worker threads
//!   share one heap instead of each growing a private arena, and sets the trim/mmap thresholds low.
//! * [`release`] hands the free heap back (`malloc_trim`) and drops this process's page-table mappings of clean
//!   file-backed pages (executable code, read-only data and relocation tables: `MADV_DONTNEED` on a private read-only file mapping
//!   just unmaps it; the next touch is a minor fault from the page cache, no I/O, no data lost). Kernel fault-around
//!   maps 16 pages per fault, so after startup far more code is mapped than the idle process ever touches.
//!   Writable mappings (`.data`, RELRO, heap) are never touched.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn init() {
    // SAFETY: plain glibc tunables, called before any thread is spawned.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 1);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 128 * 1024);
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
        libc::mallopt(libc::M_TOP_PAD, 0);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn init() {}

/// Returns free heap and clean mapped file pages to the OS. Safe to call at any time from any thread.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn release() {
    // SAFETY: malloc_trim only releases free memory.
    unsafe {
        libc::malloc_trim(0);
    }
    let Ok(smaps) = std::fs::read_to_string("/proc/self/smaps") else { return };
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    for (a, b) in droppable_ranges(&smaps) {
        if b > a && a % page == 0 {
            // SAFETY: a private file mapping that is not writable and holds no copy-on-write page (checked from
            // smaps just now: `Anonymous: 0`), so DONTNEED only unmaps pages that refault from the file.
            unsafe {
                libc::madvise(a as *mut libc::c_void, b - a, libc::MADV_DONTNEED);
            }
        }
    }
}

/// Address ranges in `/proc/self/smaps` text that are file-backed, private, read-only (code and read-only data) and
/// entirely unmodified. A RELRO region that relocation dirtied reads `Anonymous` > 0 and is never listed.
pub fn droppable_ranges(smaps: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut cur: Option<(usize, usize)> = None;
    for line in smaps.lines() {
        let mut f = line.split_whitespace();
        let first = f.next().unwrap_or("");
        if first.contains('-') && !first.ends_with(':') {
            // a mapping header: `start-end perms offset dev inode path`
            cur = None;
            let (perms, _off, _dev, inode, path) = (f.next(), f.next(), f.next(), f.next(), f.next());
            let (Some(perms), Some(inode), Some(path)) = (perms, inode, path) else { continue };
            let p = perms.as_bytes();
            if p.len() < 4 || p[1] == b'w' || p[3] != b'p' || inode == "0" || !path.starts_with('/') {
                continue;
            }
            if let Some((a, b)) = first.split_once('-') {
                if let (Ok(a), Ok(b)) = (usize::from_str_radix(a, 16), usize::from_str_radix(b, 16)) {
                    cur = Some((a, b));
                }
            }
        } else if first == "Anonymous:" {
            if let (Some(range), Some("0")) = (cur, f.next()) {
                out.push(range);
            }
            cur = None;
        }
    }
    out
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn release() {}

#[cfg(test)]
mod tests {
    #[test]
    fn only_clean_read_only_file_mappings_are_dropped() {
        let smaps = "\
00400000-00500000 r--p 00000000 08:01 1234 /usr/bin/x
Size: 1024 kB
Anonymous: 0 kB
00500000-00900000 r-xp 00100000 08:01 1234 /usr/bin/x
Anonymous: 0 kB
00900000-00a00000 r--p 00500000 08:01 1234 /usr/bin/x
Anonymous: 1024 kB
00a00000-00b00000 rw-p 00600000 08:01 1234 /usr/bin/x
Anonymous: 0 kB
00c00000-00d00000 rw-p 00000000 00:00 0 [heap]
Anonymous: 0 kB
00e00000-00f00000 r--p 00000000 00:00 0 [vvar]
Anonymous: 0 kB
01000000-01100000 r-xs 00000000 08:01 99 /lib/shared
Anonymous: 0 kB
";
        assert_eq!(super::droppable_ranges(smaps), vec![(0x400000, 0x500000), (0x500000, 0x900000)]);
    }

    #[test]
    fn release_keeps_the_process_working() {
        super::init();
        let v: Vec<u64> = (0..100_000).collect();
        drop(v);
        super::release();
        // code that was unmapped is faulted back in
        assert_eq!((1..=10u64).sum::<u64>(), 55);
        super::release();
    }
}

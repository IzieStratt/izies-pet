//! Ports of tests/test_health_bounds.py and tests/test_health_recovery.py (the governor's own cases belong to
//! `features::groundskeeper::governor`).
use super::errors::{LineParser, Ordered, MAX_DETAIL_LINES, MAX_LINE, MAX_PENDING_ERRORS};
use super::probe::*;
use super::redact::{redact_params, Redactor, REDACT_WINDOW, REDACTED};
use super::*;
use crate::testkit::TestApp;
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

fn tmp_state() -> String {
    let dir = std::env::temp_dir().join(format!("hm-test-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("state.json").to_string_lossy().to_string()
}

// --- fakes --------------------------------------------------------------------------------------------

#[derive(Default)]
struct FakeProbe {
    families: Mutex<Vec<ChildFamily>>,
    stopped: Mutex<Vec<u32>>,
    restarts: AtomicUsize,
    held: Mutex<Vec<(String, f64)>>,
}

impl Probe for FakeProbe {
    fn sample(&self) -> Values {
        values(100.0, 5.0, 50.0)
    }
    fn own_command(&self) -> String {
        "python main.py".into()
    }
    fn child_families(&self) -> Vec<ChildFamily> {
        self.families.lock().unwrap().clone()
    }
    fn process_usage(&self, _pid: u32) -> Option<(f64, f64)> {
        None
    }
    fn thread_cpu(&self) -> Vec<(u64, f64)> {
        vec![]
    }
    fn stop_processes(&self, pids: &[u32]) {
        self.stopped.lock().unwrap().extend_from_slice(pids);
    }
    fn held_by_module(&self) -> Vec<(String, f64)> {
        self.held.lock().unwrap().clone()
    }
    fn restart_self(&self) {
        self.restarts.fetch_add(1, Ordering::SeqCst);
    }
}

struct FakePart {
    info: PartInfo,
    modules: Vec<String>,
    children: Vec<String>,
    forks: bool,
}

#[derive(Default)]
struct FakeGov {
    parts: Mutex<Vec<FakePart>>,
}

impl FakeGov {
    fn register(&self, name: &str, label: &str, modules: &[&str], children: &[&str], forks: bool) {
        self.parts.lock().unwrap().push(FakePart {
            info: PartInfo { name: name.into(), label: label.into(), pausable: true, ..Default::default() },
            modules: modules.iter().map(|s| s.to_string()).collect(),
            children: children.iter().map(|s| s.to_string()).collect(),
            forks,
        });
    }
}

impl GovernorApi for FakeGov {
    fn parts(&self) -> Vec<PartInfo> {
        self.parts.lock().unwrap().iter().map(|p| p.info.clone()).collect()
    }
    fn set_level(&self, name: &str, level: u8, reason: &str) {
        let mut parts = self.parts.lock().unwrap();
        let p = &mut parts.iter_mut().find(|p| p.info.name == name).unwrap().info;
        let t = now();
        if level > p.level && p.level == NORMAL {
            if t - p.since > 6.0 * 3600.0 {
                p.trips = 0;
            }
            p.trips += 1;
        }
        p.level = level;
        p.since = t;
        p.reason = reason.into();
    }
    fn part_for_command(&self, command: &str, is_fork: bool) -> Option<String> {
        self.parts.lock().unwrap().iter().find(|p| p.children.iter().any(|c| command.contains(c.as_str())) || (is_fork && p.forks)).map(|p| p.info.name.clone())
    }
    fn part_for_thread(&self, _tid: u64) -> Option<String> {
        None
    }
    fn part_for_module(&self, module: &str) -> Option<String> {
        let parts = self.parts.lock().unwrap();
        let mut best: Option<(usize, String)> = None;
        for p in parts.iter() {
            for prefix in &p.modules {
                if (module == prefix || module.starts_with(&format!("{prefix}.."))) || module == prefix || module.starts_with(&format!("{prefix}.")) {
                    if best.as_ref().map(|b| prefix.len() > b.0).unwrap_or(true) {
                        best = Some((prefix.len(), p.info.name.clone()));
                    }
                }
            }
        }
        best.map(|b| b.1)
    }
    fn relieve(&self, _: &str, _: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
}

struct Fx {
    t: TestApp,
    m: Arc<Monitor>,
    probe: Arc<FakeProbe>,
    gov: Arc<FakeGov>,
}

fn fx_cfg(extra: &str) -> Fx {
    let cfg = format!("slack:\n  userid: UADMIN\nhealth_monitor:\n  state_file: \"{}\"\n  sustain: 3\n{extra}", tmp_state());
    let probe = Arc::new(FakeProbe::default());
    let gov = Arc::new(FakeGov::default());
    let (p2, g2) = (probe.clone(), gov.clone());
    let mut made = None;
    let t = TestApp::with(&cfg, &[], |reg| {
        let app = reg.app();
        let m = Monitor::with(app.clone(), p2, Redactor::new(vec![]));
        m.set_governor(g2);
        *app.globals.ext::<MonitorSlot>().0.lock().unwrap() = Some(m.clone());
        made = Some(m);
        register(reg);
    });
    Fx { t, m: made.unwrap(), probe, gov }
}

fn fx() -> Fx {
    fx_cfg("")
}

fn values(bot_mb: f64, cpu: f64, free_pct: f64) -> Values {
    [("bot_mb", bot_mb), ("cpu", cpu), ("free_pct", free_pct), ("free_mb", 1000.0), ("total_mb", 2000.0), ("disk_pct", 10.0), ("disk_free_gb", 10.0), ("load", 0.1), ("children", 0.0), ("threads", 5.0), ("uptime", 100.0), ("sys_cpu", 20.0)]
        .into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

/// The recovery fixture: three made-up parts, nothing real touched.
fn monitor() -> Fx {
    let f = fx();
    {
        let mut st = f.m.state.lock().unwrap();
        for (k, v) in [("recover_after", 3.0), ("restore_after", 4.0), ("max_restarts_per_hour", 0.0), ("bot_memory_mb", 900.0), ("cpu_percent", 90.0), ("min_free_memory_percent", 15.0)] {
            st.settings.set_num(k, v);
        }
        st.settings.set_switch("auto_recover", true);
    }
    *f.m.never_pause.lock().unwrap() = ["guard".to_string()].into_iter().collect();
    f.m.sync_thresholds();
    f.gov.register("feeds", "RSS feeds", &["src.helpers.rss_feed"], &[], false);
    f.gov.register("renders", "check-emoji renders", &[], &["effects.py"], false);
    f.gov.register("guard", "the watchdog", &[], &[], false);
    f
}

fn use_(f: &Fx, parts: &[(&str, f64, f64)]) {
    let mut st = f.m.state.lock().unwrap();
    st.usage.rows.clear();
    for (key, cpu, mb) in parts {
        let part = f.gov.part(key);
        st.usage.rows.push((key.to_string(), recovery::UsageRow { label: part.as_ref().map(|p| p.label.clone()).unwrap_or(key.to_string()), part: part.map(|p| p.name), cpu: *cpu, mb: *mb }));
    }
}

fn step(f: &Fx, bot_mb: f64, cpu: f64, free_pct: f64) -> Option<&'static str> {
    let v = values(bot_mb, cpu, free_pct);
    let p = f.m.problems(&v);
    f.m.recover(&v, &p)
}
fn calm(f: &Fx) -> Option<&'static str> {
    step(f, 100.0, 5.0, 50.0)
}
fn level(f: &Fx, name: &str) -> &'static str {
    LEVELS[f.gov.part(name).unwrap().level as usize]
}
fn post_texts(f: &Fx) -> Vec<String> {
    f.t.fake.messages().iter().map(|m| m["text"].as_str().unwrap().to_string()).collect()
}

// --- tests/test_health_bounds.py ---------------------------------------------------------------------

/// test_health_bounds.py::test_buffer_without_newline_is_capped
#[test]
fn buffer_without_newline_is_capped() {
    let mut p = LineParser::default();
    let mut reported = vec![];
    for _ in 0..50 {
        p.feed(&format!("{} failed ", "x".repeat(10000)), &mut reported);
    }
    assert!(p.buffer.chars().count() <= MAX_LINE);
    assert!(!reported.is_empty() && reported.iter().all(|(t, _, _)| t.ends_with("[truncated]")));
    assert!(reported.iter().all(|(t, _, _)| t.chars().count() <= MAX_LINE + 20));
}

#[test]
fn long_traceback_detail_is_capped() {
    let mut p = LineParser::default();
    let mut reported = vec![];
    p.feed("Traceback (most recent call last):\n", &mut reported);
    for i in 0..5000 {
        p.feed(&format!("  File \"x.py\", line {i}, in f\n"), &mut reported);
    }
    assert!(p.current.as_ref().unwrap().detail_len() <= MAX_DETAIL_LINES);
    p.feed("ValueError: boom\n", &mut reported);
    assert_eq!(reported.len(), 1);
    let (title, detail, _) = &reported[0];
    let lines: Vec<&str> = detail.split('\n').collect();
    assert_eq!(title, "ValueError: boom");
    assert!(lines.len() <= MAX_DETAIL_LINES + 2);
    assert!(lines.iter().any(|l| l.contains("more lines truncated")) && *lines.last().unwrap() == "ValueError: boom");
}

#[test]
fn every_write_is_redacted() {
    let secret = format!("sk-{}", "A".repeat(30));
    let r = Redactor::new(vec![]);
    for size in [100usize, 25000, 300000] {
        let pad = "y".repeat(size);
        let text = r.redact(&format!("{pad} token={} {secret} api_key: {} {pad}\n", "Z".repeat(40), "Q".repeat(20)));
        assert!(!text.contains(&secret) && !text.contains(&"Z".repeat(40)) && !text.contains(&"Q".repeat(20)));
        assert_eq!(text.matches(REDACTED).count(), 3, "size {size}");
    }
}

#[test]
fn windowed_redaction_matches_plain_redaction_and_catches_seams() {
    let parts: Vec<String> = (0..400).map(|i| format!("line {i} key={}{i} https://x?token=abcdef{i}&b=1 ok", "v".repeat(30))).collect();
    let text = parts.join(" ");
    assert!(text.len() > REDACT_WINDOW * 4);
    let windowed = Redactor::new(vec![]).redact(&text);
    let plain = redact_params(&text);
    assert_eq!(windowed, plain);
    for offset in REDACT_WINDOW - 40..REDACT_WINDOW + 5 {
        let text = format!("{}secret={} tail", " ".repeat(offset), "S".repeat(3000));
        assert!(!Redactor::new(vec![]).redact(&text).contains("SSSSSS"), "offset {offset}");
    }
}

#[test]
fn redaction_of_pathological_input_is_bounded() {
    let started = std::time::Instant::now();
    Redactor::new(vec![]).redact(&"a-".repeat(100000));
    assert!(started.elapsed().as_secs() < 5);
}

#[test]
fn already_redacted_values_are_left_alone_and_secret_shapes_go() {
    let r = Redactor::new(vec!["hunter2hunter2".into()]);
    assert_eq!(r.redact("token=[redacted] x"), "token=[redacted] x");
    assert_eq!(r.redact("pw is hunter2hunter2 ok"), "pw is [redacted] ok");
    assert_eq!(r.redact("Authorization: Bearer abcdefghijkl"), "Authorization: [redacted]");
    assert!(!r.redact("see xoxb-1234567890-abcdefghij").contains("xoxb"));
    assert_eq!(r.redact(""), "");
}

#[test]
fn pending_errors_are_capped_and_overflow_is_reported() {
    let f = fx();
    for i in 0..MAX_PENDING_ERRORS + 250 {
        f.m.report_error(&format!("boom {}{}x", (b'A' + (i % 26) as u8) as char, i % 7), "", "s");
    }
    assert_eq!(f.m.errors.lock().unwrap().pending.len(), MAX_PENDING_ERRORS);
    assert_eq!(f.m.errors.lock().unwrap().dropped, 250);
    f.m.flush_errors().unwrap();
    let posts = f.t.fake.messages();
    assert_eq!(posts.len(), 1);
    assert!(posts[0]["blocks"].as_array().unwrap().iter().any(|b| b.to_string().contains("250 more not shown")));
    let e = f.m.errors.lock().unwrap();
    assert!(e.pending.is_empty() && e.dropped == 0);
}

#[test]
fn dedup_maps_are_bounded() {
    let f = fx();
    f.m.errors.lock().unwrap().max_keys = 50;
    for round in 0..5usize {
        for i in 0..40usize {
            let n = round * 40 + i;
            f.m.report_error(&format!("error {}{}", (b'A' + (n % 26) as u8) as char, (b'A' + (n / 26) as u8) as char), "", "s");
        }
        f.m.flush_errors().unwrap();
    }
    assert!(f.m.errors.lock().unwrap().last_sent.len() <= 50);
    {
        let mut e = f.m.errors.lock().unwrap();
        for i in 0..200 {
            e.suppressed.set(&format!("k{i}"), 1);
        }
    }
    f.m.flush_errors().unwrap(); // nothing pending; still trims
    assert!(f.m.errors.lock().unwrap().suppressed.len() <= 50);
}

#[test]
fn bound_evicts_oldest() {
    let mut d: Ordered<usize> = Ordered::default();
    for i in 0..10 {
        d.set(&i.to_string(), i);
    }
    d.bound(3);
    assert_eq!(d.keys(), ["7", "8", "9"]);
}

#[test]
fn same_error_is_posted_once_per_cooldown_with_a_count() {
    let f = fx();
    f.m.report_error("job 12345678 failed", "", "x");
    f.m.report_error("job 87654321 failed", "", "x");
    f.m.flush_errors().unwrap();
    let first = f.t.fake.messages();
    assert_eq!(first.len(), 1);
    assert!(first[0]["blocks"].to_string().contains("×2"));
    f.m.report_error("job 99999999 failed", "", "x");
    f.m.flush_errors().unwrap();
    assert_eq!(f.t.fake.messages().len(), 1);
    let e = f.m.errors.lock().unwrap();
    let key = e.last_sent.keys()[0].clone();
    assert_eq!(e.suppressed.get(&key).copied(), Some(1));
}

#[test]
fn stale_decisions() {
    assert!(!stale(None, 1000.0, 300.0));
    assert!(!stale(Some(1000.0), 1300.0, 300.0));
    assert!(stale(Some(1000.0), 1301.0, 300.0));
    assert!(stale(Some(0.0), 10.0, 5.0));
}

#[test]
fn may_notice_hourly() {
    assert!(may_notice(None, 5.0, 3600.0));
    assert!(!may_notice(Some(100.0), 3699.0, 3600.0));
    assert!(may_notice(Some(100.0), 3700.0, 3600.0));
}

#[test]
fn watchdog_check_posts_once_an_hour() {
    let f = fx();
    f.m.state.lock().unwrap().heartbeat = Some(0.0);
    assert!(!f.m.watchdog_check(Some(100.0)));
    assert!(f.m.watchdog_check(Some(400.0)));
    assert!(!f.m.watchdog_check(Some(430.0)));
    assert!(f.m.watchdog_check(Some(400.0 + 3600.0)));
    let posts = post_texts(&f);
    assert!(posts.len() == 2 && posts[0].contains("monitor loop"));
}

#[test]
fn post_bounded_does_not_wait_forever() {
    let started = std::time::Instant::now();
    let r = bounded(0.2, || {
        std::thread::sleep(Duration::from_secs(2));
        Ok(json!(1))
    });
    assert_eq!(r, Ok(None));
    assert!(started.elapsed().as_secs() < 2);
}

#[test]
fn post_bounded_raises_errors() {
    assert_eq!(bounded(5.0, || Err("nope".into())), Err("nope".to_string()));
}

#[test]
fn post_joins_the_channel_when_the_bot_is_not_in_it() {
    let f = fx();
    f.t.fake.fail("chat.postMessage", "not_in_channel");
    f.m.post(&[], "hi").unwrap();
    assert_eq!(f.t.fake.calls_to("conversations.join").len(), 1);
    assert_eq!(f.t.fake.messages().len(), 2);
}

// --- tests/test_health_recovery.py -------------------------------------------------------------------

#[test]
fn nothing_happens_under_the_limits() {
    let f = monitor();
    assert!((0..10).all(|_| calm(&f).is_none()));
    assert!(f.probe.stopped.lock().unwrap().is_empty() && f.probe.restarts.load(Ordering::SeqCst) == 0 && f.t.fake.messages().is_empty());
}

#[test]
fn the_part_using_the_cpu_is_slowed_then_paused_and_nothing_else_is_touched() {
    let f = monitor();
    f.probe.families.lock().unwrap().push(ChildFamily { command: "python effects.py".into(), pids: vec![] });
    use_(&f, &[("feeds", 300.0, 0.0), ("renders", 20.0, 0.0)]);
    let steps: Vec<_> = (0..6).map(|_| step(&f, 100.0, 320.0, 50.0)).collect();
    assert_eq!(steps, [None, None, Some("slowed"), None, None, Some("paused")]);
    assert_eq!((level(&f, "feeds"), level(&f, "renders")), ("paused", "normal"));
    assert_eq!(f.probe.restarts.load(Ordering::SeqCst), 0);
    let posts = post_texts(&f);
    assert!(posts[0].contains("slowed down RSS feeds, which is using 300% CPU"), "{}", posts[0]);
    assert!(posts[1].contains("paused RSS feeds"));
}

#[test]
fn pausing_ends_the_parts_child_processes() {
    let f = monitor();
    f.probe.families.lock().unwrap().push(ChildFamily { command: "python effects.py orb".into(), pids: vec![42, 43] });
    use_(&f, &[("renders", 300.0, 0.0)]);
    for _ in 0..6 {
        step(&f, 100.0, 320.0, 50.0);
    }
    assert_eq!(*f.probe.stopped.lock().unwrap(), [42, 43]);
}

#[test]
fn slowing_is_enough_when_usage_drops() {
    let f = monitor();
    use_(&f, &[("feeds", 300.0, 0.0)]);
    let steps: Vec<_> = (0..3).map(|_| step(&f, 100.0, 300.0, 50.0)).collect();
    assert_eq!(steps[2], Some("slowed"));
    assert!((0..3).all(|_| calm(&f).is_none()));
    assert_eq!(level(&f, "feeds"), "slowed");
}

#[test]
fn memory_is_pinned_on_the_part_holding_it() {
    let f = monitor();
    use_(&f, &[("renders", 0.0, 700.0), ("feeds", 0.0, 40.0)]);
    let last = (0..3).map(|_| step(&f, 1000.0, 5.0, 50.0)).last().unwrap();
    assert_eq!(last, Some("slowed"));
    assert_eq!((level(&f, "renders"), level(&f, "feeds")), ("slowed", "normal"));
    assert!(post_texts(&f)[0].contains("700 MB"));
}

#[test]
fn memory_held_in_a_modules_data_counts() {
    let f = monitor();
    f.probe.held.lock().unwrap().push(("src.helpers.rss_feed".into(), 600.0));
    let last = (0..3).map(|_| step(&f, 1000.0, 5.0, 50.0)).last().unwrap();
    assert_eq!(last, Some("slowed"));
    assert_eq!(level(&f, "feeds"), "slowed");
}

#[test]
fn once_a_part_is_paused_the_next_biggest_is_looked_at() {
    let f = monitor();
    use_(&f, &[("feeds", 200.0, 0.0), ("renders", 150.0, 0.0)]);
    let last = (0..6).map(|_| step(&f, 100.0, 350.0, 50.0)).last().unwrap();
    assert_eq!(last, Some("paused"));
    use_(&f, &[("renders", 150.0, 0.0)]);
    let last = (0..3).map(|_| step(&f, 100.0, 150.0, 50.0)).last().unwrap();
    assert_eq!(last, Some("slowed"));
    assert_eq!((level(&f, "feeds"), level(&f, "renders")), ("paused", "slowed"));
}

#[test]
fn a_protected_part_is_only_ever_slowed() {
    let f = monitor();
    use_(&f, &[("guard", 300.0, 0.0)]);
    let steps: Vec<_> = (0..12).map(|_| step(&f, 100.0, 300.0, 50.0)).collect();
    assert_eq!(steps[2], Some("slowed"));
    assert!(!steps.contains(&Some("paused")));
    assert_eq!(level(&f, "guard"), "slowed");
    assert_eq!(steps.iter().filter(|s| **s == Some("unknown")).count(), 1);
}

#[test]
fn usage_nobody_can_be_blamed_for_is_reported_not_acted_on() {
    let f = monitor();
    use_(&f, &[("basic handlers", 280.0, 0.0), ("feeds", 10.0, 0.0)]);
    let steps: Vec<_> = (0..8).map(|_| step(&f, 100.0, 300.0, 50.0)).collect();
    assert_eq!(steps, [None, None, Some("unknown"), None, None, None, None, None]);
    assert!(f.gov.limited().is_empty() && f.probe.restarts.load(Ordering::SeqCst) == 0);
    let p = &post_texts(&f)[0];
    assert!(p.contains("couldn't pin this") && p.contains("280% CPU"), "{p}");
}

#[test]
fn a_dip_under_the_limit_starts_the_count_again() {
    let f = monitor();
    use_(&f, &[("feeds", 300.0, 0.0)]);
    let steps = [step(&f, 100.0, 400.0, 50.0), step(&f, 100.0, 400.0, 50.0), calm(&f), step(&f, 100.0, 400.0, 50.0), step(&f, 100.0, 400.0, 50.0)];
    assert_eq!(steps, [None; 5]);
}

#[test]
fn parts_are_eased_back_one_step_at_a_time() {
    let f = monitor();
    use_(&f, &[("feeds", 300.0, 0.0)]);
    for _ in 0..6 {
        step(&f, 100.0, 300.0, 50.0);
    }
    assert_eq!(level(&f, "feeds"), "paused");
    use_(&f, &[]);
    let steps: Vec<_> = (0..8).map(|_| calm(&f)).collect();
    assert_eq!(steps, [None, None, None, Some("restored"), None, None, None, Some("restored")]);
    assert_eq!(level(&f, "feeds"), "normal");
    assert!(post_texts(&f).last().unwrap().contains("back to full speed"));
}

#[test]
fn a_part_that_trips_again_waits_twice_as_long() {
    let f = monitor();
    use_(&f, &[("feeds", 300.0, 0.0)]);
    for _ in 0..3 {
        step(&f, 100.0, 300.0, 50.0);
    }
    use_(&f, &[]);
    assert_eq!((0..4).map(|_| calm(&f)).last().unwrap(), Some("restored"));
    use_(&f, &[("feeds", 300.0, 0.0)]);
    assert_eq!((0..3).map(|_| step(&f, 100.0, 300.0, 50.0)).last().unwrap(), Some("slowed"));
    use_(&f, &[]);
    let steps: Vec<_> = (0..8).map(|_| calm(&f)).collect();
    assert_eq!(&steps[..7], &[None; 7]);
    assert_eq!(steps[7], Some("restored"));
}

#[test]
fn switching_it_off_puts_everything_back() {
    let f = monitor();
    use_(&f, &[("feeds", 300.0, 0.0)]);
    for _ in 0..6 {
        step(&f, 100.0, 300.0, 50.0);
    }
    f.m.state.lock().unwrap().settings.set_switch("auto_recover", false);
    assert_eq!(step(&f, 100.0, 300.0, 50.0), None);
    assert!(f.gov.limited().is_empty());
    assert!((0..10).all(|_| step(&f, 100.0, 5000.0, 50.0).is_none()));
}

#[test]
fn restart_is_a_last_resort_and_off_by_default() {
    let f = monitor();
    use_(&f, &[("basic handlers", 300.0, 0.0)]);
    for _ in 0..10 {
        step(&f, 100.0, 300.0, 50.0);
    }
    assert_eq!(f.probe.restarts.load(Ordering::SeqCst), 0);
    f.m.state.lock().unwrap().settings.set_num("max_restarts_per_hour", 1.0);
    f.m.state.lock().unwrap().recovery = Default::default();
    assert_eq!((0..3).map(|_| step(&f, 100.0, 300.0, 50.0)).last().unwrap(), Some("restart"));
    f.m.state.lock().unwrap().recovery = Default::default(); // the new process
    assert_eq!((0..3).map(|_| step(&f, 100.0, 300.0, 50.0)).last().unwrap(), Some("gave_up"));
    assert_eq!(f.probe.restarts.load(Ordering::SeqCst), 1);
}

#[test]
fn restart_is_confirmed_once_by_the_new_process() {
    let f = monitor();
    f.m.record("restart", "Bot memory is 1000 MB (limit 900 MB)", None);
    let v = values(100.0, 5.0, 50.0);
    f.m.confirm_restart(&v);
    f.m.confirm_restart(&v);
    let posts = post_texts(&f);
    assert!(posts.len() == 1 && posts[0].contains("back after its restart and under its limits"), "{posts:?}");
}

#[test]
fn history_survives_a_restart() {
    let f = monitor();
    f.m.record("slowed", "x", Some("feeds"));
    f.m.state.lock().unwrap().recoveries.clear();
    f.m.load_settings();
    let st = f.m.state.lock().unwrap();
    let got: Vec<_> = st.recoveries.iter().map(|r| (r["action"].as_str().unwrap().to_string(), r["part"].as_str().unwrap().to_string())).collect();
    assert_eq!(got, [("slowed".to_string(), "feeds".to_string())]);
}

#[test]
fn saved_settings_file_keeps_the_python_shape() {
    let f = monitor();
    f.m.record("slowed", "x", Some("feeds"));
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&f.m.state_file).unwrap()).unwrap();
    let keys: Vec<&String> = saved.as_object().unwrap().keys().collect();
    assert_eq!(keys[0], "bot_memory_mb");
    assert_eq!(keys[keys.len() - 1], "recoveries");
    assert_eq!(saved["alert_cooldown_minutes"], json!(60.0));
    assert_eq!(saved["public_log"], json!(true));
}

#[test]
fn modal_has_the_recovery_settings_state_and_history() {
    let f = monitor();
    use_(&f, &[("feeds", 300.0, 0.0)]);
    for _ in 0..3 {
        step(&f, 100.0, 300.0, 50.0);
    }
    let modal = f.m.modal(&values(100.0, 5.0, 50.0), None, true);
    let blocks = modal["blocks"].as_array().unwrap();
    let ids: Vec<&str> = blocks.iter().filter_map(|b| b["block_id"].as_str()).collect();
    for id in ["set_recover_after", "set_restore_after", "set_max_restarts_per_hour"] {
        assert!(ids.contains(&id));
    }
    let text = modal.to_string();
    assert!(text.contains("RSS feeds (slowed)") && text.contains("Busiest:") && text.contains("slowed RSS feeds"));
    let sw = blocks.iter().find(|b| b["block_id"] == "switches").unwrap();
    assert!(sw["element"]["options"].as_array().unwrap().iter().any(|o| o["value"] == "auto_recover"));
}

// --- who sees what in /iz log ------------------------------------------------------------------------

fn log_fx() -> Fx {
    let f = fx();
    f.m.errors.lock().unwrap().recent.push_back((now(), json!({"title": "SECRET-ERROR boom", "detail": "", "source": "bot"})));
    f.t.fake.reply_with("views.open", |_| Ok(json!({"ok": true, "view": {"id": "V1"}})));
    f
}

fn run_log(f: &Fx, user: &str) -> Vec<String> {
    f.t.slash(user, "C1", "log").texts()
}

fn opened(f: &Fx) -> Vec<Value> {
    f.t.fake.calls_to("views.open").iter().map(|c| c["view"].clone()).collect()
}

#[test]
fn the_command_is_not_admin_gated_by_the_dispatcher() {
    let f = log_fx();
    assert_eq!(run_log(&f, "U2"), Vec::<String>::new());
    assert_eq!(opened(&f).len(), 1);
}

#[test]
fn regulars_get_a_read_only_view_without_errors_chart_or_settings() {
    let f = log_fx();
    assert!(run_log(&f, "U2").is_empty());
    let view = &opened(&f)[0];
    assert!(view.get("submit").is_none() && view.get("callback_id").is_none());
    assert!(!view["blocks"].as_array().unwrap().iter().any(|b| ["input", "image", "actions"].contains(&b["type"].as_str().unwrap())));
    let s = view.to_string();
    assert!(!s.contains("SECRET-ERROR") && !s.contains("Recent errors") && !s.contains("drawing the chart"));
    assert!(view["blocks"].as_array().unwrap().iter().any(|b| b["type"] == "layout"));
    assert!(f.t.fake.uploads().is_empty());
}

#[test]
fn the_admin_still_gets_everything() {
    let f = log_fx();
    run_log(&f, "UADMIN");
    let view = &opened(&f)[0];
    assert_eq!(view["callback_id"], "health_settings");
    assert!(view.to_string().contains("SECRET-ERROR"));
    let ids: Vec<&str> = view["blocks"].as_array().unwrap().iter().filter_map(|b| b["block_id"].as_str()).collect();
    for id in ["switches", "set_bot_memory_mb"] {
        assert!(ids.contains(&id), "{id}");
    }
    let sw = view["blocks"].as_array().unwrap().iter().find(|b| b["block_id"] == "switches").unwrap();
    assert!(sw["element"]["options"].as_array().unwrap().iter().any(|o| o["value"] == "public_log"));
    // the chart is uploaded and the modal updated with it
    assert_eq!(f.t.fake.uploads().len(), 1);
    assert_eq!(f.t.fake.calls_to("views.update").len(), 1);
}

#[test]
fn admin_can_turn_transparency_off() {
    let f = log_fx();
    f.m.state.lock().unwrap().settings.set_switch("public_log", false);
    assert_eq!(run_log(&f, "U2"), ["nuh uh :stuck_out_tongue:"]);
    assert!(opened(&f).is_empty());
    assert_eq!(f.m.may_open("UADMIN"), Some("admin"));
    assert_eq!((f.m.may_open("U2"), f.m.may_open("")), (None, None));
    run_log(&f, "UADMIN");
    assert_eq!(opened(&f).len(), 1);
}

fn submitted(f: &Fx, overrides: &[(&str, Value)]) -> Value {
    let mut state = Map::new();
    {
        let st = f.m.state.lock().unwrap();
        for spec in &f.m.specs {
            state.insert(format!("set_{}", spec.key), json!({"value": {"value": blocks::fmt_g(st.settings.num(spec.key))}}));
        }
        let sel: Vec<Value> = SWITCHES.iter().filter(|(k, _)| st.settings.switch(k)).map(|(k, _)| json!({"value": k})).collect();
        state.insert("switches".into(), json!({"value": {"selected_options": sel}}));
    }
    for (k, v) in overrides {
        state.insert(k.to_string(), v.clone());
    }
    json!({"state": {"values": state}})
}

#[test]
fn unticking_the_switch_in_the_modal_closes_it_to_regulars() {
    let f = log_fx();
    let sel: Vec<Value> = SWITCHES.iter().filter(|(k, _)| *k != "public_log").map(|(k, _)| json!({"value": k})).collect();
    assert!(f.m.save_from_modal(&submitted(&f, &[("switches", json!({"value": {"selected_options": sel}}))])).is_none());
    assert!(!f.m.state.lock().unwrap().settings.switch("public_log"));
    assert_eq!(f.m.may_open("U2"), None);
}

#[test]
fn out_of_range_numbers_are_refused_with_the_range() {
    let f = log_fx();
    let e = f.m.save_from_modal(&submitted(&f, &[("set_bot_memory_mb", json!({"value": {"value": "5000"}}))])).unwrap();
    assert_eq!(e["set_bot_memory_mb"], "pick a number from 50 to 2048");
}

#[test]
fn only_the_admin_can_submit_the_settings_view() {
    let f = log_fx();
    let r = f.t.view_submit("health_settings", "U2", "", json!({}));
    assert_eq!(r.unwrap()["errors"]["switches"], "nuh uh :stuck_out_tongue:");
    let state = submitted(&f, &[])["state"]["values"].clone();
    assert!(f.t.view_submit("health_settings", "UADMIN", "", state).is_none());
}

#[test]
fn regulars_dont_see_the_recovery_history() {
    let f = log_fx();
    f.gov.register("check_emoji", "check-emoji renders", &[], &[], false);
    f.m.record("relieved", "CPU is 300%", Some("check_emoji"));
    run_log(&f, "U2");
    let s = opened(&f).last().unwrap().to_string();
    assert!(!s.contains("Auto-recovery") && !s.to_lowercase().contains("relieved"));
    run_log(&f, "UADMIN");
    assert!(opened(&f).last().unwrap().to_string().contains("Auto-recovery"));
}

#[test]
fn health_resume_is_admin_only_and_puts_the_part_back() {
    let f = monitor();
    use_(&f, &[("feeds", 300.0, 0.0)]);
    for _ in 0..3 {
        step(&f, 100.0, 300.0, 50.0);
    }
    f.t.action("health_resume", "U2", "feeds");
    assert_eq!(f.t.fake.calls_to("chat.postEphemeral").len(), 1);
    assert_eq!(level(&f, "feeds"), "slowed");
    f.t.action("health_resume", "UADMIN", "feeds");
    assert_eq!(level(&f, "feeds"), "normal");
    assert!(post_texts(&f).last().unwrap().contains("RSS feeds is back to full speed (resumed by <@UADMIN>)"));
    f.t.action("health_resume", "UADMIN", "feeds");
    assert_eq!(f.t.fake.calls_to("chat.postEphemeral").last().unwrap()["text"], "that part is already running at full speed");
}

#[test]
fn health_open_log_denied_gets_an_ephemeral() {
    let f = log_fx();
    f.m.state.lock().unwrap().settings.set_switch("public_log", false);
    f.t.action("health_open_log", "U2", "");
    assert_eq!(f.t.fake.calls_to("chat.postEphemeral").len(), 1);
    f.t.action("health_open_log", "UADMIN", "");
    assert_eq!(opened(&f).len(), 1);
}

// --- loop, alerts, charts and helpers ----------------------------------------------------------------

#[test]
fn sustained_problems_alert_once_then_post_the_recovery() {
    let f = fx();
    let mut ls = LoopState::default();
    // the fake probe's sample is healthy; make the limit tiny so it is "over"
    {
        let mut st = f.m.state.lock().unwrap();
        st.settings.set_num("bot_memory_mb", 50.0);
        st.settings.set_switch("auto_recover", false);
    }
    f.m.sync_thresholds();
    for _ in 0..2 {
        f.m.tick(&mut ls);
    }
    assert!(f.t.fake.messages().is_empty());
    f.m.tick(&mut ls);
    let posts = f.t.fake.messages();
    assert_eq!(posts.len(), 1);
    assert!(posts[0]["text"].as_str().unwrap().starts_with("Bot memory is high: Bot memory is 100 MB (limit 50 MB)"));
    f.m.tick(&mut ls);
    assert_eq!(f.t.fake.messages().len(), 1);
    f.m.state.lock().unwrap().settings.set_num("bot_memory_mb", 900.0);
    f.m.sync_thresholds();
    f.m.tick(&mut ls);
    let posts = post_texts(&f);
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[1], "Back to normal: Bot memory recovered");
}

#[test]
fn the_task_names_are_registered() {
    let f = fx();
    assert_eq!(f.t.task_names(), ["health-monitor", "health-watchdog"]);
    f.t.run_task_once("health-monitor");
    f.t.run_task_once("health-watchdog");
}

#[test]
fn status_blocks_text_and_meters() {
    let f = fx();
    let v = values(1000.0, 5.0, 50.0);
    let p = f.m.problems(&v);
    assert_eq!(p.len(), 1);
    let (text, blocks) = f.m.status_blocks(&v, &p, &[]);
    assert_eq!(text, "Bot memory is high: Bot memory is 1000 MB (limit 900 MB)");
    assert_eq!(blocks[1]["fields"][0]["text"], "`██████████` Bot memory 1000 / 900 MB");
    assert_eq!(blocks.last().unwrap()["elements"][0]["text"], "up 0h 1m · 0 workers · 5 threads · 0 runnable");
}

#[test]
fn meters_and_formats() {
    assert_eq!(blocks::bar(0.75, 10), "████████░░");
    assert_eq!(blocks::bar(0.25, 10), "██░░░░░░░░");
    assert_eq!(blocks::state_word(0.8), "close");
    assert_eq!(blocks::duration(90061.0), "1d 1h");
    assert_eq!(blocks::fmt_g(6.0), "6");
    assert_eq!(blocks::fmt_g(0.5), "0.5");
    assert_eq!(blocks::fmt_g(900.0), "900");
    assert_eq!(blocks::fmt_g(2048.0), "2048");
    assert_eq!(chart::nice_top(900.0 * 1.1), 1000.0);
}

#[test]
fn sar_documents_are_parsed_and_the_chart_is_a_png() {
    let doc = json!({"sysstat": {"hosts": [{"statistics": [
        {"timestamp": {"date": "2026-01-02", "time": "10:00:00"}, "cpu-load": [{"cpu": "all", "idle": 80.5}], "memory": {"memused-percent": 60.25}},
        {"timestamp": {"date": "bad", "time": "x"}},
        {"timestamp": {"date": "2026-01-02", "time": "10:10:00"}}]}]}});
    let pts = parse_sar(&doc);
    assert_eq!(pts.len(), 1);
    assert_eq!(pts[0].0, 1767348000.0);
    assert!(!pts[0].1.contains_key("sys_cpu"));
    assert_eq!(pts[0].1["free_pct"], 39.75);
    let hist: Vec<(f64, Values)> = (0..30).map(|i| (1000.0 + i as f64 * 600.0, values(100.0 + i as f64, 5.0, 50.0))).collect();
    let png = chart::render_chart(&hist, 6.0, &["bot_mb"], &|k| if k == "bot_mb" { 900.0 } else { 15.0 }, 1000.0 + 29.0 * 600.0);
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
}

#[test]
fn proc_parsers() {
    let stat = "123 (my (cmd)) S 1 123 123 0 -1 4194560 100 0 0 0 250 50 0 0 20 0 7 0 5000 1000 100 18446744073709551615";
    assert_eq!(parse_stat(stat, 100.0), Some((3.0, 1, 7, 5000)));
    assert_eq!(parse_meminfo("MemTotal:  2048000 kB\nMemFree: 1 kB\nMemAvailable:  1024000 kB\n"), Some((2048000.0 * 1024.0, 1024000.0 * 1024.0)));
    let mut m = CpuMeter::default();
    assert_eq!(m.percent(10.0, &[(1, 5.0)]), 0.0);
    assert_eq!(m.percent(20.0, &[(1, 7.0), (2, 3.0)]), 50.0);
}

#[test]
fn print_error_matching_ignores_plus_names_and_info_lines() {
    assert!(errors::print_error_matches("sync failed: boom"));
    assert!(!errors::print_error_matches("kind +error done"));
    assert!(!errors::print_error_matches("terror"));
    let mut p = LineParser::default();
    let mut out = vec![];
    p.feed("2026-01-01 00:00:00 INFO [x] sync failed\n2026-01-01 00:00:00 ERROR [feed] fetch broke 12345678\n  detail line\nnext\n", &mut out);
    assert_eq!(out, [("fetch broke 12345678".to_string(), "  detail line".to_string(), "feed".to_string())]);
}

// --- the fd tee and file format ----------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn the_tee_pump_redacts_what_it_passes_on_and_feeds_the_parser() {
    let mut a = [0i32; 2];
    let mut b = [0i32; 2];
    unsafe {
        assert_eq!(libc::pipe(a.as_mut_ptr()), 0);
        assert_eq!(libc::pipe(b.as_mut_ptr()), 0);
    }
    let text = "2026-01-01 00:00:00 ERROR [feed] token=abcdefghijkl broke\nplain ünïcode line\n";
    unsafe {
        libc::write(a[1], text.as_ptr() as *const _, text.len());
        libc::close(a[1]);
    }
    let r = Redactor::new(vec![]);
    let mut seen = String::new();
    tee::pump(a[0], b[1], |t| {
        seen.push_str(t);
        r.redact(t)
    });
    unsafe { libc::close(b[1]) };
    let mut out = vec![0u8; 4096];
    let n = unsafe { libc::read(b[0], out.as_mut_ptr() as *mut _, out.len()) } as usize;
    let out = String::from_utf8(out[..n].to_vec()).unwrap();
    assert!(out.contains("token=[redacted] broke") && !out.contains("abcdefghijkl") && out.contains("ünïcode"));
    assert_eq!(seen, text);
}

#[test]
fn settings_file_escapes_non_ascii_like_json_dump() {
    let path = tmp_state();
    write_json_ascii(&path, &json!({"a": "é·😀", "b": [1.0]})).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\n  \"a\": \"\\u00e9\\u00b7\\ud83d\\ude00\",\n  \"b\": [\n    1.0\n  ]\n}");
    for (x, want) in [(1e16, "1e+16"), (1.5e-5, "1.5e-05"), (0.0001, "0.0001"), (123456789012345680.0, "1.2345678901234568e+17"), (900.0, "900.0"), (1763700000.123456, "1763700000.123456"), (0.1, "0.1"), (1e15, "1000000000000000.0")] {
        assert_eq!(pyjson::float_repr(x), want);
    }
    assert_eq!(round_to(2.675, 2), 2.67);
    assert_eq!(round_to(19.5, 2), 19.5);
}

#[test]
fn stdout_and_stderr_have_separate_parsers() {
    let f = fx();
    f.m.capture_stream(0, "Traceback (most recent call last):\n");
    f.m.capture_stream(1, "ValueError: not a traceback line\n");
    f.m.capture_stream(0, "  File \"x.py\", line 1\nKeyError: 'k'\n");
    let pending: Vec<String> = f.m.errors.lock().unwrap().pending.iter().map(|p| p.title.clone()).collect();
    assert_eq!(pending, ["KeyError: 'k'"]);
}

/// Pillow's own `render_chart` output (tests/fixtures/health_chart, made by parity/health_chart_ref.py).
#[test]
fn the_chart_is_pixel_identical_to_pillow() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/health_chart");
    for name in ["busy", "sparse", "empty", "twelve"] {
        let spec: Value = serde_json::from_str(&std::fs::read_to_string(format!("{dir}/{name}.json")).unwrap()).unwrap();
        let history: Vec<(f64, Values)> = spec["history"].as_array().unwrap().iter().map(|p| {
            (p[0].as_f64().unwrap(), p[1].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_f64().unwrap())).collect())
        }).collect();
        let th = &spec["thresholds"];
        let limits = |k: &str| th[k].as_f64().unwrap();
        let hl: Vec<String> = spec["highlight"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
        let hl: Vec<&str> = hl.iter().map(String::as_str).collect();
        let ours = chart::render_chart_image(&history, spec["hours"].as_f64().unwrap(), &hl, &limits, spec["end"].as_f64().unwrap());
        let want = image::open(format!("{dir}/{name}.png")).unwrap().to_rgb8();
        assert_eq!((ours.w as u32, ours.h as u32), want.dimensions(), "{name}");
        // The reference was rasterised with macOS FreeType 2.14. Debian 13 ships 2.13.3, whose hinting moves the edge
        // pixels of one or two glyphs by up to ~40 levels; elsewhere the match must stay exact. Off macOS allow at most
        // 40 such pixels per chart (of ~600k), each within 64 levels.
        let (tol, allowed): (i32, i32) = if cfg!(target_os = "macos") { (0, 0) } else { (4, 40) };
        let mut bad = 0;
        let mut worst = 0;
        for (i, px) in want.pixels().enumerate() {
            let o = ours.px(i % ours.w, i / ours.w);
            let d = (0..3).map(|c| (o[c] as i32 - px.0[c] as i32).abs()).max().unwrap();
            if d > tol {
                bad += 1;
                worst = worst.max(d);
                if bad <= 12 { eprintln!("{name} ({}, {}) ours {:?} want {:?}", i % ours.w, i / ours.w, &o[..3], px.0); }
            }
        }
        eprintln!("{name}: {bad} differing pixels, worst {worst}");
        assert!(bad <= allowed && worst <= if allowed == 0 { 0 } else { 64 }, "{name}: {bad} pixels differ (worst {worst})");
    }
}


#[test]
fn registered_held_sizes_are_reported_from_one_megabyte() {
    probe::register_held("src.test.big", || 5.0);
    probe::register_held("src.test.small", || 0.5);
    let held = probe::held_snapshot();
    assert!(held.iter().any(|(m, mb)| m == "src.test.big" && *mb == 5.0));
    assert!(!held.iter().any(|(m, _)| m == "src.test.small"));
    let f = fx();
    for i in 0..2000 {
        f.m.state.lock().unwrap().history.push_back((i as f64, values(1.0, 1.0, 1.0)));
    }
    assert!(f.m.held_mb() > 1.9);
}

#[test]
fn dropped_state_stops_being_reported() {
    // state that is dropped stops being reported (the registry holds it weakly)
    let owned = std::sync::Arc::new(vec![0u8; 2 << 20]);
    probe::register_held_arc("src.test.dropped", &owned, |v| v.len());
    assert!(probe::held_snapshot().iter().any(|(m, _)| m == "src.test.dropped"));
    drop(owned);
    assert!(!probe::held_snapshot().iter().any(|(m, _)| m == "src.test.dropped"));
}

#[test]
fn shared_state_and_python_sizes() {
    use probe::pysize as py;
    assert_eq!(py::string(5), 46);
    assert_eq!(py::json(&serde_json::json!(null)), 0);
    assert!(py::json(&serde_json::json!({"a": [1, 2.5, "x"]})) > 300);
    assert!(probe::mb(1 << 20) == 1.0);
}

#[test]
fn container_cpu_and_runnable_come_from_the_cgroup() {
    assert_eq!(parse_usage_usec("usage_usec 5000000\nuser_usec 1\nsystem_usec 1\n"), Some(5_000_000));
    assert_eq!(parse_usage_usec("nope"), None);
    assert_eq!(cgroup_cpus(Some("200000 100000\n"), Some("0-11")), 2.0);
    assert_eq!(cgroup_cpus(Some("max 100000"), Some("0-3,8\n")), 5.0);
    assert!(cgroup_cpus(None, None) >= 1.0);
    assert!(is_running("9 (a (b)) R 1 2") && !is_running("9 (a (b)) S 1 2"));
    let dir = std::env::temp_dir().join(format!("hm-cg-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let w = |n: &str, c: &str| std::fs::write(dir.join(n), c).unwrap();
    w("cpu.max", "max 100000\n");
    w("cpuset.cpus.effective", "0-11\n");
    w("cpu.stat", "usage_usec 1000000\n");
    w("cgroup.procs", &format!("{}\n", std::process::id()));
    let p = ProcFs::with_cgroup(dir.to_str().unwrap());
    assert_eq!(p.container_cpu(), Some(0.0)); // first call
    w("cpu.stat", "usage_usec 1000000\n");
    assert_eq!(p.container_cpu(), Some(0.0)); // no usage since
    assert!(p.runnable().is_some());
    assert!(ProcFs::with_cgroup("/nonexistent-cgroup").container_cpu().is_none());
    assert!(ProcFs::with_cgroup("/nonexistent-cgroup").runnable().is_none());
    std::fs::remove_dir_all(&dir).ok();
}

// --- the retired "Send to Claude" button ------------------------------------------------------------

// --- disk care ---------------------------------------------------------------------------------------

fn disk_values(disk_pct: f64) -> Values {
    let mut v = values(100.0, 5.0, 50.0);
    v.insert("disk_pct".into(), disk_pct);
    v
}

fn aged(dir: &std::path::Path, name: &str, age_secs: u64) -> std::path::PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, vec![1u8; 1000]).unwrap();
    let f = std::fs::File::options().write(true).open(&p).unwrap();
    f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs)).unwrap();
    p
}

/// A monitor with a fake cleaner that records each call's `urgent`, and a folder of leftovers.
fn disk_fixture() -> (Fx, Arc<Mutex<Vec<bool>>>, std::path::PathBuf) {
    let f = monitor();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let c2 = calls.clone();
    disk::add_cleaner(&f.m.app, "pfp pictures", move |_, urgent| {
        c2.lock().unwrap().push(urgent);
        disk::Freed { files: 3, bytes: 5 * 1024 * 1024 }
    });
    let dir = std::path::PathBuf::from(tmp_state()).parent().unwrap().join("bot");
    std::fs::create_dir_all(&dir).unwrap();
    disk::set_dirs(&f.m.app, vec![dir.clone()]);
    (f, calls, dir)
}

#[test]
fn full_disk_runs_the_cleaners_and_says_what_it_freed() {
    let (f, calls, dir) = disk_fixture();
    let old_tmp = aged(&dir, "state.json.tmp", 7200);
    let new_tmp = aged(&dir, "rss.json.tmp", 60);
    let quote = aged(&dir, "quote_1765630000.123.png", 7200);
    let prev = aged(&dir, "izies-pet.prev", 7200);
    let corrupt = aged(&dir, "check_emoji_state.json.corrupt", 8 * 86400);
    let notes = aged(&dir, "notes.txt", 8 * 86400);
    let full = disk_values(95.0);
    let p = f.m.problems(&full);
    let at = 1_000_000.0;
    // first sample over: only the quiet hourly cleanup (not urgent yet, nothing posted)
    f.m.care_for_disk(&full, &p, at);
    assert_eq!(*calls.lock().unwrap(), [false]);
    assert!(!old_tmp.exists() && !quote.exists());
    assert!(new_tmp.exists() && prev.exists() && corrupt.exists() && notes.exists());
    assert!(post_texts(&f).is_empty());
    // over for recover_after (3) samples: urgent
    f.m.care_for_disk(&full, &p, at + 60.0);
    f.m.care_for_disk(&full, &p, at + 120.0);
    assert_eq!(*calls.lock().unwrap(), [false, true]);
    assert!(!corrupt.exists(), "old corrupt backups go when the disk is full");
    assert!(prev.exists() && notes.exists() && new_tmp.exists());
    let posts = post_texts(&f);
    assert_eq!(posts.len(), 1);
    assert!(posts[0].contains("the disk was 95% full (limit 90%), so I cleaned up 5.0 MB: leftover files 0.0 MB (1 files), pfp pictures 5.0 MB (3 files). It's 10% full now"), "{}", posts[0]);
    // still full: waits 30 minutes before trying again
    f.m.care_for_disk(&full, &p, at + 180.0);
    assert_eq!(calls.lock().unwrap().len(), 2);
    f.m.care_for_disk(&full, &p, at + 120.0 + disk::URGENT_SECONDS);
    assert_eq!(calls.lock().unwrap().last(), Some(&true));
    assert_eq!(post_texts(&f).len(), 2);
    // back under: the count starts over
    let ok = disk_values(50.0);
    f.m.care_for_disk(&ok, &f.m.problems(&ok), at + 4000.0);
    assert_eq!(f.m.state.lock().unwrap().recovery.disk_over, 0);
}

#[test]
fn disk_cleanup_waits_for_auto_recovery() {
    let (f, calls, _dir) = disk_fixture();
    f.m.state.lock().unwrap().settings.set_switch("auto_recover", false);
    let full = disk_values(95.0);
    let p = f.m.problems(&full);
    for i in 0..5 {
        f.m.care_for_disk(&full, &p, 1_000_000.0 + 60.0 * i as f64);
    }
    // the hourly tidy still runs; nothing urgent, nothing posted
    assert_eq!(*calls.lock().unwrap(), [false]);
    assert!(post_texts(&f).is_empty());
}

#[test]
fn still_full_lists_the_biggest_things() {
    let dir = std::path::PathBuf::from(tmp_state()).parent().unwrap().join("big");
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(dir.join("models").join("a.gguf"), vec![0u8; 3000]).unwrap();
    std::fs::write(dir.join("small.json"), b"{}").unwrap();
    let big = disk::biggest(&dir, 5);
    assert_eq!(big[0], ("models".to_string(), 3000));
    assert_eq!(big[1].0, "small.json");
}

#[test]
fn distinctive_and_opaque_provider_credentials_are_redacted() {
    let vars = [
        ("LOSTFM_PUSH_TOKEN", "opaque-lostfm-push"), ("LOSTFM_INBOX_TOKEN", "opaque-lostfm-inbox"),
        ("SPOTIFY_CLIENT_SECRET", "opaque-spotify-client"), ("SPOTIFY_REFRESH_TOKEN", "opaque-spotify-refresh"),
        ("LASTFM_API_KEY", "opaque-lastfm-key"), ("STEAM_API_KEY", "opaque-steam-key"),
        ("WEBSUB_SECRET", "opaque-websub-secret"),
    ];
    let redactor = Redactor::new(redact::secret_values_from(vars.iter().map(|(k, v)| (k.to_string(), v.to_string()))));
    for (_, val) in vars { assert_eq!(redactor.redact(val), REDACTED); }
    for prefix in ["github_pat_", "ghp_", "sk-proj-", "xoxb-", "xoxp-", "xoxc-", "xoxd-", "xapp-"] {
        let val = format!("{prefix}{}", "A".repeat(35));
        assert_eq!(redactor.redact(&val), REDACTED);
    }
    assert!(!redactor.redact("https://fake:synthetic@example.test/feed").contains("synthetic"));
}

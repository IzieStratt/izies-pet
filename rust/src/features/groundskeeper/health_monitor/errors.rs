//! Error capture of health_monitor.py: the stdout/stderr `_Tee` line parser, `report_error`, the dedup maps and
//! the once-a-minute batched report.
use super::{escape, Monitor, TAG};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::OnceLock;

pub const MAX_PENDING_ERRORS: usize = 500;
pub const MAX_ERROR_KEYS: usize = 2000;
pub const MAX_LINE: usize = 64 * 1024;
pub const MAX_DETAIL_LINES: usize = 200;

fn log_error_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\S+ \S+ (ERROR|CRITICAL) \[([^\]]+)\] (.*)").unwrap())
}
fn print_error_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)failed|failure|error|exception|couldn't|could not").unwrap())
}
fn level_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r" (INFO|DEBUG|WARNING) \[").unwrap())
}
fn tag_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\s*\[([^\]]+)\]").unwrap())
}
fn noise_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\b[0-9a-f]{8,}\b|\b[UCFTWD][A-Z0-9]{8,}\b|\d+(\.\d+)?").unwrap())
}

/// `PRINT_ERROR_RE.search(line)`: `(?<![+\w-])(failed|...)(?![+\w-])` without lookaround.
pub fn print_error_matches(line: &str) -> bool {
    let bad = |c: char| c == '+' || c == '-' || c.is_alphanumeric() || c == '_';
    print_error_re().find_iter(line).any(|m| {
        let before = line[..m.start()].chars().next_back();
        let after = line[m.end()..].chars().next();
        !before.map(bad).unwrap_or(false) && !after.map(bad).unwrap_or(false)
    })
}

#[derive(Default, Clone)]
pub struct Building {
    title: String,
    source: String,
    detail: Vec<String>,
    in_traceback: bool,
    cut: usize,
}

/// A finished error: (title, detail, source).
pub type Found = (String, String, String);

#[derive(Default)]
pub struct LineParser {
    pub(super) buffer: String,
    pub(super) current: Option<Building>,
}

impl Building {
    pub fn detail_len(&self) -> usize {
        self.detail.len()
    }
}

fn truncate_chars(line: &str) -> String {
    if line.chars().count() > MAX_LINE {
        let cut: String = line.chars().take(MAX_LINE).collect();
        format!("{cut} [truncated]")
    } else {
        line.to_string()
    }
}

impl LineParser {
    /// `_Tee.write`'s parsing half: whole lines go to the state machine, a long unterminated tail is passed on
    /// as a truncated line.
    pub fn feed(&mut self, data: &str, out: &mut Vec<Found>) {
        self.buffer.push_str(data);
        if self.buffer.contains('\n') {
            let buf = std::mem::take(&mut self.buffer);
            let mut parts: Vec<&str> = buf.split('\n').collect();
            let rest = parts.pop().unwrap_or("").to_string();
            for line in parts {
                self.line(&truncate_chars(line), out);
            }
            self.buffer = rest;
        }
        if self.buffer.len() > MAX_LINE && self.buffer.chars().count() > MAX_LINE {
            let head: String = self.buffer.chars().take(MAX_LINE).collect();
            self.buffer.clear();
            self.line(&format!("{head} [truncated]"), out);
        }
    }

    fn line(&mut self, line: &str, out: &mut Vec<Found>) {
        if line.contains(TAG) {
            return;
        }
        if let Some(cur) = self.current.as_mut() {
            let continuation = line.starts_with([' ', '\t']) || line.starts_with("Traceback") || line.starts_with("During handling") || line.starts_with("The above exception") || line.trim().is_empty();
            if continuation {
                if cur.detail.len() >= MAX_DETAIL_LINES {
                    cur.cut += 1;
                } else {
                    cur.detail.push(line.to_string());
                }
                if line.starts_with("Traceback") {
                    cur.in_traceback = true;
                }
                return;
            }
            if cur.in_traceback {
                cur.detail.push(line.to_string());
                if cur.title.is_empty() {
                    cur.title = line.to_string();
                }
                cur.in_traceback = false;
                self.finish(out);
                return;
            }
            self.finish(out);
        }
        if let Some(c) = log_error_re().captures(line) {
            self.current = Some(Building { title: c[3].to_string(), source: c[2].to_string(), ..Default::default() });
        } else if line.starts_with("Traceback") {
            self.current = Some(Building { source: "traceback".into(), detail: vec![line.to_string()], in_traceback: true, ..Default::default() });
        } else if print_error_matches(line) && !level_re().is_match(line) {
            let source = tag_re().captures(line).map(|t| t[1].to_string()).unwrap_or_else(|| "output".into());
            self.current = Some(Building { title: line.trim().to_string(), source, ..Default::default() });
        }
    }

    fn finish(&mut self, out: &mut Vec<Found>) {
        if let Some(mut e) = self.current.take() {
            if !e.title.is_empty() {
                if e.cut > 0 {
                    let at = e.detail.len().saturating_sub(1);
                    e.detail.insert(at, format!("[{} more lines truncated]", e.cut));
                }
                out.push((e.title, e.detail.join("\n"), e.source));
            }
        }
    }
}

/// Insertion-ordered map with O(log n) oldest eviction (a Python dict used as an LRU-ish bound).
#[derive(Default)]
pub struct Ordered<V> {
    map: HashMap<String, (u64, V)>,
    order: std::collections::BTreeMap<u64, String>,
    seq: u64,
}

impl<V> Ordered<V> {
    pub fn len(&self) -> usize {
        self.map.len()
    }
    pub fn get(&self, k: &str) -> Option<&V> {
        self.map.get(k).map(|(_, v)| v)
    }
    pub fn contains(&self, k: &str) -> bool {
        self.map.contains_key(k)
    }
    /// Inserts (keeping the position when the key exists, like a dict).
    pub fn set(&mut self, k: &str, v: V) {
        if let Some(slot) = self.map.get_mut(k) {
            slot.1 = v;
            return;
        }
        self.seq += 1;
        self.order.insert(self.seq, k.to_string());
        self.map.insert(k.to_string(), (self.seq, v));
    }
    pub fn remove(&mut self, k: &str) -> Option<V> {
        let (seq, v) = self.map.remove(k)?;
        self.order.remove(&seq);
        Some(v)
    }
    pub fn keys(&self) -> Vec<String> {
        self.order.values().cloned().collect()
    }
    /// `_bound`: drops the oldest keys until at most `limit` remain.
    pub fn bound(&mut self, limit: usize) {
        while self.map.len() > limit {
            let Some((&seq, _)) = self.order.iter().next() else { break };
            if let Some(k) = self.order.remove(&seq) {
                self.map.remove(&k);
            }
        }
    }
}

pub struct Pending {
    pub title: String,
    pub detail: String,
    pub source: String,
    pub key: String,
}

pub struct ErrState {
    pub pending: Vec<Pending>,
    pub dropped: usize,
    pub last_sent: Ordered<f64>,
    pub suppressed: Ordered<u64>,
    pub recent: VecDeque<(f64, Value)>,
    pub max_pending: usize,
    pub max_keys: usize,
}

impl Default for ErrState {
    fn default() -> Self {
        ErrState { pending: vec![], dropped: 0, last_sent: Ordered::default(), suppressed: Ordered::default(), recent: VecDeque::new(), max_pending: MAX_PENDING_ERRORS, max_keys: MAX_ERROR_KEYS }
    }
}

/// An error being reported: `{**error, "count", "earlier"}`.
pub struct Fresh {
    pub title: String,
    pub detail: String,
    pub source: String,
    pub key: String,
    pub count: u64,
    pub earlier: i64,
}

fn chars_prefix(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}
fn chars_suffix(s: &str, n: usize) -> String {
    let c = s.chars().count();
    s.chars().skip(c.saturating_sub(n)).collect()
}

pub fn error_container(e: &Fresh) -> Value {
    let detail = e.detail.trim();
    let mut notes = vec![format!("`{}`", escape(&chars_prefix(&e.source, 60)))];
    if e.count > 1 {
        notes.push(format!("×{}", e.count));
    }
    if e.earlier > 0 {
        notes.push(format!("{} more since last time", e.earlier));
    }
    let body = if detail.is_empty() { chars_prefix(&e.title, 2800) } else { chars_suffix(detail, 2800) };
    let title = chars_prefix(&e.title, 150);
    json!({"type": "container", "title": {"type": "plain_text", "text": if title.is_empty() { "error".to_string() } else { title }},
        "subtitle": {"type": "mrkdwn", "text": chars_prefix(&notes.join(" · "), 150)},
        "is_collapsible": true, "default_collapsed": true,
        "child_blocks": [{"type": "rich_text", "elements": [{"type": "rich_text_preformatted", "elements": [{"type": "text", "text": body}]}]}]})
}

pub fn error_blocks(errors: &[Fresh], dropped: usize) -> (String, Vec<Value>) {
    let count: u64 = errors.iter().map(|e| e.count).sum();
    let mut sources: Vec<&str> = vec![];
    for e in errors {
        if !sources.contains(&e.source.as_str()) {
            sources.push(&e.source);
        }
    }
    let where_ = if sources.len() == 1 { format!(" in {}", sources[0]) } else { String::new() };
    let line = format!("*{count} error{}{where_}*", if count != 1 { "s" } else { "" });
    let mut blocks = vec![json!({"type": "section", "text": {"type": "mrkdwn", "text": line}, "accessory": super::blocks::open_accessory()})];
    blocks.extend(errors.iter().take(8).map(error_container));
    if errors.len() > 8 {
        blocks.push(json!({"type": "context", "elements": [{"type": "mrkdwn", "text": format!("and {} more", errors.len() - 8)}]}));
    }
    if dropped > 0 {
        blocks.push(json!({"type": "context", "elements": [{"type": "mrkdwn", "text": format!("{dropped} more not shown (too many errors at once)")}]}));
    }
    (format!("{count} error(s){where_}: {}", chars_prefix(&errors[0].title, 200)), blocks)
}

impl Monitor {
    /// Feeds raw output (log lines) to the error parser; the Python `_Tee.write` minus the pass-through.
    pub fn capture(&self, data: &str) {
        self.capture_stream(1, data);
    }

    /// `stream` 0 is stdout's tee, 1 stderr's (each keeps its own buffer and half-built error).
    pub fn capture_stream(&self, stream: usize, data: &str) {
        let mut found = Vec::new();
        {
            let Ok(mut p) = self.parsers[stream.min(1)].lock() else { return };
            p.feed(data, &mut found);
        }
        for (title, detail, source) in found {
            self.report_error(&title, &detail, &source);
        }
    }

    pub fn report_error(&self, title: &str, detail: &str, source: &str) {
        let (title, detail, source) = (self.redact(title), self.redact(detail), self.redact(source));
        let raw = format!("{source}|{title}");
        let key = chars_prefix(&noise_re().replace_all(&raw, "#"), 300);
        let mut e = self.errors.lock().unwrap();
        if e.pending.len() < e.max_pending {
            e.pending.push(Pending { title: title.clone(), detail: detail.clone(), source: source.clone(), key });
        } else {
            e.dropped += 1;
        }
        if e.recent.len() >= 20 {
            e.recent.pop_front();
        }
        e.recent.push_back((super::now(), json!({"title": title, "detail": detail, "source": source})));
    }

    /// `_flush_errors`.
    pub fn flush_errors(&self) -> Result<(), String> {
        let (pending, dropped) = {
            let mut e = self.errors.lock().unwrap();
            (std::mem::take(&mut e.pending), std::mem::take(&mut e.dropped))
        };
        let now = super::now();
        let (cooldown, reports_on) = {
            let s = self.state.lock().unwrap();
            (s.settings.num("error_cooldown_minutes") * 60.0, s.settings.switch("error_reports"))
        };
        let mut fresh: Vec<Fresh> = Vec::new();
        let errors = {
            let mut e = self.errors.lock().unwrap();
            for p in pending {
                let idx = fresh.iter().position(|f| f.key == p.key);
                let last = e.last_sent.get(&p.key).copied().unwrap_or(0.0);
                if now - last < cooldown || idx.is_some() {
                    let n = e.suppressed.get(&p.key).copied().unwrap_or(0) + 1;
                    e.suppressed.set(&p.key, n);
                    if let Some(i) = idx {
                        fresh[i].count += 1;
                    }
                    continue;
                }
                fresh.push(Fresh { title: p.title, detail: p.detail, source: p.source, key: p.key, count: 1, earlier: 0 });
            }
            let max = e.max_keys;
            e.suppressed.bound(max);
            if fresh.is_empty() || !reports_on {
                return Ok(());
            }
            for f in fresh.iter_mut() {
                e.last_sent.remove(&f.key);
                e.last_sent.set(&f.key, now);
                f.earlier = e.suppressed.remove(&f.key).unwrap_or(0) as i64 - (f.count as i64 - 1);
            }
            e.last_sent.bound(max);
            fresh
        };
        let (text, blocks) = error_blocks(&errors, dropped);
        self.post_bounded(&blocks, &text, 20.0).map(|_| ())
    }
}

#[allow(dead_code)]
fn _unused(_: &Building) {}

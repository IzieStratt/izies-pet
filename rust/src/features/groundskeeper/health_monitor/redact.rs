//! `redact()` of health_monitor.py: env var secrets by value, tokens by shape, and key=/token= parameters.
//!
//! Python's `SECRET_PARAM_RE` has a negative lookahead (`(?!\[redacted\])`) that the `regex` crate lacks; it is
//! emulated by rejecting a match whose value starts with `[redacted]` and searching on from the next character.
use regex::Regex;
use std::sync::OnceLock;

pub const REDACTED: &str = "[redacted]";
pub const REDACT_WINDOW: usize = 4096;
pub const REDACT_OVERLAP: usize = 1024;

fn secret_name_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)KEY|TOKEN|SECRET|PASSWORD|PASS|XOX|COOKIE|AUTH|SESSION|CREDENTIAL|WEBHOOK").unwrap())
}

// One scan rather than one pass over the log line for each provider. Formats without a distinct
// prefix (Spotify, Steam, Last.fm, Lost.fm and WebSub) use exact configured values and named fields.
fn shapes() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(concat!(
        r"(?i:\b(?:bearer|basic)\s+)[A-Za-z0-9._~+/=-]{8,}",
        r"|\bxox[a-z]-[A-Za-z0-9%_-]{10,}",
        r"|\bxapp-[A-Za-z0-9-]{10,}",
        r"|\b(?:sk|pk|rk)-[A-Za-z0-9_-]{16,}",
        r"|\b(?:github_pat_[A-Za-z0-9_]{20,}|gh[pousr]_[A-Za-z0-9]{20,})",
        r"|\bAIza[0-9A-Za-z_-]{30,}",
        r"|\bey[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}",
        r#"|https://hooks\.slack\.com/[^\s"'>]+"#,
        r#"|https?://[^/\s<>'"@]+@"#,
    )).unwrap())
}

#[cfg(test)]
pub fn param_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(concat!(
            r#"(?i)(["']?\b[\w-]{0,64}(?:key|token|secret|password|passwd|sig|signature|auth|cookie|session)[\w-]{0,64}["']?\s*[=:]\s*["']?)"#,
            r#"([^\s"'&,;)}\]]{6,})"#
        ))
        .unwrap()
    })
}

fn is_value_char(c: char) -> bool {
    !(c.is_whitespace() || matches!(c, '"' | '\'' | '&' | ',' | ';' | ')' | '}' | ']'))
}

fn is_word(c: char) -> bool {
    regex_syntax::is_word_character(c)
}

/// Does `kw` (lowercase ASCII) match at the start of `chars`, ignoring case the way `(?i)` does (the Kelvin sign
/// folds to `k` and the long s to `s`)?
fn kw_at(chars: &[char], kw: &str) -> bool {
    kw.len() <= chars.len()
        && kw.chars().zip(chars).all(|(k, &c)| match k {
            'k' => matches!(c, 'k' | 'K' | '\u{212A}'),
            's' => matches!(c, 's' | 'S' | '\u{17F}'),
            k => c.to_ascii_lowercase() == k,
        })
}

const KEYWORDS: [&str; 10] = ["key", "token", "secret", "password", "passwd", "sig", "signature", "auth", "cookie", "session"];

/// Hand-written equivalent of `SECRET_PARAM_RE`'s search (the regex's Unicode `[\w-]{0,64}` pair compiles to a
/// multi-megabyte program): `(["']?\b[\w-]{0,64}KEYWORD[\w-]{0,64}["']?\s*[=:]\s*["']?)([^\s"'&,;)}\]]{6,})`, leftmost.
/// Returns (match start, value start, value end) in bytes of the first match starting at or after `pos`.
fn find_param(hay: &str, pos: usize) -> Option<(usize, usize, usize)> {
    const MAXRUN: usize = 64 + 9 + 64; // longest word run that can still be split around a keyword
    let is_quote = |c: char| c == '"' || c == '\'';
    let prev_word = |at: usize| hay[..at].chars().next_back().map_or(false, is_word);
    let mut i = pos;
    while i <= hay.len() {
        let rest = &hay[i..];
        let Some(c) = rest.chars().next() else { return None };
        let p = if is_quote(c) { i + 1 } else { i };
        'start: {
            // \b at p
            let next_word = hay[p..].chars().next().map_or(false, is_word);
            if prev_word(p) == next_word {
                break 'start;
            }
            // the maximal [\w-] run from p (long runs cannot hold a keyword with 64 word characters each side)
            let run: Vec<char> = hay[p..].chars().take(MAXRUN + 1).take_while(|&c| is_word(c) || c == '-').collect();
            if run.len() > MAXRUN {
                break 'start;
            }
            let e = run.len();
            let fits = (0..e).any(|k| k <= 64 && KEYWORDS.iter().any(|kw| kw_at(&run[k..], kw) && e - (k + kw.len()) <= 64));
            if !fits {
                break 'start;
            }
            let mut q = p + run.iter().map(|c| c.len_utf8()).sum::<usize>();
            let skip = |q: &mut usize, f: &dyn Fn(char) -> bool| {
                while let Some(c) = hay[*q..].chars().next() {
                    if !f(c) {
                        break;
                    }
                    *q += c.len_utf8();
                }
            };
            if hay[q..].chars().next().map_or(false, is_quote) {
                q += 1;
            }
            skip(&mut q, &|c| c.is_whitespace());
            if !hay[q..].starts_with(|c| c == '=' || c == ':') {
                break 'start;
            }
            q += 1;
            skip(&mut q, &|c| c.is_whitespace());
            if hay[q..].chars().next().map_or(false, is_quote) {
                q += 1;
            }
            let vs = q;
            skip(&mut q, &is_value_char);
            if hay[vs..q].chars().count() < 6 {
                break 'start;
            }
            return Some((i, vs, q));
        }
        i += c.len_utf8();
    }
    None
}

/// Next valid `SECRET_PARAM_RE` match at or after byte `pos` in `text[..end]`: (group 1 end = value start, value end,
/// match start). Matches whose value is already `[redacted]` are skipped like the lookahead does.
fn next_param(text: &str, end: usize, mut pos: usize) -> Option<(usize, usize, usize)> {
    let hay = &text[..end];
    while pos <= hay.len() {
        let (ms, vs, ve) = find_param(hay, pos)?;
        if hay[vs..].starts_with(REDACTED) {
            let step = hay[ms..].chars().next().map(char::len_utf8).unwrap_or(1);
            pos = ms + step;
            continue;
        }
        return Some((vs, ve, ms));
    }
    None
}

/// Values of env vars whose names look secret (>= 8 chars), longest first.
pub fn secret_values_from(vars: impl Iterator<Item = (String, String)>) -> Vec<String> {
    let mut values: Vec<String> = vars.filter(|(k, v)| secret_name_re().is_match(k) && v.chars().count() >= 8).map(|(_, v)| v).collect();
    values.sort();
    values.dedup();
    values.sort_by_key(|v| std::cmp::Reverse(v.chars().count()));
    values
}

pub struct Redactor {
    secrets: Vec<String>,
}

impl Redactor {
    pub fn new(secrets: Vec<String>) -> Redactor {
        Redactor { secrets }
    }

    pub fn from_env() -> Redactor {
        Redactor::new(secret_values_from(std::env::vars()))
    }

    pub fn redact(&self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let mut text = text.to_string();
        for value in &self.secrets {
            if text.contains(value.as_str()) {
                text = text.replace(value.as_str(), REDACTED);
            }
        }
        if let std::borrow::Cow::Owned(clean) = shapes().replace_all(&text, REDACTED) {
            text = clean;
        }
        if text.chars().count() > REDACT_WINDOW {
            return redact_params_windowed(&text);
        }
        redact_params(&text)
    }
}

/// Cheap necessary condition for `SECRET_PARAM_RE` to match anywhere: a `=` or `:` and one of the name words
/// (ASCII case-insensitive, plus the two non-ASCII characters Unicode case folding maps onto `k` and `s`).
/// It lets the (very large, Unicode `\w{0,64}`) regex stay uncompiled for the usual log line.
fn may_have_param(text: &str) -> bool {
    if !text.bytes().any(|b| b == b'=' || b == b':') {
        return false;
    }
    let folded: String = text
        .chars()
        .map(|c| match c {
            '\u{17F}' => 's',
            '\u{212A}' => 'k',
            c => c.to_ascii_lowercase(),
        })
        .collect();
    ["key", "token", "secret", "password", "passwd", "sig", "auth", "cookie", "session"].iter().any(|w| folded.contains(w))
}

/// `SECRET_PARAM_RE.sub(lambda m: m.group(1) + REDACTED, text)`.
pub fn redact_params(text: &str) -> String {
    if !may_have_param(text) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let (mut last, mut pos) = (0, 0);
    while let Some((vs, ve, ms)) = next_param(text, text.len(), pos) {
        out.push_str(&text[last..vs]);
        out.push_str(REDACTED);
        let _ = ms;
        last = ve;
        pos = ve.max(vs + 1);
        if pos > text.len() {
            break;
        }
    }
    out.push_str(&text[last..]);
    out
}

/// `_redact_params_windowed`: overlapping windows (in characters), values cut at a seam followed to their end.
pub fn redact_params_windowed(text: &str) -> String {
    if !may_have_param(text) {
        return text.to_string();
    }
    let mut offs: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    let n = offs.len();
    offs.push(text.len());
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut start = 0;
    while start < n {
        let end = n.min(start + REDACT_WINDOW);
        let (bs, be) = (offs[start], offs[end]);
        let mut pos = bs;
        while let Some((vs, raw_end, _ms)) = next_param(text, be, pos) {
            let mut ve = raw_end;
            if ve == be && end < n {
                ve += text[ve..].chars().take_while(|c| is_value_char(*c)).map(char::len_utf8).sum::<usize>();
            }
            spans.push((vs, ve));
            pos = raw_end.max(vs + 1);
            if pos >= be {
                break;
            }
        }
        if end == n {
            break;
        }
        start = end - REDACT_OVERLAP;
    }
    if spans.is_empty() {
        return text.to_string();
    }
    spans.sort();
    let mut out = String::new();
    let mut last = 0;
    for (a, b) in spans {
        if b <= last {
            continue;
        }
        if a < last {
            last = b;
            continue;
        }
        out.push_str(&text[last..a]);
        out.push_str(REDACTED);
        last = b;
    }
    out.push_str(&text[last..]);
    out
}

#[cfg(test)]
mod hand_matcher_tests {
    use super::*;

    #[test]
    fn matches_the_regex() {
        let frags = ["key", "KEY", "Token", "secret", "password", "passwd", "sig", "signature", "AUTH", "cookie", "session", "\u{212A}ey", "\u{17F}ecret", "=", ":", " ", "  ", "\t", "\"", "'", "-", "_", "a", "Zz", "9", "é", "日本", "[redacted]", "abcdef", "&", ",", ")", "x", "\u{a0}", "\n", "k", "e", "y"];
        let mut seed = 12345u64;
        let mut next = move || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize
        };
        let mut hits = 0;
        for _ in 0..60000 {
            let n = 1 + next() % 14;
            let text: String = (0..n).map(|_| frags[next() % frags.len()]).collect();
            let mut pos = 0;
            if next() % 3 == 0 {
                while !text.is_char_boundary(pos) || pos < next() % (text.len() + 1) {
                    pos = (pos + 1).min(text.len());
                    if pos == text.len() {
                        break;
                    }
                }
            }
            let want = param_re().captures_at(&text, pos).map(|c| (c.get(0).unwrap().start(), c.get(2).unwrap().start(), c.get(2).unwrap().end()));
            hits += want.is_some() as usize;
            assert_eq!(find_param(&text, pos), want, "text={text:?} pos={pos}");
        }
        assert!(hits > 300, "only {hits} matches exercised");
    }

    #[test]
    fn long_runs() {
        for n in [60, 64, 65, 70, 130, 137, 138, 300] {
            for tail in [0usize, 1, 60, 64, 65] {
                let text = format!("{}key{}=abcdefgh", "a".repeat(n), "b".repeat(tail));
                let want = param_re().captures_at(&text, 0).map(|c| (c.get(0).unwrap().start(), c.get(2).unwrap().start(), c.get(2).unwrap().end()));
                assert_eq!(find_param(&text, 0), want, "n={n} tail={tail}");
            }
        }
    }
}

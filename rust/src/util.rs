//! Pure helpers ported from src/shared.py (time, duration, link parsing, URL quoting).
use regex::Regex;
use std::sync::OnceLock;

/// `parse_clock_time(value, default=(21, 30))`: accepts "8:30PM", "8:30AM" or "21:30".
pub fn parse_clock_time(value: &str) -> (u32, u32) {
    const DEFAULT: (u32, u32) = (21, 30);
    let value = value.trim().to_uppercase();
    let (body, meridiem) = if let Some(b) = value.strip_suffix("PM") {
        (b, Some(true))
    } else if let Some(b) = value.strip_suffix("AM") {
        (b, Some(false))
    } else {
        (value.as_str(), None)
    };
    let parts: Vec<&str> = body.split(':').collect();
    if parts.len() != 2 {
        return DEFAULT;
    }
    let (Ok(mut hour), Ok(minute)) = (parts[0].trim().parse::<i64>(), parts[1].trim().parse::<i64>())
    else {
        return DEFAULT;
    };
    match meridiem {
        Some(true) if hour != 12 => hour += 12,
        Some(false) if hour == 12 => hour = 0,
        _ => {}
    }
    if !((0..=23).contains(&hour) && (0..=59).contains(&minute)) {
        return DEFAULT;
    }
    (hour as u32, minute as u32)
}

/// Slack's link markup turned back into plain addresses, so a command reads a link the same however it was
/// written: `<https://x|label>` (a pasted hyperlink with its own text, or a link Slack shortened) and `<https://x>`
/// both become `https://x`, with Slack's `&amp;` undone. Mentions (`<@U…>`, `<#C…|name>`, `<!here>`) stay as they are.
/// A link run up against other text gets a space so it stays its own word.
pub fn unwrap_slack_links(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?i)<((?:https?|feed):[^|>\s]+)(?:\|[^>]*)?>").unwrap());
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for c in re.captures_iter(text) {
        let m = c.get(0).unwrap();
        out.push_str(&text[last..m.start()]);
        if out.chars().next_back().is_some_and(|ch| !ch.is_whitespace()) {
            out.push(' ');
        }
        let url = c[1].replace("&amp;", "&");
        // a bare domain typed in a message, which Slack links as http:// with the domain as its text: keep what was
        // typed, so readers that want https add it themselves
        let typed = c.get(0).unwrap().as_str().strip_suffix('>').and_then(|t| t.split_once('|')).map(|(_, label)| label.replace("&amp;", "&"));
        match typed.filter(|t| url.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://")) && url[7..] == *t) {
            Some(t) => out.push_str(&t),
            None => out.push_str(&url),
        }
        if text[m.end()..].chars().next().is_some_and(|ch| !ch.is_whitespace()) {
            out.push(' ');
        }
        last = m.end();
    }
    out.push_str(&text[last..]);
    out
}

/// `parse_thread_ts(link)`: pulls "1234567890.123456" out of a permalink or a raw ts.
pub fn parse_thread_ts(link: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"p(\d{10})(\d{6})|(\d{10})\.(\d{6})").unwrap());
    let mut link = link.trim();
    if link.starts_with('<') && link.ends_with('>') && link.len() >= 2 {
        link = &link[1..link.len() - 1];
    }
    let caps = re.captures(link)?;
    if let Some(a) = caps.get(1) {
        Some(format!("{}.{}", a.as_str(), caps.get(2)?.as_str()))
    } else {
        Some(format!("{}.{}", caps.get(3)?.as_str(), caps.get(4)?.as_str()))
    }
}

/// `parse_thread_root_ts(link)`: like [`parse_thread_ts`], but a permalink to a thread reply
/// (`...?thread_ts=<root>`) yields the root ts, so thread commands work on the whole thread.
pub fn parse_thread_root_ts(link: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"[?&]thread_ts=(\d{10}\.\d{6})").unwrap());
    if let Some(c) = re.captures(link) {
        return Some(c[1].to_string());
    }
    parse_thread_ts(link)
}

/// `parse_channel_id(link)`: channel from `/archives/<id>` or `/client/<team>/<id>`.
pub fn parse_channel_id(link: &str) -> Option<String> {
    static ARCHIVES: OnceLock<Regex> = OnceLock::new();
    static CLIENT: OnceLock<Regex> = OnceLock::new();
    let archives = ARCHIVES.get_or_init(|| Regex::new(r"/archives/([A-Z0-9]+)").unwrap());
    let client = CLIENT.get_or_init(|| Regex::new(r"/client/[A-Z0-9]+/([A-Z0-9]+)").unwrap());
    archives
        .captures(link)
        .or_else(|| client.captures(link))
        .map(|c| c[1].to_string())
}

/// `format_duration(seconds)`: "1 hour 1 minute", "2 minutes".
pub fn format_duration(seconds: i64) -> String {
    let m = seconds.div_euclid(60);
    let h = m.div_euclid(60);
    let m = m.rem_euclid(60);
    let plural = |n: i64, word: &str| format!("{n} {word}{}", if n != 1 { "s" } else { "" });
    if h != 0 {
        format!("{} {}", plural(h, "hour"), plural(m, "minute"))
    } else {
        plural(m, "minute")
    }
}

/// `format_short_duration(seconds)`: "1h 30m", "10m". Fractional input truncates like int().
pub fn format_short_duration(seconds: f64) -> String {
    let total = seconds.trunc() as i64;
    let hours = total.div_euclid(3600);
    let minutes = total.rem_euclid(3600).div_euclid(60);
    match (hours != 0, minutes != 0) {
        (true, true) => format!("{hours}h {minutes}m"),
        (true, false) => format!("{hours}h"),
        _ => format!("{minutes}m"),
    }
}

/// `slack_time(ts)`: a Slack date token rendered in the viewer's timezone.
pub fn slack_time(ts: i64) -> String {
    format!("<!date^{ts}^{{time}}|time>")
}

/// `spotify_search(q)`: `urllib.parse.quote` with its default safe="/".
pub fn spotify_search(q: &str) -> String {
    format!("https://open.spotify.com/search/{}", quote(q))
}

/// Percent-encodes everything except unreserved characters (for query-string values).
pub fn query_encode(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Python `repr(float)` / `str(float)`: shortest round-trip digits, fixed notation for decimal exponents in
/// `-4 < decpt <= 16`, otherwise `d.ddde+XX` with at least two exponent digits (`1e-05`, `1e+16`), `inf`, `nan`.
pub fn py_float_repr(x: f64) -> String {
    if x.is_nan() {
        return "nan".into();
    }
    if x.is_infinite() {
        return if x < 0.0 { "-inf".into() } else { "inf".into() };
    }
    let sign = if x.is_sign_negative() { "-" } else { "" };
    if x == 0.0 {
        return format!("{sign}0.0");
    }
    // `{:e}` gives the shortest round-trip digits: "1.2345e-5"
    let e = format!("{:e}", x.abs());
    let (mant, exp) = e.split_once('e').unwrap_or((&e, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let decpt = exp + 1;
    if decpt > 16 || decpt < -3 {
        let mut m = digits[..1].to_string();
        if digits.len() > 1 {
            m.push('.');
            m.push_str(&digits[1..]);
        }
        let e10 = decpt - 1;
        return format!("{sign}{m}e{}{:02}", if e10 < 0 { '-' } else { '+' }, e10.abs());
    }
    let n = digits.len() as i32;
    let body = if decpt <= 0 {
        format!("0.{}{}", "0".repeat((-decpt) as usize), digits)
    } else if decpt >= n {
        format!("{}{}.0", digits, "0".repeat((decpt - n) as usize))
    } else {
        format!("{}.{}", &digits[..decpt as usize], &digits[decpt as usize..])
    };
    format!("{sign}{body}")
}

/// Code points of the digit zero of every Unicode decimal-digit (Nd) run of ten (Unicode 17.0.0), which
/// Python's `float()` / `int()` map to ASCII digits.
const ND_ZEROS: [u32; 77] = [0x30, 0x660, 0x6F0, 0x7C0, 0x966, 0x9E6, 0xA66, 0xAE6, 0xB66, 0xBE6, 0xC66, 0xCE6, 0xD66, 0xDE6, 0xE50, 0xED0, 0xF20, 0x1040, 0x1090, 0x17E0, 0x1810, 0x1946, 0x19D0, 0x1A80, 0x1A90, 0x1B50, 0x1BB0, 0x1C40, 0x1C50, 0xA620, 0xA8D0, 0xA900, 0xA9D0, 0xA9F0, 0xAA50, 0xABF0, 0xFF10, 0x104A0, 0x10D30, 0x10D40, 0x11066, 0x110F0, 0x11136, 0x111D0, 0x112F0, 0x11450, 0x114D0, 0x11650, 0x116C0, 0x116D0, 0x116DA, 0x11730, 0x118E0, 0x11950, 0x11BF0, 0x11C50, 0x11D50, 0x11DA0, 0x11DE0, 0x11F50, 0x16130, 0x16A60, 0x16AC0, 0x16B50, 0x16D70, 0x1CCF0, 0x1D7CE, 0x1D7D8, 0x1D7E2, 0x1D7EC, 0x1D7F6, 0x1E140, 0x1E2F0, 0x1E4F0, 0x1E5F1, 0x1E950, 0x1FBF0];

/// The ASCII digit for a Unicode decimal digit (`unicodedata.decimal`), if `c` is one.
fn nd_digit(c: char) -> Option<char> {
    let cp = c as u32;
    if c.is_ascii() {
        return None;
    }
    ND_ZEROS.iter().find(|z| cp >= **z && cp < **z + 10).and_then(|z| char::from_digit(cp - z, 10))
}

/// Python `float(str)`: surrounding whitespace, `inf`/`infinity`/`nan` (any case, optional sign), underscores
/// between digits; `None` where Python raises `ValueError`.
pub fn py_float_parse(text: &str) -> Option<f64> {
    // str.strip() whitespace (adds the \x1c-\x1f separators to Rust's), then Unicode digits -> ASCII
    let t = text.trim_matches(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c));
    if t.is_empty() {
        return None;
    }
    let mapped: String = t.chars().map(|c| nd_digit(c).unwrap_or(c)).collect();
    let t = mapped.as_str();
    let chars: Vec<char> = t.chars().collect();
    for (i, c) in chars.iter().enumerate() {
        if *c == '_' && !(i > 0 && i + 1 < chars.len() && chars[i - 1].is_ascii_digit() && chars[i + 1].is_ascii_digit()) {
            return None;
        }
    }
    let cleaned: String = t.chars().filter(|c| *c != '_').collect();
    // Rust also accepts a few spellings Python rejects ("infinit", "+nan" is fine); keep to the shared grammar.
    let lower = cleaned.to_ascii_lowercase();
    let unsigned = lower.trim_start_matches(['+', '-']);
    if lower.len() - unsigned.len() > 1 {
        return None;
    }
    if unsigned.chars().next().is_some_and(|c| c.is_alphabetic()) && !matches!(unsigned, "inf" | "infinity" | "nan") {
        return None;
    }
    cleaned.parse::<f64>().ok()
}

/// Python `repr(str)`.
pub fn py_str_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::from(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python `repr(list_of_str)`.
pub fn py_list_repr(items: &[String]) -> String {
    format!("[{}]", items.iter().map(|s| py_str_repr(s)).collect::<Vec<_>>().join(", "))
}

/// The message of the `json.JSONDecodeError` that `json.loads(text)` raises (CPython 3.13+ wording), or `None`
/// when `text` is valid JSON. Mirrors `json.decoder` / `json.scanner` step by step, positions in characters.
pub fn py_json_decode_error(text: &str) -> Option<String> {
    struct P<'a> {
        s: &'a [char],
    }
    type R<T> = Result<T, (String, usize)>;
    impl P<'_> {
        fn ws(&self, mut i: usize) -> usize {
            while i < self.s.len() && matches!(self.s[i], ' ' | '\t' | '\n' | '\r') {
                i += 1;
            }
            i
        }
        fn at(&self, i: usize) -> Option<char> {
            self.s.get(i).copied()
        }
        fn starts(&self, i: usize, w: &str) -> bool {
            w.chars().enumerate().all(|(k, c)| self.at(i + k) == Some(c))
        }
        fn digits(&self, mut i: usize) -> usize {
            while self.at(i).is_some_and(|c| c.is_ascii_digit()) {
                i += 1;
            }
            i
        }
        // StopIteration(idx) is Err(("", idx)); callers turn it into "Expecting value".
        fn value(&self, i: usize) -> R<usize> {
            match self.at(i) {
                Some('"') => self.string(i + 1),
                Some('{') => self.object(i + 1),
                Some('[') => self.array(i + 1),
                Some('n') if self.starts(i, "null") => Ok(i + 4),
                Some('t') if self.starts(i, "true") => Ok(i + 4),
                Some('f') if self.starts(i, "false") => Ok(i + 5),
                _ => {
                    // number: (-?(?:0|[1-9]\d*))(\.\d+)?([eE][-+]?\d+)?
                    let mut j = i;
                    if self.at(j) == Some('-') {
                        j += 1;
                    }
                    let int_end = match self.at(j) {
                        Some('0') => Some(j + 1),
                        Some(c) if c.is_ascii_digit() => Some(self.digits(j)),
                        _ => None,
                    };
                    if let Some(mut e) = int_end {
                        if self.at(e) == Some('.') && self.digits(e + 1) > e + 1 {
                            e = self.digits(e + 1);
                        }
                        if matches!(self.at(e), Some('e' | 'E')) {
                            let mut k = e + 1;
                            if matches!(self.at(k), Some('-' | '+')) {
                                k += 1;
                            }
                            if self.digits(k) > k {
                                e = self.digits(k);
                            }
                        }
                        return Ok(e);
                    }
                    if self.starts(i, "NaN") {
                        Ok(i + 3)
                    } else if self.starts(i, "Infinity") {
                        Ok(i + 8)
                    } else if self.starts(i, "-Infinity") {
                        Ok(i + 9)
                    } else {
                        Err((String::new(), i))
                    }
                }
            }
        }
        fn val_or_expect(&self, i: usize) -> R<usize> {
            self.value(i).map_err(|(m, p)| if m.is_empty() { ("Expecting value".to_string(), p) } else { (m, p) })
        }
        fn hex4(&self, pos: usize) -> R<u32> {
            let from = (pos + 1).min(self.s.len());
            let end = (pos + 5).min(self.s.len());
            let esc: String = self.s[from..end].iter().collect();
            if esc.chars().count() == 4 && esc.chars().all(|c| c.is_ascii_hexdigit()) {
                return Ok(u32::from_str_radix(&esc, 16).unwrap_or(0));
            }
            Err(("Invalid \\uXXXX escape".to_string(), pos))
        }
        fn string(&self, mut end: usize) -> R<usize> {
            let begin = end - 1;
            loop {
                let mut j = end;
                while j < self.s.len() && !matches!(self.s[j], '"' | '\\') && (self.s[j] as u32) >= 0x20 {
                    j += 1;
                }
                if j >= self.s.len() {
                    return Err(("Unterminated string starting at".into(), begin));
                }
                end = j + 1;
                match self.s[j] {
                    '"' => return Ok(end),
                    '\\' => {}
                    _ => return Err(("Invalid control character at".into(), j)),
                }
                let Some(esc) = self.at(end) else {
                    return Err(("Unterminated string starting at".into(), begin));
                };
                if esc != 'u' {
                    if !matches!(esc, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't') {
                        return Err(("Invalid \\escape".to_string(), end - 1));
                    }
                    end += 1;
                } else {
                    let uni = self.hex4(end)?;
                    end += 5;
                    if (0xd800..=0xdbff).contains(&uni) && self.starts(end, "\\u") {
                        let uni2 = self.hex4(end + 1)?;
                        if (0xdc00..=0xdfff).contains(&uni2) {
                            end += 6;
                        }
                    }
                }
            }
        }
        fn object(&self, mut end: usize) -> R<usize> {
            if self.at(end) != Some('"') {
                end = self.ws(end);
                match self.at(end) {
                    Some('}') => return Ok(end + 1),
                    Some('"') => {}
                    _ => return Err(("Expecting property name enclosed in double quotes".into(), end)),
                }
            }
            end += 1;
            loop {
                end = self.string(end)?;
                if self.at(end) != Some(':') {
                    end = self.ws(end);
                    if self.at(end) != Some(':') {
                        return Err(("Expecting ':' delimiter".into(), end));
                    }
                }
                end += 1;
                end = self.ws(end);
                end = self.val_or_expect(end)?;
                end = self.ws(end);
                let nc = self.at(end);
                end += 1;
                if nc == Some('}') {
                    return Ok(end);
                }
                if nc != Some(',') {
                    return Err(("Expecting ',' delimiter".into(), end - 1));
                }
                let comma = end - 1;
                end = self.ws(end);
                let nc = self.at(end);
                end += 1;
                if nc != Some('"') {
                    if nc == Some('}') {
                        return Err(("Illegal trailing comma before end of object".into(), comma));
                    }
                    return Err(("Expecting property name enclosed in double quotes".into(), end - 1));
                }
            }
        }
        fn array(&self, mut end: usize) -> R<usize> {
            end = self.ws(end);
            if self.at(end) == Some(']') {
                return Ok(end + 1);
            }
            loop {
                end = self.val_or_expect(end)?;
                end = self.ws(end);
                let nc = self.at(end);
                end += 1;
                if nc == Some(']') {
                    return Ok(end);
                }
                if nc != Some(',') {
                    return Err(("Expecting ',' delimiter".into(), end - 1));
                }
                let comma = end - 1;
                end = self.ws(end);
                if self.at(end) == Some(']') {
                    return Err(("Illegal trailing comma before end of array".into(), comma));
                }
            }
        }
    }
    let chars: Vec<char> = text.chars().collect();
    let p = P { s: &chars };
    let fail = |(msg, pos): (String, usize)| {
        let upto = &chars[..pos.min(chars.len())];
        let lineno = upto.iter().filter(|c| **c == '\n').count() + 1;
        let colno = match upto.iter().rposition(|c| *c == '\n') {
            Some(nl) => pos - nl,
            None => pos + 1,
        };
        Some(format!("{msg}: line {lineno} column {colno} (char {pos})"))
    };
    if chars.first() == Some(&'\u{feff}') {
        return fail(("Unexpected UTF-8 BOM (decode using utf-8-sig)".into(), 0));
    }
    let start = p.ws(0);
    let end = match p.val_or_expect(start) {
        Ok(e) => e,
        Err(e) => return fail(e),
    };
    let end = p.ws(end);
    if end != chars.len() {
        return fail(("Extra data".into(), end));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    // Ported from tests/test_shared.py
    #[test]
    fn slack_links_become_plain_addresses() {
        assert_eq!(unwrap_slack_links("<https://www.youtube.com/@kenadianthecat|(4) Kenadian The Cat - YouTube>"), "https://www.youtube.com/@kenadianthecat");
        assert_eq!(unwrap_slack_links("feed <https://a.b/f.xml> #x"), "feed https://a.b/f.xml #x");
        assert_eq!(unwrap_slack_links("rip -b <https://x.slack.com/archives/C1/p1700000000123456?thread_ts=1700000000.000100&amp;cid=C1|this thread here>"), "rip -b https://x.slack.com/archives/C1/p1700000000123456?thread_ts=1700000000.000100&cid=C1");
        assert_eq!(unwrap_slack_links("move <#C12345678|general> <@U1|izie> <!here>"), "move <#C12345678|general> <@U1|izie> <!here>");
        assert_eq!(unwrap_slack_links("a<https://a.b|x>b"), "a https://a.b b");
        assert_eq!(unwrap_slack_links("<HTTPS://A.B/c|C>"), "HTTPS://A.B/c");
        assert_eq!(unwrap_slack_links("<feed:https://blog.example/rss.xml>"), "feed:https://blog.example/rss.xml");
        assert_eq!(unwrap_slack_links("feed <http://blog.example/rss.xml|blog.example/rss.xml>"), "feed blog.example/rss.xml");
        assert_eq!(unwrap_slack_links("feed <http://blog.example/rss.xml|my blog>"), "feed http://blog.example/rss.xml");
        assert_eq!(unwrap_slack_links("<mailto:a@b.c|a@b.c> plain https://x.y"), "<mailto:a@b.c|a@b.c> plain https://x.y");
        assert_eq!(unwrap_slack_links("upload-emoji <https://x.slack.com/archives/C1/p1700000002000000|start> <https://x.slack.com/archives/C1/p1700000001000000|end>"),
            "upload-emoji https://x.slack.com/archives/C1/p1700000002000000 https://x.slack.com/archives/C1/p1700000001000000");
    }

    #[test]
    fn thread_ts() {
        assert_eq!(
            parse_thread_ts("https://slack.com/archives/C1234567890/p1234567890.123456").as_deref(),
            Some("1234567890.123456")
        );
        assert_eq!(parse_thread_ts("1234567890.123456").as_deref(), Some("1234567890.123456"));
        assert_eq!(
            parse_thread_ts("<https://slack.com/archives/C1/p1234567890.123456>").as_deref(),
            Some("1234567890.123456")
        );
        assert_eq!(parse_thread_ts("not a link"), None);
        assert_eq!(parse_thread_ts(""), None);
    }

    #[test]
    fn thread_root_ts_prefers_thread_ts_param() {
        let reply = "https://hackclub.slack.com/archives/C0123456789/p1795817851930369?thread_ts=1795810000.000100&cid=C0123456789";
        assert_eq!(parse_thread_root_ts(reply).as_deref(), Some("1795810000.000100"));
        assert_eq!(parse_thread_ts(reply).as_deref(), Some("1795817851.930369"));
        let root = "https://hackclub.slack.com/archives/C0123456789/p1795810000000100";
        assert_eq!(parse_thread_root_ts(root).as_deref(), Some("1795810000.000100"));
    }

    #[test]
    fn channel_id() {
        assert_eq!(
            parse_channel_id("https://slack.com/archives/C1234567890/p1234567890.123456").as_deref(),
            Some("C1234567890")
        );
        assert_eq!(
            parse_channel_id("https://app.slack.com/client/T1234567890/C1234567890").as_deref(),
            Some("C1234567890")
        );
        assert_eq!(parse_channel_id("no channel here"), None);
    }

    #[test]
    fn clock_time() {
        assert_eq!(parse_clock_time("8:30PM"), (20, 30));
        assert_eq!(parse_clock_time("8:30AM"), (8, 30));
        assert_eq!(parse_clock_time("12:00PM"), (12, 0));
        assert_eq!(parse_clock_time("12:00AM"), (0, 0));
        assert_eq!(parse_clock_time("21:30"), (21, 30));
        assert_eq!(parse_clock_time("09:05"), (9, 5));
        assert_eq!(parse_clock_time("not a time"), (21, 30));
        assert_eq!(parse_clock_time("99:99"), (21, 30));
    }

    #[test]
    fn durations() {
        assert_eq!(format_duration(0), "0 minutes");
        assert_eq!(format_duration(45), "0 minutes");
        assert_eq!(format_duration(60), "1 minute");
        assert_eq!(format_duration(120), "2 minutes");
        assert_eq!(format_duration(3600), "1 hour 0 minutes");
        assert_eq!(format_duration(3660), "1 hour 1 minute");
        assert_eq!(format_duration(7200), "2 hours 0 minutes");
        assert_eq!(format_short_duration(0.0), "0m");
        assert_eq!(format_short_duration(45.0), "0m");
        assert_eq!(format_short_duration(600.0), "10m");
        assert_eq!(format_short_duration(3600.0), "1h");
        assert_eq!(format_short_duration(5400.0), "1h 30m");
    }

    #[test]
    fn slack_time_markup() {
        assert_eq!(slack_time(1234567890), "<!date^1234567890^{time}|time>");
    }

    #[test]
    fn spotify_quoting() {
        assert_eq!(
            spotify_search("a b/c&d"),
            "https://open.spotify.com/search/a%20b/c%26d"
        );
    }

    #[test]
    fn py_float_repr_matches_python() {
        let cases: [(f64, &str); 18] = [
            (2.0, "2.0"), (0.5, "0.5"), (1e-5, "1e-05"), (1.5e-5, "1.5e-05"), (0.0001, "0.0001"), (0.00012, "0.00012"),
            (1e16, "1e+16"), (1e15, "1000000000000000.0"), (123456789012345680.0, "1.2345678901234568e+17"), (-0.0, "-0.0"),
            (0.0, "0.0"), (1.0 / 3.0, "0.3333333333333333"), (100.0, "100.0"), (1700000000.1234567, "1700000000.1234567"),
            (f64::INFINITY, "inf"), (f64::NEG_INFINITY, "-inf"), (5e-324, "5e-324"), (1.7976931348623157e308, "1.7976931348623157e+308"),
        ];
        for (x, want) in cases {
            assert_eq!(py_float_repr(x), want, "{x:?}");
        }
        assert_eq!(py_float_repr(f64::NAN), "nan");
    }

    #[test]
    fn py_float_parse_matches_python() {
        assert_eq!(py_float_parse("2"), Some(2.0));
        assert_eq!(py_float_parse(" 1_0.5 "), Some(10.5));
        assert_eq!(py_float_parse("1e-5"), Some(1e-5));
        assert_eq!(py_float_parse("-Infinity"), Some(f64::NEG_INFINITY));
        assert!(py_float_parse("nan").unwrap().is_nan());
        // Unicode decimal digits (Nd): Arabic-Indic, Devanagari, fullwidth, mathematical bold
        assert_eq!(py_float_parse("\u{661}\u{662}.\u{665}"), Some(12.5));
        assert_eq!(py_float_parse("\u{967}e\u{968}"), Some(100.0));
        assert_eq!(py_float_parse("\u{ff11}\u{ff10}"), Some(10.0));
        assert_eq!(py_float_parse("\u{1d7d9}"), Some(1.0));
        assert_eq!(py_float_parse("\u{a0}5\u{2003}"), Some(5.0));
        assert_eq!(py_float_parse("\u{b2}"), None);
        for bad in ["", "abc", "1__0", "_1", "1_", "--1", "1.2.3", "infinit", "0x10"] {
            assert_eq!(py_float_parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn py_list_repr_matches_python() {
        assert_eq!(py_list_repr(&["C1".into(), "C2".into()]), "['C1', 'C2']");
        assert_eq!(py_list_repr(&[]), "[]");
        assert_eq!(py_str_repr("it's"), "\"it's\"");
        assert_eq!(py_str_repr("a\\b\n"), "'a\\\\b\\n'");
    }
}

#[cfg(test)]
mod py_json_tests {
    use super::*;
    pub const PY_JSON_CASES: &[(&str, Option<&str>)] = &[
        ("", Some("Expecting value: line 1 column 1 (char 0)")),
        (" ", Some("Expecting value: line 1 column 2 (char 1)")),
        ("not json", Some("Expecting value: line 1 column 1 (char 0)")),
        ("{", Some("Expecting property name enclosed in double quotes: line 1 column 2 (char 1)")),
        ("[", Some("Expecting value: line 1 column 2 (char 1)")),
        ("{\"a\"", Some("Expecting ':' delimiter: line 1 column 5 (char 4)")),
        ("{\"a\":", Some("Expecting value: line 1 column 6 (char 5)")),
        ("{\"a\":1", Some("Expecting ',' delimiter: line 1 column 7 (char 6)")),
        ("{\"a\":1,", Some("Expecting property name enclosed in double quotes: line 1 column 8 (char 7)")),
        ("{\"a\":1,}", Some("Illegal trailing comma before end of object: line 1 column 7 (char 6)")),
        ("[1,]", Some("Illegal trailing comma before end of array: line 1 column 3 (char 2)")),
        ("[1,2", Some("Expecting ',' delimiter: line 1 column 5 (char 4)")),
        ("[1 2]", Some("Expecting ',' delimiter: line 1 column 4 (char 3)")),
        ("{'a': 1}", Some("Expecting property name enclosed in double quotes: line 1 column 2 (char 1)")),
        ("{\"a\" 1}", Some("Expecting ':' delimiter: line 1 column 6 (char 5)")),
        ("{\"a\":1 \"b\":2}", Some("Expecting ',' delimiter: line 1 column 8 (char 7)")),
        ("\"abc", Some("Unterminated string starting at: line 1 column 1 (char 0)")),
        ("\"a\\qb\"", Some("Invalid \\escape: line 1 column 3 (char 2)")),
        ("\"a\\u12\"", Some("Invalid \\uXXXX escape: line 1 column 4 (char 3)")),
        ("\"a\\u12zz\"", Some("Invalid \\uXXXX escape: line 1 column 4 (char 3)")),
        ("\"a\nb\"", Some("Invalid control character at: line 1 column 3 (char 2)")),
        ("nul", Some("Expecting value: line 1 column 1 (char 0)")),
        ("tru", Some("Expecting value: line 1 column 1 (char 0)")),
        ("01", Some("Extra data: line 1 column 2 (char 1)")),
        ("-", Some("Expecting value: line 1 column 1 (char 0)")),
        ("-x", Some("Expecting value: line 1 column 1 (char 0)")),
        (".5", Some("Expecting value: line 1 column 1 (char 0)")),
        ("1.", Some("Extra data: line 1 column 2 (char 1)")),
        ("1e", Some("Extra data: line 1 column 2 (char 1)")),
        ("1e+", Some("Extra data: line 1 column 2 (char 1)")),
        ("[1.5e3, -0, 0.1]", None),
        ("NaN", None),
        ("[Infinity, -Infinity]", None),
        ("{\"a\": [1, 2, {\"b\": null}]} x", Some("Extra data: line 1 column 28 (char 27)")),
        ("\u{feff}{}", Some("Unexpected UTF-8 BOM (decode using utf-8-sig): line 1 column 1 (char 0)")),
        ("{\"xoxd\": \"x\"}\n\n]", Some("Extra data: line 3 column 1 (char 15)")),
        ("[\n1,\n2,\n", Some("Expecting value: line 4 column 1 (char 8)")),
        ("{\n  \"a\": \n}", Some("Expecting value: line 3 column 1 (char 10)")),
        ("\"\\ud800\\u12\"", Some("Invalid \\uXXXX escape: line 1 column 9 (char 8)")),
        ("\"\\u 1f \"", Some("Invalid \\uXXXX escape: line 1 column 3 (char 2)")),
        ("\"\\u+0ff\"", Some("Invalid \\uXXXX escape: line 1 column 3 (char 2)")),
        ("\"\\u1_00\"", Some("Invalid \\uXXXX escape: line 1 column 3 (char 2)")),
        ("\u{e9}{", Some("Expecting value: line 1 column 1 (char 0)")),
        ("\u{e9}\n  [1 2]", Some("Expecting value: line 1 column 1 (char 0)")),
        ("{\"teams\": [}", Some("Expecting value: line 1 column 12 (char 11)")),
        ("{,}", Some("Expecting property name enclosed in double quotes: line 1 column 2 (char 1)")),
        ("[,]", Some("Expecting value: line 1 column 2 (char 1)")),
        ("true false", Some("Extra data: line 1 column 6 (char 5)")),
        ("{\"a\":1}}", Some("Extra data: line 1 column 8 (char 7)")),
        ("\"\\", Some("Unterminated string starting at: line 1 column 1 (char 0)")),
        ("\"abc\\", Some("Unterminated string starting at: line 1 column 1 (char 0)")),
        ("{\"a\"\n:\n1\n,\n\"b\"", Some("Expecting ':' delimiter: line 5 column 4 (char 14)")),
        ("[1]\n\n[2]", Some("Extra data: line 3 column 1 (char 5)")),
        ("\t\r\n 7 ", None),
        ("{\"a\":\"\\u00zz\"}", Some("Invalid \\uXXXX escape: line 1 column 8 (char 7)")),
    ];

    /// Corpus generated with CPython's `json.loads` (see rust/parity notes): every message and position agrees.
    #[test]
    fn py_json_decode_error_matches_cpython() {
        for (text, want) in PY_JSON_CASES {
            assert_eq!(py_json_decode_error(text).as_deref(), *want, "{text:?}");
        }
    }
}

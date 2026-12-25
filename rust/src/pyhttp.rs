//! What Python's `httpx` and `requests` print and do, for the features that show those messages.
//!
//! * [`status_error`]: `httpx.Response.raise_for_status()` text, with the reason phrase the server sent.
//! * [`reason_phrase`]: the status line's reason phrase of a reqwest response (HTTP/1.1; hyper only keeps it
//!   when it differs from the canonical one, otherwise the canonical phrase is what the server sent).
//! * [`requests_error`]: the text of the `requests.exceptions` a `requests.post(..., timeout=n)` raises.
//!   Connection failures carry the urllib3 connection object's memory address in Python
//!   (`<urllib3.connection.HTTPSConnection object at 0x7f...>`), which cannot be reproduced; a fixed
//!   placeholder address is printed.
//!
//! * [`httpx_text`] / [`httpx_exception_name`]: the one httpx transport-error mapping every caller uses (Slack
//!   client, stalkers, scrobbler); its TLS part is `neterr`'s.
//! * JSON decode errors: `util::py_json_decode_error` (one implementation; `stalkers::py_json_error` calls it).

/// The reason phrase of the response's status line.
pub fn reason_phrase(resp: &reqwest::Response) -> String {
    if let Some(r) = resp.extensions().get::<hyper::ext::ReasonPhrase>() {
        return String::from_utf8_lossy(r.as_bytes()).into_owned();
    }
    resp.status().canonical_reason().unwrap_or("").to_string()
}

/// `httpx.Response.raise_for_status()`: `None` for 2xx, else the `HTTPStatusError` message.
pub fn status_error(status: u16, reason: &str, url: &str, location: Option<&str>) -> Option<String> {
    if (200..300).contains(&status) {
        return None;
    }
    let kind = match status / 100 {
        1 => "Informational response",
        3 => "Redirect response",
        4 => "Client error",
        5 => "Server error",
        _ => "Invalid status code",
    };
    let mut msg = format!("{kind} '{status} {reason}' for url '{url}'");
    if let (true, Some(l)) = (matches!(status, 301 | 302 | 303 | 307 | 308), location) {
        msg.push_str(&format!("\nRedirect location: '{l}'"));
    }
    msg.push_str(&format!("\nFor more information check: https://developer.mozilla.org/en-US/docs/Web/HTTP/Status/{status}"));
    Some(msg)
}

#[derive(Clone, Debug, PartialEq)]
pub enum ReqFailure {
    ConnectTimeout,
    ReadTimeout,
    NameResolution,
    ConnectionRefused,
    /// A TLS failure (certificate verify, alert, EOF), in the OpenSSL wording of `neterr`.
    Tls(String, String),
    Other(String),
}

/// Classifies a reqwest error the way urllib3 would.
pub fn classify(e: &reqwest::Error) -> ReqFailure {
    let mut chain = String::new();
    let mut cur: Option<&dyn std::error::Error> = Some(e);
    let mut refused = false;
    while let Some(c) = cur {
        chain.push_str(&c.to_string());
        chain.push('\n');
        if let Some(io) = c.downcast_ref::<std::io::Error>() {
            refused |= io.kind() == std::io::ErrorKind::ConnectionRefused;
        }
        cur = c.source();
    }
    if e.is_timeout() {
        return if e.is_connect() { ReqFailure::ConnectTimeout } else { ReqFailure::ReadTimeout };
    }
    if refused {
        return ReqFailure::ConnectionRefused;
    }
    {
        use crate::neterr::{self, Failure, SSL_C_LINE};
        let host = e.url().and_then(|u| u.host_str()).unwrap_or("");
        let repr = |s: String| crate::util::py_str_repr(&s);
        match neterr::classify(&neterr::chain_of(e), false, host, &Vec::new) {
            Failure::CertVerify(why) => return ReqFailure::Tls("SSLCertVerificationError".into(), format!("1, {}", repr(format!("[SSL: CERTIFICATE_VERIFY_FAILED] certificate verify failed: {why} (_ssl.c:{SSL_C_LINE})")))),
            Failure::TlsAlert(code, reason) => return ReqFailure::Tls("SSLError".into(), format!("1, {}", repr(format!("[SSL: {code}] {reason} (_ssl.c:{SSL_C_LINE})")))),
            Failure::TlsEof => return ReqFailure::Tls("SSLEOFError".into(), format!("8, {}", repr(format!("[SSL: UNEXPECTED_EOF_WHILE_READING] EOF occurred in violation of protocol (_ssl.c:{SSL_C_LINE})")))),
            _ => {}
        }
    }
    if chain.contains("dns error") || chain.contains("failed to lookup") {
        return ReqFailure::NameResolution;
    }
    ReqFailure::Other(e.to_string())
}

fn num(t: f64) -> String {
    if t.fract() == 0.0 { format!("{}", t as i64) } else { format!("{t}") }
}

/// `str(requests.exceptions.*)` for a failed request to `scheme://host[:port]path` with `timeout=timeout`.
pub fn requests_error(f: &ReqFailure, scheme: &str, host: &str, port: u16, path: &str, timeout: f64) -> String {
    let pool = format!("{}ConnectionPool(host='{host}', port={port})", if scheme == "https" { "HTTPS" } else { "HTTP" });
    let conn = format!("<urllib3.connection.{}Connection object at 0x7f0000000000>", if scheme == "https" { "HTTPS" } else { "HTTP" });
    let t = num(timeout);
    match f {
        ReqFailure::ReadTimeout => format!("{pool}: Read timed out. (read timeout={t})"),
        ReqFailure::ConnectTimeout => format!("{pool}: Max retries exceeded with url: {path} (Caused by ConnectTimeoutError({conn}, 'Connection to {host} timed out. (connect timeout={t})'))"),
        ReqFailure::NameResolution => format!("{pool}: Max retries exceeded with url: {path} (Caused by NameResolutionError(\"{conn}: Failed to resolve '{host}' ([Errno -2] Name or service not known)\"))"),
        ReqFailure::ConnectionRefused => format!("{pool}: Max retries exceeded with url: {path} (Caused by NewConnectionError('{conn}: Failed to establish a new connection: [Errno 111] Connection refused'))"),
        ReqFailure::Tls(class, args) => format!("{pool}: Max retries exceeded with url: {path} (Caused by SSLError({class}({args})))"),
        ReqFailure::Other(m) => m.clone(),
    }
}

/// The `httpx` exception class a Python request would have raised for this transport error (the Rust
/// transport error strings start with it: `"ConnectError: ..."`).
pub fn httpx_exception_name(e: &reqwest::Error) -> &'static str {
    let mut chain = format!("{e:?}");
    let mut src: Option<&dyn std::error::Error> = std::error::Error::source(e);
    while let Some(c) = src {
        chain.push_str(&format!(" {c:?} {c}"));
        src = c.source();
    }
    let chain = chain.to_lowercase();
    if e.is_timeout() {
        return if e.is_connect() || chain.contains("connect") { "ConnectTimeout" } else { "ReadTimeout" };
    }
    if e.is_connect() {
        return "ConnectError";
    }
    if chain.contains("incompletemessage") || chain.contains("connection closed before message completed") || chain.contains("invalid http") || chain.contains("parse") && chain.contains("hyper") {
        return "RemoteProtocolError";
    }
    if e.is_builder() {
        return "InvalidURL";
    }
    if e.is_redirect() {
        return "TooManyRedirects";
    }
    if chain.contains("brokenpipe") || chain.contains("broken pipe") {
        return "WriteError";
    }
    if e.is_body() || e.is_decode() || chain.contains("connectionreset") || chain.contains("connection reset") || chain.contains("unexpectedeof") {
        return "ReadError";
    }
    "RequestError"
}


/// `str(exc)` of the httpx exception a Python request would have raised (Linux wording, like the server runs;
/// all the URLs the bot fetches are https, so the timeout texts are the ssl-socket ones). TLS failures use the
/// OpenSSL-style mapping of `neterr` (certificate verify reasons, alert names, `_ssl.c` line).
pub fn httpx_text(e: &reqwest::Error) -> String {
    use crate::neterr;
    let links = neterr::chain_of(e);
    let mut chain = String::new();
    let (mut refused, mut reset) = (false, false);
    for l in &links {
        chain.push_str(&l.text.to_lowercase());
        chain.push('\n');
        refused |= l.kind == Some(std::io::ErrorKind::ConnectionRefused);
        reset |= l.kind == Some(std::io::ErrorKind::ConnectionReset);
    }
    let host = e.url().and_then(|u| u.host_str()).unwrap_or("").to_string();
    match httpx_exception_name(e) {
        "ConnectTimeout" => return "timed out".into(),
        "ReadTimeout" => return "The read operation timed out".into(),
        _ => {}
    }
    if let Some(t) = tls_text(&links, &host) {
        return t;
    }
    match httpx_exception_name(e) {
        "ConnectError" if refused => "[Errno 111] Connection refused".into(),
        // checked first: hyper wraps every lookup failure as "dns error", the temporary one included
        "ConnectError" if chain.contains("temporary failure in name resolution") => "[Errno -3] Temporary failure in name resolution".into(),
        "ConnectError" if chain.contains("dns error") || chain.contains("failed to lookup") || chain.contains("name or service not known") || chain.contains("nodename nor servname") => "[Errno -2] Name or service not known".into(),
        "RemoteProtocolError" => "Server disconnected without sending a response.".into(),
        "ReadError" | "ConnectError" if reset => "[Errno 104] Connection reset by peer".into(),
        _ => e.to_string(),
    }
}

/// The `ssl.SSLError` text (`[SSL: ...] ... (_ssl.c:N)`) of a TLS failure in an error chain, if it is one.
pub fn tls_text(links: &[crate::neterr::Link], host: &str) -> Option<String> {
    use crate::neterr::{self, Failure, SSL_C_LINE};
    match neterr::classify(links, false, host, &Vec::new) {
        Failure::CertVerify(why) => Some(format!("[SSL: CERTIFICATE_VERIFY_FAILED] certificate verify failed: {why} (_ssl.c:{SSL_C_LINE})")),
        Failure::TlsAlert(code, reason) => Some(format!("[SSL: {code}] {reason} (_ssl.c:{SSL_C_LINE})")),
        Failure::TlsEof => Some(format!("[SSL: UNEXPECTED_EOF_WHILE_READING] EOF occurred in violation of protocol (_ssl.c:{SSL_C_LINE})")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_errors_read_like_httpx() {
        assert!(status_error(204, "No Content", "u", None).is_none());
        assert_eq!(
            status_error(404, "Not Found", "https://h/x?a=1", None).unwrap(),
            "Client error '404 Not Found' for url 'https://h/x?a=1'\nFor more information check: https://developer.mozilla.org/en-US/docs/Web/HTTP/Status/404"
        );
        // the server's own wording wins
        assert!(status_error(503, "Back soon", "u", None).unwrap().starts_with("Server error '503 Back soon' for url 'u'"));
        assert!(status_error(302, "Found", "u", Some("https://n/")).unwrap().contains("'u'\nRedirect location: 'https://n/'\nFor more"));
        assert!(!status_error(304, "Not Modified", "u", Some("https://n/")).unwrap().contains("Redirect location"));
        assert!(status_error(700, "", "u", None).unwrap().starts_with("Invalid status code '700 '"));
    }

    #[test]
    fn tls_failures_render_like_requests() {
        let f = ReqFailure::Tls("SSLError".into(), "1, '[SSL: WRONG_VERSION_NUMBER] wrong version number (_ssl.c:1147)'".into());
        assert_eq!(requests_error(&f, "https", "h", 443, "/p", 5.0), "HTTPSConnectionPool(host='h', port=443): Max retries exceeded with url: /p (Caused by SSLError(SSLError(1, '[SSL: WRONG_VERSION_NUMBER] wrong version number (_ssl.c:1147)')))");
    }

    #[test]
    fn requests_errors_read_like_urllib3() {
        assert_eq!(requests_error(&ReqFailure::ReadTimeout, "https", "slack.com", 443, "/api/x", 15.0), "HTTPSConnectionPool(host='slack.com', port=443): Read timed out. (read timeout=15)");
        let c = requests_error(&ReqFailure::ConnectTimeout, "https", "slack.com", 443, "/api/x", 15.0);
        assert!(c.starts_with("HTTPSConnectionPool(host='slack.com', port=443): Max retries exceeded with url: /api/x (Caused by ConnectTimeoutError(<urllib3.connection.HTTPSConnection object at 0x"));
        assert!(c.ends_with("'Connection to slack.com timed out. (connect timeout=15)'))"));
        assert!(requests_error(&ReqFailure::NameResolution, "https", "h", 443, "/", 1.5).contains("Failed to resolve 'h' ([Errno -2] Name or service not known)"));
    }
}

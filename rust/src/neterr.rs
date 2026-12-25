//! What Python's `requests` (through the bot's `_PublicHTTPSPool`) says when a fetch fails, as `str(exception)`.
//!
//! The texts were captured from the bot's own `_get_checked` against local servers:
//!
//! * a failed `connect()` / socket error is a raw `OSError` out of `_PublicOnly._new_conn`, which urllib3 wraps in
//!   `ProtocolError('Connection aborted.', OSError)` (so there is no "Max retries exceeded" for those),
//! * TLS errors become `SSLError(...)` and do get "Max retries exceeded with url: ... (Caused by ...)",
//! * every timeout until the response headers have arrived (TCP connect, TLS handshake, waiting for the status
//!   line) is `ReadTimeout: <pool>: Read timed out. (read timeout=N)`; during the body it is
//!   `ConnectionError: <pool>: Read timed out.`,
//! * the pool is named after its class, `_PublicHTTPSPool(host='h', port=443)`.
use crate::util::py_str_repr;
use std::error::Error;
use std::io::ErrorKind;

/// The `_ssl.c` line CPython puts in SSL error texts. Source of the value: the bot's deployed interpreter is the
/// one in the checkout's `venv` (`venv/pyvenv.cfg`: CPython 3.15.2, in use since 2026-11-18; the unit file runs
/// `venv/bin/activate` and nothing in the repo pins another version). Measured with that interpreter's own TLS
/// handshake failure: 3.12.16 prints 1011, 3.14.10 1130, 3.15.2 1147. Change this when the venv's CPython changes.
pub const SSL_C_LINE: u32 = 1147;

/// Where a request was going.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub host: String,
    pub port: u16,
    /// `request.path_url`: path and query.
    pub path_url: String,
    /// The read timeout passed to `requests`, as Python prints it.
    pub timeout: String,
}

impl Target {
    pub fn pool(&self) -> String {
        format!("_PublicHTTPSPool(host={}, port={})", py_str_repr(&self.host), self.port)
    }
}

/// A Python `OSError` as it is repr'd: class, errno (Linux numbers), strerror.
#[derive(Clone, Debug, PartialEq)]
pub struct OsErr {
    pub class: &'static str,
    pub errno: i32,
    pub msg: &'static str,
}

impl OsErr {
    pub fn repr(&self) -> String {
        format!("{}({}, {})", self.class, self.errno, py_str_repr(self.msg))
    }
    /// From a raw Linux errno.
    pub fn from_errno(errno: i32) -> OsErr {
        let (class, msg) = match errno {
            111 => ("ConnectionRefusedError", "Connection refused"),
            104 => ("ConnectionResetError", "Connection reset by peer"),
            103 => ("ConnectionAbortedError", "Software caused connection abort"),
            32 => ("BrokenPipeError", "Broken pipe"),
            110 => ("TimeoutError", "Connection timed out"),
            101 => ("OSError", "Network is unreachable"),
            113 => ("OSError", "No route to host"),
            112 => ("OSError", "Host is down"),
            99 => ("OSError", "Cannot assign requested address"),
            98 => ("OSError", "Address already in use"),
            24 => ("OSError", "Too many open files"),
            _ => ("OSError", "Unknown error"),
        };
        OsErr { class, errno, msg }
    }
    /// From an `io::ErrorKind` when the raw errno is not known.
    pub fn from_kind(kind: ErrorKind) -> OsErr {
        OsErr::from_errno(match kind {
            ErrorKind::ConnectionRefused => 111,
            ErrorKind::ConnectionReset => 104,
            ErrorKind::ConnectionAborted => 103,
            ErrorKind::BrokenPipe => 32,
            ErrorKind::TimedOut => 110,
            ErrorKind::NetworkUnreachable => 101,
            ErrorKind::HostUnreachable => 113,
            ErrorKind::AddrNotAvailable => 99,
            ErrorKind::AddrInUse => 98,
            _ => 0,
        })
    }
}

/// The failures the fetch path can hit, one per distinct text.
#[derive(Clone, Debug, PartialEq)]
pub enum Failure {
    /// A socket error while connecting, sending or waiting for the headers.
    Os(OsErr),
    /// Connect, TLS handshake or status line took longer than the timeout.
    Timeout,
    /// The body stalled.
    BodyTimeout,
    /// `SSLCertVerificationError`, with OpenSSL's verify message.
    CertVerify(String),
    /// Another `ssl.SSLError`: OpenSSL library code and reason, e.g. `WRONG_VERSION_NUMBER`, `wrong version number`.
    TlsAlert(String, String),
    /// `ssl.SSLEOFError`.
    TlsEof,
    RemoteDisconnected,
    BadStatusLine(String),
    /// urllib3's `IncompleteRead` inside `ProtocolError('Connection broken: ...')`.
    BodyIncomplete { read: u64, expected: Option<u64> },
    BodyOs(OsErr),
    /// A chunked body that stops before its last chunk.
    ResponseEndedPrematurely,
    /// A non-integer chunk size line (with the bytes read so far).
    InvalidChunkLength(Vec<u8>, u64),
    /// An `http.client` exception inside `ProtocolError('Connection aborted.', ...)`: class and message.
    HttpExc(String, String),
    /// The download outlived its deadline (`ValueError("feed took too long to download")`, not a requests error).
    TooSlow,
}

/// `repr(bytes)`.
pub fn py_bytes_repr(b: &[u8]) -> String {
    let q = if b.contains(&b'\'') && !b.contains(&b'"') { '"' } else { '\'' };
    let mut out = String::from("b");
    out.push(q);
    for &c in b {
        match c {
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            c if c as char == q => {
                out.push('\\');
                out.push(c as char);
            }
            0x20..=0x7e => out.push(c as char),
            c => out.push_str(&format!("\\x{c:02x}")),
        }
    }
    out.push(q);
    out
}

/// `repr(str)` the way CPython prints it: C1 controls, NBSP and the soft hyphen are escaped too.
fn repr_str(s: &str) -> String {
    let base = py_str_repr(s);
    base.chars().map(|c| if matches!(c as u32, 0x80..=0xa0 | 0xad) { format!("\\x{:02x}", c as u32) } else { c.to_string() }).collect()
}

/// `str(exception)` for a failure.
pub fn render(t: &Target, f: &Failure) -> String {
    let max_retries = |cause: String| format!("{}: Max retries exceeded with url: {} (Caused by {cause})", t.pool(), t.path_url);
    match f {
        Failure::Os(o) => format!("('Connection aborted.', {})", o.repr()),
        Failure::Timeout => format!("{}: Read timed out. (read timeout={})", t.pool(), t.timeout),
        Failure::BodyTimeout => format!("{}: Read timed out.", t.pool()),
        Failure::CertVerify(why) => max_retries(format!(
            "SSLError(SSLCertVerificationError(1, {}))",
            py_str_repr(&format!("[SSL: CERTIFICATE_VERIFY_FAILED] certificate verify failed: {why} (_ssl.c:{SSL_C_LINE})"))
        )),
        Failure::TlsAlert(code, reason) => max_retries(format!("SSLError(SSLError(1, {}))", py_str_repr(&format!("[SSL: {code}] {reason} (_ssl.c:{SSL_C_LINE})")))),
        Failure::TlsEof => max_retries(format!(
            "SSLError(SSLEOFError(8, {}))",
            py_str_repr(&format!("[SSL: UNEXPECTED_EOF_WHILE_READING] EOF occurred in violation of protocol (_ssl.c:{SSL_C_LINE})"))
        )),
        Failure::RemoteDisconnected => "('Connection aborted.', RemoteDisconnected('Remote end closed connection without response'))".to_string(),
        Failure::BadStatusLine(l) => format!("('Connection aborted.', BadStatusLine({}))", repr_str(l)),
        Failure::BodyIncomplete { read, expected } => {
            let inc = format!("IncompleteRead({read} bytes read, {} more expected)", expected.map(|e| e.to_string()).unwrap_or_else(|| "None".into()));
            format!("({}, {inc})", py_str_repr(&format!("Connection broken: {inc}")))
        }
        Failure::BodyOs(o) => format!("({}, {})", py_str_repr(&format!("Connection broken: {}", o.repr())), o.repr()),
        Failure::ResponseEndedPrematurely => "Response ended prematurely".to_string(),
        Failure::InvalidChunkLength(line, read) => format!("InvalidChunkLength(got length {}, {read} bytes read)", py_bytes_repr(line)),
        Failure::HttpExc(class, msg) => format!("('Connection aborted.', {class}({}))", repr_str(msg)),
        Failure::TooSlow => "feed took too long to download".to_string(),
    }
}

/// One link of an error's `source()` chain, reduced to what classification looks at.
#[derive(Clone, Debug, Default)]
pub struct Link {
    pub text: String,
    pub kind: Option<ErrorKind>,
    pub os: Option<i32>,
}

pub fn chain_of(e: &(dyn Error + 'static)) -> Vec<Link> {
    let mut out = vec![];
    let mut cur: Option<&(dyn Error + 'static)> = Some(e);
    while let Some(c) = cur {
        let io = c.downcast_ref::<std::io::Error>();
        out.push(Link { text: c.to_string(), kind: io.map(|i| i.kind()), os: io.and_then(|i| i.raw_os_error()) });
        cur = c.source();
    }
    out
}

/// OpenSSL's text for a rustls `CertificateError` (its `Debug` name), or None when it is not one.
pub fn cert_reason(text: &str) -> Option<String> {
    let rest = text.split("invalid peer certificate: ").nth(1)?;
    let name = rest.split(|c: char| !c.is_alphanumeric()).next().unwrap_or("");
    Some(match name {
        "Expired" | "ExpiredContext" => "certificate has expired".to_string(),
        "NotValidYet" | "NotValidYetContext" => "certificate is not yet valid".to_string(),
        "NotValidForName" | "NotValidForNameContext" => {
            // the hostname is the caller's: filled in by `classify`
            "Hostname mismatch, certificate is not valid for '{host}'.".to_string()
        }
        "Revoked" => "certificate revoked".to_string(),
        "BadSignature" => "certificate signature failure".to_string(),
        "InvalidPurpose" | "InvalidPurposeContext" => "unsupported certificate purpose".to_string(),
        "UnhandledCriticalExtension" => "unhandled critical extension".to_string(),
        "BadEncoding" => "ASN1 lib".to_string(),
        "UnsupportedSignatureAlgorithm" | "UnsupportedSignatureAlgorithmContext" => "certificate signature failure".to_string(),
        "UnknownRevocationStatus" | "ExpiredRevocationList" | "ExpiredRevocationListContext" => "unable to get certificate CRL".to_string(),
        "UnknownIssuer" => "{issuer}".to_string(), // decided by the caller (needs the presented chain)
        _ => "unable to get local issuer certificate".to_string(),
    })
}

/// OpenSSL (code, reason) of a TLS alert name rustls received (`received fatal alert: HandshakeFailure`).
pub fn alert_reason(alert: &str) -> (&'static str, &'static str) {
    match alert {
        "HandshakeFailure" => ("SSLV3_ALERT_HANDSHAKE_FAILURE", "sslv3 alert handshake failure"),
        "ProtocolVersion" => ("TLSV1_ALERT_PROTOCOL_VERSION", "tlsv1 alert protocol version"),
        "InternalError" => ("TLSV1_ALERT_INTERNAL_ERROR", "tlsv1 alert internal error"),
        "BadCertificate" => ("SSLV3_ALERT_BAD_CERTIFICATE", "sslv3 alert bad certificate"),
        "UnsupportedCertificate" => ("SSLV3_ALERT_UNSUPPORTED_CERTIFICATE", "sslv3 alert unsupported certificate"),
        "CertificateRevoked" => ("SSLV3_ALERT_CERTIFICATE_REVOKED", "sslv3 alert certificate revoked"),
        "CertificateExpired" => ("SSLV3_ALERT_CERTIFICATE_EXPIRED", "sslv3 alert certificate expired"),
        "CertificateUnknown" => ("SSLV3_ALERT_CERTIFICATE_UNKNOWN", "sslv3 alert certificate unknown"),
        "IllegalParameter" => ("SSLV3_ALERT_ILLEGAL_PARAMETER", "sslv3 alert illegal parameter"),
        "UnexpectedMessage" => ("SSLV3_ALERT_UNEXPECTED_MESSAGE", "sslv3 alert unexpected message"),
        "BadRecordMac" => ("SSLV3_ALERT_BAD_RECORD_MAC", "sslv3 alert bad record mac"),
        "DecryptError" => ("TLSV1_ALERT_DECRYPT_ERROR", "tlsv1 alert decrypt error"),
        "DecodeError" => ("TLSV1_ALERT_DECODE_ERROR", "tlsv1 alert decode error"),
        "AccessDenied" => ("TLSV1_ALERT_ACCESS_DENIED", "tlsv1 alert access denied"),
        "InsufficientSecurity" => ("TLSV1_ALERT_INSUFFICIENT_SECURITY", "tlsv1 alert insufficient security"),
        "NoApplicationProtocol" => ("TLSV1_ALERT_NO_APPLICATION_PROTOCOL", "tlsv1 alert no application protocol"),
        "UnrecognizedName" => ("TLSV1_UNRECOGNIZED_NAME", "tlsv1 unrecognized name"),
        "UnknownCA" => ("TLSV1_ALERT_UNKNOWN_CA", "tlsv1 alert unknown ca"),
        "DecompressionFailure" => ("SSLV3_ALERT_DECOMPRESSION_FAILURE", "sslv3 alert decompression failure"),
        "UserCanceled" => ("TLSV1_ALERT_USER_CANCELLED", "tlsv1 alert user cancelled"),
        "NoRenegotiation" => ("SSLV3_ALERT_NO_RENEGOTIATION", "sslv3 alert no renegotiation"),
        "UnsupportedExtension" => ("TLSV1_ALERT_UNSUPPORTED_EXTENSION", "tlsv1 alert unsupported extension"),
        "RecordOverflow" => ("TLSV1_ALERT_RECORD_OVERFLOW", "tlsv1 alert record overflow"),
        "CloseNotify" => ("SSLV3_ALERT_CLOSE_NOTIFY", "sslv3 alert close notify"),
        _ => ("SSLV3_ALERT_HANDSHAKE_FAILURE", "sslv3 alert handshake failure"),
    }
}

/// Which OpenSSL message the verify failure "unknown issuer" is, from the DER certificates the server presented.
pub fn unknown_issuer_message(chain: &[Vec<u8>]) -> &'static str {
    fn names(der: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
        // Certificate ::= SEQUENCE { tbsCertificate SEQUENCE { [0] version?, serial, sigAlg, issuer, validity, subject, ... } ... }
        fn tlv(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
            let tag = *b.first()?;
            let l0 = *b.get(1)? as usize;
            let (len, hdr) = if l0 < 0x80 {
                (l0, 2)
            } else {
                let n = l0 & 0x7f;
                if n == 0 || n > 4 {
                    return None;
                }
                let mut v = 0usize;
                for i in 0..n {
                    v = (v << 8) | *b.get(2 + i)? as usize;
                }
                (v, 2 + n)
            };
            let end = hdr.checked_add(len)?;
            Some((tag, b.get(hdr..end)?, b.get(end..)?))
        }
        let (_, cert, _) = tlv(der)?;
        let (_, tbs, _) = tlv(cert)?;
        let mut rest = tbs;
        let (tag, _, r) = tlv(rest)?;
        rest = if tag == 0xa0 { r } else { rest };
        let (_, _, r) = tlv(rest)?; // serial
        let (_, _, r) = tlv(r)?; // signature algorithm
        let whole = |s: &[u8]| -> Option<(Vec<u8>, usize)> {
            let (_, v, after) = tlv(s)?;
            let consumed = s.len() - after.len();
            let _ = v;
            Some((s[..consumed].to_vec(), consumed))
        };
        let (issuer, n) = whole(r)?;
        let r = &r[n..];
        let (_, _, r) = tlv(r)?; // validity
        let (subject, _) = whole(r)?;
        Some((issuer, subject))
    }
    let self_signed = |der: &Vec<u8>| names(der).is_some_and(|(i, s)| i == s);
    match chain.len() {
        0 => "unable to get local issuer certificate",
        1 if self_signed(&chain[0]) => "self-signed certificate",
        _ if chain.last().is_some_and(self_signed) && chain.len() > 1 => "self-signed certificate in certificate chain",
        _ => "unable to get local issuer certificate",
    }
}

/// Classifies the error chain of a failed request (before the response headers arrived).
/// `timed_out`: reqwest said timeout. `chain_certs`: the certificates the server presented, if they had to be
/// fetched (only asked for on an unknown-issuer failure).
pub fn classify(links: &[Link], timed_out: bool, host: &str, chain_certs: &dyn Fn() -> Vec<Vec<u8>>) -> Failure {
    if timed_out || links.iter().any(|l| l.kind == Some(ErrorKind::TimedOut) && l.os.is_none()) {
        return Failure::Timeout;
    }
    for l in links {
        if let Some(mut why) = cert_reason(&l.text) {
            if why == "{issuer}" {
                why = unknown_issuer_message(&chain_certs()).to_string();
            }
            return Failure::CertVerify(why.replace("{host}", host));
        }
    }
    for l in links {
        if let Some(a) = l.text.split("received fatal alert: ").nth(1) {
            let name = a.split(|c: char| !c.is_alphanumeric()).next().unwrap_or("");
            let (code, reason) = alert_reason(name);
            return Failure::TlsAlert(code.into(), reason.into());
        }
        if l.text.contains("InvalidContentType") || l.text.contains("received corrupt message") || l.text.contains("unknown version") || l.text.contains("InvalidMessage") {
            return Failure::TlsAlert("WRONG_VERSION_NUMBER".into(), "wrong version number".into());
        }
        if l.text.contains("peer is incompatible") || l.text.contains("PeerIncompatible") {
            return Failure::TlsAlert("SSLV3_ALERT_HANDSHAKE_FAILURE".into(), "sslv3 alert handshake failure".into());
        }
        if l.text.contains("close_notify") || l.text.contains("tls handshake eof") || (l.kind == Some(ErrorKind::UnexpectedEof) && l.text.contains("handshake")) {
            return Failure::TlsEof;
        }
    }
    if links.iter().any(|l| l.text.contains("connection closed before message completed")) {
        return Failure::RemoteDisconnected;
    }
    for l in links {
        if let Some(n) = l.os {
            return Failure::Os(OsErr::from_errno(match n {
                // the host's errno (macOS during development) to the Linux number Python prints on the server
                61 => 111,
                54 => 104,
                53 => 103,
                60 => 110,
                51 => 101,
                65 => 113,
                49 => 99,
                other => other,
            }));
        }
        if let Some(k) = l.kind {
            if k != ErrorKind::Other && k != ErrorKind::UnexpectedEof {
                return Failure::Os(OsErr::from_kind(k));
            }
        }
    }
    if links.iter().any(|l| l.kind == Some(ErrorKind::UnexpectedEof)) {
        return Failure::RemoteDisconnected;
    }
    if links.iter().any(|l| l.text.contains("invalid HTTP") || l.text.contains("invalid URI")) {
        return Failure::BadStatusLine(String::new());
    }
    Failure::Os(OsErr::from_errno(0))
}

/// Classifies an error that happened while reading the body: `read` bytes arrived so far, `expected` is the
/// Content-Length (None when chunked).
pub fn classify_body(links: &[Link], timed_out: bool, read: u64, expected: Option<u64>, chunked: bool) -> Failure {
    if timed_out || links.iter().any(|l| l.kind == Some(ErrorKind::TimedOut) && l.os.is_none()) {
        return Failure::BodyTimeout;
    }
    for l in links {
        if let Some(n) = l.os {
            let n = match n {
                54 => 104,
                32 => 32,
                other => other,
            };
            return Failure::BodyOs(OsErr::from_errno(n));
        }
        if let Some(k) = l.kind {
            if matches!(k, ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::BrokenPipe) {
                return Failure::BodyOs(OsErr::from_kind(k));
            }
        }
    }
    if chunked {
        return Failure::ResponseEndedPrematurely;
    }
    Failure::BodyIncomplete { read, expected: expected.map(|e| e.saturating_sub(read)) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn target() -> Target {
        Target { host: "127.0.0.1".into(), port: 1, path_url: "/feed?x=1".into(), timeout: "1".into() }
    }

    /// str(exception) of the bot's own fetch path, with errno numbers as Linux prints
    /// them (the corpus was captured on macOS: 61 -> 111, 54 -> 104).
    #[test]
    fn texts_match_what_the_bots_fetch_path_raises() {
        let cases: Vec<Value> = include_str!("../tests/fixtures/neterr_cases.jsonl").lines().filter(|l| l.starts_with('{')).map(|l| serde_json::from_str(l).unwrap()).collect();
        assert!(cases.len() >= 12);
        let want = |name: &str| -> String {
            let c = cases.iter().find(|c| c["name"] == name).unwrap_or_else(|| panic!("{name}"));
            let t = c.get("text").or(c.get("raise_for_status")).unwrap().as_str().unwrap();
            t.replace("PORT", "1").replace("(54,", "(104,").replace("ConnectionResetError(54", "ConnectionResetError(104").replace("(61,", "(111,")
        };
        let t = target();
        let f: Vec<(&str, Failure)> = vec![
            ("self_signed", Failure::CertVerify("self-signed certificate".into())),
            ("hostname_mismatch", Failure::CertVerify("Hostname mismatch, certificate is not valid for 'localhost'.".into())),
            ("wrong_version", Failure::TlsAlert("WRONG_VERSION_NUMBER".into(), "wrong version number".into())),
            ("eof", Failure::TlsEof),
            ("garbage", Failure::BadStatusLine("GARBAGE\r\n".into())),
            ("slow_headers", Failure::Timeout),
            ("slow_body", Failure::BodyTimeout),
            ("no_response", Failure::RemoteDisconnected),
            ("reset", Failure::Os(OsErr::from_errno(104))),
            ("reset_body", Failure::BodyOs(OsErr::from_errno(104))),
            ("truncated_body", Failure::BodyIncomplete { read: 2, expected: Some(8) }),
            ("chunked_trunc", Failure::ResponseEndedPrematurely),
            ("refused", Failure::Os(OsErr::from_errno(111))),
            ("connect_timeout", Failure::Timeout),
        ];
        for (name, failure) in f {
            let mut tt = t.clone();
            if name == "hostname_mismatch" {
                tt.host = "localhost".into();
            }
            if name == "connect_timeout" {
                tt.host = "192.0.2.1".into();
                tt.port = 443;
            }
            let want = if name == "connect_timeout" { want(name).replace("port=1)", "port=443)") } else { want(name) };
            // the corpus replaced the port number by PORT; the slow_* cases used timeout=1
            assert_eq!(render(&tt, &failure), want, "{name}");
        }
    }

    #[test]
    fn rustls_errors_map_to_openssl_texts() {
        let link = |t: &str| vec![Link { text: t.into(), ..Default::default() }];
        let certs = || -> Vec<Vec<u8>> { vec![] };
        let c = |t: &str, host: &str| classify(&link(t), false, host, &certs);
        assert_eq!(c("invalid peer certificate: Expired", "h"), Failure::CertVerify("certificate has expired".into()));
        assert_eq!(c("invalid peer certificate: NotValidYet", "h"), Failure::CertVerify("certificate is not yet valid".into()));
        assert_eq!(c("invalid peer certificate: NotValidForName", "x.example"), Failure::CertVerify("Hostname mismatch, certificate is not valid for 'x.example'.".into()));
        assert_eq!(c("invalid peer certificate: UnknownIssuer", "h"), Failure::CertVerify("unable to get local issuer certificate".into()));
        assert_eq!(c("invalid peer certificate: Revoked", "h"), Failure::CertVerify("certificate revoked".into()));
        assert_eq!(c("received fatal alert: HandshakeFailure", "h"), Failure::TlsAlert("SSLV3_ALERT_HANDSHAKE_FAILURE".into(), "sslv3 alert handshake failure".into()));
        assert_eq!(c("received fatal alert: ProtocolVersion", "h"), Failure::TlsAlert("TLSV1_ALERT_PROTOCOL_VERSION".into(), "tlsv1 alert protocol version".into()));
        assert_eq!(c("received corrupt message of type InvalidContentType", "h"), Failure::TlsAlert("WRONG_VERSION_NUMBER".into(), "wrong version number".into()));
        assert_eq!(c("peer closed connection without sending TLS close_notify", "h"), Failure::TlsEof);
        assert_eq!(c("connection closed before message completed", "h"), Failure::RemoteDisconnected);
        let io = |k, os| vec![Link { text: "x".into(), kind: Some(k), os }];
        let refused = classify(&io(ErrorKind::ConnectionRefused, Some(111)), false, "h", &certs);
        assert_eq!(render(&target(), &refused), "('Connection aborted.', ConnectionRefusedError(111, 'Connection refused'))");
        assert_eq!(classify(&io(ErrorKind::ConnectionRefused, Some(61)), false, "h", &certs), Failure::Os(OsErr::from_errno(111)));
        assert_eq!(render(&target(), &classify(&io(ErrorKind::NetworkUnreachable, None), false, "h", &certs)), "('Connection aborted.', OSError(101, 'Network is unreachable'))");
        assert_eq!(render(&target(), &classify(&io(ErrorKind::HostUnreachable, None), false, "h", &certs)), "('Connection aborted.', OSError(113, 'No route to host'))");
        assert_eq!(classify(&[], true, "h", &certs), Failure::Timeout);
        assert_eq!(classify_body(&[], true, 0, None, false), Failure::BodyTimeout);
        assert_eq!(classify_body(&io(ErrorKind::UnexpectedEof, None), false, 2, Some(10), false), Failure::BodyIncomplete { read: 2, expected: Some(8) });
        assert_eq!(classify_body(&io(ErrorKind::UnexpectedEof, None), false, 5, None, true), Failure::ResponseEndedPrematurely);
        assert_eq!(classify_body(&io(ErrorKind::ConnectionReset, None), false, 2, Some(10), false), Failure::BodyOs(OsErr::from_errno(104)));
    }

    #[test]
    fn unknown_issuer_tells_self_signed_from_missing_issuer() {
        // minimal certificates: SEQUENCE { SEQUENCE { serial, sigAlg, issuer, validity, subject } }
        fn name(cn: &str) -> Vec<u8> {
            let mut v = vec![0x30, cn.len() as u8];
            v.extend_from_slice(cn.as_bytes());
            v
        }
        fn cert(issuer: &str, subject: &str) -> Vec<u8> {
            let mut tbs = vec![0x02, 0x01, 0x01, 0x30, 0x00];
            tbs.extend(name(issuer));
            tbs.extend([0x30, 0x00]);
            tbs.extend(name(subject));
            let mut tbs_seq = vec![0x30, tbs.len() as u8];
            tbs_seq.extend(tbs);
            let mut out = vec![0x30, tbs_seq.len() as u8];
            out.extend(tbs_seq);
            out
        }
        assert_eq!(unknown_issuer_message(&[cert("a", "a")]), "self-signed certificate");
        assert_eq!(unknown_issuer_message(&[cert("ca", "leaf")]), "unable to get local issuer certificate");
        assert_eq!(unknown_issuer_message(&[cert("ca", "leaf"), cert("ca", "ca")]), "self-signed certificate in certificate chain");
        assert_eq!(unknown_issuer_message(&[cert("root", "leaf"), cert("root", "mid")]), "unable to get local issuer certificate");
    }
}

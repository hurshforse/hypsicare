//! Just enough HTTP/1.1 for diagnostics: URL parsing, request building and response-head parsing.
//!
//! Requests always carry `Connection: close`, a fixed `User-Agent` and no credentials. URLs with user info are
//! rejected, and host/path are validated so nothing user-supplied can inject headers.

use serde::{Deserialize, Serialize};
use std::net::IpAddr;

/// Longest response head we will buffer.
pub const MAX_HEAD_BYTES: usize = 16 * 1024;

/// A parsed `http(s)` URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Url {
    /// `true` for `https`.
    pub tls: bool,
    /// Host name or IP literal (IPv6 without brackets).
    pub host: String,
    /// Port (defaults 80/443).
    pub port: u16,
    /// Path and query, always starting with `/`.
    pub path: String,
}

/// Why a URL was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UrlError {
    /// Not `http://` or `https://`.
    #[error("only http:// and https:// URLs are supported")]
    Scheme,
    /// No host.
    #[error("URL has no host")]
    NoHost,
    /// User info (`user:pass@`) is refused so credentials never travel in probe URLs.
    #[error("URLs with credentials are not accepted")]
    Credentials,
    /// Bad port.
    #[error("invalid port")]
    Port,
    /// Control characters, spaces or other unsafe bytes.
    #[error("URL contains unsafe characters")]
    Unsafe,
    /// Host is not a valid name or IP literal.
    #[error("invalid host")]
    Host,
}

impl Url {
    /// Parses `http://host[:port][/path][?query]`; fragments are dropped.
    ///
    /// # Errors
    /// See [`UrlError`].
    pub fn parse(s: &str) -> Result<Self, UrlError> {
        if s.len() > 2048 || s.bytes().any(|b| b <= 0x20 || b == 0x7f || !b.is_ascii()) {
            return Err(UrlError::Unsafe);
        }
        let (tls, rest) = if let Some(r) = s.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = s.strip_prefix("http://") {
            (false, r)
        } else {
            return Err(UrlError::Scheme);
        };
        let rest = rest.split('#').next().unwrap_or(rest);
        let (authority, path) = match rest.find(['/', '?']) {
            Some(i) if rest.as_bytes()[i] == b'/' => (&rest[..i], rest[i..].to_string()),
            Some(i) => (&rest[..i], format!("/{}", &rest[i..])),
            None => (rest, "/".to_string()),
        };
        if authority.contains('@') {
            return Err(UrlError::Credentials);
        }
        let (host, port_str) = if let Some(r) = authority.strip_prefix('[') {
            let (h, after) = r.split_once(']').ok_or(UrlError::Host)?;
            (h, after.strip_prefix(':'))
        } else {
            match authority.rsplit_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (authority, None),
            }
        };
        if host.is_empty() {
            return Err(UrlError::NoHost);
        }
        let valid_name = host.len() <= 253
            && host.split('.').all(|l| !l.is_empty() && l.len() <= 63)
            && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.');
        if host.parse::<IpAddr>().is_err() && !valid_name {
            return Err(UrlError::Host);
        }
        let port = match port_str {
            None => {
                if tls {
                    443
                } else {
                    80
                }
            }
            Some(p) => p.parse::<u16>().ok().filter(|p| *p != 0).ok_or(UrlError::Port)?,
        };
        Ok(Self { tls, host: host.to_string(), port, path })
    }

    /// The `Host` header value.
    #[must_use]
    pub fn host_header(&self) -> String {
        let h = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        let default = if self.tls { 443 } else { 80 };
        if self.port == default { h } else { format!("{h}:{}", self.port) }
    }

    /// The literal address if the host is an IP.
    #[must_use]
    pub fn ip_literal(&self) -> Option<IpAddr> {
        self.host.parse().ok()
    }
}

/// Request methods used by the diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Method {
    /// `HEAD`.
    Head,
    /// `GET`.
    Get,
    /// `POST`.
    Post,
    /// `PUT`.
    Put,
}

impl Method {
    fn as_str(self) -> &'static str {
        match self {
            Self::Head => "HEAD",
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
        }
    }
}

/// Builds a request head. `body_len` adds `Content-Length` (for `POST`/`PUT`).
#[must_use]
pub fn build_request(method: Method, url: &Url, body_len: Option<u64>) -> Vec<u8> {
    let mut s = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: hypsicare-net/{}\r\nAccept: */*\r\nConnection: close\r\n",
        method.as_str(),
        url.path,
        url.host_header(),
        env!("CARGO_PKG_VERSION")
    );
    if let Some(n) = body_len {
        s.push_str(&format!("Content-Type: application/octet-stream\r\nContent-Length: {n}\r\n"));
    }
    s.push_str("\r\n");
    s.into_bytes()
}

/// A parsed response head.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseHead {
    /// Status code.
    pub status: u16,
    /// `Content-Length` if present and numeric.
    pub content_length: Option<u64>,
    /// Number of header lines.
    pub header_count: usize,
    /// `Transfer-Encoding` includes `chunked` (the body is framed and must be decoded with [`ChunkedDecoder`]).
    #[serde(default)]
    pub chunked: bool,
}

/// Incremental decoder for HTTP/1.1 chunked bodies. It only *counts* payload bytes (nothing is stored), so
/// chunk-size lines, chunk terminators and trailers never inflate a throughput figure. Input may be split at any
/// byte boundary.
#[derive(Debug, Clone)]
pub struct ChunkedDecoder {
    state: ChunkState,
    line: Vec<u8>,
    payload: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkState {
    /// Reading a chunk-size line.
    Size,
    /// Inside chunk data with this many bytes left.
    Data(u64),
    /// Expecting the CR after chunk data.
    DataCr,
    /// Expecting the LF after chunk data.
    DataLf,
    /// Reading trailer lines until the empty line.
    Trailer,
    /// The terminating chunk and trailers were fully read.
    Done,
    /// The stream is not valid chunked framing.
    Malformed,
}

/// Longest chunk-size or trailer line accepted.
const MAX_CHUNK_LINE: usize = 1024;

impl Default for ChunkedDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl ChunkedDecoder {
    /// A decoder positioned at the start of a chunked body.
    #[must_use]
    pub fn new() -> Self {
        Self { state: ChunkState::Size, line: Vec::new(), payload: 0 }
    }

    /// Consumes `input` and returns how many of its bytes were payload. Bytes after the final chunk are ignored.
    pub fn feed(&mut self, input: &[u8]) -> u64 {
        let before = self.payload;
        let mut i = 0;
        while i < input.len() {
            match self.state {
                ChunkState::Done | ChunkState::Malformed => break,
                ChunkState::Data(left) => {
                    let n = usize::try_from(left).unwrap_or(usize::MAX).min(input.len() - i);
                    self.payload += n as u64;
                    i += n;
                    let left = left - n as u64;
                    self.state = if left == 0 { ChunkState::DataCr } else { ChunkState::Data(left) };
                }
                ChunkState::DataCr => {
                    self.state = if input[i] == b'\r' { ChunkState::DataLf } else { ChunkState::Malformed };
                    i += 1;
                }
                ChunkState::DataLf => {
                    self.state = if input[i] == b'\n' { ChunkState::Size } else { ChunkState::Malformed };
                    i += 1;
                }
                ChunkState::Size | ChunkState::Trailer => {
                    let b = input[i];
                    i += 1;
                    if b != b'\n' {
                        if self.line.len() >= MAX_CHUNK_LINE {
                            self.state = ChunkState::Malformed;
                        } else {
                            self.line.push(b);
                        }
                        continue;
                    }
                    let line = std::mem::take(&mut self.line);
                    let line = line.strip_suffix(b"\r").unwrap_or(&line);
                    if self.state == ChunkState::Trailer {
                        if line.is_empty() {
                            self.state = ChunkState::Done;
                        }
                        continue;
                    }
                    let hex = line.split(|b| *b == b';').next().unwrap_or(&[]);
                    let hex = std::str::from_utf8(hex).unwrap_or("").trim();
                    self.state = match u64::from_str_radix(hex, 16) {
                        Ok(0) if !hex.is_empty() => ChunkState::Trailer,
                        Ok(n) if hex.len() <= 16 => ChunkState::Data(n),
                        _ => ChunkState::Malformed,
                    };
                }
            }
        }
        self.payload - before
    }

    /// Payload bytes counted so far.
    #[must_use]
    pub fn payload_bytes(&self) -> u64 {
        self.payload
    }

    /// `true` once the terminating chunk and its trailers were read: the body is complete.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.state == ChunkState::Done
    }

    /// `true` when the stream violated chunked framing.
    #[must_use]
    pub fn is_malformed(&self) -> bool {
        self.state == ChunkState::Malformed
    }
}

/// Position just past the first blank line (`\r\n\r\n`), if the head is complete.
#[must_use]
pub fn head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

/// Parses a response head (status line + headers). `None` if it is not HTTP/1.x or the status is not numeric.
#[must_use]
pub fn parse_response_head(head: &[u8]) -> Option<ResponseHead> {
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split("\r\n");
    let status_line = lines.next()?;
    let mut parts = status_line.split_whitespace();
    let version = parts.next()?;
    if !version.starts_with("HTTP/1.") {
        return None;
    }
    let status: u16 = parts.next()?.parse().ok().filter(|s| (100..=599).contains(s))?;
    let mut content_length = None;
    let mut header_count = 0;
    let mut chunked = false;
    for l in lines {
        if l.is_empty() {
            break;
        }
        header_count += 1;
        if let Some((k, v)) = l.split_once(':') {
            let k = k.trim();
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().ok();
            } else if k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        }
    }
    // Chunked framing overrides Content-Length (RFC 9112 section 6.3).
    if chunked {
        content_length = None;
    }
    Some(ResponseHead { status, content_length, header_count, chunked })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn parses_urls() {
        let u = Url::parse("https://example.org/a/b?x=1#frag").unwrap();
        assert_eq!((u.tls, u.host.as_str(), u.port, u.path.as_str()), (true, "example.org", 443, "/a/b?x=1"));
        let u = Url::parse("http://10.0.0.1:8080").unwrap();
        assert_eq!((u.tls, u.port, u.path.as_str()), (false, 8080, "/"));
        assert_eq!(u.host_header(), "10.0.0.1:8080");
        let u = Url::parse("http://[::1]:9/x").unwrap();
        assert_eq!(u.host, "::1");
        assert_eq!(u.host_header(), "[::1]:9");
        assert_eq!(u.ip_literal(), Some("::1".parse().unwrap()));
        assert_eq!(Url::parse("http://h?q=1").unwrap().path, "/?q=1");
    }

    #[test]
    fn rejects_bad_urls() {
        for (s, e) in [
            ("ftp://x", UrlError::Scheme),
            ("http://", UrlError::NoHost),
            ("http://u:p@host/", UrlError::Credentials),
            ("http://host:0/", UrlError::Port),
            ("http://host:99999/", UrlError::Port),
            ("http://ho st/", UrlError::Unsafe),
            ("http://host/\r\nX: y", UrlError::Unsafe),
            ("http://bad_host!/", UrlError::Host),
            ("http://a..b/", UrlError::Host),
            ("http://[::1/", UrlError::Host),
        ] {
            assert_eq!(Url::parse(s), Err(e), "{s}");
        }
    }

    #[test]
    fn request_and_response() {
        let u = Url::parse("http://example.org/p").unwrap();
        let r = String::from_utf8(build_request(Method::Head, &u, None)).unwrap();
        assert!(r.starts_with("HEAD /p HTTP/1.1\r\nHost: example.org\r\n"));
        assert!(r.ends_with("\r\n\r\n") && r.contains("Connection: close"));
        let r = String::from_utf8(build_request(Method::Put, &u, Some(10))).unwrap();
        assert!(r.contains("Content-Length: 10\r\n"));
        let h = parse_response_head(b"HTTP/1.1 204 No Content\r\nContent-Length: 12\r\nServer: x\r\n\r\n").unwrap();
        assert_eq!((h.status, h.content_length, h.header_count), (204, Some(12), 2));
        assert!(!h.chunked);
        let h =
            parse_response_head(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, Chunked\r\nContent-Length: 5\r\n\r\n")
                .unwrap();
        assert!(h.chunked && h.content_length.is_none());
        assert!(parse_response_head(b"SSH-2.0-OpenSSH\r\n\r\n").is_none());
        assert!(parse_response_head(b"HTTP/1.1 abc\r\n\r\n").is_none());
        assert!(parse_response_head(b"HTTP/1.1 999 x\r\n\r\n").is_none());
        assert_eq!(head_end(b"HTTP/1.1 200 OK\r\n\r\nbody"), Some(19));
        assert_eq!(head_end(b"HTTP/1.1 200 OK\r\n"), None);
    }

    fn chunk_encode(payload: &[u8], sizes: &[usize], trailer: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let mut i = 0;
        let mut k = 0;
        while i < payload.len() {
            let n = sizes[k % sizes.len()].max(1).min(payload.len() - i);
            k += 1;
            out.extend_from_slice(format!("{n:X};ext=1\r\n").as_bytes());
            out.extend_from_slice(&payload[i..i + n]);
            out.extend_from_slice(b"\r\n");
            i += n;
        }
        out.extend_from_slice(b"0\r\n");
        if trailer {
            out.extend_from_slice(b"X-Sum: 1\r\n");
        }
        out.extend_from_slice(b"\r\n");
        out
    }

    #[test]
    fn chunked_decoder_counts_payload_not_framing_and_detects_truncation() {
        let payload = vec![7_u8; 1000];
        let enc = chunk_encode(&payload, &[100, 37], true);
        assert!(enc.len() > payload.len() + 30, "framing must exist");
        let mut d = ChunkedDecoder::new();
        assert_eq!(d.feed(&enc), 1000);
        assert!(d.is_complete() && !d.is_malformed());
        // Truncated stream: payload counted so far, never complete.
        let mut t = ChunkedDecoder::new();
        t.feed(&enc[..enc.len() - 12]);
        assert!(!t.is_complete() && t.payload_bytes() <= 1000);
        // Garbage is flagged, huge sizes do not overflow.
        let mut g = ChunkedDecoder::new();
        g.feed(b"zz\r\n");
        assert!(g.is_malformed());
        let mut g = ChunkedDecoder::new();
        g.feed(b"FFFFFFFFFFFFFFFFFFFF\r\n");
        assert!(g.is_malformed());
    }

    proptest! {
        #[test]
        fn chunked_decoder_is_split_invariant(
            payload in proptest::collection::vec(any::<u8>(), 0..600),
            sizes in proptest::collection::vec(1_usize..90, 1..5),
            cuts in proptest::collection::vec(1_usize..40, 1..8),
            trailer in any::<bool>(),
        ) {
            let enc = chunk_encode(&payload, &sizes, trailer);
            let mut d = ChunkedDecoder::new();
            let (mut i, mut k) = (0, 0);
            while i < enc.len() {
                let n = cuts[k % cuts.len()].min(enc.len() - i);
                k += 1;
                d.feed(&enc[i..i + n]);
                i += n;
            }
            prop_assert!(d.is_complete());
            prop_assert_eq!(d.payload_bytes(), payload.len() as u64);
        }

        #[test]
        fn chunked_decoder_never_panics(b in proptest::collection::vec(any::<u8>(), 0..300)) {
            let mut d = ChunkedDecoder::new();
            d.feed(&b);
            prop_assert!(d.payload_bytes() <= b.len() as u64);
        }

        #[test]
        fn url_parser_never_panics_and_accepted_urls_are_header_safe(s in "\\PC{0,80}") {
            if let Ok(u) = Url::parse(&s) {
                prop_assert!(!u.host.is_empty());
                prop_assert!(u.path.starts_with('/'));
                let req = build_request(Method::Get, &u, None);
                // exactly one blank line: the head terminator at the very end
                prop_assert_eq!(head_end(&req), Some(req.len()));
            }
        }

        #[test]
        fn head_parser_never_panics(b in proptest::collection::vec(any::<u8>(), 0..200)) {
            let _ = parse_response_head(&b);
            let _ = head_end(&b);
        }
    }
}

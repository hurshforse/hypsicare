//! A minimal, hardened DNS-over-UDP client.
//!
//! Why our own: the probe path must be cancellable within 100 ms, must time each resolver separately and must
//! never go through NSS (`getaddrinfo` cannot be interrupted and hides which server answered). The wire format
//! handled here is just enough for diagnostics: one question, `A`/`AAAA`/`CNAME` answers, bounded compression
//! pointer chasing, response validation (id, question echo, QR bit). Truncated (TC) answers are reported as such;
//! there is no TCP fallback.

use hypsicare_core::CancelToken;
use serde::{Deserialize, Serialize};
use std::hash::{BuildHasher, Hasher};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

/// Record type to ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RecordType {
    /// IPv4 address.
    A,
    /// IPv6 address.
    Aaaa,
}

impl RecordType {
    fn code(self) -> u16 {
        match self {
            Self::A => 1,
            Self::Aaaa => 28,
        }
    }
}

/// Decoded answer data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecordData {
    /// A record.
    A(Ipv4Addr),
    /// AAAA record.
    Aaaa(Ipv6Addr),
    /// CNAME target.
    Cname(String),
    /// Any other record type (code only).
    Other(u16),
}

/// One answer record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsAnswer {
    /// Owner name.
    pub name: String,
    /// TTL in seconds.
    pub ttl: u32,
    /// Data.
    pub data: RecordData,
}

/// Why a name could not be encoded or a response could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DnsError {
    /// The query name is empty, too long, has an empty/oversized label or non-ASCII characters.
    #[error("invalid DNS name: {0}")]
    BadName(&'static str),
    /// The packet is shorter than its own structure claims.
    #[error("truncated packet")]
    Truncated,
    /// A compression pointer loops or runs out of bounds.
    #[error("bad compression pointer")]
    BadPointer,
    /// Header says this is not a response, or the id does not match.
    #[error("not a matching response")]
    NotMatching,
    /// The question section does not echo the query.
    #[error("question mismatch")]
    QuestionMismatch,
}

/// Encodes a standard recursive query for `name`.
///
/// # Errors
/// [`DnsError::BadName`] for names that cannot be put on the wire (IDN must be punycoded by the caller).
pub fn build_query(id: u16, name: &str, qtype: RecordType) -> Result<Vec<u8>, DnsError> {
    let name = name.strip_suffix('.').unwrap_or(name);
    if name.is_empty() {
        return Err(DnsError::BadName("empty"));
    }
    if name.len() > 253 {
        return Err(DnsError::BadName("longer than 253 bytes"));
    }
    let mut p = Vec::with_capacity(18 + name.len());
    p.extend_from_slice(&id.to_be_bytes());
    p.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in name.split('.') {
        if label.is_empty() {
            return Err(DnsError::BadName("empty label"));
        }
        if label.len() > 63 {
            return Err(DnsError::BadName("label longer than 63 bytes"));
        }
        if !label.is_ascii() || label.bytes().any(|b| b < 0x21 || b == 0x7f) {
            return Err(DnsError::BadName("non-ASCII or control character"));
        }
        p.push(label.len() as u8);
        p.extend_from_slice(label.as_bytes());
    }
    p.push(0);
    p.extend_from_slice(&qtype.code().to_be_bytes());
    p.extend_from_slice(&1_u16.to_be_bytes());
    Ok(p)
}

/// Reads a (possibly compressed) name starting at `pos`; returns the name and the position after the name's
/// first encoding. At most 16 pointer jumps and 255 name bytes.
fn read_name(buf: &[u8], mut pos: usize) -> Result<(String, usize), DnsError> {
    let mut name = String::new();
    let mut end: Option<usize> = None;
    let mut jumps = 0;
    loop {
        let len = *buf.get(pos).ok_or(DnsError::Truncated)?;
        match len & 0xC0 {
            0x00 => {
                pos += 1;
                if len == 0 {
                    return Ok((name, end.unwrap_or(pos)));
                }
                let l = usize::from(len);
                let label = buf.get(pos..pos + l).ok_or(DnsError::Truncated)?;
                if !name.is_empty() {
                    name.push('.');
                }
                // Names from the network are untrusted text: keep printable ASCII only.
                name.extend(label.iter().map(|&b| if (0x21..0x7f).contains(&b) { b as char } else { '?' }));
                if name.len() > 255 {
                    return Err(DnsError::BadPointer);
                }
                pos += l;
            }
            0xC0 => {
                let lo = *buf.get(pos + 1).ok_or(DnsError::Truncated)?;
                let target = (usize::from(len & 0x3F) << 8) | usize::from(lo);
                if end.is_none() {
                    end = Some(pos + 2);
                }
                jumps += 1;
                if jumps > 16 || target >= buf.len() {
                    return Err(DnsError::BadPointer);
                }
                pos = target;
            }
            _ => return Err(DnsError::BadPointer),
        }
    }
}

/// Test-only access to the name reader.
#[cfg(test)]
pub(crate) fn read_name_pub(buf: &[u8], pos: usize) -> Result<(String, usize), DnsError> {
    read_name(buf, pos)
}

/// A validated response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedResponse {
    /// Response code (0 NOERROR, 2 SERVFAIL, 3 NXDOMAIN, 5 REFUSED, ...).
    pub rcode: u8,
    /// TC bit.
    pub truncated: bool,
    /// Answers (at most 64 decoded).
    pub answers: Vec<DnsAnswer>,
}

/// Parses and validates a response to the query `(id, name, qtype)`.
///
/// # Errors
/// Any structural problem, a non-response, a wrong id or a question that does not echo the query.
pub fn parse_response(buf: &[u8], id: u16, name: &str, qtype: RecordType) -> Result<ParsedResponse, DnsError> {
    if buf.len() < 12 {
        return Err(DnsError::Truncated);
    }
    let rd16 = |o: usize| u16::from_be_bytes([buf[o], buf[o + 1]]);
    if rd16(0) != id || buf[2] & 0x80 == 0 {
        return Err(DnsError::NotMatching);
    }
    let truncated = buf[2] & 0x02 != 0;
    let rcode = buf[3] & 0x0F;
    let (qd, an) = (usize::from(rd16(4)), usize::from(rd16(6)));
    if qd != 1 {
        return Err(DnsError::QuestionMismatch);
    }
    let (qname, mut pos) = read_name(buf, 12)?;
    let tail = buf.get(pos..pos + 4).ok_or(DnsError::Truncated)?;
    if !qname.eq_ignore_ascii_case(name.strip_suffix('.').unwrap_or(name))
        || u16::from_be_bytes([tail[0], tail[1]]) != qtype.code()
        || u16::from_be_bytes([tail[2], tail[3]]) != 1
    {
        return Err(DnsError::QuestionMismatch);
    }
    pos += 4;
    let mut answers = Vec::new();
    for _ in 0..an.min(64) {
        let (owner, p) = read_name(buf, pos)?;
        let fixed = buf.get(p..p + 10).ok_or(DnsError::Truncated)?;
        let rtype = u16::from_be_bytes([fixed[0], fixed[1]]);
        let ttl = u32::from_be_bytes([fixed[4], fixed[5], fixed[6], fixed[7]]);
        let rdlen = usize::from(u16::from_be_bytes([fixed[8], fixed[9]]));
        let rd_start = p + 10;
        let rdata = buf.get(rd_start..rd_start + rdlen).ok_or(DnsError::Truncated)?;
        let data = match (rtype, rdlen) {
            (1, 4) => RecordData::A(Ipv4Addr::new(rdata[0], rdata[1], rdata[2], rdata[3])),
            (28, 16) => {
                let mut o = [0_u8; 16];
                o.copy_from_slice(rdata);
                RecordData::Aaaa(Ipv6Addr::from(o))
            }
            (5, _) => RecordData::Cname(read_name(buf, rd_start)?.0),
            (1 | 28, _) => return Err(DnsError::Truncated),
            (t, _) => RecordData::Other(t),
        };
        answers.push(DnsAnswer { name: owner, ttl, data });
        pos = rd_start + rdlen;
    }
    Ok(ParsedResponse { rcode, truncated, answers })
}

/// How a single query ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DnsOutcome {
    /// NOERROR with at least one address record of the requested type.
    Answer,
    /// NOERROR with no answers (name exists, no such record type) or only a CNAME chain.
    NoData,
    /// NXDOMAIN.
    NxDomain,
    /// Any other non-zero response code (2 SERVFAIL, 5 REFUSED, ...).
    ServerError(u8),
    /// No valid response before the deadline.
    Timeout,
    /// The server answered with something unparseable.
    Malformed(String),
    /// Local I/O error (network unreachable, send failed, ...).
    IoError(String),
    /// The caller cancelled.
    Cancelled,
}

impl DnsOutcome {
    /// `true` when the server gave a usable DNS-level answer (including NXDOMAIN/NODATA: the resolver is working).
    #[must_use]
    pub fn server_responded(&self) -> bool {
        matches!(self, Self::Answer | Self::NoData | Self::NxDomain | Self::ServerError(_))
    }

    /// `true` for failures that mean the resolver is not doing its job (timeout, SERVFAIL/REFUSED, garbage, I/O).
    #[must_use]
    pub fn is_failure(&self) -> bool {
        matches!(self, Self::Timeout | Self::ServerError(_) | Self::Malformed(_) | Self::IoError(_))
    }
}

/// Result of one query to one server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DnsQueryResult {
    /// Server asked.
    pub server: SocketAddr,
    /// Name asked.
    pub name: String,
    /// Type asked.
    pub qtype: RecordType,
    /// Time from send to the valid response (or to the failure/timeout).
    pub elapsed_ms: f64,
    /// Outcome.
    pub outcome: DnsOutcome,
    /// Decoded answers.
    pub answers: Vec<DnsAnswer>,
    /// TC bit seen.
    pub truncated: bool,
}

impl DnsQueryResult {
    /// Addresses of the requested type in the answers.
    #[must_use]
    pub fn addresses(&self) -> Vec<IpAddr> {
        self.answers
            .iter()
            .filter_map(|a| match a.data {
                RecordData::A(v) => Some(IpAddr::V4(v)),
                RecordData::Aaaa(v) => Some(IpAddr::V6(v)),
                _ => None,
            })
            .collect()
    }
}

/// A random 32-bit value (not cryptographic strength; used for unique probe names).
pub(crate) fn random_u32() -> u32 {
    let mut h = std::hash::RandomState::new().build_hasher();
    h.write_u16(COUNTER.fetch_add(1, Ordering::Relaxed));
    (h.finish() >> 16) as u32
}

static COUNTER: AtomicU16 = AtomicU16::new(0);

/// An unpredictable 16-bit query id (random hasher seed mixed with a counter).
fn next_id() -> u16 {
    let mut h = std::hash::RandomState::new().build_hasher();
    h.write_u16(COUNTER.fetch_add(1, Ordering::Relaxed));
    (h.finish() & 0xFFFF) as u16
}

/// Sends one UDP query and waits for the matching response.
///
/// Packets that fail validation (wrong id, wrong question) are ignored and the wait continues until `timeout`,
/// like a real resolver (this also shrugs off stray or spoofed datagrams). Cancellation is polled every 50 ms.
#[must_use]
pub fn query_udp(
    server: SocketAddr,
    name: &str,
    qtype: RecordType,
    timeout: Duration,
    cancel: &CancelToken,
) -> DnsQueryResult {
    let start = Instant::now();
    let finish = |outcome: DnsOutcome, answers: Vec<DnsAnswer>, truncated: bool| DnsQueryResult {
        server,
        name: name.to_string(),
        qtype,
        elapsed_ms: crate::util::dur_ms(start.elapsed()),
        outcome,
        answers,
        truncated,
    };
    let id = next_id();
    let query = match build_query(id, name, qtype) {
        Ok(q) => q,
        Err(e) => return finish(DnsOutcome::IoError(e.to_string()), Vec::new(), false),
    };
    let bind: SocketAddr =
        if server.is_ipv4() { (Ipv4Addr::UNSPECIFIED, 0).into() } else { (Ipv6Addr::UNSPECIFIED, 0).into() };
    let sock = match UdpSocket::bind(bind).and_then(|s| s.connect(server).map(|()| s)) {
        Ok(s) => s,
        Err(e) => return finish(DnsOutcome::IoError(e.to_string()), Vec::new(), false),
    };
    let _ = sock.set_read_timeout(Some(Duration::from_millis(50)));
    // Restart the clock at the send so socket setup is not billed to the resolver.
    let sent = Instant::now();
    if let Err(e) = sock.send(&query) {
        return finish(DnsOutcome::IoError(e.to_string()), Vec::new(), false);
    }
    let deadline = sent + timeout;
    let mut buf = [0_u8; 1500];
    let done = |outcome: DnsOutcome, answers: Vec<DnsAnswer>, truncated: bool| DnsQueryResult {
        server,
        name: name.to_string(),
        qtype,
        elapsed_ms: crate::util::dur_ms(sent.elapsed()),
        outcome,
        answers,
        truncated,
    };
    loop {
        if cancel.is_cancelled() {
            return done(DnsOutcome::Cancelled, Vec::new(), false);
        }
        if Instant::now() >= deadline {
            return done(DnsOutcome::Timeout, Vec::new(), false);
        }
        match sock.recv(&mut buf) {
            Ok(n) => match parse_response(&buf[..n], id, name, qtype) {
                Ok(r) => {
                    let outcome = match r.rcode {
                        0 if r.answers.iter().any(|a| matches!(a.data, RecordData::A(_) | RecordData::Aaaa(_))) => {
                            DnsOutcome::Answer
                        }
                        0 => DnsOutcome::NoData,
                        3 => DnsOutcome::NxDomain,
                        c => DnsOutcome::ServerError(c),
                    };
                    return done(outcome, r.answers, r.truncated);
                }
                Err(DnsError::NotMatching | DnsError::QuestionMismatch) => {}
                Err(e) => return done(DnsOutcome::Malformed(e.to_string()), Vec::new(), false),
            },
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted
                ) => {}
            // ICMP port unreachable surfaces as ConnectionRefused on a connected UDP socket.
            Err(e) => return done(DnsOutcome::IoError(e.to_string()), Vec::new(), false),
        }
    }
}

/// The outcome of resolving a host name through a list of servers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolveResult {
    /// Resolved addresses (empty on failure).
    pub addresses: Vec<IpAddr>,
    /// Server that gave the final answer.
    pub server: Option<SocketAddr>,
    /// Total time spent.
    pub elapsed_ms: f64,
    /// Every query attempted, in order.
    pub attempts: Vec<DnsQueryResult>,
}

impl ResolveResult {
    /// The last attempt's outcome, which explains a failure.
    #[must_use]
    pub fn last_outcome(&self) -> Option<&DnsOutcome> {
        self.attempts.last().map(|a| &a.outcome)
    }
}

/// Resolves `host` by asking each server in turn for `A`, then `AAAA` when `A` yields no address.
///
/// A server that times out or errors is skipped; NXDOMAIN is authoritative and stops the search.
#[must_use]
pub fn resolve_host(
    servers: &[SocketAddr],
    host: &str,
    per_query_timeout: Duration,
    cancel: &CancelToken,
) -> ResolveResult {
    let start = Instant::now();
    let mut attempts = Vec::new();
    for &server in servers {
        for qtype in [RecordType::A, RecordType::Aaaa] {
            let r = query_udp(server, host, qtype, per_query_timeout, cancel);
            let addrs = r.addresses();
            let outcome = r.outcome.clone();
            attempts.push(r);
            if !addrs.is_empty() {
                return ResolveResult {
                    addresses: addrs,
                    server: Some(server),
                    elapsed_ms: crate::util::dur_ms(start.elapsed()),
                    attempts,
                };
            }
            match outcome {
                DnsOutcome::NxDomain | DnsOutcome::Cancelled => {
                    return ResolveResult {
                        addresses: Vec::new(),
                        server: Some(server),
                        elapsed_ms: crate::util::dur_ms(start.elapsed()),
                        attempts,
                    };
                }
                DnsOutcome::NoData => {} // try AAAA
                _ => break,              // this server is unhealthy: next server
            }
        }
    }
    ResolveResult { addresses: Vec::new(), server: None, elapsed_ms: crate::util::dur_ms(start.elapsed()), attempts }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::FakeDns;
    use proptest::prelude::*;

    fn response(id: u16, name: &str, qtype: RecordType, rcode: u8, answers: &[(RecordData, u32)]) -> Vec<u8> {
        let q = build_query(id, name, qtype).unwrap();
        let mut p = q.clone();
        p[2] = 0x81;
        p[3] = 0x80 | rcode;
        p[6..8].copy_from_slice(&(answers.len() as u16).to_be_bytes());
        for (d, ttl) in answers {
            p.extend_from_slice(&[0xC0, 0x0C]);
            let (t, rd): (u16, Vec<u8>) = match d {
                RecordData::A(a) => (1, a.octets().to_vec()),
                RecordData::Aaaa(a) => (28, a.octets().to_vec()),
                RecordData::Cname(_) => (5, vec![0xC0, 0x0C]),
                RecordData::Other(t) => (*t, vec![1, 2, 3]),
            };
            p.extend_from_slice(&t.to_be_bytes());
            p.extend_from_slice(&1_u16.to_be_bytes());
            p.extend_from_slice(&ttl.to_be_bytes());
            p.extend_from_slice(&(rd.len() as u16).to_be_bytes());
            p.extend_from_slice(&rd);
        }
        p
    }

    #[test]
    fn query_encoding_is_exact() {
        let q = build_query(0x1234, "www.example.com", RecordType::A).unwrap();
        assert_eq!(&q[..12], &[0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&q[12..], b"\x03www\x07example\x03com\x00\x00\x01\x00\x01");
        assert!(build_query(1, "", RecordType::A).is_err());
        assert!(build_query(1, "a..b", RecordType::A).is_err());
        assert!(build_query(1, &"a".repeat(64), RecordType::A).is_err());
        assert!(build_query(1, "bücher.de", RecordType::A).is_err());
        assert!(build_query(1, &format!("{}.com", "a.".repeat(130)), RecordType::A).is_err());
        assert!(build_query(1, "trailing.dot.", RecordType::Aaaa).is_ok());
    }

    #[test]
    fn parses_answers_and_cname_with_compression() {
        let r = response(
            7,
            "example.com",
            RecordType::A,
            0,
            &[(RecordData::Cname(String::new()), 60), (RecordData::A(Ipv4Addr::new(93, 184, 216, 34)), 300)],
        );
        let p = parse_response(&r, 7, "example.com", RecordType::A).unwrap();
        assert_eq!(p.rcode, 0);
        assert_eq!(p.answers.len(), 2);
        assert_eq!(p.answers[0].data, RecordData::Cname("example.com".into()));
        assert_eq!(p.answers[1].data, RecordData::A(Ipv4Addr::new(93, 184, 216, 34)));
        assert_eq!(p.answers[1].ttl, 300);
    }

    #[test]
    fn rejects_mismatched_and_hostile_packets() {
        let r = response(7, "example.com", RecordType::A, 0, &[]);
        assert_eq!(parse_response(&r, 8, "example.com", RecordType::A), Err(DnsError::NotMatching));
        assert_eq!(parse_response(&r, 7, "other.com", RecordType::A), Err(DnsError::QuestionMismatch));
        assert_eq!(parse_response(&r[..5], 7, "example.com", RecordType::A), Err(DnsError::Truncated));
        let mut query_not_response = r.clone();
        query_not_response[2] = 0x01;
        assert_eq!(parse_response(&query_not_response, 7, "example.com", RecordType::A), Err(DnsError::NotMatching));
        // Compression loop: the answer name points at itself.
        let mut loopy = response(7, "example.com", RecordType::A, 0, &[(RecordData::A(Ipv4Addr::LOCALHOST), 1)]);
        let off = 12 + 13 + 4;
        loopy[off] = 0xC0;
        loopy[off + 1] = off as u8;
        assert_eq!(parse_response(&loopy, 7, "example.com", RecordType::A), Err(DnsError::BadPointer));
        // Claims 1000 answers with none present.
        let mut liar = r.clone();
        liar[6..8].copy_from_slice(&1000_u16.to_be_bytes());
        assert!(parse_response(&liar, 7, "example.com", RecordType::A).is_err());
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]
        #[test]
        fn parser_never_panics_on_arbitrary_bytes(bytes in proptest::collection::vec(any::<u8>(), 0..300), id in any::<u16>()) {
            let _ = parse_response(&bytes, id, "example.com", RecordType::A);
        }

        #[test]
        fn parser_never_panics_on_mutated_valid_packets(pos in 0usize..80, val in any::<u8>()) {
            let mut r = response(7, "example.com", RecordType::A, 0, &[(RecordData::A(Ipv4Addr::new(1, 2, 3, 4)), 5)]);
            let n = r.len();
            r[pos % n] = val;
            let _ = parse_response(&r, 7, "example.com", RecordType::A);
        }

        #[test]
        fn encoded_queries_roundtrip_the_question(labels in proptest::collection::vec("[a-z0-9-]{1,20}", 1..5)) {
            let name = labels.join(".");
            let q = build_query(9, &name, RecordType::A).unwrap();
            let (decoded, _) = read_name(&q, 12).unwrap();
            prop_assert_eq!(decoded, name);
        }
    }

    #[test]
    fn udp_query_against_fake_server() {
        let dns = FakeDns::start(&[("host.test", Ipv4Addr::new(127, 0, 0, 1))]);
        let c = CancelToken::new();
        let r = query_udp(dns.addr(), "host.test", RecordType::A, Duration::from_secs(1), &c);
        assert_eq!(r.outcome, DnsOutcome::Answer);
        assert_eq!(r.addresses(), vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
        let nx = query_udp(dns.addr(), "nope.test", RecordType::A, Duration::from_secs(1), &c);
        assert_eq!(nx.outcome, DnsOutcome::NxDomain);
        assert!(nx.outcome.server_responded() && !nx.outcome.is_failure());
        // The fake has no AAAA data for a known name: NODATA.
        let nd = query_udp(dns.addr(), "host.test", RecordType::Aaaa, Duration::from_secs(1), &c);
        assert_eq!(nd.outcome, DnsOutcome::NoData);
    }

    #[test]
    fn silent_server_times_out_and_cancel_is_prompt() {
        let dns = FakeDns::start_silent();
        let c = CancelToken::new();
        let r = query_udp(dns.addr(), "x.test", RecordType::A, Duration::from_millis(250), &c);
        assert_eq!(r.outcome, DnsOutcome::Timeout);
        assert!(r.elapsed_ms >= 240.0 && r.elapsed_ms < 1000.0, "{}", r.elapsed_ms);
        let c2 = CancelToken::new();
        let c3 = c2.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            c3.cancel();
        });
        let t = Instant::now();
        let r = query_udp(dns.addr(), "x.test", RecordType::A, Duration::from_secs(30), &c2);
        h.join().unwrap();
        assert_eq!(r.outcome, DnsOutcome::Cancelled);
        assert!(t.elapsed() < Duration::from_millis(600));
    }

    #[test]
    fn resolve_host_skips_dead_server_and_stops_on_nxdomain() {
        let dead = FakeDns::start_silent();
        let live = FakeDns::start(&[("host.test", Ipv4Addr::new(127, 0, 0, 1))]);
        let c = CancelToken::new();
        let r = resolve_host(&[dead.addr(), live.addr()], "host.test", Duration::from_millis(150), &c);
        assert_eq!(r.addresses, vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
        assert_eq!(r.server, Some(live.addr()));
        assert_eq!(r.attempts.len(), 2);
        let r = resolve_host(&[live.addr(), dead.addr()], "gone.test", Duration::from_millis(150), &c);
        assert!(r.addresses.is_empty());
        assert_eq!(r.last_outcome(), Some(&DnsOutcome::NxDomain));
        assert_eq!(r.attempts.len(), 1);
    }

    #[test]
    fn spoofed_wrong_id_datagrams_are_ignored() {
        let dns = FakeDns::start_noisy(&[("host.test", Ipv4Addr::new(127, 0, 0, 1))]);
        let r = query_udp(dns.addr(), "host.test", RecordType::A, Duration::from_secs(1), &CancelToken::new());
        assert_eq!(r.outcome, DnsOutcome::Answer);
    }

    #[test]
    fn queries_work_over_the_ipv6_loopback() {
        let Some(dns) = crate::testkit::FakeDns::start_v6(&[("v6.test", Ipv4Addr::new(192, 0, 2, 7))]) else { return };
        let r = query_udp(dns.addr(), "v6.test", RecordType::A, Duration::from_secs(1), &CancelToken::new());
        assert_eq!(r.outcome, DnsOutcome::Answer, "{r:?}");
        assert_eq!(r.answers.len(), 1);
        // An unscoped link-local server fails locally (EINVAL); the report says so as data.
        let r = query_udp(
            "[fe80::1]:53".parse().unwrap(),
            "v6.test",
            RecordType::A,
            Duration::from_millis(200),
            &CancelToken::new(),
        );
        assert!(matches!(r.outcome, DnsOutcome::IoError(_)), "{r:?}");
    }
}

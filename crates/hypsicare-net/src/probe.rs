//! Reachability probes: unprivileged ICMP echo (`SOCK_DGRAM` + `IPPROTO_ICMP`) with a TCP-connect fallback.
//!
//! ICMP "ping sockets" need no capability when `net.ipv4.ping_group_range` contains one of the user's groups.
//! When they are not permitted (or fail to open) the prober falls back to timing a TCP handshake and says so:
//! every result carries the [`ProbeMethodUsed`]. A TCP *refusal* (RST) still proves the host answered, so it is
//! reported as [`ProbeResult::Refused`] and counted as an answer, with the count surfaced separately.

use crate::netio::{ConnectError, SLICE, connect_tcp};
use crate::stats::ProbeSample;
use crate::util::dur_ms;
use hypsicare_core::{CancelToken, Missing, Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

/// Which probe method the caller wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ProbeMethod {
    /// ICMP when permitted and openable, else TCP connect.
    #[default]
    Auto,
    /// ICMP only (fails if not permitted).
    Icmp,
    /// TCP connect only.
    Tcp,
}

/// The method a prober actually uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProbeMethodUsed {
    /// Unprivileged ICMP echo over a datagram socket.
    IcmpDgram,
    /// TCP handshake timing against this port.
    TcpConnect {
        /// Destination port.
        port: u16,
    },
    /// A caller-supplied backend.
    Custom,
}

impl ProbeMethodUsed {
    /// Short human label (`"ICMP echo"`, `"TCP connect :443"`).
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::IcmpDgram => "ICMP echo".to_string(),
            Self::TcpConnect { port } => format!("TCP connect :{port}"),
            Self::Custom => "custom probe".to_string(),
        }
    }
}

/// Outcome of a single probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeResult {
    /// Positive answer (echo reply, or completed handshake) after this round trip.
    Reply(Duration),
    /// TCP only: RST received. The host is up; the port is closed.
    Refused(Duration),
    /// No answer before the timeout.
    Timeout,
    /// The network or host is unreachable (local routing error or ICMP unreachable).
    Unreachable(String),
    /// Anything else that went wrong locally.
    Error(String),
    /// The caller cancelled.
    Cancelled,
}

impl ProbeResult {
    /// Round trip when the target answered in any way.
    #[must_use]
    pub fn rtt(&self) -> Option<Duration> {
        match self {
            Self::Reply(d) | Self::Refused(d) => Some(*d),
            _ => None,
        }
    }
}

/// A source of probe results for one target.
pub trait Prober: Send {
    /// The method in use.
    fn method(&self) -> ProbeMethodUsed;
    /// Sends one probe and waits at most `timeout` (polling `cancel` at least every 100 ms).
    fn probe(&mut self, timeout: Duration, cancel: &CancelToken) -> ProbeResult;
}

fn checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    for c in data.chunks(2) {
        sum += u32::from(u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)]));
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

/// Builds an ICMP/ICMPv6 echo request. The v4 checksum is filled in; for v6 the kernel computes it.
pub(crate) fn build_echo_request(v6: bool, id: u16, seq: u16, payload_len: usize) -> Vec<u8> {
    let mut p = vec![if v6 { 128 } else { 8 }, 0, 0, 0];
    p.extend_from_slice(&id.to_be_bytes());
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend((0..payload_len).map(|i| (i % 251) as u8));
    if !v6 {
        let c = checksum(&p);
        p[2..4].copy_from_slice(&c.to_be_bytes());
    }
    p
}

/// `true` if `buf` (an ICMP message without IP header) is an echo reply with sequence number `seq`.
pub(crate) fn is_echo_reply(v6: bool, buf: &[u8], seq: u16) -> bool {
    buf.len() >= 8 && buf[0] == if v6 { 129 } else { 0 } && u16::from_be_bytes([buf[6], buf[7]]) == seq
}

/// Whether the kernel lets this user open an ICMP datagram socket, from `ping_group_range` and the process's
/// groups (`/proc/self/status`). `Unavailable` when it cannot be determined (the caller may still try).
#[must_use]
pub fn icmp_permitted(root: &SysRoot) -> Reading<bool> {
    let range = root.read_trimmed("/proc/sys/net/ipv4/ping_group_range");
    let range = match range {
        Reading::Value(r) => r,
        Reading::Unavailable(m) => return Reading::Unavailable(m),
    };
    let mut it = range.split_whitespace().map(str::parse::<u64>);
    let (Some(Ok(lo)), Some(Ok(hi))) = (it.next(), it.next()) else {
        return Reading::missing_with(Unavailable::Error, "ping_group_range is malformed");
    };
    if lo > hi {
        return Reading::Value(false); // "1 0" is the kernel's way of saying disabled
    }
    let status = match root.read_to_string("/proc/self/status") {
        Reading::Value(s) => s,
        Reading::Unavailable(m) => return Reading::Unavailable(m),
    };
    let mut gids: Vec<u64> = Vec::new();
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Gid:") {
            // real, effective, saved, fs
            gids.extend(rest.split_whitespace().take(2).filter_map(|g| g.parse::<u64>().ok()));
        } else if let Some(rest) = line.strip_prefix("Groups:") {
            gids.extend(rest.split_whitespace().filter_map(|g| g.parse::<u64>().ok()));
        }
    }
    if gids.is_empty() {
        return Reading::missing_with(Unavailable::Error, "could not read this process's groups");
    }
    Reading::Value(gids.iter().any(|g| (lo..=hi).contains(g)))
}

/// ICMP echo over an unprivileged datagram socket.
#[derive(Debug)]
pub struct IcmpProber {
    sock: Socket,
    v6: bool,
    seq: u16,
}

impl IcmpProber {
    /// Opens a connected ICMP datagram socket to `addr`.
    ///
    /// # Errors
    /// `PermissionDenied` when `ping_group_range` excludes the user, `Unsupported` when the kernel lacks ping
    /// sockets for this family, `Error` otherwise.
    pub fn new(addr: IpAddr) -> Result<Self, Missing> {
        Self::new_scoped(addr, 0)
    }

    /// Like [`IcmpProber::new`] with an IPv6 scope id (interface index), required for link-local addresses.
    ///
    /// # Errors
    /// As [`IcmpProber::new`]; additionally `Unsupported` for a link-local IPv6 address with `scope_id == 0`.
    pub fn new_scoped(addr: IpAddr, scope_id: u32) -> Result<Self, Missing> {
        if scope_id == 0 && crate::util::is_link_local_v6(addr) {
            return Err(Missing::unsupported(format!(
                "{addr} is an IPv6 link-local address and its interface is unknown, so it cannot be probed"
            )));
        }
        let (domain, proto) =
            if addr.is_ipv4() { (Domain::IPV4, Protocol::ICMPV4) } else { (Domain::IPV6, Protocol::ICMPV6) };
        let sock = Socket::new(domain, Type::DGRAM, Some(proto)).map_err(|e| match e.raw_os_error() {
            Some(13 | 1) => {
                Missing::permission_denied("ICMP datagram sockets are not permitted (net.ipv4.ping_group_range)")
            }
            Some(93 | 94 | 97) => {
                Missing::unsupported("kernel has no unprivileged ICMP sockets for this address family")
            }
            _ => Missing::error(format!("opening ICMP socket: {e}")),
        })?;
        sock.connect(&SockAddr::from(crate::util::socket_addr(addr, 0, scope_id)))
            .map_err(|e| Missing::error(format!("ICMP connect: {e}")))?;
        sock.set_read_timeout(Some(SLICE)).map_err(|e| Missing::error(e.to_string()))?;
        Ok(Self { sock, v6: addr.is_ipv6(), seq: 0 })
    }
}

impl Prober for IcmpProber {
    fn method(&self) -> ProbeMethodUsed {
        ProbeMethodUsed::IcmpDgram
    }

    fn probe(&mut self, timeout: Duration, cancel: &CancelToken) -> ProbeResult {
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;
        // The kernel overwrites the identifier of a ping socket with its own, so match on the sequence number.
        let pkt = build_echo_request(self.v6, 0, seq, 32);
        let start = Instant::now();
        if let Err(e) = (&self.sock).send_all_compat(&pkt) {
            return classify_io(&e);
        }
        let mut buf = [0_u8; 1500];
        loop {
            if cancel.is_cancelled() {
                return ProbeResult::Cancelled;
            }
            if start.elapsed() >= timeout {
                return ProbeResult::Timeout;
            }
            match (&self.sock).read(&mut buf) {
                Ok(n) if is_echo_reply(self.v6, &buf[..n], seq) => return ProbeResult::Reply(start.elapsed()),
                Ok(_) => {} // stale reply to an earlier probe, or another ICMP type
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return classify_io(&e),
            }
        }
    }
}

/// `Write::write_all` on `&Socket` without the trait import clash.
trait SendAll {
    fn send_all_compat(self, data: &[u8]) -> std::io::Result<()>;
}
impl SendAll for &Socket {
    fn send_all_compat(self, data: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        let mut s = self;
        s.write_all(data)
    }
}

fn classify_io(e: &std::io::Error) -> ProbeResult {
    match e.raw_os_error() {
        Some(100 | 101 | 112 | 113 | 111) => ProbeResult::Unreachable(e.to_string()),
        _ => ProbeResult::Error(e.to_string()),
    }
}

/// TCP-handshake timing.
#[derive(Debug)]
pub struct TcpProber {
    target: SocketAddr,
}

impl TcpProber {
    /// Probes `addr:port`.
    #[must_use]
    pub fn new(addr: IpAddr, port: u16) -> Self {
        Self { target: SocketAddr::new(addr, port) }
    }

    /// Probes `addr:port` with an IPv6 scope id (interface index), required for link-local addresses.
    #[must_use]
    pub fn new_scoped(addr: IpAddr, port: u16, scope_id: u32) -> Self {
        Self { target: crate::util::socket_addr(addr, port, scope_id) }
    }
}

impl Prober for TcpProber {
    fn method(&self) -> ProbeMethodUsed {
        ProbeMethodUsed::TcpConnect { port: self.target.port() }
    }

    fn probe(&mut self, timeout: Duration, cancel: &CancelToken) -> ProbeResult {
        let start = Instant::now();
        match connect_tcp(self.target, timeout, cancel) {
            Ok((stream, d)) => {
                drop(stream);
                ProbeResult::Reply(d)
            }
            Err(ConnectError::Refused) => ProbeResult::Refused(start.elapsed()),
            Err(ConnectError::Timeout) => ProbeResult::Timeout,
            Err(ConnectError::Cancelled) => ProbeResult::Cancelled,
            Err(ConnectError::Unreachable(s)) => ProbeResult::Unreachable(s),
            Err(ConnectError::Other(s)) => ProbeResult::Error(s),
        }
    }
}

/// A prober plus the explanation of how it was chosen.
pub struct ProberChoice {
    /// The prober.
    pub prober: Box<dyn Prober>,
    /// Why this method (for the report; mentions fallbacks).
    pub note: String,
}

impl std::fmt::Debug for ProberChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProberChoice").field("method", &self.prober.method()).field("note", &self.note).finish()
    }
}

/// Chooses and opens a prober for `addr`.
///
/// `tcp_port` is the port used for TCP fallback probes. With [`ProbeMethod::Icmp`] a failure to open the socket is
/// returned as an error instead of falling back.
///
/// # Errors
/// Only for `ProbeMethod::Icmp` when ICMP is unavailable.
pub fn make_prober(root: &SysRoot, addr: IpAddr, method: ProbeMethod, tcp_port: u16) -> Result<ProberChoice, Missing> {
    make_prober_scoped(root, addr, 0, method, tcp_port)
}

/// Like [`make_prober`] with an IPv6 scope id (interface index). Link-local IPv6 targets (`fe80::/10`, typical
/// for router and resolver addresses) are unreachable without it: the kernel answers `EINVAL`. A link-local
/// address with `scope_id == 0` is therefore refused up front instead of being probed and reported as down.
///
/// # Errors
/// As [`make_prober`]; additionally `Unsupported` for a link-local IPv6 target with `scope_id == 0`.
pub fn make_prober_scoped(
    root: &SysRoot,
    addr: IpAddr,
    scope_id: u32,
    method: ProbeMethod,
    tcp_port: u16,
) -> Result<ProberChoice, Missing> {
    if scope_id == 0 && crate::util::is_link_local_v6(addr) {
        return Err(Missing::unsupported(format!(
            "{addr} is an IPv6 link-local address and its interface is unknown, so it cannot be probed"
        )));
    }
    let tcp = |note: String| ProberChoice { prober: Box::new(TcpProber::new_scoped(addr, tcp_port, scope_id)), note };
    match method {
        ProbeMethod::Tcp => Ok(tcp("TCP connect requested".to_string())),
        ProbeMethod::Icmp => IcmpProber::new_scoped(addr, scope_id)
            .map(|p| ProberChoice { prober: Box::new(p), note: "ICMP echo requested".to_string() }),
        ProbeMethod::Auto => {
            let permitted = icmp_permitted(root);
            if permitted.value() == Some(&false) {
                return Ok(tcp(
                    "ICMP not permitted for this user (net.ipv4.ping_group_range); using TCP connect timing"
                        .to_string(),
                ));
            }
            match IcmpProber::new_scoped(addr, scope_id) {
                Ok(p) => Ok(ProberChoice { prober: Box::new(p), note: "unprivileged ICMP echo".to_string() }),
                Err(m) => Ok(tcp(format!("ICMP unavailable ({}); using TCP connect timing", m.detail))),
            }
        }
    }
}

/// Pacing and limits of a probe series.
#[derive(Debug, Clone, Copy)]
pub struct SeriesConfig {
    /// Time between probe sends (fixed schedule; a slow probe delays the next).
    pub interval: Duration,
    /// Per-probe timeout.
    pub timeout: Duration,
    /// Total run time.
    pub duration: Duration,
}

/// Everything a probe series produced.
#[derive(Debug, Clone, Default)]
pub struct SeriesOutcome {
    /// One entry per probe sent.
    pub samples: Vec<ProbeSample>,
    /// Probes answered only by a TCP RST.
    pub refused: u64,
    /// Probes that failed with an `Unreachable` error (a local routing error or an ICMP unreachable). They stay in
    /// `samples` as lost probes, but they are not evidence of random packet loss.
    pub unreachable: u64,
    /// Probes that could not be sent at all because of a local error (a firewall refusing the send, no buffer
    /// space, ...). They never left this host, so they are NOT in `samples`: counting them as lost would blame
    /// the network for a local fault.
    pub unsent: u64,
    /// Distinct local error texts (at most five), each followed by how often it happened when more than once.
    pub errors: Vec<String>,
    /// The run was cut short by cancellation.
    pub cancelled: bool,
}

/// Runs probes on a fixed schedule until `cfg.duration` elapses or `cancel` fires. `start` is the shared time
/// origin so several series can be laid on one timeline. `on_probe` is called after every probe.
pub fn run_probe_series(
    prober: &mut dyn Prober,
    cfg: SeriesConfig,
    start: Instant,
    cancel: &CancelToken,
    on_probe: &mut dyn FnMut(&ProbeSample),
) -> SeriesOutcome {
    let mut out = SeriesOutcome::default();
    let mut error_counts: Vec<(String, u64)> = Vec::new();
    let note_error = |counts: &mut Vec<(String, u64)>, e: &String| {
        if let Some(c) = counts.iter_mut().find(|(t, _)| t == e) {
            c.1 += 1;
        } else if counts.len() < 5 {
            counts.push((e.clone(), 1));
        }
    };
    let end = Instant::now() + cfg.duration;
    let mut next = Instant::now();
    loop {
        if cancel.is_cancelled() {
            out.cancelled = true;
            break;
        }
        let now = Instant::now();
        if now >= end {
            break;
        }
        if next > now && cancel.sleep((next - now).min(end - now)) {
            out.cancelled = true;
            break;
        }
        let sent_at = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        next += cfg.interval;
        let r = prober.probe(cfg.timeout, cancel);
        let rtt_ms = match &r {
            ProbeResult::Cancelled => {
                out.cancelled = true;
                break;
            }
            ProbeResult::Reply(d) => Some(dur_ms(*d)),
            ProbeResult::Refused(d) => {
                out.refused += 1;
                Some(dur_ms(*d))
            }
            ProbeResult::Timeout => None,
            ProbeResult::Unreachable(e) => {
                out.unreachable += 1;
                note_error(&mut error_counts, e);
                None
            }
            ProbeResult::Error(e) => {
                // A probe that never left this host says nothing about the network: it is neither sent nor lost.
                out.unsent += 1;
                note_error(&mut error_counts, e);
                continue;
            }
        };
        let s = ProbeSample { at_ms: sent_at, rtt_ms };
        on_probe(&s);
        out.samples.push(s);
    }
    out.errors = error_counts.into_iter().map(|(t, n)| if n > 1 { format!("{t} (x{n})") } else { t }).collect();
    out
}

/// A scripted prober for deterministic tests of loss, outage and jitter pipelines.
#[derive(Debug)]
pub struct ScriptedProber {
    script: Vec<ProbeResult>,
    next: usize,
    repeat_last: bool,
}

impl ScriptedProber {
    /// Plays `script` in order; after the end it repeats the last entry (or answers 1 ms if the script is empty).
    #[must_use]
    pub fn new(script: Vec<ProbeResult>) -> Self {
        Self { script, next: 0, repeat_last: true }
    }
}

impl Prober for ScriptedProber {
    fn method(&self) -> ProbeMethodUsed {
        ProbeMethodUsed::Custom
    }

    fn probe(&mut self, _timeout: Duration, _cancel: &CancelToken) -> ProbeResult {
        let r = self
            .script
            .get(self.next)
            .or_else(|| if self.repeat_last { self.script.last() } else { None })
            .cloned()
            .unwrap_or(ProbeResult::Reply(Duration::from_millis(1)));
        self.next += 1;
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{TcpServer, echo_handler};
    use std::net::Ipv4Addr;
    use std::sync::atomic::Ordering;

    fn cfg(ms: u64, total_ms: u64) -> SeriesConfig {
        SeriesConfig {
            interval: Duration::from_millis(ms),
            timeout: Duration::from_millis(200),
            duration: Duration::from_millis(total_ms),
        }
    }

    #[test]
    fn echo_packet_layout_and_checksum() {
        let p = build_echo_request(false, 0x1234, 7, 32);
        assert_eq!(p.len(), 40);
        assert_eq!((p[0], p[1]), (8, 0));
        // A packet including its own checksum sums to zero.
        assert_eq!(checksum(&p), 0);
        assert_eq!(build_echo_request(true, 1, 1, 8)[0], 128);
        let mut reply = p.clone();
        reply[0] = 0;
        assert!(is_echo_reply(false, &reply, 7));
        assert!(!is_echo_reply(false, &reply, 8));
        assert!(!is_echo_reply(false, &p, 7));
        assert!(!is_echo_reply(false, &[0, 0, 0], 7));
    }

    fn proc_root(range: &str, status: &str) -> (tempfile::TempDir, SysRoot) {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("proc/sys/net/ipv4")).unwrap();
        std::fs::create_dir_all(d.path().join("proc/self")).unwrap();
        std::fs::write(d.path().join("proc/sys/net/ipv4/ping_group_range"), range).unwrap();
        std::fs::write(d.path().join("proc/self/status"), status).unwrap();
        let r = SysRoot::new(d.path());
        (d, r)
    }

    #[test]
    fn ping_group_range_logic() {
        let status = "Name:\tx\nGid:\t1000\t1000\t1000\t1000\nGroups:\t10 1000 998\n";
        assert_eq!(icmp_permitted(&proc_root("0\t2147483647\n", status).1).value(), Some(&true));
        assert_eq!(icmp_permitted(&proc_root("1 0\n", status).1).value(), Some(&false));
        assert_eq!(icmp_permitted(&proc_root("2000 3000\n", status).1).value(), Some(&false));
        assert_eq!(icmp_permitted(&proc_root("998 998\n", status).1).value(), Some(&true));
        assert!(icmp_permitted(&proc_root("junk\n", status).1).is_unavailable());
        assert!(icmp_permitted(&proc_root("0 10\n", "Name:\tx\n").1).is_unavailable());
        let d = tempfile::tempdir().unwrap();
        assert!(icmp_permitted(&SysRoot::new(d.path())).is_unavailable());
    }

    #[test]
    fn auto_falls_back_to_tcp_when_not_permitted() {
        let (_d, root) = proc_root("1 0\n", "Gid:\t1000\t1000\t1000\t1000\n");
        let c = make_prober(&root, IpAddr::V4(Ipv4Addr::LOCALHOST), ProbeMethod::Auto, 9).unwrap();
        assert_eq!(c.prober.method(), ProbeMethodUsed::TcpConnect { port: 9 });
        assert!(c.note.contains("ping_group_range"), "{}", c.note);
    }

    #[test]
    fn tcp_prober_measures_connects_and_reports_refusal() {
        let srv = TcpServer::start(echo_handler);
        let mut p = TcpProber::new(srv.addr().ip(), srv.addr().port());
        let cancel = CancelToken::new();
        let r = p.probe(Duration::from_secs(1), &cancel);
        assert!(matches!(r, ProbeResult::Reply(_)), "{r:?}");
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let mut p = TcpProber::new(IpAddr::V4(Ipv4Addr::LOCALHOST), closed);
        assert!(matches!(p.probe(Duration::from_secs(1), &cancel), ProbeResult::Refused(_)));
    }

    #[test]
    fn series_with_scripted_loss_and_outage() {
        let ms = |v: u64| ProbeResult::Reply(Duration::from_millis(v));
        let script = vec![
            ms(10),
            ms(12),
            ProbeResult::Timeout,
            ProbeResult::Timeout,
            ProbeResult::Timeout,
            ms(11),
            ProbeResult::Refused(Duration::from_millis(2)),
            ProbeResult::Unreachable("no route".into()),
        ];
        let mut p = ScriptedProber::new(script);
        let mut seen = 0;
        let o = run_probe_series(
            &mut p,
            SeriesConfig { duration: Duration::from_millis(400), ..cfg(5, 400) },
            Instant::now(),
            &CancelToken::new(),
            &mut |_| seen += 1,
        );
        assert!(o.samples.len() >= 8 && seen == o.samples.len(), "{}", o.samples.len());
        assert_eq!(o.refused, 1);
        assert!(o.unreachable >= 1);
        assert_eq!(o.errors.len(), 1);
        assert!(o.errors[0].starts_with("no route"), "{:?}", o.errors);
        assert_eq!(o.samples[0].rtt_ms, Some(10.0));
        assert_eq!(o.samples[2].rtt_ms, None);
        assert!(o.samples.windows(2).all(|w| w[0].at_ms <= w[1].at_ms));
        let outages = crate::stats::find_outages(&o.samples[..6], 3);
        assert_eq!(outages.len(), 1);
    }

    #[test]
    fn probes_that_never_left_the_host_are_neither_sent_nor_lost() {
        let ms = |v: u64| ProbeResult::Reply(Duration::from_millis(v));
        let script = vec![ms(10), ProbeResult::Error("sendto: Operation not permitted".into()), ms(11)];
        let mut p = ScriptedProber::new(script);
        let o = run_probe_series(
            &mut p,
            SeriesConfig { duration: Duration::from_millis(150), ..cfg(5, 150) },
            Instant::now(),
            &CancelToken::new(),
            &mut |_| {},
        );
        // The script's last entry (a reply) repeats, so the single local failure is the only one.
        assert_eq!(o.unsent, 1, "{o:?}");
        assert_eq!(o.errors, vec!["sendto: Operation not permitted".to_string()]);
        assert!(
            o.samples.iter().all(|s| s.rtt_ms.is_some()),
            "a local failure must not become a lost probe: {:?}",
            o.samples
        );
        let s = crate::stats::summarize(&o.samples);
        assert_eq!(s.loss_pct.value().copied(), Some(0.0));
        // A series where every send fails has no samples at all (not 100 % loss).
        let mut p = ScriptedProber::new(vec![ProbeResult::Error("ENOBUFS".into())]);
        let o = run_probe_series(
            &mut p,
            SeriesConfig { duration: Duration::from_millis(100), ..cfg(5, 100) },
            Instant::now(),
            &CancelToken::new(),
            &mut |_| {},
        );
        assert!(o.samples.is_empty() && o.unsent >= 3 && o.errors[0].starts_with("ENOBUFS (x"), "{o:?}");
    }

    #[test]
    fn series_stops_promptly_on_cancel() {
        let mut p = ScriptedProber::new(vec![ProbeResult::Reply(Duration::from_millis(1))]);
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            c2.cancel();
        });
        let t = Instant::now();
        let o = run_probe_series(
            &mut p,
            SeriesConfig {
                interval: Duration::from_secs(5),
                timeout: Duration::from_secs(1),
                duration: Duration::from_secs(60),
            },
            Instant::now(),
            &cancel,
            &mut |_| {},
        );
        h.join().unwrap();
        assert!(o.cancelled);
        assert!(t.elapsed() < Duration::from_millis(500));
        assert_eq!(o.samples.len(), 1);
    }

    #[test]
    fn link_local_ipv6_without_a_scope_is_refused_not_probed() {
        let root = SysRoot::real();
        let ll: IpAddr = "fe80::1".parse().unwrap();
        for m in [ProbeMethod::Auto, ProbeMethod::Tcp, ProbeMethod::Icmp] {
            let e = make_prober_scoped(&root, ll, 0, m, 80).unwrap_err();
            assert_eq!(e.kind, Unavailable::Unsupported, "{m:?}: {e:?}");
            assert!(e.detail.contains("link-local"));
        }
        assert_eq!(IcmpProber::new(ll).unwrap_err().kind, Unavailable::Unsupported);
        // With a scope the prober exists; the interface index is one no machine has, so nothing is ever sent.
        let c = make_prober_scoped(&root, ll, 4_000_000, ProbeMethod::Tcp, 80).unwrap();
        assert_eq!(c.prober.method(), ProbeMethodUsed::TcpConnect { port: 80 });
        // A global IPv6 address needs no scope.
        assert!(make_prober_scoped(&root, "2001:db8::1".parse().unwrap(), 0, ProbeMethod::Tcp, 80).is_ok());
    }

    #[test]
    fn scoped_link_local_tcp_probe_reaches_the_kernel_with_its_scope() {
        // Without the scope id the kernel says EINVAL; with a (nonexistent) scope it gets as far as the
        // interface lookup (ENODEV) or the routing decision. No packet is sent either way.
        let mut p = TcpProber::new_scoped("fe80::1".parse().unwrap(), 80, 4_000_000);
        let r = p.probe(Duration::from_millis(300), &CancelToken::new());
        match r {
            ProbeResult::Error(e) | ProbeResult::Unreachable(e) => {
                assert!(!e.contains("Invalid argument"), "scope id was dropped: {e}");
            }
            other => panic!("unexpected {other:?}"),
        }
        let mut p = TcpProber::new("fe80::1".parse().unwrap(), 80);
        match p.probe(Duration::from_millis(300), &CancelToken::new()) {
            ProbeResult::Error(e) | ProbeResult::Unreachable(e) => {
                assert!(e.contains("Invalid argument") || e.contains("os error"), "{e}");
            }
            other => panic!("unscoped link-local must fail locally, got {other:?}"),
        }
    }

    #[test]
    fn ipv6_loopback_is_probed_over_real_sockets() {
        let Ok(l) = std::net::TcpListener::bind("[::1]:0") else { return }; // host without ::1
        let port = l.local_addr().unwrap().port();
        let mut p = TcpProber::new("::1".parse().unwrap(), port);
        assert!(matches!(p.probe(Duration::from_secs(1), &CancelToken::new()), ProbeResult::Reply(_)));
        drop(l);
        assert!(matches!(p.probe(Duration::from_secs(1), &CancelToken::new()), ProbeResult::Refused(_)));
        if let Ok(mut i) = IcmpProber::new("::1".parse().unwrap()) {
            assert!(matches!(i.probe(Duration::from_secs(1), &CancelToken::new()), ProbeResult::Reply(_)));
        }
    }

    /// Outage and recovery over a real TCP path: while the listener swallows SYNs the probes time out, and the
    /// outage detector reports one interval that ends when the listener answers again.
    #[test]
    fn real_connect_timeouts_form_one_outage_interval() {
        let l = crate::testkit::StallableListener::start();
        let mut p = TcpProber::new(l.addr().ip(), l.addr().port());
        let stalled = l.stalled.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            stalled.store(true, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(900));
            stalled.store(false, Ordering::Relaxed);
        });
        let o = run_probe_series(
            &mut p,
            SeriesConfig {
                interval: Duration::from_millis(60),
                timeout: Duration::from_millis(150),
                duration: Duration::from_millis(2400),
            },
            Instant::now(),
            &CancelToken::new(),
            &mut |_| {},
        );
        h.join().unwrap();
        let outages = crate::stats::find_outages(&o.samples, 3);
        assert_eq!(outages.len(), 1, "{outages:?}");
        let out = &outages[0];
        assert!(!out.ongoing, "{out:?}");
        assert!((400..=900).contains(&out.start_ms), "{out:?}");
        assert!((500..=1500).contains(&out.duration_ms), "{out:?}");
        let s = crate::stats::summarize(&o.samples);
        assert!(s.loss_pct.value().is_some_and(|l| *l > 5.0 && *l < 70.0), "{:?}", s.loss_pct);
        assert!(
            o.samples.last().unwrap().rtt_ms.is_some(),
            "recovered by the end: {:?}",
            &o.samples[o.samples.len().saturating_sub(40)..]
        );
    }

    /// ICMP to loopback: works where `ping_group_range` allows it; where it does not the test only checks that the
    /// refusal is reported as data. Nothing leaves the machine.
    #[test]
    fn icmp_loopback_if_permitted() {
        let root = SysRoot::real();
        match IcmpProber::new(IpAddr::V4(Ipv4Addr::LOCALHOST)) {
            Ok(mut p) => {
                let r = p.probe(Duration::from_secs(1), &CancelToken::new());
                assert!(matches!(r, ProbeResult::Reply(_)), "{r:?}");
            }
            Err(m) => {
                assert!(
                    matches!(m.kind, Unavailable::PermissionDenied | Unavailable::Unsupported | Unavailable::Error),
                    "{m:?}"
                );
                assert_ne!(icmp_permitted(&root).value(), Some(&true), "permitted yet socket failed: {m:?}");
            }
        }
    }
}

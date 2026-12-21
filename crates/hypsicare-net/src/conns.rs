//! Local connections: TCP/UDP sockets from `/proc/net/{tcp,tcp6,udp,udp6}` with their owning process, plus the
//! honest answer on per-process bandwidth.
//!
//! Only metadata is read (addresses, ports, state, queue sizes). Packet contents are never captured.

use crate::util::{ipv4_from_proc_hex, ipv6_from_proc_words};
use hypsicare_core::{Missing, Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

/// Transport protocol of a socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Proto {
    /// TCP over IPv4.
    Tcp4,
    /// TCP over IPv6.
    Tcp6,
    /// UDP over IPv4.
    Udp4,
    /// UDP over IPv6.
    Udp6,
}

/// Socket state (TCP states; UDP uses `Established` for connected and `Close` for unconnected).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SockState {
    /// Established.
    Established,
    /// SYN sent.
    SynSent,
    /// SYN received.
    SynRecv,
    /// FIN wait 1.
    FinWait1,
    /// FIN wait 2.
    FinWait2,
    /// TIME_WAIT.
    TimeWait,
    /// Closed / unconnected UDP.
    Close,
    /// CLOSE_WAIT.
    CloseWait,
    /// LAST_ACK.
    LastAck,
    /// Listening.
    Listen,
    /// Closing.
    Closing,
    /// Any other value.
    Other(u8),
}

impl SockState {
    fn from_hex(h: u8) -> Self {
        match h {
            1 => Self::Established,
            2 => Self::SynSent,
            3 => Self::SynRecv,
            4 => Self::FinWait1,
            5 => Self::FinWait2,
            6 => Self::TimeWait,
            7 => Self::Close,
            8 => Self::CloseWait,
            9 => Self::LastAck,
            10 => Self::Listen,
            11 => Self::Closing,
            n => Self::Other(n),
        }
    }
}

/// The process a socket belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessRef {
    /// Process id.
    pub pid: u32,
    /// `/proc/<pid>/comm` (untrusted text).
    pub comm: String,
}

/// One socket table row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Connection {
    /// Protocol.
    pub proto: Proto,
    /// Local address.
    pub local: SocketAddr,
    /// Remote address (unspecified for listeners and unconnected UDP).
    pub remote: SocketAddr,
    /// State.
    pub state: SockState,
    /// Transmit queue bytes.
    pub tx_queue: u64,
    /// Receive queue bytes.
    pub rx_queue: u64,
    /// Owning uid.
    pub uid: u32,
    /// Socket inode (key to `/proc/<pid>/fd`).
    pub inode: u64,
    /// Owning process: only resolvable for processes whose `/proc/<pid>/fd` the current user may read.
    pub owner: Reading<ProcessRef>,
}

fn parse_addr(proto: Proto, s: &str) -> Option<SocketAddr> {
    let (a, p) = s.split_once(':')?;
    let port = u16::from_str_radix(p, 16).ok()?;
    let ip = match proto {
        Proto::Tcp4 | Proto::Udp4 => IpAddr::V4(ipv4_from_proc_hex(a)?),
        Proto::Tcp6 | Proto::Udp6 => IpAddr::V6(ipv6_from_proc_words(a)?),
    };
    Some(SocketAddr::new(ip, port))
}

/// Parses one of the four `/proc/net` socket tables. Owners are left unresolved (`NotSampled`).
#[must_use]
pub fn parse_proc_net_sockets(proto: Proto, text: &str) -> Vec<Connection> {
    let mut out = Vec::new();
    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 10 {
            continue;
        }
        let (Some(local), Some(remote)) = (parse_addr(proto, f[1]), parse_addr(proto, f[2])) else { continue };
        let Ok(st) = u8::from_str_radix(f[3], 16) else { continue };
        let Some((tx, rx)) = f[4].split_once(':') else { continue };
        let (Ok(tx), Ok(rx)) = (u64::from_str_radix(tx, 16), u64::from_str_radix(rx, 16)) else { continue };
        let (Ok(uid), Ok(inode)) = (f[7].parse::<u32>(), f[9].parse::<u64>()) else { continue };
        out.push(Connection {
            proto,
            local,
            remote,
            state: SockState::from_hex(st),
            tx_queue: tx,
            rx_queue: rx,
            uid,
            inode,
            owner: Reading::not_sampled(),
        });
    }
    out
}

/// Result of scanning `/proc/<pid>/fd`.
#[derive(Debug, Default)]
struct OwnerMap {
    by_inode: HashMap<u64, ProcessRef>,
    unreadable_pids: usize,
}

fn scan_owners(root: &SysRoot) -> Reading<OwnerMap> {
    let pids = match root.list_dir("/proc") {
        Reading::Value(v) => v,
        Reading::Unavailable(m) => return Reading::Unavailable(m),
    };
    let mut map = OwnerMap::default();
    for name in pids {
        let Ok(pid) = name.parse::<u32>() else { continue };
        let fd_dir = format!("/proc/{pid}/fd");
        let fds = match root.list_dir(&fd_dir) {
            Reading::Value(v) => v,
            Reading::Unavailable(m) => {
                if m.kind == Unavailable::PermissionDenied {
                    map.unreadable_pids += 1;
                }
                continue;
            }
        };
        let mut comm: Option<String> = None;
        for fd in fds {
            let Some(target) = root.read_link(format!("{fd_dir}/{fd}")).into_value() else { continue };
            let t = target.to_string_lossy();
            let Some(inode) =
                t.strip_prefix("socket:[").and_then(|r| r.strip_suffix(']')).and_then(|n| n.parse::<u64>().ok())
            else {
                continue;
            };
            let c = comm
                .get_or_insert_with(|| {
                    root.read_trimmed(format!("/proc/{pid}/comm")).into_value().unwrap_or_else(|| "?".to_string())
                })
                .clone();
            map.by_inode.entry(inode).or_insert(ProcessRef { pid, comm: c });
        }
    }
    Reading::Value(map)
}

/// Reads all local sockets and resolves owners where the user may look.
///
/// Owner semantics per socket: `Value` when found; `PermissionDenied` when some `/proc/<pid>/fd` directories were
/// unreadable (another user's processes), so the owner may be one of them; `NotPresent` for inode 0 (TIME_WAIT
/// and similar have no owner) or when every process was readable and none holds the inode (kernel-internal).
///
/// A socket owned by **another uid** is always `PermissionDenied` when no readable process holds it: with `/proc`
/// mounted `hidepid=2` other users' PIDs are not even listed, so the absence of an owner proves nothing.
#[must_use]
pub fn read_connections(root: &SysRoot) -> Reading<Vec<Connection>> {
    read_connections_as(root, rustix::process::getuid().as_raw())
}

/// [`read_connections`] for an explicit current uid (tests and callers acting on behalf of a user). uid 0 can
/// inspect every process, so for it an unowned socket really is kernel-internal.
#[must_use]
pub fn read_connections_as(root: &SysRoot, our_uid: u32) -> Reading<Vec<Connection>> {
    let tables = [
        (Proto::Tcp4, "/proc/net/tcp"),
        (Proto::Tcp6, "/proc/net/tcp6"),
        (Proto::Udp4, "/proc/net/udp"),
        (Proto::Udp6, "/proc/net/udp6"),
    ];
    let mut conns = Vec::new();
    let mut first_err: Option<Missing> = None;
    let mut any = false;
    for (proto, path) in tables {
        match root.read_to_string(path) {
            Reading::Value(t) => {
                any = true;
                conns.extend(parse_proc_net_sockets(proto, &t));
            }
            Reading::Unavailable(m) => {
                // tcp6/udp6 are legitimately absent when IPv6 is disabled.
                if first_err.is_none() {
                    first_err = Some(m);
                }
            }
        }
    }
    if !any {
        return Reading::Unavailable(first_err.unwrap_or_else(|| Missing::error("no socket tables readable")));
    }
    let owners = scan_owners(root);
    for c in &mut conns {
        c.owner = match &owners {
            Reading::Value(m) => match m.by_inode.get(&c.inode) {
                Some(p) => Reading::Value(p.clone()),
                None if c.inode == 0 => {
                    Reading::missing_with(Unavailable::NotPresent, "no owning socket (e.g. TIME_WAIT)")
                }
                None if our_uid != 0 && c.uid != our_uid => Reading::missing_with(
                    Unavailable::PermissionDenied,
                    format!(
                        "socket belongs to uid {}; other users' processes cannot be inspected (or are hidden by hidepid)",
                        c.uid
                    ),
                ),
                None if m.unreadable_pids > 0 => Reading::missing_with(
                    Unavailable::PermissionDenied,
                    format!(
                        "owner is not among the processes this user may inspect ({} others unreadable)",
                        m.unreadable_pids
                    ),
                ),
                None => Reading::missing_with(Unavailable::NotPresent, "no process holds this socket"),
            },
            Reading::Unavailable(m) => Reading::Unavailable(m.clone()),
        };
    }
    Reading::Value(conns)
}

/// Per-process bandwidth.
///
/// Honest answer for an unprivileged build: **`Unsupported`**. The kernel keeps per-interface and per-socket
/// counters, but attributing bytes to *processes* needs either eBPF/cgroup-skb accounting or `nethogs`-style
/// packet capture (both privileged and the latter reads packet data, which this suite never does), or the netlink
/// `sock_diag` `tcp_info` byte counters (a possible unprivileged partial answer for a user's own TCP sockets, not
/// implemented here). `/proc/<pid>/io` counts all I/O including files and is **not** a network measure, so it is
/// deliberately not used as an approximation.
#[must_use]
pub fn process_bandwidth() -> Reading<Vec<ProcessBandwidth>> {
    Reading::missing_with(
        Unavailable::Unsupported,
        "per-process network bandwidth needs eBPF/cgroup accounting or packet capture (privileged); \
         /proc/<pid>/io mixes file I/O and is not used; per-interface rates are available instead",
    )
}

/// One process's network throughput (only constructible by a privileged backend; see [`process_bandwidth`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProcessBandwidth {
    /// The process.
    pub process: ProcessRef,
    /// Received bytes per second.
    pub rx_bps: f64,
    /// Transmitted bytes per second.
    pub tx_bps: f64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const TCP: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   0: 0100007F:0035 00000000:0000 0A 00000000:00000000 00:00000000 00000000   193        0 11111 1 0000000000000000 100 0 0 10 0\n\
   1: 0500A8C0:C350 22C3A5D8:01BB 01 00000010:00000020 02:000A72F0 00000000  1000        0 22222 2 0000000000000000 20 4 30 10 -1\n\
   2: 0500A8C0:C351 22C3A5D8:01BB 06 00000000:00000000 03:00000000 00000000     0        0 0 3 0000000000000000\n\
   garbage\n\
   3: ZZZZZZZZ:0035 00000000:0000 0A 00000000:00000000 00:00000000 00000000   193        0 1 1\n";

    fn write(root: &Path, rel: &str, content: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    #[test]
    fn parses_tcp_table_and_skips_garbage() {
        if cfg!(target_endian = "big") {
            return;
        }
        let c = parse_proc_net_sockets(Proto::Tcp4, TCP);
        assert_eq!(c.len(), 3);
        assert_eq!(c[0].local, "127.0.0.1:53".parse().unwrap());
        assert_eq!(c[0].state, SockState::Listen);
        assert_eq!(c[1].remote, "216.165.195.34:443".parse().unwrap());
        assert_eq!(c[1].tx_queue, 0x10);
        assert_eq!(c[1].uid, 1000);
        assert_eq!(c[2].state, SockState::TimeWait);
    }

    #[test]
    fn tcp6_address_words() {
        if cfg!(target_endian = "big") {
            return;
        }
        let t = "sl local rem st q tr retr uid timeout inode\n 0: 00000000000000000000000001000000:0016 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000 0 0 5 1 0\n";
        let c = parse_proc_net_sockets(Proto::Tcp6, t);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].local, "[::1]:22".parse().unwrap());
    }

    #[test]
    fn owner_resolution_distinguishes_found_denied_and_none() {
        if cfg!(target_endian = "big") {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(r, "proc/net/tcp", TCP);
        // pid 100 is ours and holds inode 22222.
        std::fs::create_dir_all(r.join("proc/100/fd")).unwrap();
        std::os::unix::fs::symlink("socket:[22222]", r.join("proc/100/fd/3")).unwrap();
        std::os::unix::fs::symlink("/dev/null", r.join("proc/100/fd/4")).unwrap();
        write(r, "proc/100/comm", "firefox\n");
        let root = SysRoot::new(r);
        let all = read_connections_as(&root, 193).into_value().unwrap();
        let owner = |i: u64| all.iter().find(|c| c.inode == i).unwrap().owner.clone();
        assert_eq!(owner(22222).into_value().unwrap(), ProcessRef { pid: 100, comm: "firefox".into() });
        // Everything readable and nobody holds 11111: NotPresent (kernel socket), not a guess.
        assert_eq!(owner(11111).missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
        assert_eq!(owner(0).missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
        // A pid directory we cannot read turns "unknown owner" into PermissionDenied.
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(r.join("proc/200/fd")).unwrap();
        std::fs::set_permissions(r.join("proc/200/fd"), std::fs::Permissions::from_mode(0o000)).unwrap();
        let readable_anyway = std::fs::read_dir(r.join("proc/200/fd")).is_ok(); // running as root
        let all = read_connections_as(&root, 193).into_value().unwrap();
        let o = all.iter().find(|c| c.inode == 11111).unwrap().owner.clone();
        if !readable_anyway {
            assert_eq!(o.missing_reason().map(|m| m.kind), Some(Unavailable::PermissionDenied));
        }
        std::fs::set_permissions(r.join("proc/200/fd"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// With `hidepid` other users' PIDs are not listed at all, so no `/proc/<pid>/fd` is ever unreadable. A socket
    /// of another uid must still be `PermissionDenied`, not the confident "no process holds this socket".
    #[test]
    fn other_users_sockets_are_permission_denied_even_when_pids_are_hidden() {
        if cfg!(target_endian = "big") {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "proc/net/tcp", TCP);
        let root = SysRoot::new(d.path());
        let as_user = read_connections_as(&root, 1000).into_value().unwrap();
        let theirs = as_user.iter().find(|c| c.inode == 11111).unwrap(); // uid 193
        let m = theirs.owner.missing_reason().unwrap();
        assert_eq!(m.kind, Unavailable::PermissionDenied, "{m:?}");
        assert!(m.detail.contains("193"));
        // Our own unowned socket (none here) and TIME_WAIT stay NotPresent; root sees everything.
        let tw = as_user.iter().find(|c| c.inode == 0).unwrap();
        assert_eq!(tw.owner.missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
        let as_root = read_connections_as(&root, 0).into_value().unwrap();
        let theirs = as_root.iter().find(|c| c.inode == 11111).unwrap();
        assert_eq!(theirs.owner.missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
    }

    #[test]
    fn no_tables_is_unavailable() {
        let d = tempfile::tempdir().unwrap();
        assert!(read_connections(&SysRoot::new(d.path())).is_unavailable());
    }

    #[test]
    fn process_bandwidth_is_honestly_unsupported() {
        let b = process_bandwidth();
        let m = b.missing_reason().unwrap();
        assert_eq!(m.kind, Unavailable::Unsupported);
        assert!(m.detail.contains("eBPF"));
    }
}

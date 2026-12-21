//! Cancellable socket primitives.
//!
//! The standard library offers no way to interrupt a blocking `connect`/`read`, so everything here works in
//! slices of at most [`SLICE`]: non-blocking connect polled with `poll(2)`, and reads/writes with a short socket
//! timeout inside a loop that re-checks the [`CancelToken`] and an overall deadline. Cancellation latency is
//! therefore bounded by one slice (rule 6: at most 100 ms).

use hypsicare_core::CancelToken;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

/// Longest uninterrupted wait on a socket.
pub(crate) const SLICE: Duration = Duration::from_millis(50);

/// Why a TCP connect did not produce a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConnectError {
    /// RST received: the host is up and nothing listens on that port.
    Refused,
    /// No answer before the deadline.
    Timeout,
    /// Network/host unreachable or similar routing failure.
    Unreachable(String),
    /// The caller cancelled.
    Cancelled,
    /// Another socket error.
    Other(String),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused => f.write_str("connection refused"),
            Self::Timeout => f.write_str("connect timed out"),
            Self::Unreachable(s) => write!(f, "unreachable: {s}"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::Other(s) => write!(f, "connect error: {s}"),
        }
    }
}

fn classify(e: &io::Error) -> ConnectError {
    match e.kind() {
        io::ErrorKind::ConnectionRefused => ConnectError::Refused,
        io::ErrorKind::TimedOut => ConnectError::Timeout,
        _ => match e.raw_os_error() {
            // ENETUNREACH 101, EHOSTUNREACH 113, ENETDOWN 100, EHOSTDOWN 112, EADDRNOTAVAIL 99, EAFNOSUPPORT 97
            Some(97 | 99 | 100 | 101 | 112 | 113) => ConnectError::Unreachable(e.to_string()),
            _ => ConnectError::Other(e.to_string()),
        },
    }
}

/// Connects with a deadline, polling cancellation every [`SLICE`]. Returns the stream (blocking mode, Nagle off)
/// and the connect duration.
pub(crate) fn connect_tcp(
    addr: SocketAddr,
    timeout: Duration,
    cancel: &CancelToken,
) -> Result<(TcpStream, Duration), ConnectError> {
    let start = Instant::now();
    let sock = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP)).map_err(|e| classify(&e))?;
    sock.set_nonblocking(true).map_err(|e| classify(&e))?;
    match sock.connect(&SockAddr::from(addr)) {
        Ok(()) => {}
        Err(e)
            if e.raw_os_error() == Some(rustix::io::Errno::INPROGRESS.raw_os_error())
                || e.kind() == io::ErrorKind::WouldBlock =>
        {
            let deadline = start + timeout;
            loop {
                if cancel.is_cancelled() {
                    return Err(ConnectError::Cancelled);
                }
                let now = Instant::now();
                if now >= deadline {
                    return Err(ConnectError::Timeout);
                }
                let wait = (deadline - now).min(SLICE);
                let ts = Timespec { tv_sec: 0, tv_nsec: i64::from(wait.subsec_nanos()) };
                let mut fds = [PollFd::new(&sock, PollFlags::OUT)];
                match poll(&mut fds, Some(&ts)) {
                    Ok(0) => continue,
                    Ok(_) => break,
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(e) => return Err(ConnectError::Other(io::Error::from(e).to_string())),
                }
            }
            match sock.take_error() {
                Ok(None) => {}
                Ok(Some(e)) | Err(e) => return Err(classify(&e)),
            }
        }
        Err(e) => return Err(classify(&e)),
    }
    let elapsed = start.elapsed();
    sock.set_nonblocking(false).map_err(|e| classify(&e))?;
    let stream: TcpStream = sock.into();
    let _ = stream.set_nodelay(true);
    Ok((stream, elapsed))
}

/// A stream whose reads and writes honour a [`CancelToken`] and an adjustable deadline.
#[derive(Debug)]
pub(crate) struct CancellableStream {
    inner: TcpStream,
    cancel: CancelToken,
    deadline: Instant,
}

impl CancellableStream {
    /// Wraps `inner`; operations fail with `TimedOut` once `deadline` passes.
    pub(crate) fn new(inner: TcpStream, cancel: CancelToken, deadline: Instant) -> Self {
        let _ = inner.set_read_timeout(Some(SLICE));
        let _ = inner.set_write_timeout(Some(SLICE));
        Self { inner, cancel, deadline }
    }

    /// Moves the deadline (each stage gets its own budget).
    pub(crate) fn set_deadline(&mut self, deadline: Instant) {
        self.deadline = deadline;
    }

    fn gate(&self) -> io::Result<()> {
        if self.cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        if Instant::now() >= self.deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "deadline exceeded"));
        }
        Ok(())
    }
}

fn is_retry(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted)
}

impl Read for CancellableStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            self.gate()?;
            match self.inner.read(buf) {
                Err(e) if is_retry(&e) => {}
                other => return other,
            }
        }
    }
}

impl Write for CancellableStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            self.gate()?;
            match self.inner.write(buf) {
                Err(e) if is_retry(&e) => {}
                other => return other,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{TcpServer, echo_handler};
    use std::net::TcpListener;

    #[test]
    fn connects_and_reports_time() {
        let srv = TcpServer::start(echo_handler);
        let (mut s, d) = connect_tcp(srv.addr(), Duration::from_secs(1), &CancelToken::new()).unwrap();
        assert!(d < Duration::from_millis(500));
        s.write_all(b"x").unwrap();
    }

    #[test]
    fn refused_is_distinct_from_timeout() {
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let r = connect_tcp(SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_secs(1), &CancelToken::new());
        assert_eq!(r.err(), Some(ConnectError::Refused));
    }

    #[test]
    fn pre_cancelled_connect_returns_cancelled() {
        let c = CancelToken::new();
        c.cancel();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        // May complete instantly on loopback before the first poll; both are acceptable but a cancelled
        // token must never be reported as a timeout or success-after-cancel for a pending connect.
        let r = connect_tcp(l.local_addr().unwrap(), Duration::from_secs(1), &c);
        assert!(matches!(r, Ok(_) | Err(ConnectError::Cancelled)));
    }

    #[test]
    fn read_is_cancellable_within_a_slice() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let cancel = CancelToken::new();
        let (stream, _) = connect_tcp(addr, Duration::from_secs(1), &cancel).unwrap();
        let (_peer, _) = l.accept().unwrap(); // peer never writes
        let mut cs = CancellableStream::new(stream, cancel.clone(), Instant::now() + Duration::from_secs(30));
        let c2 = cancel.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            c2.cancel();
        });
        let t = Instant::now();
        let e = cs.read(&mut [0_u8; 8]).unwrap_err();
        h.join().unwrap();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        assert!(t.elapsed() < Duration::from_millis(400), "{:?}", t.elapsed());
    }

    #[test]
    fn read_deadline_times_out() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let cancel = CancelToken::new();
        let (stream, _) = connect_tcp(l.local_addr().unwrap(), Duration::from_secs(1), &cancel).unwrap();
        let (_peer, _) = l.accept().unwrap();
        let mut cs = CancellableStream::new(stream, cancel, Instant::now() + Duration::from_millis(150));
        let e = cs.read(&mut [0_u8; 8]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
    }
}

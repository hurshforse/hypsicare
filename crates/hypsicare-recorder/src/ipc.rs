//! The control socket server (`docs/ARCHITECTURE.md` section 5).
//!
//! * A Unix stream socket with mode 0600 inside the 0700 runtime directory.
//! * Every connection's peer uid (`SO_PEERCRED`) must equal the daemon's effective uid.
//! * Frames are `u32` little-endian length plus JSON, at most [`MAX_FRAME`](crate::proto::MAX_FRAME).
//! * Malformed input (invalid JSON, wrong shape, oversized or truncated frame, a sender too slow to finish a
//!   frame) closes *that connection* and nothing else.
//! * The number of open connections is bounded; the surplus is told "busy" and closed.
//! * Each connection has its own thread; a panic in a request handler is caught and answered as an
//!   internal error.

use crate::error::{ControlError, ErrorCode, RecorderError};
use crate::proto::{FrameError, ReadLimits, Request, Response, read_message, write_message};
use hypsicare_core::CancelToken;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

/// Longest usable socket path (`sun_path` is 108 bytes including the terminating NUL).
pub const MAX_SOCKET_PATH: usize = 107;

/// Limits of the control server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpcLimits {
    /// Most connections served at the same time.
    pub max_connections: usize,
    /// Frame size and timeouts for reading requests.
    pub read: ReadLimits,
    /// Longest a response may take to be written.
    pub write_timeout: Duration,
}

impl Default for IpcLimits {
    fn default() -> Self {
        Self { max_connections: 16, read: ReadLimits::default(), write_timeout: Duration::from_secs(5) }
    }
}

/// Counters of the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IpcStats {
    /// Connections accepted and served.
    pub accepted: u64,
    /// Connections turned away because the limit was reached.
    pub rejected_busy: u64,
    /// Connections closed because the peer was another user.
    pub rejected_peer: u64,
    /// Connections closed because of malformed, oversized, truncated or too slow input.
    pub closed_bad_input: u64,
    /// Requests answered.
    pub requests: u64,
    /// Connections open right now.
    pub open: u64,
}

/// What the server calls for every well-formed request.
pub trait Handler: Send + Sync {
    /// Answers one request.
    fn handle(&self, request: Request) -> Response;
}

#[derive(Default)]
struct Counters {
    accepted: AtomicU64,
    rejected_busy: AtomicU64,
    rejected_peer: AtomicU64,
    closed_bad_input: AtomicU64,
    requests: AtomicU64,
    open: AtomicUsize,
}

struct Shared {
    handler: Arc<dyn Handler>,
    limits: IpcLimits,
    cancel: CancelToken,
    counters: Counters,
    uid: u32,
}

/// A running control server. Dropping it stops it and removes the socket.
pub struct IpcServer {
    path: PathBuf,
    shared: Arc<Shared>,
    accept: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for IpcServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IpcServer").field("path", &self.path).finish_non_exhaustive()
    }
}

/// `true` if `peer_uid` may use the socket of a daemon running as `daemon_uid`.
#[must_use]
pub fn peer_allowed(peer_uid: u32, daemon_uid: u32) -> bool {
    peer_uid == daemon_uid
}

impl IpcServer {
    /// Binds the socket and starts accepting. The caller must already hold the instance lock: a stale
    /// socket file at `path` is removed.
    ///
    /// # Errors
    /// [`RecorderError::SocketPathTooLong`] or [`RecorderError::Io`].
    pub fn bind(
        path: &Path,
        limits: IpcLimits,
        handler: Arc<dyn Handler>,
        cancel: &CancelToken,
    ) -> Result<Self, RecorderError> {
        use std::os::unix::ffi::OsStrExt;
        let len = path.as_os_str().as_bytes().len();
        if len > MAX_SOCKET_PATH {
            return Err(RecorderError::SocketPathTooLong { path: path.to_path_buf(), len, max: MAX_SOCKET_PATH });
        }
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(RecorderError::io(format!("cannot remove stale socket {}", path.display()), e)),
        }
        let listener = UnixListener::bind(path)
            .map_err(|e| RecorderError::io(format!("cannot bind control socket {}", path.display()), e))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| RecorderError::io("cannot restrict control socket permissions", e))?;
        listener.set_nonblocking(true).map_err(|e| RecorderError::io("cannot make the socket non-blocking", e))?;
        let shared = Arc::new(Shared {
            handler,
            limits,
            cancel: cancel.child(),
            counters: Counters::default(),
            uid: rustix::process::geteuid().as_raw(),
        });
        let s2 = Arc::clone(&shared);
        let accept = std::thread::Builder::new()
            .name("hyp-ipc-accept".into())
            .spawn(move || accept_loop(&listener, &s2))
            .map_err(|e| RecorderError::io("cannot start the accept thread", e))?;
        Ok(Self { path: path.to_path_buf(), shared, accept: Some(accept) })
    }

    /// Counter snapshot.
    #[must_use]
    pub fn stats(&self) -> IpcStats {
        let c = &self.shared.counters;
        IpcStats {
            accepted: c.accepted.load(Ordering::Relaxed),
            rejected_busy: c.rejected_busy.load(Ordering::Relaxed),
            rejected_peer: c.rejected_peer.load(Ordering::Relaxed),
            closed_bad_input: c.closed_bad_input.load(Ordering::Relaxed),
            requests: c.requests.load(Ordering::Relaxed),
            open: c.open.load(Ordering::Relaxed) as u64,
        }
    }

    /// Path of the socket.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Stops accepting, closes connections (within about 100 ms) and removes the socket file.
    pub fn stop(&mut self) {
        self.shared.cancel.cancel();
        if let Some(h) = self.accept.take() {
            let _ = h.join();
        }
        // Connection threads poll the token every 100 ms; give them a moment to leave.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while self.shared.counters.open.load(Ordering::SeqCst) > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_loop(listener: &UnixListener, shared: &Arc<Shared>) {
    loop {
        if shared.cancel.is_cancelled() {
            return;
        }
        match listener.accept() {
            Ok((stream, _)) => admit(stream, shared),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if shared.cancel.sleep(Duration::from_millis(20)) {
                    return;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => {
                tracing::warn!(error = %e, "control socket accept failed");
                if shared.cancel.sleep(Duration::from_millis(200)) {
                    return;
                }
            }
        }
    }
}

struct OpenGuard(Arc<Shared>);

impl Drop for OpenGuard {
    fn drop(&mut self) {
        self.0.counters.open.fetch_sub(1, Ordering::SeqCst);
    }
}

fn admit(mut stream: UnixStream, shared: &Arc<Shared>) {
    let c = &shared.counters;
    if stream.set_nonblocking(false).is_err() {
        return;
    }
    match rustix::net::sockopt::socket_peercred(&stream) {
        Ok(cred) if peer_allowed(cred.uid.as_raw(), shared.uid) => {}
        Ok(_) | Err(_) => {
            c.rejected_peer.fetch_add(1, Ordering::Relaxed);
            return;
        }
    }
    if c.open.fetch_add(1, Ordering::SeqCst) >= shared.limits.max_connections {
        c.open.fetch_sub(1, Ordering::SeqCst);
        c.rejected_busy.fetch_add(1, Ordering::Relaxed);
        let busy = Response::Error(ControlError::new(ErrorCode::Busy, "too many control connections"));
        let _ = write_message(&mut stream, &busy, Duration::from_millis(100));
        return;
    }
    c.accepted.fetch_add(1, Ordering::Relaxed);
    let guard = OpenGuard(Arc::clone(shared));
    let s = Arc::clone(shared);
    let spawned = std::thread::Builder::new().name("hyp-ipc-conn".into()).spawn(move || {
        let _guard = guard;
        serve(stream, &s);
    });
    if spawned.is_err() {
        // The guard moved into the closure that was never run is dropped with it: the count is restored.
        tracing::warn!("cannot start a connection thread");
    }
}

fn serve(mut stream: UnixStream, shared: &Shared) {
    let limits = &shared.limits;
    loop {
        match read_message::<Request>(&mut stream, &limits.read, &shared.cancel) {
            Ok(req) => {
                shared.counters.requests.fetch_add(1, Ordering::Relaxed);
                let resp = catch_unwind(AssertUnwindSafe(|| shared.handler.handle(req))).unwrap_or_else(|_| {
                    Response::Error(ControlError::new(ErrorCode::Internal, "the request handler failed"))
                });
                if write_message(&mut stream, &resp, limits.write_timeout).is_err() {
                    return;
                }
            }
            Err(FrameError::Closed | FrameError::IdleTimeout | FrameError::Cancelled) => return,
            Err(e @ (FrameError::Decode(_) | FrameError::TooLarge { .. })) => {
                shared.counters.closed_bad_input.fetch_add(1, Ordering::Relaxed);
                let resp = Response::Error(ControlError::new(ErrorCode::BadRequest, e.to_string()));
                let _ = write_message(&mut stream, &resp, Duration::from_millis(500));
                return;
            }
            Err(FrameError::Truncated | FrameError::FrameTimeout | FrameError::Io(_)) => {
                shared.counters.closed_bad_input.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{read_frame, write_frame};
    use std::io::Write;

    struct Echo;
    impl Handler for Echo {
        fn handle(&self, r: Request) -> Response {
            match r {
                Request::Annotate { text } if text == "panic" => panic!("handler bug"),
                Request::Annotate { text } => Response::Ok { message: text },
                _ => Response::Ok { message: "other".into() },
            }
        }
    }

    fn server(limits: IpcLimits) -> (tempfile::TempDir, IpcServer, CancelToken) {
        let d = tempfile::tempdir().unwrap();
        let cancel = CancelToken::new();
        let s = IpcServer::bind(&d.path().join("s.sock"), limits, Arc::new(Echo), &cancel).unwrap();
        (d, s, cancel)
    }

    fn quick() -> IpcLimits {
        IpcLimits {
            max_connections: 4,
            read: ReadLimits { max_frame: 4096, idle: Duration::from_secs(5), frame: Duration::from_millis(300) },
            write_timeout: Duration::from_secs(1),
        }
    }

    fn ask(path: &Path, text: &str) -> Response {
        let mut c = UnixStream::connect(path).unwrap();
        write_message(&mut c, &Request::Annotate { text: text.into() }, Duration::from_secs(1)).unwrap();
        read_message(&mut c, &ReadLimits::default(), &CancelToken::new()).unwrap()
    }

    #[test]
    fn serves_requests_and_survives_bad_clients() {
        let (_d, s, _c) = server(quick());
        let p = s.path().to_path_buf();
        assert_eq!(ask(&p, "a"), Response::Ok { message: "a".into() });
        // invalid JSON
        let mut c = UnixStream::connect(&p).unwrap();
        write_frame(&mut c, b"{oops", Duration::from_secs(1)).unwrap();
        let r: Response = read_message(&mut c, &ReadLimits::default(), &CancelToken::new()).unwrap();
        assert!(matches!(r, Response::Error(ControlError { code: ErrorCode::BadRequest, .. })));
        assert!(
            read_frame(
                &mut c,
                &ReadLimits { idle: Duration::from_secs(1), ..ReadLimits::default() },
                &CancelToken::new()
            )
            .is_err(),
            "connection is closed"
        );
        // oversized
        let mut c = UnixStream::connect(&p).unwrap();
        c.write_all(&(1_000_000_u32).to_le_bytes()).unwrap();
        let r: Response = read_message(&mut c, &ReadLimits::default(), &CancelToken::new()).unwrap();
        assert!(matches!(r, Response::Error(ControlError { code: ErrorCode::BadRequest, .. })));
        // truncated
        let mut c = UnixStream::connect(&p).unwrap();
        c.write_all(&[50, 0, 0, 0, b'{']).unwrap();
        drop(c);
        // slow loris
        let mut c = UnixStream::connect(&p).unwrap();
        c.write_all(&[50, 0]).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let _ = c.write_all(&[0, 0]);
        // handler panic
        assert!(matches!(ask(&p, "panic"), Response::Error(ControlError { code: ErrorCode::Internal, .. })));
        // still alive
        assert_eq!(ask(&p, "b"), Response::Ok { message: "b".into() });
        assert!(s.stats().closed_bad_input >= 3);
    }

    #[test]
    fn connection_count_is_bounded() {
        let (_d, s, _c) = server(IpcLimits { max_connections: 2, ..quick() });
        let p = s.path().to_path_buf();
        let held: Vec<UnixStream> = (0..2).map(|_| UnixStream::connect(&p).unwrap()).collect();
        std::thread::sleep(Duration::from_millis(100));
        let mut third = UnixStream::connect(&p).unwrap();
        let r: Response = read_message(&mut third, &ReadLimits::default(), &CancelToken::new()).unwrap();
        assert!(matches!(r, Response::Error(ControlError { code: ErrorCode::Busy, .. })));
        assert_eq!(s.stats().rejected_busy, 1);
        drop(held);
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(ask(&p, "later"), Response::Ok { message: "later".into() });
    }

    #[test]
    fn socket_is_private_and_removed_on_stop() {
        let (_d, mut s, _c) = server(quick());
        let p = s.path().to_path_buf();
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        s.stop();
        assert!(!p.exists());
    }

    #[test]
    fn long_paths_are_refused_clearly() {
        let d = tempfile::tempdir().unwrap();
        let long = d.path().join("x".repeat(120)).join("s.sock");
        let e = IpcServer::bind(&long, quick(), Arc::new(Echo), &CancelToken::new()).unwrap_err();
        assert!(matches!(e, RecorderError::SocketPathTooLong { .. }), "{e}");
    }

    #[test]
    fn only_the_daemon_user_is_allowed() {
        assert!(peer_allowed(1000, 1000));
        assert!(!peer_allowed(0, 1000));
        assert!(!peer_allowed(1001, 1000));
    }
}

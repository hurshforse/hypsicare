//! [`RecorderClient`]: the typed client the GUI (and `hypsicared status|stop`) uses to talk to a daemon.

use crate::config::ConfigPatch;
use crate::error::ControlError;
use crate::lock::{InstanceLock, LockState};
use crate::proto::{ConfigReport, FrameError, MAX_FRAME, ReadLimits, Request, Response, read_message, write_message};
use crate::status::Status;
use hypsicare_core::{CancelToken, Paths, Record, RecorderConfig};
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Why a client call failed.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// No daemon is listening on the socket.
    #[error("no recorder is running ({0})")]
    NotRunning(io::Error),
    /// The connection broke or timed out.
    #[error("connection to the recorder failed: {0}")]
    Connection(#[from] FrameError),
    /// The daemon refused or failed the request.
    #[error("the recorder refused the request: {0}")]
    Remote(#[from] ControlError),
    /// The daemon answered with a response of the wrong kind.
    #[error("unexpected response from the recorder: {0}")]
    Unexpected(String),
}

/// Default time to wait for an answer.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// One connection to the daemon's control socket.
#[derive(Debug)]
pub struct RecorderClient {
    stream: UnixStream,
    path: PathBuf,
    timeout: Duration,
}

impl RecorderClient {
    /// Connects to the socket at `path`.
    ///
    /// # Errors
    /// [`ClientError::NotRunning`] if nothing listens there.
    pub fn connect(path: &Path) -> Result<Self, ClientError> {
        Self::connect_with_timeout(path, DEFAULT_TIMEOUT)
    }

    /// [`RecorderClient::connect`] with an explicit answer timeout.
    ///
    /// # Errors
    /// As [`RecorderClient::connect`].
    pub fn connect_with_timeout(path: &Path, timeout: Duration) -> Result<Self, ClientError> {
        let stream = UnixStream::connect(path).map_err(ClientError::NotRunning)?;
        Ok(Self { stream, path: path.to_path_buf(), timeout })
    }

    /// Connects to the socket of the daemon that belongs to `paths`.
    ///
    /// # Errors
    /// As [`RecorderClient::connect`].
    pub fn connect_paths(paths: &Paths) -> Result<Self, ClientError> {
        Self::connect(&paths.recorder_socket())
    }

    /// Path of the socket.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.path
    }

    /// Sends a request and returns the raw response (including `Response::Error`).
    ///
    /// # Errors
    /// [`ClientError::Connection`] when the connection breaks; the client must then be reconnected.
    pub fn request(&mut self, req: &Request) -> Result<Response, ClientError> {
        write_message(&mut self.stream, req, self.timeout)?;
        let limits = ReadLimits { max_frame: MAX_FRAME, idle: self.timeout, frame: self.timeout };
        Ok(read_message::<Response>(&mut self.stream, &limits, &CancelToken::new())?)
    }

    fn ok(&mut self, req: &Request) -> Result<String, ClientError> {
        match self.request(req)? {
            Response::Ok { message } => Ok(message),
            Response::Started { session } => Ok(session),
            Response::Error(e) => Err(e.into()),
            other => Err(ClientError::Unexpected(format!("{other:?}"))),
        }
    }

    /// Asks for the recorder's status.
    ///
    /// # Errors
    /// See [`ClientError`].
    pub fn status(&mut self) -> Result<Status, ClientError> {
        match self.request(&Request::Status)? {
            Response::Status(s) => Ok(*s),
            Response::Error(e) => Err(e.into()),
            other => Err(ClientError::Unexpected(format!("{other:?}"))),
        }
    }

    /// Starts a session; returns its id.
    ///
    /// # Errors
    /// [`ClientError::Remote`] with `AlreadyRecording` while a session is open.
    pub fn start_recording(&mut self, config: RecorderConfig) -> Result<String, ClientError> {
        self.ok(&Request::StartRecording { config })
    }

    /// Ends the open session cleanly.
    ///
    /// # Errors
    /// [`ClientError::Remote`] with `NotRecording` when no session is open.
    pub fn stop_recording(&mut self) -> Result<String, ClientError> {
        self.ok(&Request::StopRecording)
    }

    /// Changes the running configuration.
    ///
    /// # Errors
    /// [`ClientError::Remote`] with `InvalidConfig` for out-of-range values.
    pub fn set_config(&mut self, patch: ConfigPatch) -> Result<ConfigReport, ClientError> {
        match self.request(&Request::SetConfig { patch })? {
            Response::ConfigApplied(r) => Ok(r),
            Response::Error(e) => Err(e.into()),
            other => Err(ClientError::Unexpected(format!("{other:?}"))),
        }
    }

    /// Forwards a test record (`TestStarted`, `TestProgress`, `TestMismatch` or `TestFinished`).
    ///
    /// # Errors
    /// [`ClientError::Remote`] with `Forbidden` for any other record kind.
    pub fn test_record(&mut self, record: Record) -> Result<(), ClientError> {
        self.ok(&Request::TestRecord(record)).map(|_| ())
    }

    /// Writes a note into the timeline.
    ///
    /// # Errors
    /// See [`ClientError`].
    pub fn annotate(&mut self, text: impl Into<String>) -> Result<(), ClientError> {
        self.ok(&Request::Annotate { text: text.into() }).map(|_| ())
    }

    /// Asks the daemon to end its session and exit.
    ///
    /// # Errors
    /// See [`ClientError`].
    pub fn shutdown(&mut self) -> Result<(), ClientError> {
        self.ok(&Request::Shutdown).map(|_| ())
    }
}

/// A client that reconnects by itself.
///
/// A request is re-sent after a reconnect only when it is safe to repeat (`Status`) or when the failure
/// happened before the daemon could have seen it (the connection could not be made). Anything else that
/// fails on a broken connection is reported, never silently repeated, so an annotation or a test record
/// cannot be stored twice; the *next* call reconnects.
#[derive(Debug)]
pub struct ReconnectingClient {
    path: PathBuf,
    timeout: Duration,
    inner: Option<RecorderClient>,
    /// How long [`ReconnectingClient::request`] keeps trying to connect.
    pub connect_budget: Duration,
}

impl ReconnectingClient {
    /// A client for the socket at `path`; connects on first use.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into(), timeout: DEFAULT_TIMEOUT, inner: None, connect_budget: Duration::from_secs(3) }
    }

    /// For the daemon of `paths`.
    #[must_use]
    pub fn for_paths(paths: &Paths) -> Self {
        Self::new(paths.recorder_socket())
    }

    fn connect(&mut self) -> Result<&mut RecorderClient, ClientError> {
        if self.inner.is_none() {
            let deadline = Instant::now() + self.connect_budget;
            let mut wait = Duration::from_millis(20);
            loop {
                match RecorderClient::connect_with_timeout(&self.path, self.timeout) {
                    Ok(c) => {
                        self.inner = Some(c);
                        break;
                    }
                    Err(e) if Instant::now() >= deadline => return Err(e),
                    Err(_) => {
                        std::thread::sleep(wait);
                        wait = (wait * 2).min(Duration::from_millis(500));
                    }
                }
            }
        }
        self.inner.as_mut().ok_or_else(|| ClientError::Unexpected("no connection".into()))
    }

    /// Sends a request, connecting first if necessary (see the type documentation for retry rules).
    ///
    /// # Errors
    /// See [`ClientError`].
    pub fn request(&mut self, req: &Request) -> Result<Response, ClientError> {
        let idempotent = matches!(req, Request::Status);
        for attempt in 0..2 {
            let client = self.connect()?;
            match client.request(req) {
                Ok(r) => return Ok(r),
                Err(ClientError::Connection(e)) => {
                    self.inner = None;
                    if !(idempotent && attempt == 0) {
                        return Err(ClientError::Connection(e));
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Err(ClientError::Unexpected("reconnect loop ended".into()))
    }

    /// Status, reconnecting as needed.
    ///
    /// # Errors
    /// See [`ClientError`].
    pub fn status(&mut self) -> Result<Status, ClientError> {
        match self.request(&Request::Status)? {
            Response::Status(s) => Ok(*s),
            Response::Error(e) => Err(e.into()),
            other => Err(ClientError::Unexpected(format!("{other:?}"))),
        }
    }

    /// Forwards a test record.
    ///
    /// # Errors
    /// See [`ClientError`].
    pub fn test_record(&mut self, record: Record) -> Result<(), ClientError> {
        match self.request(&Request::TestRecord(record))? {
            Response::Ok { .. } => Ok(()),
            Response::Error(e) => Err(e.into()),
            other => Err(ClientError::Unexpected(format!("{other:?}"))),
        }
    }

    /// Writes a note into the timeline.
    ///
    /// # Errors
    /// See [`ClientError`].
    pub fn annotate(&mut self, text: impl Into<String>) -> Result<(), ClientError> {
        match self.request(&Request::Annotate { text: text.into() })? {
            Response::Ok { .. } => Ok(()),
            Response::Error(e) => Err(e.into()),
            other => Err(ClientError::Unexpected(format!("{other:?}"))),
        }
    }
}

/// Result of [`probe`].
#[derive(Debug)]
pub enum DaemonProbe {
    /// A daemon answered `Status`.
    Running(Box<Status>),
    /// No daemon: the lock is free.
    NotRunning,
    /// The lock is held but the socket does not answer: a daemon that is still starting, or one that is
    /// stuck. The pid is the one the holder wrote into the lock file.
    Unresponsive {
        /// Pid of the lock holder, when readable.
        pid: Option<u32>,
        /// Why the socket did not answer.
        reason: String,
    },
}

/// Answers "is a daemon running?" for the daemon of `paths`, without starting one.
#[must_use]
pub fn probe(paths: &Paths) -> DaemonProbe {
    probe_with_timeout(paths, Duration::from_secs(2))
}

/// [`probe`] with an explicit answer timeout.
#[must_use]
pub fn probe_with_timeout(paths: &Paths, timeout: Duration) -> DaemonProbe {
    let answered = RecorderClient::connect_with_timeout(&paths.recorder_socket(), timeout).and_then(|mut c| c.status());
    match (answered, InstanceLock::probe(&paths.recorder_lock())) {
        (Ok(s), _) => DaemonProbe::Running(Box::new(s)),
        (Err(_), LockState::Free) => DaemonProbe::NotRunning,
        (Err(e), LockState::Held { pid }) => DaemonProbe::Unresponsive { pid, reason: e.to_string() },
    }
}

/// `true` if a daemon of `paths` answers.
#[must_use]
pub fn is_daemon_running(paths: &Paths) -> bool {
    matches!(probe(paths), DaemonProbe::Running(_))
}

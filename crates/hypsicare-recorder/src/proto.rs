//! Control protocol: requests, responses and the frame codec.
//!
//! A frame is `u32` little-endian length followed by that many bytes of JSON. Frames larger than
//! [`MAX_FRAME`] are refused before anything is allocated.

use crate::config::ConfigPatch;
use crate::error::ControlError;
use crate::status::Status;
use hypsicare_core::{CancelToken, Record, RecorderConfig};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

/// Largest accepted frame body (1 MiB).
pub const MAX_FRAME: usize = 1024 * 1024;

/// What a client can ask.
// One short-lived value per request: boxing `TestRecord` would only complicate the public API.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Request {
    /// Report the recorder's state and self-measurement.
    Status,
    /// Begin a session with this configuration (refused while one is open).
    StartRecording {
        /// What to record.
        config: RecorderConfig,
    },
    /// End the open session cleanly; the daemon keeps running, idle.
    StopRecording,
    /// Change the configuration of the open session without restarting it.
    SetConfig {
        /// The change.
        patch: ConfigPatch,
    },
    /// Forward a test record so it lands in the same timeline. Only `TestStarted`, `TestProgress`,
    /// `TestMismatch` and `TestFinished` are accepted.
    TestRecord(Record),
    /// Write a user annotation into the timeline.
    Annotate {
        /// The note (capped at 8 KiB).
        text: String,
    },
    /// End the session cleanly and exit.
    Shutdown,
}

/// What the daemon answers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Response {
    /// Answer to `Status`.
    Status(Box<Status>),
    /// The request was carried out.
    Ok {
        /// What was done (human-readable).
        message: String,
    },
    /// Answer to `SetConfig`.
    ConfigApplied(ConfigReport),
    /// A session was started.
    Started {
        /// The new session's id.
        session: String,
    },
    /// The request was refused or failed.
    Error(ControlError),
}

/// What `SetConfig` did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigReport {
    /// Fields that took effect immediately.
    pub applied: Vec<String>,
    /// Fields that were stored but only take effect at the next session (with the reason).
    pub deferred: Vec<String>,
}

/// Why reading or writing a frame failed.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    /// The peer closed the connection between frames.
    #[error("connection closed")]
    Closed,
    /// The peer closed the connection in the middle of a frame.
    #[error("connection closed in the middle of a frame")]
    Truncated,
    /// The announced length exceeds the limit; nothing was read.
    #[error("frame of {len} bytes exceeds the limit of {max}")]
    TooLarge {
        /// Announced length.
        len: u64,
        /// The limit.
        max: usize,
    },
    /// No frame started within the idle timeout.
    #[error("idle timeout")]
    IdleTimeout,
    /// A frame started but did not complete in time (slow sender).
    #[error("frame not completed in time")]
    FrameTimeout,
    /// The owner asked to stop.
    #[error("cancelled")]
    Cancelled,
    /// The body is not valid JSON of the expected type.
    #[error("invalid message: {0}")]
    Decode(String),
    /// Another I/O error.
    #[error("i/o error: {0}")]
    Io(#[from] io::Error),
}

/// Timeouts and limits for reading frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadLimits {
    /// Largest accepted body.
    pub max_frame: usize,
    /// How long to wait for a frame to start.
    pub idle: Duration,
    /// How long a started frame may take to arrive completely.
    pub frame: Duration,
}

impl Default for ReadLimits {
    fn default() -> Self {
        Self { max_frame: MAX_FRAME, idle: Duration::from_secs(60), frame: Duration::from_secs(5) }
    }
}

/// How often a blocked read wakes up to check the cancel token and the deadlines.
const SLICE: Duration = Duration::from_millis(100);

enum Fill {
    Full,
    /// EOF after this many bytes.
    Eof,
}

fn fill(
    s: &mut UnixStream,
    buf: &mut [u8],
    first_deadline: Instant,
    cancel: &CancelToken,
    on_timeout: impl Fn() -> FrameError,
) -> Result<Fill, FrameError> {
    let mut got = 0;
    while got < buf.len() {
        if cancel.is_cancelled() {
            return Err(FrameError::Cancelled);
        }
        let now = Instant::now();
        if now >= first_deadline {
            return Err(on_timeout());
        }
        s.set_read_timeout(Some((first_deadline - now).min(SLICE).max(Duration::from_millis(1))))?;
        match s.read(&mut buf[got..]) {
            Ok(0) => return Ok(Fill::Eof),
            Ok(n) => got += n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Fill::Full)
}

/// Reads one frame body.
///
/// The length prefix is validated against `limits.max_frame` before the body is read or allocated. Waiting
/// for the *first byte* is bounded by `limits.idle`; once a byte has arrived the whole frame must complete
/// within `limits.frame` (a deadline for the frame, not per read: a sender that dribbles one byte at a time
/// cannot hold the connection).
///
/// # Errors
/// See [`FrameError`].
pub fn read_frame(s: &mut UnixStream, limits: &ReadLimits, cancel: &CancelToken) -> Result<Vec<u8>, FrameError> {
    let mut head = [0_u8; 4];
    // First byte: idle timeout.
    let idle_deadline = Instant::now() + limits.idle;
    match fill(s, &mut head[..1], idle_deadline, cancel, || FrameError::IdleTimeout)? {
        Fill::Eof => return Err(FrameError::Closed),
        Fill::Full => {}
    }
    let frame_deadline = Instant::now() + limits.frame;
    match fill(s, &mut head[1..], frame_deadline, cancel, || FrameError::FrameTimeout)? {
        Fill::Eof => return Err(FrameError::Truncated),
        Fill::Full => {}
    }
    let len = u64::from(u32::from_le_bytes(head));
    if len > limits.max_frame as u64 {
        return Err(FrameError::TooLarge { len, max: limits.max_frame });
    }
    let mut body = vec![0_u8; usize::try_from(len).unwrap_or(0)];
    match fill(s, &mut body, frame_deadline, cancel, || FrameError::FrameTimeout)? {
        Fill::Eof => Err(FrameError::Truncated),
        Fill::Full => Ok(body),
    }
}

/// Writes one frame, giving up after `timeout` in total.
///
/// # Errors
/// [`FrameError::TooLarge`] if `payload` exceeds [`MAX_FRAME`]; [`FrameError::FrameTimeout`] if the peer
/// does not read in time; I/O errors.
pub fn write_frame(s: &mut UnixStream, payload: &[u8], timeout: Duration) -> Result<(), FrameError> {
    if payload.len() > MAX_FRAME {
        return Err(FrameError::TooLarge { len: payload.len() as u64, max: MAX_FRAME });
    }
    let mut buf = Vec::with_capacity(payload.len() + 4);
    buf.extend_from_slice(&u32::try_from(payload.len()).unwrap_or(u32::MAX).to_le_bytes());
    buf.extend_from_slice(payload);
    let deadline = Instant::now() + timeout;
    let mut sent = 0;
    while sent < buf.len() {
        let now = Instant::now();
        if now >= deadline {
            return Err(FrameError::FrameTimeout);
        }
        s.set_write_timeout(Some((deadline - now).max(Duration::from_millis(1))))?;
        match s.write(&buf[sent..]) {
            Ok(0) => return Err(FrameError::Io(io::ErrorKind::WriteZero.into())),
            Ok(n) => sent += n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Serializes `msg` and writes it as one frame.
///
/// # Errors
/// As [`write_frame`], plus [`FrameError::Decode`] if serialization fails.
pub fn write_message<T: Serialize>(s: &mut UnixStream, msg: &T, timeout: Duration) -> Result<(), FrameError> {
    let bytes = serde_json::to_vec(msg).map_err(|e| FrameError::Decode(e.to_string()))?;
    write_frame(s, &bytes, timeout)
}

/// Reads one frame and decodes it.
///
/// # Errors
/// As [`read_frame`], plus [`FrameError::Decode`] for invalid JSON or the wrong shape.
pub fn read_message<T: for<'de> Deserialize<'de>>(
    s: &mut UnixStream,
    limits: &ReadLimits,
    cancel: &CancelToken,
) -> Result<T, FrameError> {
    let body = read_frame(s, limits, cancel)?;
    serde_json::from_slice(&body).map_err(|e| FrameError::Decode(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn pair() -> (UnixStream, UnixStream) {
        UnixStream::pair().unwrap()
    }

    fn quick() -> ReadLimits {
        ReadLimits { max_frame: 1024, idle: Duration::from_millis(300), frame: Duration::from_millis(300) }
    }

    #[test]
    fn round_trip() {
        let (mut a, mut b) = pair();
        write_message(&mut a, &Request::Annotate { text: "hi".into() }, Duration::from_secs(1)).unwrap();
        let r: Request = read_message(&mut b, &quick(), &CancelToken::new()).unwrap();
        assert_eq!(r, Request::Annotate { text: "hi".into() });
    }

    #[test]
    fn oversized_length_is_refused_before_reading_the_body() {
        let (mut a, mut b) = pair();
        a.write_all(&(2048_u32).to_le_bytes()).unwrap();
        let e = read_frame(&mut b, &quick(), &CancelToken::new()).unwrap_err();
        assert!(matches!(e, FrameError::TooLarge { len: 2048, max: 1024 }), "{e:?}");
        // A 4 GiB claim must not allocate anything either.
        let (mut a, mut b) = pair();
        a.write_all(&u32::MAX.to_le_bytes()).unwrap();
        assert!(matches!(read_frame(&mut b, &quick(), &CancelToken::new()), Err(FrameError::TooLarge { .. })));
    }

    #[test]
    fn truncated_frames_are_detected() {
        let (mut a, mut b) = pair();
        a.write_all(&[10, 0, 0, 0, b'{']).unwrap();
        drop(a);
        assert!(matches!(read_frame(&mut b, &quick(), &CancelToken::new()), Err(FrameError::Truncated)));
        let (mut a, mut b) = pair();
        a.write_all(&[10, 0]).unwrap();
        drop(a);
        assert!(matches!(read_frame(&mut b, &quick(), &CancelToken::new()), Err(FrameError::Truncated)));
        let (a, mut b) = pair();
        drop(a);
        assert!(matches!(read_frame(&mut b, &quick(), &CancelToken::new()), Err(FrameError::Closed)));
    }

    #[test]
    fn idle_and_dribbling_peers_time_out() {
        let (_a, mut b) = pair();
        assert!(matches!(read_frame(&mut b, &quick(), &CancelToken::new()), Err(FrameError::IdleTimeout)));
        // One byte every 100 ms never trips a per-read timeout but must trip the frame deadline.
        let (mut a, mut b) = pair();
        let t = thread::spawn(move || {
            for byte in [8_u8, 0, 0, 0, b'{', b' ', b' ', b' ', b' ', b' ', b' ', b'}'] {
                if a.write_all(&[byte]).is_err() {
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
        let started = Instant::now();
        let e = read_frame(&mut b, &quick(), &CancelToken::new()).unwrap_err();
        assert!(matches!(e, FrameError::FrameTimeout), "{e:?}");
        assert!(started.elapsed() < Duration::from_millis(900));
        drop(b);
        t.join().unwrap();
    }

    #[test]
    fn cancel_interrupts_a_blocked_read() {
        let (_a, mut b) = pair();
        let c = CancelToken::new();
        let c2 = c.clone();
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            c2.cancel();
        });
        let limits = ReadLimits { idle: Duration::from_secs(30), ..quick() };
        assert!(matches!(read_frame(&mut b, &limits, &c), Err(FrameError::Cancelled)));
        t.join().unwrap();
    }

    #[test]
    fn decode_errors_are_reported_not_panics() {
        let (mut a, mut b) = pair();
        write_frame(&mut a, b"{not json", Duration::from_secs(1)).unwrap();
        assert!(matches!(read_message::<Request>(&mut b, &quick(), &CancelToken::new()), Err(FrameError::Decode(_))));
        write_frame(&mut a, br#"{"Bogus":1}"#, Duration::from_secs(1)).unwrap();
        assert!(matches!(read_message::<Request>(&mut b, &quick(), &CancelToken::new()), Err(FrameError::Decode(_))));
        write_frame(&mut a, b"[1,2,3]", Duration::from_secs(1)).unwrap();
        assert!(matches!(read_message::<Request>(&mut b, &quick(), &CancelToken::new()), Err(FrameError::Decode(_))));
    }

    #[test]
    fn writing_an_oversized_frame_is_refused() {
        let (mut a, _b) = pair();
        let big = vec![b' '; MAX_FRAME + 1];
        assert!(matches!(write_frame(&mut a, &big, Duration::from_secs(1)), Err(FrameError::TooLarge { .. })));
    }

    proptest::proptest! {
        #[test]
        fn arbitrary_bytes_never_panic_the_decoder(bytes in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..200)) {
            let (mut a, mut b) = pair();
            let _ = a.write_all(&bytes);
            drop(a);
            let limits = ReadLimits { max_frame: 128, idle: Duration::from_millis(50), frame: Duration::from_millis(50) };
            let _ = read_message::<Request>(&mut b, &limits, &CancelToken::new());
        }
    }
}

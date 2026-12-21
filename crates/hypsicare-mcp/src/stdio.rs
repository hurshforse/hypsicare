//! The stdio transport: newline-delimited JSON-RPC on a reader and a writer (stdin/stdout in the binary).
//!
//! * One message per line. Lines are read as bytes with a hard size cap ([`DEFAULT_MAX_LINE`]); an
//!   over-long line is discarded up to its newline and answered with an error, never buffered.
//! * UTF-8 is checked by the JSON-RPC layer (`-32700` for invalid UTF-8).
//! * Requests that run tools are executed on scoped worker threads (at most
//!   [`ServerConfig::max_in_flight`](crate::server::ServerConfig) at once) so that a
//!   `notifications/cancelled` arriving while a tool runs can cancel it; a cancelled request gets no
//!   response. Responses are written through one mutex, one line each.
//! * Nothing but protocol messages is ever written to the output; diagnostics go to stderr.

use crate::jsonrpc::{self, INVALID_REQUEST};
use crate::server::{Connection, Step};
use parking_lot::Mutex;
use serde_json::Value;
use std::io::{BufRead, Write};

/// Longest accepted message in bytes (1 MiB).
pub const DEFAULT_MAX_LINE: usize = 1024 * 1024;

enum Line {
    Message(Vec<u8>),
    TooLong,
}

/// Reads one line of at most `max` bytes. `Ok(None)` at end of input.
fn read_line_capped<R: BufRead>(input: &mut R, max: usize) -> std::io::Result<Option<Line>> {
    let mut buf: Vec<u8> = Vec::new();
    let mut too_long = false;
    let mut any = false;
    loop {
        let chunk = input.fill_buf()?;
        if chunk.is_empty() {
            return Ok(if any { Some(finish(buf, too_long)) } else { None });
        }
        any = true;
        match chunk.iter().position(|b| *b == b'\n') {
            Some(i) => {
                if !too_long {
                    if buf.len() + i > max {
                        too_long = true;
                        buf.clear();
                    } else {
                        buf.extend_from_slice(&chunk[..i]);
                    }
                }
                input.consume(i + 1);
                return Ok(Some(finish(buf, too_long)));
            }
            None => {
                let n = chunk.len();
                if !too_long {
                    if buf.len() + n > max {
                        too_long = true;
                        buf.clear();
                    } else {
                        buf.extend_from_slice(chunk);
                    }
                }
                input.consume(n);
            }
        }
    }
}

fn finish(buf: Vec<u8>, too_long: bool) -> Line {
    if too_long { Line::TooLong } else { Line::Message(buf) }
}

/// Serves one stdio session until the input ends.
///
/// # Errors
/// Only I/O errors of the reader; a failing writer ends the session quietly (the client is gone).
pub fn serve<R, W>(conn: &Connection, mut input: R, output: W, max_line: usize) -> std::io::Result<()>
where
    R: BufRead,
    W: Write + Send,
{
    let out = Mutex::new(output);
    let broken = std::sync::atomic::AtomicBool::new(false);
    let send = |line: &str| {
        let mut w = out.lock();
        let ok = w.write_all(line.as_bytes()).and_then(|()| w.write_all(b"\n")).and_then(|()| w.flush());
        if ok.is_err() {
            broken.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    };
    let result = std::thread::scope(|scope| -> std::io::Result<()> {
        loop {
            if broken.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(());
            }
            let Some(line) = read_line_capped(&mut input, max_line)? else { return Ok(()) };
            match line {
                Line::TooLong => {
                    send(&jsonrpc::error_response(
                        &Value::Null,
                        INVALID_REQUEST,
                        &format!("message is larger than {max_line} bytes"),
                    ));
                }
                Line::Message(bytes) => match conn.begin(&bytes) {
                    Step::Reply(Some(r)) => send(&r),
                    Step::Reply(None) => {}
                    Step::Call(call) => {
                        let send = &send;
                        scope.spawn(move || {
                            if let Some(r) = call.run(false) {
                                send(&r);
                            }
                        });
                    }
                },
            }
        }
    });
    if result.is_err() || broken.load(std::sync::atomic::Ordering::SeqCst) {
        conn.cancel_all();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn lines(data: &[u8], max: usize) -> Vec<String> {
        let mut c = Cursor::new(data.to_vec());
        let mut out = Vec::new();
        while let Some(l) = read_line_capped(&mut c, max).unwrap() {
            out.push(match l {
                Line::Message(b) => String::from_utf8_lossy(&b).into_owned(),
                Line::TooLong => "<too long>".into(),
            });
        }
        out
    }

    #[test]
    fn framing() {
        assert_eq!(lines(b"a\nb\n", 10), ["a", "b"]);
        assert_eq!(lines(b"a\nb", 10), ["a", "b"]);
        assert_eq!(lines(b"\n\n", 10), ["", ""]);
        assert_eq!(lines(b"aaaaaaaaaaaa\nb\n", 5), ["<too long>", "b"]);
        assert_eq!(lines(b"aaaaaaaaaaaa", 5), ["<too long>"]);
        assert!(lines(b"", 5).is_empty());
    }
}

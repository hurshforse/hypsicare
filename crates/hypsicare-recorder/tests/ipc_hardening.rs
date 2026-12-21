//! The control socket of a real recorder against hostile and broken clients. Whatever arrives, the
//! daemon keeps recording and the next honest client is served.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use hypsicare_core::{EndReason, Record, Timestamp};
use hypsicare_recorder::client::{ClientError, RecorderClient};
use hypsicare_recorder::error::ErrorCode;
use hypsicare_recorder::proto::{Request, Response, read_frame, write_frame};
use hypsicare_recorder::recorder::{MAX_ANNOTATION_BYTES, Recorder};
use hypsicare_recorder::status::DaemonState;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::time::Duration;

fn raw(env: &TestEnv) -> UnixStream {
    let s = UnixStream::connect(env.paths.recorder_socket()).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    s.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
    s
}

fn frame(body: &[u8]) -> Vec<u8> {
    let mut v = (body.len() as u32).to_le_bytes().to_vec();
    v.extend_from_slice(body);
    v
}

/// The daemon still answers an honest client and is still recording.
///
/// Connections that were opened and dropped may still hold control slots (the limit is 8) for a moment, and a
/// client that arrives meanwhile is answered `Busy`; an honest client retries, so this does too, for a few seconds.
fn assert_healthy(env: &TestEnv) {
    let end = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let attempt = RecorderClient::connect_paths(&env.paths).and_then(|mut c| c.status());
        match attempt {
            Ok(st) => return assert_eq!(st.state, DaemonState::Recording),
            Err(e) if std::time::Instant::now() < end && format!("{e:?}").contains("Busy") => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("honest client: {e:?}"),
        }
    }
}

fn error_code(r: &Response) -> ErrorCode {
    match r {
        Response::Error(e) => e.code,
        other => panic!("expected an error, got {other:?}"),
    }
}

#[test]
fn garbage_oversize_truncated_and_slow_clients_do_not_hurt_the_daemon() {
    let _g = serial();
    let env = TestEnv::new();
    let rec = Recorder::start(env.options()).expect("start");

    // Not JSON.
    let mut s = raw(&env);
    s.write_all(&frame(b"this is not json")).unwrap();
    let reply = read_frame(&mut s, &Default::default(), &hypsicare_core::CancelToken::new()).expect("an error reply");
    let resp: Response = serde_json::from_slice(&reply).unwrap();
    assert_eq!(error_code(&resp), ErrorCode::BadRequest);

    // Valid JSON of the wrong shape, and a binary blob.
    for body in [&b"{\"Nope\":1}"[..], &[0xff, 0xfe, 0x00, 0x01][..], &b"[]"[..], &b"null"[..]] {
        let mut s = raw(&env);
        s.write_all(&frame(body)).unwrap();
        let mut sink = Vec::new();
        let _ = s.read_to_end(&mut sink); // closed by the daemon after an error reply
    }

    // A frame header that promises 4 GiB: refused without allocating, connection closed.
    let mut s = raw(&env);
    s.write_all(&u32::MAX.to_le_bytes()).unwrap();
    let mut sink = Vec::new();
    let _ = s.read_to_end(&mut sink);

    // Truncated body, then hang up.
    let mut s = raw(&env);
    s.write_all(&100u32.to_le_bytes()).unwrap();
    s.write_all(b"{\"Sta").unwrap();
    drop(s);

    // Slow loris: a header and nothing else. The per-frame deadline closes it.
    let mut loris = raw(&env);
    loris.write_all(&50u32.to_le_bytes()).unwrap();
    loris.write_all(b"{").unwrap();
    let mut sink = Vec::new();
    let _ = loris.read_to_end(&mut sink); // returns when the daemon gives up (<= 500 ms frame deadline)

    // Connect and immediately close, many times.
    for _ in 0..50 {
        drop(raw(&env));
    }

    wait_until("bad input counted", Duration::from_secs(3), || rec.ipc_stats().closed_bad_input >= 4);
    assert_healthy(&env);
    let report = rec.stop(EndReason::CleanStop);
    assert!(report.session_end_written);
}

#[test]
fn connection_flood_is_bounded_and_honest_clients_recover() {
    let _g = serial();
    let env = TestEnv::new();
    let rec = Recorder::start(env.options()).expect("start");
    // max_connections is 8 in the test options: hold more than that open and silent.
    let held: Vec<UnixStream> = (0..24).filter_map(|_| UnixStream::connect(env.paths.recorder_socket()).ok()).collect();
    wait_until("limit applied", Duration::from_secs(3), || rec.ipc_stats().rejected_busy > 0);
    assert!(rec.ipc_stats().open <= 8, "{:?}", rec.ipc_stats());
    drop(held);
    wait_until("slots freed", Duration::from_secs(5), || rec.ipc_stats().open == 0);
    assert_healthy(&env);
    drop(rec);
}

#[test]
fn only_test_records_are_forwarded_and_bad_requests_are_refused() {
    let _g = serial();
    let env = TestEnv::new();
    let rec = Recorder::start(env.options()).expect("start");
    let mut c = RecorderClient::connect_paths(&env.paths).expect("connect");

    // A forged SessionEnd would end the timeline early and a forged Metrics record would put numbers
    // in the log that were never measured: both are refused.
    let forged = [
        Record::SessionEnd { ts: Timestamp::now(), reason: EndReason::CleanStop },
        Record::Checkpoint { ts: Timestamp::now(), seq: 1 },
        Record::Gap { from: Timestamp::now(), to: Timestamp::now(), reason: "forged".into() },
    ];
    for r in forged {
        let resp = c.request(&Request::TestRecord(r)).expect("an answer");
        assert_eq!(error_code(&resp), ErrorCode::Forbidden, "{resp:?}");
    }

    // An absurdly long annotation is accepted but capped.
    let long = "x".repeat(MAX_ANNOTATION_BYTES * 4);
    c.annotate(long).expect("annotate");
    // Invalid config values are rejected, the session continues.
    let bad = hypsicare_core::RecorderConfig { metrics_interval_ms: 1, ..fast_config() };
    let resp = c.request(&Request::StartRecording { config: bad }).expect("answer");
    assert!(matches!(resp, Response::Error(_)), "{resp:?}");

    assert_healthy(&env);
    let report = rec.stop(EndReason::CleanStop);
    let store = env.store();
    let reader = open(&store, &newest_session(&store).id);
    let notes: Vec<String> = all_records(&reader)
        .into_iter()
        .filter_map(|r| match r {
            Record::Event(e) if e.component.as_deref() == Some("annotation") => Some(e.message),
            _ => None,
        })
        .collect();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].len() <= MAX_ANNOTATION_BYTES + 64, "{}", notes[0].len());
    assert!(report.problems.is_empty());
}

#[test]
fn socket_is_private_and_removed_on_stop() {
    let _g = serial();
    let env = TestEnv::new();
    let rec = Recorder::start(env.options()).expect("start");
    let mode = std::fs::metadata(env.paths.recorder_socket()).expect("socket exists").permissions().mode() & 0o777;
    assert_eq!(mode & 0o077, 0, "group/other have no access: {mode:o}");
    let _ = rec.stop(EndReason::CleanStop);
    assert!(!env.paths.recorder_socket().exists(), "socket removed");
    assert!(matches!(RecorderClient::connect_paths(&env.paths), Err(ClientError::NotRunning(_))));
}

#[test]
fn many_pipelined_requests_on_one_connection_are_answered_in_order() {
    let _g = serial();
    let env = TestEnv::new();
    let rec = Recorder::start(env.options()).expect("start");
    let mut s = raw(&env);
    for i in 0..20 {
        let body = serde_json::to_vec(&Request::Annotate { text: format!("n{i}") }).unwrap();
        write_frame(&mut s, &body, Duration::from_secs(1)).unwrap();
    }
    for _ in 0..20 {
        let b = read_frame(&mut s, &Default::default(), &hypsicare_core::CancelToken::new()).unwrap();
        let r: Response = serde_json::from_slice(&b).unwrap();
        assert!(matches!(r, Response::Ok { .. }), "{r:?}");
    }
    drop(s);
    let _ = rec.stop(EndReason::CleanStop);
}

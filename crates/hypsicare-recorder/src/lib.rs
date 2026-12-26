//! `hypsicare-recorder`: the always-on recorder behind Hypsicare's persistent logging and crash investigation.
//!
//! The crate is a library plus the `hypsicared` binary. The daemon samples the machine at a configurable
//! interval, follows the journal and the kernel log, tracks service state changes, snapshots the hardware
//! inventory, and writes everything into one crash-tolerant session of `hypsicare-store`. It measures and
//! reports its own cost, degrades visibly when the disk is full instead of failing, and says so in the
//! recording when it could not record something (a [`Gap`](hypsicare_core::Record::Gap), a note, an event).
//! It never claims to know why a recording stopped: a session without an end marker is reported as exactly
//! that.
//!
//! # Layout
//!
//! | Module | Role |
//! |---|---|
//! | [`recorder`] | [`Recorder`](recorder::Recorder): starts the lock, the control socket and the session; the daemon's core |
//! | [`session`] | one recording session: the writer thread plus every producer feeding it |
//! | [`config`] | [`Settings`](config::Settings), the TOML file, live [`ConfigPatch`](config::ConfigPatch) |
//! | [`proto`], [`ipc`] | the control protocol (length-prefixed JSON) and the hardened socket server |
//! | [`client`] | [`RecorderClient`](client::RecorderClient), reconnecting client, daemon probe |
//! | [`spawn`] | detached start (`setsid`, log file) and the systemd **user** unit text |
//! | [`status`] | what `Status` reports, including previous unterminated sessions and self-measurement |
//! | [`clock`] | wall, boot and monotonic clocks and the suspend/stall detector (injectable) |
//! | [`events`], [`services`], [`inventory`], [`collectors`] | the producers |
//! | [`selfmeter`] | the recorder's own CPU, memory and write rates |
//! | [`once`], [`cli`] | `hypsicared --once` and the command line |
//! | [`lock`], [`signals`], [`error`] | single-instance lock, termination signals, error types |
//!
//! The daemon needs no init system: `hypsicared run` works in a terminal, `--detach` starts it in the
//! background, and [`spawn::systemd_user_unit`] produces a unit for those who prefer systemd.

#![deny(unsafe_code)]

pub mod cli;
pub mod client;
pub mod clock;
pub mod collectors;
pub mod config;
pub mod error;
pub mod events;
pub mod inventory;
pub mod ipc;
mod live;
pub mod lock;
mod logging;
pub mod once;
pub mod proto;
mod pump;
pub mod recorder;
pub mod selfmeter;
pub mod services;
pub mod session;
pub mod signals;
pub mod spawn;
pub mod status;
pub mod watchdog;
mod writer;

/// `1 record`, `3 records`: a number with the words that fit it.
pub(crate) fn counted<N: std::fmt::Display + PartialEq + From<u8>>(n: N, one: &str, many: &str) -> String {
    format!("{n} {}", if n == N::from(1) { one } else { many })
}

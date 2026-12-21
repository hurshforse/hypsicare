//! `hypsicare-sysmgmt`: Linux computer-management data for Hypsicare.
//!
//! | module | contents |
//! |---|---|
//! | [`events`] | unified event readers (journald, `/dev/kmsg`, log files, pstore) and the data-driven classifier |
//! | [`services`] | [`services::ServiceManager`], systemd via `systemctl`, OpenRC/runit/s6 read-only detection |
//! | [`devices`] | devices to drivers to modules to firmware, taint, conflicts, package updates |
//! | [`stability`] | boot timing, cross-boot findings with novelty, OS responsiveness probe |
//! | [`common`] | [`ProposedChange`], limits |
//!
//! Rules this crate follows (see `docs/ARCHITECTURE.md`): missing data is a `Reading::Unavailable` with a
//! reason, never zero; external tools run through `CommandRunner` with argv only; log text is untrusted
//! and never interpolated into commands; nothing here changes the system except
//! `services::ServiceManager::execute`, which only runs an action the caller built from an explicit,
//! user-approved request.

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod common;
pub mod devices;
pub mod events;
pub mod services;
pub mod stability;

pub use common::{MAX_MESSAGE_BYTES, ProposedChange};

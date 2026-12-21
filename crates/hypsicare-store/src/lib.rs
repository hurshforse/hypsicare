//! `hypsicare-store`: the on-disk session store (`docs/ARCHITECTURE.md` section 4).
//!
//! A *session* is a directory of append-only *segments*. Each segment is a header followed by
//! CRC-protected frames holding [`hypsicare_core::Record`]s encoded as JSON (self-describing, so records
//! written by newer versions survive). The crate provides:
//!
//! | piece | what it does |
//! |---|---|
//! | [`SessionWriter`] | single appender (advisory lock), checkpoints with `fdatasync`, rotation, metric-table re-emission, torn-tail recovery, degradation to events-only on low disk / caps / `ENOSPC`, overhead counters |
//! | [`Store`] | list sessions with metadata, open readers, pin/unpin, retention by age and size |
//! | [`SessionReader`] | read-only; safe beside a live writer and after a killed one; time-range iteration, metric series with downsampling, event queries with stable cursors, tests, inventories, gaps, boot ids |
//! | [`mod@format`] | the byte-level format and the recovering [`format::FrameScanner`] |
//! | [`io`] | file-system traits plus [`io::testing`] fault injection |
//!
//! Design rules, in short: the data is the truth, sidecar indexes are rebuildable hints; readers never
//! write; missing data is reported (`torn_bytes`, gaps, unavailable buckets), never invented; a full disk
//! degrades recording, it never crashes the recorder.

#![forbid(unsafe_code)]

mod error;
pub mod format;
mod index;
mod info;
pub mod io;
mod layout;
mod overhead;
mod reader;
mod segment;
mod series;
mod store;
mod writer;

pub use error::{Result, StoreError, is_disk_full};
pub use format::{KindSet, RecordKind};
pub use info::{RecordPos, RecoveryReport, SessionInfo, SessionState};
pub use layout::SessionMeta;
pub use overhead::WriterStats;
pub use reader::{
    EventPage, EventQuery, GapInfo, MAX_PAGE, MetricTable, Order, RecordIter, Scan, SessionReader, SessionStartInfo,
    StoredEvent, StoredInventory, StoredRecord, TestRunInfo,
};
pub use series::{Bucket, BucketStats, BucketStatus, MAX_BUCKETS, Series};
pub use store::{RemovalReason, RemovedSession, RetentionPolicy, RetentionReport, Store};
pub use writer::{
    AppendOutcome, DEGRADE_NOTE_EVENTS_ONLY, DEGRADE_NOTE_STOPPED, DegradeReason, FinishReport, NewSession,
    SessionWriter, WriterConfig, WriterMode, is_degrade_note,
};

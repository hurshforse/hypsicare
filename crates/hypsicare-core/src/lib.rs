//! `hypsicare-core`: the shared types, traits and helpers every Hypsicare crate builds on.
//!
//! This crate is the contract of `docs/ARCHITECTURE.md` section 3 in code. It does no I/O beyond what
//! `std` offers (plus two clock/uid syscalls through `rustix`), contains no `unsafe`, and spawns threads
//! only inside [`command::RealCommandRunner`].
//!
//! # Module map
//!
//! | module | contents |
//! |---|---|
//! | [`availability`] | [`Reading`], [`Unavailable`], [`Missing`]: the "no value is never zero" rule |
//! | [`time`] | [`Timestamp`] (wall + boot clocks), [`BootId`], [`SessionId`], [`TimeRange`] |
//! | [`metrics`] | [`MetricId`], [`Unit`], [`MetricDesc`], [`Sample`], [`Stats`], [`StatsAccumulator`] |
//! | [`event`] | [`Severity`], [`EventSource`], [`EventTag`], [`EventOrigin`], [`Event`], [`EventFilter`] |
//! | [`finding`] | [`Confidence`], [`Evidence`], [`Finding`], [`Novelty`] |
//! | [`testing`] | test specs/results/verdicts, [`TestSink`], [`DiagnosticTest`], fault-injection gate |
//! | [`cancel`] | [`CancelToken`] (children, deadlines, cancellable sleep) |
//! | [`record`] | [`Record`] (what the store persists), [`HostIdent`], [`RecorderConfig`], [`EndReason`], [`Opaque`] |
//! | [`sysroot`] | [`SysRoot`]: fixture-able `/proc` `/sys` `/etc` access returning [`Reading`] |
//! | [`command`] | [`CommandRunner`] trait, [`RealCommandRunner`], [`ScriptedCommandRunner`] fake |
//! | [`paths`] | [`Paths`]: XDG locations with the `HYPSICARE_HOME` override |
//! | [`queue`] | [`live_channel`] (drop-oldest) and [`lag_channel`] (back-pressure) bounded queues |
//! | [`redact`] | [`Redactor`] with stable placeholders and per-category counts |
//!
//! # Conventions for downstream crates
//!
//! * Measurements are [`Reading<T>`]. Never convert a missing reading to a number.
//! * Read kernel files through a [`SysRoot`], run tools through a [`CommandRunner`]; then tests can use
//!   fixture trees and scripted commands.
//! * Long operations take a `&CancelToken` and poll it at least every 100 ms.
//! * Cross-thread traffic uses [`queue`] (live-view data drops oldest, recorder-bound data back-pressures).
//! * Everything text-like that came from the system or from logs is untrusted; run it through a
//!   [`Redactor`] before it leaves the machine.
//! * Persisted enums carry an `Unknown` variant; handle it (usually "show as unknown"). Unit-variant enums
//!   (`Unavailable`, `EventTag`, `Unit`, ...) decode *any* unrecognised value, including one a newer version
//!   wrote with data, as `Unknown`. [`Verdict`] and [`Record`] keep the raw value in `Unknown { .. }` and
//!   serialize it back unchanged, so a newer `TestFinished` verdict never turns into a fake "interrupted
//!   test". A known variant with a malformed body is still a decode error (corruption): the store should
//!   skip that frame and count it, not abort.
//! * The store's encoding **must be self-describing** (JSON, CBOR, named MessagePack): the forward-compat
//!   decoders go through a generic value. A positional format such as bincode or postcard cannot be used
//!   for [`Record`] without explicit versioning.
//! * Floats: a [`Reading`] holding NaN/inf serializes as `Unavailable(Error)`; plain float fields (scores,
//!   progress metrics, limits, statistics) are written as `"NaN"`/`"inf"`/`"-inf"` strings, never as `null`,
//!   so one bad value cannot make a whole record undecodable.
//! * [`SessionId`] and [`BootId`] validate on decode *and* encode.

#![forbid(unsafe_code)]

pub mod availability;
pub mod cancel;
pub mod command;
pub(crate) mod compat;
pub mod event;
pub mod finding;
pub mod metrics;
pub mod paths;
pub mod queue;
pub mod record;
pub mod redact;
pub mod sysroot;
pub mod testing;
pub mod time;

pub use availability::{Missing, Reading, Unavailable};
pub use cancel::{CancelReason, CancelToken, Cancelled};
pub use command::{
    CallObserver, CommandOutput, CommandRunner, CommandSpec, ExitInfo, RealCommandRunner, ScriptedCallback,
    ScriptedCommandRunner, ScriptedResponse,
};
pub use event::{
    ANNOTATION_COMPONENT, ANNOTATION_ORIGIN_KIND, Event, EventFilter, EventOrigin, EventSource, EventTag, Severity,
};
pub use finding::{Confidence, Evidence, Finding, Novelty};
pub use metrics::{MetricDesc, MetricId, Sample, Stats, StatsAccumulator, Unit, fnv1a64};
pub use paths::{Paths, PathsError};
pub use queue::{
    Disconnected, LagReceiver, LagSender, LiveReceiver, LiveSender, QueueStats, SendError, lag_channel, live_channel,
};
pub use record::{EndReason, HostIdent, Opaque, Record, RecorderConfig};
pub use redact::{IpPolicy, RedactionCategory, RedactionContext, RedactionCounts, Redactor};
pub use sysroot::SysRoot;
pub use testing::{
    CollectingSink, Coverage, DiagnosticTest, FAULT_INJECTION_ENV, FAULT_INJECTION_NOTE, FAULT_INJECTION_PARAM,
    FaultInjection, FaultInjectionError, FaultInjector, FaultKind, GPU_LIMIT_NOT_ENFORCED, NullSink, ResourceBudget,
    SCENE_REVISION_NOTE, Score, StopConditions, TestKind, TestMismatch, TestProgress, TestResult, TestRunId, TestSink,
    TestSpec, VIEW_MOVED_NOTE, Verdict, says_limit_not_enforced, scene_revision, view_was_moved,
};
pub use time::{BootId, SessionId, TimeRange, Timestamp};

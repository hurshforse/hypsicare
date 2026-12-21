//! Findings: [`Confidence`], [`Evidence`], [`Finding`], [`Novelty`].

use crate::event::{EventOrigin, Severity};
use crate::metrics::MetricId;
use crate::testing::TestRunId;
use crate::time::TimeRange;
use serde::{Deserialize, Serialize};

/// How sure we are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub enum Confidence {
    /// Established by a deterministic check or an unambiguous record.
    Verified,
    /// Evidence points this way but alternatives remain.
    Suspected,
    /// Weak or conflicting evidence.
    Uncertain,
    /// A level written by a newer version.
    #[serde(other)]
    Unknown,
}
crate::compat::lenient_unit_enum!(Confidence);

/// Whether something is new for this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub enum Novelty {
    /// Background noise seen in earlier boots at a similar rate.
    Routine,
    /// First seen.
    New,
    /// Seen before and recurring.
    Repeated,
    /// Occurred close to an incident.
    NearIncident,
    /// A value written by a newer version.
    #[serde(other)]
    Unknown,
}
crate::compat::lenient_unit_enum!(Novelty);

/// A pointer to the data supporting a finding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    /// What this evidence shows.
    pub description: String,
    /// Events that support it.
    pub events: Vec<EventOrigin>,
    /// Metric windows that support it.
    pub metrics: Vec<(MetricId, TimeRange)>,
    /// A test run that supports it.
    pub test: Option<TestRunId>,
}

/// An analysis conclusion with its evidence and its gaps.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Finding {
    /// Stable id for the finding kind/instance.
    pub id: String,
    /// Short title.
    pub title: String,
    /// Confidence.
    pub confidence: Confidence,
    /// Severity.
    pub severity: Severity,
    /// Explanation.
    pub summary: String,
    /// Supporting evidence.
    pub evidence: Vec<Evidence>,
    /// What data was missing or inconclusive.
    pub missing: Vec<String>,
    /// Targeted tests that would narrow it down.
    pub next_tests: Vec<String>,
    /// Routine / new / repeated / near-incident.
    pub novelty: Novelty,
}

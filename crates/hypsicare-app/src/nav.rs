//! Navigation model: views, rail groups, shortcuts and badges (`docs/UI_DESIGN.md` section 4).

use hypsicare_core::{EventOrigin, MetricId, SessionId, TestRunId, TimeRange};
use serde::{Deserialize, Serialize};

/// Every view of the application. The order of [`ViewId::ALL`] is the order of the rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ViewId {
    /// Live cards, top processes, recent events.
    Overview,
    /// Process table.
    Processes,
    /// Hardware inventory.
    Hardware,
    /// Stress and stability tests.
    Stability,
    /// The Hypsi Bench GPU benchmark.
    MooseBench,
    /// Results of all tests.
    Results,
    /// Storage devices and health.
    Storage,
    /// Motherboard sensors and hardware error sources.
    Board,
    /// Devices and drivers.
    Devices,
    /// systemd units.
    Services,
    /// Unified event log.
    Events,
    /// OS stability findings.
    OsStability,
    /// Network health.
    Network,
    /// Time-aligned investigation surface.
    Timeline,
    /// The previous recording.
    PreviousRun,
    /// Incident report.
    Incident,
    /// AI sharing control.
    AiAccess,
    /// Markdown export.
    Export,
    /// Settings.
    Settings,
}

impl ViewId {
    /// Whether the view has a search or filter field of its own that takes `Ctrl+F` (Processes, Services, Devices,
    /// Events, Results, AI access). Elsewhere `Ctrl+F` goes to the top-bar box, if the view has one (see
    /// [`crate::views::View::accepts_global_search`]). The top-bar box and the field of the view hold the
    /// same text.
    #[must_use]
    pub fn has_own_search_field(self) -> bool {
        matches!(self, Self::Processes | Self::Services | Self::Devices | Self::Events | Self::Results | Self::AiAccess)
    }

    /// Whether the view shows the time range of the top bar; elsewhere the range selector is left out.
    #[must_use]
    pub fn follows_range(self) -> bool {
        matches!(self, Self::Overview | Self::Board | Self::Stability)
    }

    /// All views in rail order.
    pub const ALL: [ViewId; 19] = [
        Self::Overview,
        Self::Processes,
        Self::Hardware,
        Self::Stability,
        Self::MooseBench,
        Self::Results,
        Self::Storage,
        Self::Board,
        Self::Devices,
        Self::Services,
        Self::Events,
        Self::OsStability,
        Self::Network,
        Self::Timeline,
        Self::PreviousRun,
        Self::Incident,
        Self::AiAccess,
        Self::Export,
        Self::Settings,
    ];

    /// The title shown in the rail and as the page title.
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Processes => "Processes",
            Self::Hardware => "Hardware",
            Self::Stability => "Stability",
            Self::MooseBench => "Hypsi Bench",
            Self::Results => "Results",
            Self::Storage => "Storage",
            Self::Board => "Board",
            Self::Devices => "Devices",
            Self::Services => "Services",
            Self::Events => "Events",
            Self::OsStability => "OS stability",
            Self::Network => "Network",
            Self::Timeline => "Timeline",
            Self::PreviousRun => "Previous run",
            Self::Incident => "Incident",
            Self::AiAccess => "AI access",
            Self::Export => "Export",
            Self::Settings => "Settings",
        }
    }

    /// Stable machine name used by `--view`, for example `moose_bench`.
    #[must_use]
    pub fn slug(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Processes => "processes",
            Self::Hardware => "hardware",
            Self::Stability => "stability",
            Self::MooseBench => "moose_bench",
            Self::Results => "results",
            Self::Storage => "storage",
            Self::Board => "board",
            Self::Devices => "devices",
            Self::Services => "services",
            Self::Events => "events",
            Self::OsStability => "os_stability",
            Self::Network => "network",
            Self::Timeline => "timeline",
            Self::PreviousRun => "previous_run",
            Self::Incident => "incident",
            Self::AiAccess => "ai_access",
            Self::Export => "export",
            Self::Settings => "settings",
        }
    }

    /// Parses a slug or a title, ignoring case and treating `-`, `_` and space alike.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        let norm = |t: &str| t.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        let want = norm(s);
        Self::ALL.into_iter().find(|v| norm(v.slug()) == want || norm(v.title()) == want)
    }

    /// One sentence from the design document saying what the view is for (used by the placeholder).
    #[must_use]
    pub fn summary(self) -> &'static str {
        match self {
            Self::Overview => "Six live cards, top processes and recent notable events.",
            Self::Processes => {
                "Searchable process tree with CPU, memory, GPU, disk and network per process. Read-only."
            }
            Self::Hardware => "Inventory as collapsible sections, driver details, snapshots and comparison.",
            Self::Stability => "Component checklist, presets, estimates and the live run panel.",
            Self::MooseBench => "The Hypsi Bench preview, presets, modes and result card.",
            Self::Results => "All test results across sessions, with comparison of two results.",
            Self::Storage => "Device tree, SMART/NVMe health, self-tests. Hypsicare never writes to raw devices.",
            Self::Board => "Grouped sensors with mapping confidence, EDAC, PCIe AER and machine checks.",
            Self::Devices => "Devices with driver, module, firmware and state; evidence and proposed changes.",
            Self::Services => "systemd units with filters, detail and confirmed start/stop actions.",
            Self::Events => "Unified, virtualised event log with filters, density strip and detail drawer.",
            Self::OsStability => "Findings grouped by novelty, plus the responsiveness probe.",
            Self::Network => "Interface cards, routes, connections and the guided test.",
            Self::Timeline => "Stacked time-aligned lanes with zoom, pan and range selection.",
            Self::PreviousRun => "What the last unterminated recording shows, without claiming a crash.",
            Self::Incident => "The four questions with evidence chips and suggested next tests.",
            Self::AiAccess => "Sharing status, grant wizard, connection help and the MCP audit table.",
            Self::Export => "Export the selection or everything retained, locally, after a preview.",
            Self::Settings => "Recorder, UI, tests, privacy, paths and about.",
        }
    }

    /// The rail group of this view.
    #[must_use]
    pub fn group(self) -> RailGroup {
        RailGroup::ALL.into_iter().find(|g| g.items().contains(&self)).unwrap_or(RailGroup::Settings)
    }
}

/// A rail group. `Settings` is the unnamed last group below the separator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RailGroup {
    /// MONITOR.
    Monitor,
    /// TEST.
    Test,
    /// HEALTH.
    Health,
    /// SYSTEM.
    System,
    /// NETWORK.
    Network,
    /// INVESTIGATE.
    Investigate,
    /// SHARE.
    Share,
    /// Settings (below the separator, no heading).
    Settings,
}

impl RailGroup {
    /// All groups in rail order; `Ctrl+1` to `Ctrl+8` select them.
    pub const ALL: [RailGroup; 8] = [
        Self::Monitor,
        Self::Test,
        Self::Health,
        Self::System,
        Self::Network,
        Self::Investigate,
        Self::Share,
        Self::Settings,
    ];

    /// The heading shown above the group (empty for the settings group).
    #[must_use]
    pub fn heading(self) -> &'static str {
        match self {
            Self::Monitor => "MONITOR",
            Self::Test => "TEST",
            Self::Health => "HEALTH",
            Self::System => "SYSTEM",
            Self::Network => "NETWORK",
            Self::Investigate => "INVESTIGATE",
            Self::Share => "SHARE",
            Self::Settings => "",
        }
    }

    /// The items of the group in order.
    #[must_use]
    pub fn items(self) -> &'static [ViewId] {
        match self {
            Self::Monitor => &[ViewId::Overview, ViewId::Processes, ViewId::Hardware],
            Self::Test => &[ViewId::Stability, ViewId::MooseBench, ViewId::Results],
            Self::Health => &[ViewId::Storage, ViewId::Board],
            Self::System => &[ViewId::Devices, ViewId::Services, ViewId::Events, ViewId::OsStability],
            Self::Network => &[ViewId::Network],
            Self::Investigate => &[ViewId::Timeline, ViewId::PreviousRun, ViewId::Incident],
            Self::Share => &[ViewId::AiAccess, ViewId::Export],
            Self::Settings => &[ViewId::Settings],
        }
    }
}

/// A badge on a rail item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Badge {
    /// Red dot: verified errors.
    Errors,
    /// Amber dot: suspected findings.
    Suspected,
    /// A number, for example failed units.
    Count(u32),
}

/// Where an evidence link points: an event or a metric window.
#[derive(Debug, Clone, PartialEq)]
pub enum EvidenceTarget {
    /// One event, identified by its origin locator.
    Event(EventOrigin),
    /// A metric over a time window.
    Metric {
        /// The metric.
        metric: MetricId,
        /// The window.
        range: TimeRange,
    },
    /// A stored session.
    Session(SessionId),
    /// A whole view.
    View(ViewId),
    /// A time window of a recording in the Timeline, optionally with the event that matters in it. A
    /// `session` of `None` means the recording the Timeline is showing.
    Timeline {
        /// The recording, or `None` for the one on screen.
        session: Option<SessionId>,
        /// The window to select and zoom to.
        range: TimeRange,
        /// The event to point at inside the window, if one prompted the link.
        origin: Option<EventOrigin>,
    },
    /// One test run: Results opens with it picked.
    TestRun(TestRunId),
    /// One systemd unit by name (`nvidia-persistenced.service`): Services opens with it searched.
    Unit(String),
}

impl EvidenceTarget {
    /// The view that shows this target.
    #[must_use]
    pub fn view(&self) -> ViewId {
        match self {
            Self::Event(_) => ViewId::Events,
            Self::Metric { .. } => ViewId::Timeline,
            Self::Session(_) => ViewId::PreviousRun,
            Self::View(v) => *v,
            Self::Timeline { .. } => ViewId::Timeline,
            Self::TestRun(_) => ViewId::Results,
            Self::Unit(_) => ViewId::Services,
        }
    }
}

/// An action triggered by a keyboard shortcut (see [`crate::state::shortcut_action`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutAction {
    /// `Ctrl+1` to `Ctrl+8`: go to a rail group.
    Group(usize),
    /// `Ctrl+R`: start or stop recording.
    ToggleRecording,
    /// `Esc`: close dialogs.
    CloseDialogs,
    /// `Ctrl+F`: focus the search box.
    FocusSearch,
    /// `Ctrl+.`: stop all tests.
    StopAllTests,
    /// `Ctrl++` or `Ctrl+=`: larger interface.
    ZoomIn,
    /// `Ctrl+-`: smaller interface.
    ZoomOut,
    /// `Ctrl+0`: automatic interface size.
    ZoomReset,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn rail_groups_cover_every_view_exactly_once_in_order() {
        let from_groups: Vec<ViewId> = RailGroup::ALL.iter().flat_map(|g| g.items().iter().copied()).collect();
        assert_eq!(from_groups, ViewId::ALL.to_vec());
        let unique: HashSet<_> = from_groups.iter().collect();
        assert_eq!(unique.len(), 19);
    }

    #[test]
    fn slugs_and_titles_parse_back() {
        for v in ViewId::ALL {
            assert_eq!(ViewId::parse(v.slug()), Some(v));
            assert_eq!(ViewId::parse(v.title()), Some(v));
            assert_eq!(ViewId::parse(&v.slug().to_uppercase().replace('_', "-")), Some(v));
        }
        assert_eq!(ViewId::parse("nope"), None);
    }

    #[test]
    fn group_headings_match_the_design() {
        let h: Vec<_> = RailGroup::ALL.iter().map(|g| g.heading()).collect();
        assert_eq!(h, ["MONITOR", "TEST", "HEALTH", "SYSTEM", "NETWORK", "INVESTIGATE", "SHARE", ""]);
        assert_eq!(ViewId::Events.group(), RailGroup::System);
    }
}

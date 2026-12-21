//! Reusable widgets of the application shell.
//!
//! Everything a view needs to draw honest data lives here:
//!
//! * [`reading_label`] / [`reading_value`] / [`state_label`]: the data-state vocabulary (`value`,
//!   `not present`, `unsupported`, `needs permission`, `<tool> not available`, `waiting`, `gap`, `asleep`,
//!   `read failed`) with painter-drawn glyphs, colours and tooltips (module [`reading`]).
//! * [`verdict_chip`], [`confidence_chip`], [`severity_dot`], [`stat_line`], [`evidence_link`] (module [`chips`]).
//! * [`TimeGraph`]: gap-aware time series with brush, zoom and synchronised axes (module [`graph`]).
//! * [`MetricCard`]: big value, sparkline, min/avg/max and secondary readings (module [`metric_card`]).
//! * [`VirtualTable`]: sortable, filterable table that renders only visible rows (module [`table`]).
//! * [`ConfirmRequest`] and [`confirm_dialog`]: the confirmation every system-changing action goes through.
//! * [`Toasts`]: the notification area.

pub mod chips;
pub mod confirm;
pub mod glyph;
pub mod graph;
pub mod layout;
pub mod metric_card;
pub mod reading;
pub mod table;
pub mod toast;

pub use chips::{
    caption, chip, confidence_chip, evidence_link, page_title, sanitize_inline, section_heading, severity_dot,
    stat_line, verdict_chip, verdict_text,
};
pub use confirm::{ConfirmRequest, ConfirmState, PasswordPrompt, confirm_dialog};
pub use glyph::{Glyph, glyph, paint_glyph};
pub use graph::{GraphPoint, GraphResponse, GraphSeries, TimeGraph, XLabels, YAxis};
pub use layout::{card, dim, split_right};
pub use metric_card::{MetricCard, Secondary};
pub use reading::{
    DataState, StateHints, StateText, describe_missing, reading_label, reading_text, reading_value, state_label,
};
pub use table::{Column, TableState, VirtualTable};
pub use toast::{Toast, ToastLevel, Toasts};

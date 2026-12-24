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
//! * [`page_header`], [`master_detail`], [`card_grid`], [`primary_button`], [`WidthClass`]: the layout helpers
//!   that adapt a view to its width (module [`layout`]).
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
pub(crate) mod row_keys;
pub use row_keys::cursor_row_in_sight;
pub mod table;
pub mod toast;

pub use chips::{
    caption, chip, confidence_chip, evidence_link, page_title, sanitize_inline, section_heading, severity_dot,
    stat_line, verdict_chip, verdict_text,
};
pub use confirm::{ConfirmRequest, ConfirmState, PasswordPrompt, confirm_dialog};
pub use glyph::{Glyph, glyph, icon_button, paint_glyph};
pub use graph::{GraphPoint, GraphResponse, GraphSeries, TimeGraph, XLabels, YAxis};
pub use layout::{
    DetailCtl, MasterDetail, Pane, WidthClass, card, card_grid, columns_for, dim, loading, mark_selected,
    master_detail, open_details, page_header, page_scroll, primary_button, primary_button_enabled, prose,
    selectable_label, selectable_value, selected_row_mark, split_right, summary_line, text_measure, text_width,
};
pub use metric_card::{MetricCard, Secondary};
pub use reading::{
    DataState, StateHints, StateText, describe_missing, reading_label, reading_text, reading_value, state_label,
};
pub use table::{Column, TableState, VirtualTable};
pub use toast::{Toast, ToastLevel, Toasts};

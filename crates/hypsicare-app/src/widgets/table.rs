//! A virtualised table for 100k+ rows with sorting and a text filter.
//!
//! Only the rows in view are laid out ([`egui_extras::TableBuilder`] row virtualisation). Sorting and
//! filtering run over an index vector that is rebuilt only when the rows, the filter or the sort change,
//! never per frame. The filter matches every whitespace-separated word, case-insensitively, against a
//! per-row search string computed once in [`VirtualTable::set_rows`].

use crate::theme;
use egui::{Align, Layout, RichText, Sense, Ui};
use egui_extras::{Column as XColumn, TableBuilder};
use std::cmp::Ordering;

/// One column.
pub struct Column<R> {
    /// Header text.
    pub title: &'static str,
    /// Initial width in points.
    pub width: f32,
    /// How to compare two rows for sorting; `None` makes the column unsortable.
    pub cmp: Option<fn(&R, &R) -> Ordering>,
    /// Draws the cell.
    pub cell: fn(&mut Ui, &R),
    /// Right-align the header and cell (numbers).
    pub right: bool,
}

/// How far the columns may shrink to fit a narrow area (they truncate their text), at the very least. With
/// more columns than this leaves room for, the table is still wider than its area.
const MIN_SCALE: f32 = 0.2;

/// Width the last column keeps at least.
const LAST_COLUMN_MIN: f32 = 40.0;

/// The factor (`MIN_SCALE` to 1) the initial column widths are multiplied by so the columns fit `available` points
/// with `gap` between them. A table wider than its area would be cut off at the edge (the table clips, it
/// does not scroll sideways); narrower columns truncate their text instead.
fn width_scale<R>(columns: &[Column<R>], available: f32, gap: f32) -> f32 {
    let Some((_, head)) = columns.split_last() else { return 1.0 };
    let wanted: f32 = head.iter().map(|c| c.width).sum();
    let room = available - gap * columns.len() as f32 - LAST_COLUMN_MIN;
    if !room.is_finite() || wanted <= 0.0 || wanted <= room { 1.0 } else { (room / wanted).clamp(MIN_SCALE, 1.0) }
}

/// What the cached filtered and sorted index vector was built from: row generation, filter text, sort.
type ViewKey = (u64, String, Option<(usize, bool)>);

/// The state the caller keeps between frames.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TableState {
    /// The filter text.
    pub filter: String,
    /// Sorted column and direction (`true` = ascending).
    pub sort: Option<(usize, bool)>,
    /// The selected row (index into the rows given to [`VirtualTable::set_rows`]).
    pub selected: Option<usize>,
}

/// What a table frame reports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableResponse {
    /// The row clicked this frame (index into the source rows).
    pub clicked: Option<usize>,
    /// How many rows were laid out this frame.
    pub rendered_rows: usize,
}

/// The table.
pub struct VirtualTable<R> {
    columns: Vec<Column<R>>,
    rows: Vec<R>,
    haystack: Vec<String>,
    search_text: fn(&R) -> String,
    version: u64,
    view: Vec<usize>,
    view_key: Option<ViewKey>,
    row_height: f32,
}

impl<R> VirtualTable<R> {
    /// A table with `columns`; `search_text` returns the text the filter matches for a row.
    #[must_use]
    pub fn new(columns: Vec<Column<R>>, search_text: fn(&R) -> String) -> Self {
        Self {
            columns,
            rows: Vec::new(),
            haystack: Vec::new(),
            search_text,
            version: 0,
            view: Vec::new(),
            view_key: None,
            row_height: 20.0,
        }
    }

    /// Replaces the rows.
    pub fn set_rows(&mut self, rows: Vec<R>) {
        self.haystack = rows.iter().map(|r| (self.search_text)(r).to_lowercase()).collect();
        self.rows = rows;
        self.version += 1;
    }

    /// Total rows.
    #[must_use]
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// `true` when there are no rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Rows that match the current filter (valid after [`VirtualTable::show`] or [`VirtualTable::refresh_view`]).
    #[must_use]
    pub fn visible_len(&self) -> usize {
        self.view.len()
    }

    /// A source row.
    #[must_use]
    pub fn row(&self, i: usize) -> Option<&R> {
        self.rows.get(i)
    }

    /// Source indices of the visible rows in display order.
    #[must_use]
    pub fn view_indices(&self) -> &[usize] {
        &self.view
    }

    /// Rebuilds the filtered and sorted index vector if anything changed.
    pub fn refresh_view(&mut self, state: &TableState) {
        let key = (self.version, state.filter.clone(), state.sort);
        if self.view_key.as_ref() == Some(&key) {
            return;
        }
        let words: Vec<String> = state.filter.to_lowercase().split_whitespace().map(str::to_string).collect();
        let mut view: Vec<usize> = if words.is_empty() {
            (0..self.rows.len()).collect()
        } else {
            (0..self.rows.len()).filter(|&i| words.iter().all(|w| self.haystack[i].contains(w.as_str()))).collect()
        };
        if let Some((col, asc)) = state.sort
            && let Some(cmp) = self.columns.get(col).and_then(|c| c.cmp)
        {
            view.sort_by(|&a, &b| {
                let o = cmp(&self.rows[a], &self.rows[b]);
                if asc { o } else { o.reverse() }
            });
        }
        self.view = view;
        self.view_key = Some(key);
    }

    /// Row height in points.
    #[must_use]
    pub fn with_row_height(mut self, h: f32) -> Self {
        self.row_height = h;
        self
    }

    /// Draws the table into the remaining space of `ui` (it scrolls itself).
    pub fn show(
        &mut self,
        ui: &mut Ui,
        id: impl std::hash::Hash + std::fmt::Debug,
        state: &mut TableState,
    ) -> TableResponse {
        self.refresh_view(state);
        let t = theme::current(ui.ctx()).tokens;
        let mut out = TableResponse::default();
        // Selectable label text would swallow the click that picks a row; restored below.
        let selectable = ui.style().interaction.selectable_labels;
        ui.style_mut().interaction.selectable_labels = false;
        let scale = width_scale(&self.columns, ui.available_width(), ui.spacing().item_spacing.x);
        // The scale is part of the id: the table keeps the widths it first saw, and widths remembered from a
        // wider window would run out of the narrow one.
        let bucket = (scale * 20.0).round() as i32;
        let mut builder = TableBuilder::new(ui)
            .id_salt((id, bucket))
            .striped(true)
            .resizable(true)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center));
        for (i, c) in self.columns.iter().enumerate() {
            builder = if i + 1 == self.columns.len() {
                builder.column(XColumn::remainder().at_least(40.0).clip(true))
            } else {
                builder.column(XColumn::initial((c.width * scale).max(30.0)).at_least(30.0).clip(true))
            };
        }
        let columns = &self.columns;
        let rows = &self.rows;
        let view = &self.view;
        let row_h = self.row_height;
        builder
            .header(row_h + 4.0, |mut header| {
                for (i, c) in columns.iter().enumerate() {
                    header.col(|ui| {
                        let arrow = match state.sort {
                            Some((s, true)) if s == i => " (asc)",
                            Some((s, false)) if s == i => " (desc)",
                            _ => "",
                        };
                        let text = RichText::new(format!("{}{arrow}", c.title)).strong().color(t.text_dim);
                        let r =
                            if c.cmp.is_some() { ui.add(egui::Button::new(text).frame(false)) } else { ui.label(text) };
                        if c.cmp.is_some() && r.clicked() {
                            state.sort = match state.sort {
                                Some((s, true)) if s == i => Some((i, false)),
                                Some((s, false)) if s == i => None,
                                _ => Some((i, true)),
                            };
                        }
                    });
                }
            })
            .body(|body| {
                body.rows(row_h, view.len(), |mut row| {
                    let src = view[row.index()];
                    out.rendered_rows += 1;
                    row.set_selected(state.selected == Some(src));
                    for c in columns {
                        row.col(|ui| {
                            if c.right {
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| (c.cell)(ui, &rows[src]));
                            } else {
                                (c.cell)(ui, &rows[src]);
                            }
                        });
                    }
                    if row.response().clicked() {
                        state.selected = Some(src);
                        out.clicked = Some(src);
                    }
                });
            });
        ui.style_mut().interaction.selectable_labels = selectable;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! { static CELLS: Cell<usize> = const { Cell::new(0) }; }

    struct Row {
        name: String,
        n: u64,
    }

    fn table(n: usize) -> VirtualTable<Row> {
        let mut t = VirtualTable::new(
            vec![
                Column {
                    title: "Name",
                    width: 120.0,
                    cmp: Some(|a: &Row, b: &Row| a.name.cmp(&b.name)),
                    cell: |ui: &mut Ui, r: &Row| {
                        CELLS.with(|c| c.set(c.get() + 1));
                        ui.label(&r.name);
                    },
                    right: false,
                },
                Column {
                    title: "N",
                    width: 60.0,
                    cmp: Some(|a: &Row, b: &Row| a.n.cmp(&b.n)),
                    cell: |ui: &mut Ui, r: &Row| {
                        ui.label(r.n.to_string());
                    },
                    right: true,
                },
            ],
            |r| format!("{} {}", r.name, r.n),
        );
        t.set_rows((0..n).map(|i| Row { name: format!("proc-{i}"), n: (i as u64 * 7919) % 100_003 }).collect());
        t
    }

    #[test]
    fn columns_are_narrowed_to_fit_a_narrow_area_and_never_widened() {
        let t = table(1);
        assert_eq!(width_scale(&t.columns, 2000.0, 8.0), 1.0, "plenty of room: initial widths stay");
        let narrow = width_scale(&t.columns, 150.0, 8.0);
        assert!((0.5..1.0).contains(&narrow), "{narrow}");
        assert_eq!(width_scale(&t.columns, 0.0, 8.0), MIN_SCALE, "never below the minimum");
        assert_eq!(width_scale(&t.columns, f32::NAN, 8.0), 1.0);
        assert_eq!(width_scale::<Row>(&[], 100.0, 8.0), 1.0);
    }

    #[test]
    fn filter_matches_all_words_case_insensitively() {
        let mut t = table(1000);
        let mut st = TableState { filter: "PROC-12 7".into(), ..Default::default() };
        t.refresh_view(&st);
        assert!(t.visible_len() > 0 && t.visible_len() < 1000);
        for &i in t.view_indices() {
            let h = format!("proc-{i} ").to_lowercase();
            assert!(h.contains("proc-12"));
        }
        st.filter.clear();
        t.refresh_view(&st);
        assert_eq!(t.visible_len(), 1000);
    }

    #[test]
    fn sorting_orders_the_view_and_flips() {
        let mut t = table(500);
        let mut st = TableState { sort: Some((1, true)), ..Default::default() };
        t.refresh_view(&st);
        let ns: Vec<u64> = t.view_indices().iter().map(|&i| t.row(i).map(|r| r.n).unwrap_or(0)).collect();
        assert!(ns.windows(2).all(|w| w[0] <= w[1]));
        st.sort = Some((1, false));
        t.refresh_view(&st);
        let ns: Vec<u64> = t.view_indices().iter().map(|&i| t.row(i).map(|r| r.n).unwrap_or(0)).collect();
        assert!(ns.windows(2).all(|w| w[0] >= w[1]));
    }

    #[test]
    fn view_is_not_rebuilt_while_nothing_changes() {
        let mut t = table(100);
        let st = TableState::default();
        t.refresh_view(&st);
        let p = t.view_indices().as_ptr();
        t.refresh_view(&st);
        assert_eq!(p, t.view_indices().as_ptr());
        t.set_rows(vec![]);
        t.refresh_view(&st);
        assert_eq!(t.visible_len(), 0);
    }

    #[test]
    fn a_table_of_200k_rows_lays_out_only_the_visible_ones() {
        let mut t = table(200_000);
        let mut st = TableState::default();
        let mut shown = 0;
        let mut h = egui_kittest::Harness::builder().with_size(egui::vec2(500.0, 300.0)).build_ui(|ui| {
            let r = t.show(ui, "big", &mut st);
            shown = r.rendered_rows;
        });
        h.run_steps(2);
        drop(h);
        assert!(shown > 0 && shown < 40, "laid out {shown} rows");
        assert_eq!(t.visible_len(), 200_000);
    }
}

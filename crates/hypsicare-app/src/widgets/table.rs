//! A virtualised table for 100k+ rows with sorting and a text filter.
//!
//! Only the rows in view are laid out ([`egui_extras::TableBuilder`] row virtualisation). Sorting and
//! filtering run over an index vector that is rebuilt only when the rows, the filter or the sort change,
//! never per frame. The filter matches every whitespace-separated word, case-insensitively, against a
//! per-row search string computed once in [`VirtualTable::set_rows`].

use crate::theme;
use crate::widgets::row_keys;
use egui::{Align, Color32, Layout, RichText, Sense, Stroke, Ui};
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

/// Width of the narrowest column.
const MIN_COLUMN: f32 = 30.0;

/// Width the last column keeps at least.
const LAST_COLUMN_MIN: f32 = 40.0;

/// The factor (`MIN_SCALE` to 1) the initial column widths are multiplied by so the columns fit `available` points
/// with `gap` between them. A table wider than its area would be cut off at the edge (the table clips, it
/// does not scroll sideways); narrower columns truncate their text instead.
fn scale_for(widths: &[f32], available: f32, gap: f32, last_min: f32) -> f32 {
    let Some((_, head)) = widths.split_last() else { return 1.0 };
    let wanted: f32 = head.iter().sum();
    let room = available - gap * widths.len() as f32 - last_min;
    if !room.is_finite() || wanted <= 0.0 || wanted <= room { 1.0 } else { (room / wanted).clamp(MIN_SCALE, 1.0) }
}

/// How far a column may grow past its initial width on a wide area when no maximum is given.
const GROW_CAP: f32 = 2.0;

/// The widths of all columns but the last on an area with room to spare: the spare room goes to them first,
/// in proportion to how far each may still grow, up to its maximum; what is left over stays with the last
/// column.
fn grown(widths: &[f32], maxima: &[f32], available: f32, gap: f32) -> Vec<f32> {
    let Some((_, head)) = widths.split_last() else { return Vec::new() };
    let spare = (available - gap * widths.len() as f32 - widths.iter().sum::<f32>()).max(0.0);
    let headroom: f32 = head.iter().zip(maxima).map(|(w, m)| (m - w).max(0.0)).sum();
    let share = if headroom > 0.0 && spare.is_finite() { (spare / headroom).min(1.0) } else { 0.0 };
    // never narrower than the column can be drawn: a width that comes back different would read as a drag
    head.iter().zip(maxima).map(|(w, m)| (w + share * (m - w).max(0.0)).max(MIN_COLUMN)).collect()
}

/// What the column widths of the last frame were made from.
#[derive(Debug, Clone)]
struct Remembered {
    room: i32,
    shown: Vec<bool>,
    /// The widths given to all columns but the last.
    assigned: Vec<f32>,
    /// The user has dragged one of them since.
    dragged: bool,
}

/// What the cached filtered and sorted index vector was built from: row generation, filter text, sort.
type ViewKey = (u64, String, Option<(usize, bool)>);

/// Narrowest a column of a table with priorities may get before a less important one is dropped instead.
fn readable_min(width: f32) -> f32 {
    (width * 0.75).max(56.0).min(width)
}

/// Which columns to show in `available` points: the least important (lowest priority, then rightmost) are
/// left out until the rest fit at their minimum (the one given in `mins`, else [`readable_min`]). At least one
/// column is always shown.
fn visible_columns(widths: &[f32], mins: &[f32], priorities: &[u8], available: f32, gap: f32) -> Vec<bool> {
    let mut shown = vec![true; widths.len()];
    loop {
        let count = shown.iter().filter(|s| **s).count();
        let need: f32 = widths
            .iter()
            .enumerate()
            .filter(|(i, _)| shown[*i])
            .map(|(i, w)| mins.get(i).copied().filter(|m| *m > 0.0).unwrap_or_else(|| readable_min(*w)) + gap)
            .sum();
        if need <= available || count <= 1 {
            return shown;
        }
        let drop = (0..widths.len())
            .filter(|i| shown[*i])
            .min_by_key(|i| (priorities.get(*i).copied().unwrap_or(u8::MAX), std::cmp::Reverse(*i)))
            .filter(|i| priorities.get(*i).is_some_and(|p| *p < u8::MAX));
        match drop {
            Some(i) => shown[i] = false,
            None => return shown,
        }
    }
}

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
    /// Titles of the columns left out at this width (only with [`VirtualTable::with_priorities`]).
    pub hidden: Vec<&'static str>,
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
    priorities: Vec<u8>,
    max_widths: Vec<f32>,
    min_widths: Vec<f32>,
    reveal: Option<usize>,
    row_name: Option<fn(&R) -> String>,
    min_body: Option<f32>,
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
            priorities: Vec::new(),
            max_widths: Vec::new(),
            min_widths: Vec::new(),
            reveal: None,
            row_name: None,
            min_body: None,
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

    /// Gives the columns priorities, one per column in order. When the table is too narrow to show all of
    /// them readably, the lowest are left out (a caption says which). Columns at `u8::MAX`, or without a
    /// value, are never left out. Show what may be dropped in a details panel or a row tooltip too.
    #[must_use]
    pub fn with_priorities(mut self, priorities: &[u8]) -> Self {
        self.priorities = priorities.to_vec();
        self
    }

    /// How wide each column may grow on a wide area, one per column in order; without a value twice its
    /// initial width. The last column takes what is left whatever its value.
    #[must_use]
    pub fn with_max_widths(mut self, max: &[f32]) -> Self {
        self.max_widths = max.to_vec();
        self
    }

    /// The least width of each column, one per column in order, 0 for the usual one: a column with a minimum
    /// is not narrowed below it while others can be left out instead.
    #[must_use]
    pub fn with_min_widths(mut self, min: &[f32]) -> Self {
        self.min_widths = min.to_vec();
        self
    }

    /// The least height the scrolling rows take; without a value 200 points. A table that is given less room
    /// than this reaches past it, and rows there count as visible when they are not.
    #[must_use]
    pub fn with_min_body_height(mut self, height: f32) -> Self {
        self.min_body = Some(height);
        self
    }

    /// What a row is called for a screen reader when the keyboard is on it: the text of its first cell.
    /// Without this the whole search text is read.
    #[must_use]
    pub fn with_row_name(mut self, name: fn(&R) -> String) -> Self {
        self.row_name = Some(name);
        self
    }

    /// Scrolls, the next time the table is drawn, just far enough to show the row with source index `row`.
    pub fn reveal(&mut self, row: usize) {
        self.reveal = Some(row);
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
        // the line between two columns shows only under the pointer; its width still counts. Restored below, too.
        let resize_line = ui.visuals_mut().table.resize_stroke.replace(Stroke::new(1.0, Color32::TRANSPARENT));
        // what a column takes besides its own width: the cell margins and the line that separates it (the
        // table ignores the item spacing)
        let lines = ui.visuals().table.column_stroke.width.max(ui.visuals().table_resize_stroke().width);
        let gap = ui.spacing().item_spacing.x.max(ui.visuals().table.cell_margin.sum().x + lines);
        let widths: Vec<f32> = self.columns.iter().map(|c| c.width).collect();
        // the body's vertical scroll bar takes its share of the width
        let room = ui.available_width() - ui.spacing().scroll.allocated_width();
        let shown = visible_columns(&widths, &self.min_widths, &self.priorities, room, gap);
        let visible: Vec<usize> = (0..self.columns.len()).filter(|i| shown[*i]).collect();
        out.hidden = self.columns.iter().zip(&shown).filter(|(_, s)| !**s).map(|(c, _)| c.title).collect();
        if !out.hidden.is_empty() {
            let text = format!("Hidden at this width: {}", out.hidden.join(", "));
            ui.add(egui::Label::new(RichText::new(&text).size(theme::SIZE_CAPTION).color(t.text_faint)).truncate())
                .on_hover_text(text);
        }
        let kept: Vec<f32> = visible.iter().map(|i| widths[*i]).collect();
        let last_min = match kept.last() {
            Some(w) if !self.priorities.is_empty() => readable_min(*w).max(LAST_COLUMN_MIN),
            _ => LAST_COLUMN_MIN,
        };
        let scale = scale_for(&kept, room, gap, last_min);
        let head = &visible[..visible.len().saturating_sub(1)];
        let wanted: Vec<f32> = if scale < 1.0 {
            // a column with a minimum keeps it; the others share what is left
            // (never more than the area has beside the other columns: a narrow window must not be widened)
            let most = (room - gap * kept.len() as f32 - last_min - MIN_COLUMN * (head.len() as f32 - 1.0)).max(0.0);
            let floor = |i: usize| self.min_widths.get(i).copied().unwrap_or(0.0).min(most);
            let short = |i: usize| floor(i) > widths[i] * scale;
            let taken: f32 = head.iter().filter(|i| short(**i)).map(|i| floor(*i)).sum();
            let rest: f32 = head.iter().filter(|i| !short(**i)).map(|i| widths[*i]).sum();
            let left = room - gap * kept.len() as f32 - last_min - taken;
            let shrink = if rest > 0.0 { (left / rest).clamp(MIN_SCALE, 1.0) } else { scale };
            head.iter().map(|i| if short(*i) { floor(*i) } else { (widths[*i] * shrink).max(MIN_COLUMN) }).collect()
        } else {
            let maxima: Vec<f32> = head
                .iter()
                .map(|i| self.max_widths.get(*i).copied().unwrap_or(widths[*i] * GROW_CAP).max(widths[*i]))
                .collect();
            grown(&kept, &maxima, room, gap)
        };
        // The table remembers its column widths and ignores new initial ones. They are forgotten when the set
        // of columns changes, when the area's width changes and the user never dragged one, or when dragged
        // widths no longer fit.
        let seen = ui.make_persistent_id((&id, "table-width"));
        let last: Option<Remembered> = ui.data(|d| d.get_temp(seen));
        let room_now = room.round() as i32;
        let reset = last.as_ref().is_some_and(|l| {
            let fits = l.assigned.iter().sum::<f32>() + last_min + gap * kept.len() as f32 <= room + 1.0;
            l.shown != shown || (l.room != room_now && (!l.dragged || !fits))
        });
        let (assigned, dragged) = match &last {
            Some(l) if !reset && l.shown == shown => (l.assigned.clone(), l.dragged),
            _ => (wanted, false),
        };
        // one Tab stop for the whole table: see [`crate::widgets::row_keys`]
        let table_id = ui.scope_id().with(egui::IdSalt::new(&id));
        row_keys::skip_resize_handles(ui, table_id, visible.len());
        let row_name = self.row_name.unwrap_or(self.search_text);
        let shown_rows = self.view.len();
        let stop = row_keys::row_stop(
            ui,
            // not from the parent `ui`: opening a details panel moves the table into another one, and the
            // focus must stay
            egui::Id::unique((&id, "table-rows")),
            row_keys::table_rect(ui, shown_rows, self.row_height),
            shown_rows,
            self.row_height,
            state.selected.and_then(|s| self.view.iter().position(|i| *i == s)),
            |i| row_keys::row_key(&self.haystack[self.view[i]]),
            |i| row_name(&self.rows[self.view[i]]),
        );
        if let Some(src) = stop.enter.map(|i| self.view[i]) {
            state.selected = Some(src);
            out.clicked = Some(src);
        }
        let mut outline = None;
        let mut builder = TableBuilder::new(ui)
            .id_salt(id)
            .striped(true)
            .resizable(true)
            // cells take clicks but no focus: the table has one Tab stop of its own
            .sense(Sense::CLICK)
            .cell_layout(Layout::left_to_right(Align::Center));
        if reset {
            builder.reset();
        }
        if let Some(h) = self.min_body {
            builder = builder.min_scrolled_height(h);
        }
        if let Some(src) = self.reveal.take()
            && let Some(at) = self.view.iter().position(|i| *i == src)
        {
            builder = builder.scroll_to_row(at, None);
        }
        if let Some(at) = stop.scroll_to {
            builder = builder.scroll_to_row(at, None);
        }
        for n in 0..visible.len() {
            builder = match assigned.get(n) {
                Some(w) => builder.column(XColumn::initial(*w).at_least(MIN_COLUMN).clip(true)),
                None => builder.column(XColumn::remainder().at_least(last_min).clip(true)),
            };
        }
        let mut drawn: Vec<f32> = Vec::new();
        let columns = &self.columns;
        let rows = &self.rows;
        let view = &self.view;
        let row_h = self.row_height;
        let body = builder
            .header(row_h + 4.0, |mut header| {
                for (i, c) in visible.iter().map(|i| (*i, &columns[*i])) {
                    header.col(|ui| {
                        drawn.push(ui.max_rect().width());
                        let layout = if c.right {
                            Layout::right_to_left(Align::Center)
                        } else {
                            Layout::left_to_right(Align::Center)
                        };
                        ui.with_layout(layout, |ui| {
                            let arrow = match state.sort {
                                Some((s, true)) if s == i => " (asc)",
                                Some((s, false)) if s == i => " (desc)",
                                _ => "",
                            };
                            let text = RichText::new(format!("{}{arrow}", c.title))
                                .size(theme::SIZE_CAPTION)
                                .color(t.text_dim);
                            let r = if c.cmp.is_some() {
                                ui.add(egui::Button::new(text).frame(false))
                            } else {
                                ui.label(text)
                            };
                            if r.has_focus() {
                                row_keys::outline(ui, r.rect.expand(2.0), ui.clip_rect());
                            }
                            if c.cmp.is_some() && r.clicked() {
                                state.sort = match state.sort {
                                    Some((s, true)) if s == i => Some((i, false)),
                                    Some((s, false)) if s == i => None,
                                    _ => Some((i, true)),
                                };
                            }
                        });
                    });
                }
            })
            .body(|body| {
                body.rows(row_h, view.len(), |mut row| {
                    let at = row.index();
                    let src = view[at];
                    out.rendered_rows += 1;
                    row.set_selected(state.selected == Some(src));
                    for (n, c) in visible.iter().map(|i| &columns[*i]).enumerate() {
                        row.col(|ui| {
                            if n == 0 && state.selected == Some(src) {
                                crate::widgets::selected_row_mark(ui);
                            }
                            if c.right {
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| (c.cell)(ui, &rows[src]));
                            } else {
                                (c.cell)(ui, &rows[src]);
                            }
                        });
                    }
                    let response = row.response();
                    if response.clicked() {
                        state.selected = Some(src);
                        out.clicked = Some(src);
                    }
                    if stop.outline == Some(at) {
                        outline = Some(response.rect);
                    }
                });
            });
        row_keys::follow_row(ui, &stop, &body);
        if let Some(row) = outline {
            row_keys::cursor_outline(ui, row, body.inner_rect.intersect(ui.clip_rect()));
        }
        // a width that is not the one given was dragged (rounding aside)
        let moved = assigned.iter().zip(&drawn).any(|(a, d)| (a - d).abs() > 2.0);
        let dragged_now = moved && !reset;
        let assigned = if dragged_now { drawn[..assigned.len()].to_vec() } else { assigned };
        let remember = Remembered { room: room_now, shown, assigned, dragged: dragged || dragged_now };
        ui.data_mut(|d| d.insert_temp(seen, remember));
        ui.style_mut().interaction.selectable_labels = selectable;
        ui.visuals_mut().table.resize_stroke = resize_line;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn width_scale<R>(columns: &[Column<R>], available: f32, gap: f32) -> f32 {
        scale_for(&columns.iter().map(|c| c.width).collect::<Vec<_>>(), available, gap, LAST_COLUMN_MIN)
    }

    #[test]
    fn the_least_important_columns_go_first_before_any_gets_unreadable() {
        let w = [120.0, 60.0, 130.0, 80.0];
        assert_eq!(visible_columns(&w, &[], &[], 100.0, 8.0), [true; 4], "without priorities nothing is dropped");
        assert_eq!(visible_columns(&w, &[], &[9, 2, 1, 3], 600.0, 8.0), [true; 4]);
        assert_eq!(visible_columns(&w, &[], &[9, 2, 1, 3], 300.0, 8.0), [true, true, false, true]);
        assert_eq!(visible_columns(&w, &[], &[9, 2, 1, 3], 200.0, 8.0), [true, false, false, true]);
        assert_eq!(visible_columns(&w, &[], &[9, 2, 1, 3], 10.0, 8.0), [true, false, false, false]);
        assert_eq!(visible_columns(&w, &[], &[u8::MAX, u8::MAX, 1, 1], 10.0, 8.0), [true, true, false, false]);
        assert_eq!(
            visible_columns(&w, &[200.0], &[9, 2, 1, 3], 300.0, 8.0),
            [true, false, false, true],
            "a column with a minimum of its own keeps it and others go sooner"
        );
    }

    #[test]
    fn a_narrow_table_says_which_columns_it_left_out() {
        let mut t = table(10).with_priorities(&[2, 1]);
        let mut st = TableState::default();
        let mut hidden = Vec::new();
        let mut h = egui_kittest::Harness::builder().with_size(egui::vec2(140.0, 300.0)).build_ui(|ui| {
            hidden = t.show(ui, "narrow", &mut st).hidden;
        });
        h.run_steps(2);
        egui_kittest::kittest::Queryable::get_by_label(&h, "Hidden at this width: N");
        drop(h);
        assert_eq!(hidden, ["N"]);
    }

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
    fn spare_room_goes_to_the_first_columns_up_to_their_maximum() {
        let w = [100.0, 50.0, 80.0];
        let max = [300.0, 100.0];
        assert_eq!(grown(&w, &max, 100.0, 0.0), [100.0, 50.0], "no room, no growth");
        assert_eq!(grown(&w, &max, 355.0, 0.0), [200.0, 75.0], "half of each headroom");
        assert_eq!(grown(&w, &max, 2000.0, 0.0), [300.0, 100.0], "capped; the last column takes the rest");
    }

    #[test]
    fn columns_follow_the_area_until_the_user_drags_one() {
        let mut t = table(3);
        // left-aligned, so that the header's place is the column's edge
        t.columns[1].right = false;
        let mut st = TableState::default();
        let mut h = egui_kittest::Harness::builder().with_size(egui::vec2(160.0, 200.0)).build_ui(|ui| {
            t.show(ui, "grow", &mut st);
        });
        h.run_steps(3);
        let x = |h: &egui_kittest::Harness<'_>| egui_kittest::kittest::Queryable::get_by_label(h, "N").rect().min.x;
        let narrow = x(&h);
        h.set_size(egui::vec2(600.0, 200.0));
        h.run_steps(3);
        let wide = x(&h);
        assert!(wide > narrow + 80.0, "the first column grew: {narrow} then {wide}");
        h.set_size(egui::vec2(700.0, 200.0));
        h.run_steps(3);
        assert!((x(&h) - wide).abs() < 1.0, "it is at its maximum");

        // drag the line between the columns, then make the area a little narrower
        let y = egui_kittest::kittest::Queryable::get_by_label(&h, "N").rect().center().y;
        let cell_edge = wide - h.ctx.global_style().spacing.item_spacing.x / 2.0;
        h.drag_at(egui::pos2(cell_edge, y));
        h.run_steps(2);
        h.hover_at(egui::pos2(cell_edge - 60.0, y));
        h.run_steps(2);
        h.drop_at(egui::pos2(cell_edge - 60.0, y));
        h.run_steps(3);
        let dragged = x(&h);
        assert!(dragged < wide - 30.0, "the drag moved the column: {wide} then {dragged}");
        h.set_size(egui::vec2(650.0, 200.0));
        h.run_steps(3);
        assert!((x(&h) - dragged).abs() < 1.0, "a dragged width is kept: {dragged} then {}", x(&h));
    }

    #[test]
    fn a_column_under_the_minimum_does_not_read_as_dragged() {
        assert_eq!(grown(&[24.0, 100.0, 80.0], &[24.0, 300.0], 204.0, 0.0), [30.0, 100.0]);
        let mut t = table(3);
        t.columns[0].width = 24.0;
        t.columns.push(Column { title: "Last", width: 60.0, cmp: None, cell: |_, _| {}, right: false });
        let mut st = TableState::default();
        let mut h = egui_kittest::Harness::builder().with_size(egui::vec2(160.0, 200.0)).build_ui(|ui| {
            t.show(ui, "tiny", &mut st);
        });
        h.run_steps(3);
        let x = |h: &egui_kittest::Harness<'_>| egui_kittest::kittest::Queryable::get_by_label(h, "Last").rect().min.x;
        let narrow = x(&h);
        h.set_size(egui::vec2(600.0, 200.0));
        h.run_steps(3);
        assert!(x(&h) > narrow + 30.0, "the second column grew: {narrow} then {}", x(&h));
    }

    #[test]
    fn the_line_between_columns_shows_only_under_the_pointer() {
        let mut t = table(3);
        let mut st = TableState::default();
        let mut h = egui_kittest::Harness::builder().with_size(egui::vec2(300.0, 160.0)).build_ui(|ui| {
            theme::Theme::dark().apply(ui.ctx());
            let before = ui.visuals().table.resize_stroke;
            t.show(ui, "lines", &mut st);
            assert_eq!(ui.visuals().table.resize_stroke, before, "what follows the table keeps its look");
        });
        h.run_steps(3);
        let lines = |h: &egui_kittest::Harness<'_>| -> Vec<f32> {
            let upright = |s: &egui::epaint::ClippedShape| match &s.shape {
                egui::Shape::LineSegment { points: [a, b], .. } if a.x == b.x && b.y - a.y > 40.0 => Some(a.x),
                _ => None,
            };
            h.output().shapes.iter().filter_map(upright).collect()
        };
        assert!(lines(&h).is_empty(), "{:?}", lines(&h));
        let edge = egui_kittest::kittest::Queryable::get_by_label(&h, "proc-1").rect().min.x;
        for x in 0..300 {
            h.hover_at(egui::pos2(x as f32, 60.0));
            h.run_steps(1);
            if h.output().platform_output.cursor_icon == egui::CursorIcon::ResizeColumn {
                assert!(x as f32 > edge);
                h.run_steps(20);
                assert_eq!(lines(&h).len(), 1, "the handle under the pointer shows its line");
                return;
            }
        }
        panic!("no resize handle found");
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

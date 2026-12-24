//! Keyboard use of a table. The whole table is one Tab stop: Up, Down, Page Up, Page Down, Home and End move a
//! row cursor, Enter (or Space) does what a click on that row does. The cells themselves are clickable but take
//! no focus, and the column resize handles are passed over.

use crate::theme;
use egui::{CornerRadius, EventFilter, FocusDirection, Id, Key, Modifiers, Rect, Role, Sense, Stroke, Ui, WidgetInfo};
use std::hash::{Hash, Hasher};

/// A row's identity, so that the cursor stays on its row when the rows are replaced or re-sorted.
pub(crate) fn row_key(parts: impl Hash) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    parts.hash(&mut h);
    h.finish()
}

#[derive(Debug, Clone, Copy, Default)]
struct Cursor {
    key: u64,
    at: usize,
    /// The key of the selected row when the cursor was last placed: a new selection takes the cursor along.
    selected: Option<u64>,
    /// Enter was pressed on the cursor's row: what that does to the selection does not move the cursor.
    picked: bool,
    /// The window keeps the cursor's row in sight, until the pointer or the wheel is used.
    follow: bool,
    /// Frames spent on bringing the row into sight since it last moved: bounded, or a row that cannot be shown whole keeps the window repainting.
    tries: u8,
    /// The table's number of rows: rows that arrive or leave give the row new attempts.
    rows: usize,
    /// The table has to move its rows once more.
    again: bool,
}

/// The table's Tab stop in this frame.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RowStop {
    /// The row (in display order) to draw the focus outline on.
    pub outline: Option<usize>,
    /// The row Enter was pressed on.
    pub enter: Option<usize>,
    /// The row to bring into view.
    pub scroll_to: Option<usize>,
    /// Left (`false`) or Right (`true`) was pressed on this row: a tree closes or opens it.
    pub side: Option<(usize, bool)>,
    /// The row [`follow_row`] keeps in sight.
    follow: Option<usize>,
    /// The table's room, its number of rows, and whether the focus has just arrived.
    area: Option<(Rect, usize, bool)>,
    id: Option<Id>,
}

/// Where a table's Tab stop goes: the room it is about to take.
pub(crate) fn table_rect(ui: &Ui, rows: usize, row_height: f32) -> Rect {
    let area = ui.available_rect_before_wrap();
    let wanted = (row_height + ui.spacing().item_spacing.y) * (rows as f32 + 1.0) + 4.0;
    Rect::from_min_size(area.min, egui::vec2(area.width(), wanted.min(area.height()).max(row_height)))
}

/// Declares the Tab stop of the table `id` (call before the table is drawn) and reads its keys. `rows` is the
/// number of rows shown, `selected` the display position of the selected one.
#[allow(clippy::too_many_arguments)]
pub(crate) fn row_stop(
    ui: &mut Ui,
    id: Id,
    rect: Rect,
    rows: usize,
    row_height: f32,
    selected: Option<usize>,
    key: impl Fn(usize) -> u64,
    name: impl Fn(usize) -> String,
) -> RowStop {
    let mut out = RowStop::default();
    if rows == 0 {
        return out;
    }
    let had = ui.memory(|m| m.had_focus_last_frame(id));
    // the stop itself is only as tall as the header: it lies under the table and must not count as a panel
    let strip = Rect::from_min_size(rect.min, egui::vec2(rect.width(), row_height.min(rect.height())));
    let response = ui.interact(strip, id, Sense::focusable_noninteractive());
    if !ui.memory(|m| m.has_focus(id)) {
        return out;
    }
    ui.memory_mut(|m| {
        m.set_focus_lock_filter(
            id,
            EventFilter { vertical_arrows: true, horizontal_arrows: true, ..EventFilter::default() },
        )
    });
    let selected_key = selected.filter(|s| *s < rows).map(&key);
    ui.data_mut(|d| d.insert_temp(focused_stop_id(), id));
    let stored: Option<Cursor> = ui.data(|d| d.get_temp(id));
    let after_pick = stored.is_some_and(|c| c.picked);
    let mut at = match stored {
        Some(c) if c.picked || c.selected == selected_key || selected_key.is_none() => {
            if c.at < rows && key(c.at) == c.key {
                c.at
            } else {
                (0..rows).find(|i| key(*i) == c.key).unwrap_or(c.at.min(rows - 1))
            }
        }
        _ => selected.filter(|s| *s < rows).unwrap_or(0),
    };
    let page = ((rect.height() / row_height.max(1.0)) as usize).saturating_sub(1).max(1);
    let (moved, enter) = ui.input_mut(|i| {
        let mut to = at;
        let mut take = |k| i.count_and_consume_key(Modifiers::NONE, k);
        to = (to + take(Key::ArrowDown)).saturating_sub(take(Key::ArrowUp));
        to = (to + page * take(Key::PageDown)).saturating_sub(page * take(Key::PageUp));
        if take(Key::Home) > 0 {
            to = 0;
        }
        if take(Key::End) > 0 {
            to = rows - 1;
        }
        let to = to.min(rows - 1);
        let moved = to != at;
        at = to;
        (moved, take(Key::Enter) + take(Key::Space) > 0)
    });
    out.side = ui.input_mut(|i| {
        let left = i.consume_key(Modifiers::NONE, Key::ArrowLeft);
        let right = i.consume_key(Modifiers::NONE, Key::ArrowRight);
        (left || right).then_some((at, right))
    });
    // the pointer and the wheel take the page wherever the user wants it
    let by_hand =
        ui.input(|i| i.pointer.any_pressed() || i.events.iter().any(|e| matches!(e, egui::Event::MouseWheel { .. })));
    let follow = moved || enter || !had || (!by_hand && stored.is_some_and(|c| c.follow));
    let again = stored.is_some_and(|c| c.again) && !by_hand;
    let same = !(moved || enter || after_pick || !had);
    let tries = stored.filter(|c| same && c.rows == rows).map_or(0, |c| c.tries);
    ui.data_mut(|d| {
        d.insert_temp(
            id,
            Cursor { key: key(at), at, selected: selected_key, picked: enter, follow, tries, rows, again: false },
        )
    });
    out.id = Some(id);
    out.outline = Some(at);
    out.enter = enter.then_some(at);
    // once more after a pick: what it opens can change the table's height
    out.scroll_to = (moved || enter || after_pick || again || !had).then_some(at);
    out.follow = follow.then_some(at);
    out.area = Some((rect, rows, !had));
    let label = format!("{}, row {} of {rows}. Up and Down move, Enter picks.", name(at), at + 1);
    response.widget_info(|| WidgetInfo::labeled(Role::Row, true, &label));
    out
}

/// Where the last table row stop that had the focus is remembered.
fn focused_stop_id() -> Id {
    Id::unique("hypsicare-focused-row-stop")
}

/// Whether `id` is the Tab stop of a table.
pub(crate) fn is_row_stop(ctx: &egui::Context, id: Id) -> bool {
    ctx.data(|d| d.get_temp::<Id>(focused_stop_id())) == Some(id)
}

/// Moves the scrolling page that holds the table so that the cursor's row is in the window. Call after the
/// table is drawn, with the `ui` it was drawn in and what its body returned. (The table's own scroll area only
/// moves the rows inside the table, and rows outside the window are not drawn, so the row's place is worked
/// out from the table's offset.)
pub(crate) fn follow_row(ui: &Ui, stop: &RowStop, body: &egui::scroll_area::ScrollAreaOutput<()>) {
    let (Some(at), Some((area, rows, arrived))) = (stop.follow, stop.area) else { return };
    // the rows are equally tall, so the body's whole height gives the distance between two of them
    let line = ui.visuals().table.row_stroke.width;
    let stride = (body.content_size.y + line) / rows as f32;
    let height = stride - line;
    let view = body.inner_rect;
    let real = view.top() + at as f32 * stride - body.state.clamped_offset().y;
    let inside = real >= view.top() - 0.5 && real + height <= view.bottom() + 0.5;
    let top = real.clamp(view.top(), (view.bottom() - height).max(view.top()));
    let row = Rect::from_x_y_ranges(view.x_range(), top..=(top + height).min(view.bottom()));
    let clip = ui.clip_rect();
    let in_window = row.top() >= clip.top() - 0.5 && row.bottom() <= clip.bottom() + 0.5;
    let Some(mut cursor) = stop.id.and_then(|id| ui.data(|d| d.get_temp::<Cursor>(id))) else { return };
    if (in_window && inside) || cursor.tries >= MAX_TRIES {
        return;
    }
    cursor.tries += 1;
    cursor.again = !inside;
    let pass = ui.ctx().cumulative_pass_nr();
    ui.data_mut(|d| {
        d.insert_temp(stop.id.expect("just read"), cursor);
        d.insert_temp(wanted_row_id(), (pass, row));
    });
    ui.ctx().request_repaint();
    // a table that is mostly below the fold cannot put its row right: the page shows more of the table first
    let below = !inside && view.bottom() > clip.bottom() + 0.5;
    if in_window && !below {
        return;
    }
    // the table's room was measured before it was drawn, where it can be cut short below the fold
    let area = Rect::from_x_y_ranges(area.x_range(), area.top()..=view.bottom());
    // the whole table where it fits the window as the focus arrives, else the row, with the header if possible
    let with_header = Rect::from_x_y_ranges(row.x_range(), area.top()..=row.bottom());
    let target = if in_window {
        Rect::from_min_size(area.min, egui::vec2(area.width(), area.height().min(clip.height())))
    } else if arrived && area.height() <= clip.height() && area.contains(row.center()) {
        area
    } else if with_header.height() <= clip.height() {
        with_header
    } else {
        row
    };
    ui.scroll_to_rect_animation(target, None, egui::style::ScrollAnimation::none());
}

const MAX_TRIES: u8 = 12;

fn wanted_row_id() -> Id {
    Id::unique("hypsicare-wanted-row")
}

/// The cursor row that this pass's table could not show yet: a page around the scrolling area that holds the table moves itself to it.
pub(crate) fn wanted_row(ctx: &egui::Context) -> Option<Rect> {
    let (pass, row): (u64, Rect) = ctx.data(|d| d.get_temp(wanted_row_id()))?;
    (pass == ctx.cumulative_pass_nr()).then_some(row)
}

/// Draws the outline of a table's cursor row and notes what of the row is in sight (see [`cursor_row_in_sight`]).
pub(crate) fn cursor_outline(ui: &Ui, row: Rect, clip: Rect) {
    let pass = ui.ctx().cumulative_pass_nr();
    ui.data_mut(|d| d.insert_temp(cursor_row_id(), (pass, row, row.intersect(clip))));
    outline(ui, row, clip);
}

fn cursor_row_id() -> Id {
    Id::unique("hypsicare-cursor-row")
}

/// The keyboard cursor's row as last drawn: its whole rectangle and the part of it inside the window. `None`
/// when the last frame drew no cursor row (the row is out of sight, or no table has the focus).
pub fn cursor_row_in_sight(ctx: &egui::Context) -> Option<(Rect, Rect)> {
    let (pass, row, seen): (u64, Rect, Rect) = ctx.data(|d| d.get_temp(cursor_row_id()))?;
    (pass + 1 >= ctx.cumulative_pass_nr()).then_some((row, seen))
}

/// A focus outline.
pub(crate) fn outline(ui: &Ui, row: Rect, clip: Rect) {
    let t = theme::current(ui.ctx()).tokens;
    ui.painter().with_clip_rect(clip).rect_stroke(
        row,
        CornerRadius::same(4),
        Stroke::new(2.0, t.accent),
        egui::StrokeKind::Inside,
    );
}

/// Takes the resize handles of the `egui_extras` table `table` (with `columns` columns) out of the Tab order:
/// a handle that got the focus passes it on in the same direction. Call before the table is drawn. (The handles
/// are made focusable inside `egui_extras`, which offers no switch for it.)
pub(crate) fn skip_resize_handles(ui: &Ui, table: Id, columns: usize) {
    let memory = table.with("tab-direction");
    let tab = ui.input(|i| {
        i.events.iter().find_map(|e| match e {
            egui::Event::Key { key: Key::Tab, pressed: true, modifiers, .. } => Some(modifiers.shift),
            _ => None,
        })
    });
    if let Some(back) = tab {
        ui.data_mut(|d| d.insert_temp(memory, back));
    }
    let Some(focused) = ui.memory(|m| m.focused()) else { return };
    if (0..columns).any(|i| focused == table.with("resize_column").with(i)) {
        let back = ui.data(|d| d.get_temp::<bool>(memory)).unwrap_or(false);
        let direction = if back { FocusDirection::Previous } else { FocusDirection::Next };
        ui.memory_mut(|m| m.move_focus(direction));
        ui.ctx().request_repaint();
    }
}

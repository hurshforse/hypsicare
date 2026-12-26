//! The layout helpers every view shares, so that one code path serves a small window, a large UI scale and a
//! wide screen. All sizes are egui points of the space being laid out, never window pixels.
//!
//! * [`WidthClass`]: compact, medium or wide.
//! * [`page_header`]: the one header of a view; nothing in it ever overlaps.
//! * [`master_detail`]: a list with a side panel, which becomes list-then-details when narrow.
//! * [`columns_for`] and [`card_grid`]: equal columns that reflow, with cards of one height per row.
//! * [`primary_button`]: the accent button with a readable label.
//! * [`prose`] and [`text_measure`]: running text no wider than about 90 characters.
//! * [`card`], [`dim`], [`split_right`].

use super::glyph::{Glyph, paint_glyph};
use super::reading::{DataState, StateHints, describe_state, state_label};
use crate::theme::{self, Tokens};
use egui::{CornerRadius, Frame, Id, Margin, Response, RichText, Sense, Stroke, Ui, UiBuilder, pos2, vec2};

/// How much room there is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WidthClass {
    /// Under 600 points: one column.
    Compact,
    /// Under 960 points: two columns at most.
    Medium,
    /// 960 points and up.
    Wide,
}

impl WidthClass {
    /// Widths under this are [`WidthClass::Compact`].
    pub const COMPACT_BELOW: f32 = 600.0;
    /// Widths under this (and not compact) are [`WidthClass::Medium`].
    pub const MEDIUM_BELOW: f32 = 960.0;

    /// The class of `width` points.
    #[must_use]
    pub fn of(width: f32) -> Self {
        if width < Self::COMPACT_BELOW {
            Self::Compact
        } else if width < Self::MEDIUM_BELOW {
            Self::Medium
        } else {
            Self::Wide
        }
    }

    /// The class of the width still free in `ui`.
    #[must_use]
    pub fn of_ui(ui: &Ui) -> Self {
        Self::of(ui.available_width())
    }

    /// `true` for [`WidthClass::Compact`].
    #[must_use]
    pub fn is_compact(self) -> bool {
        self == Self::Compact
    }
}

/// Characters of running text in one line, at most.
pub const TEXT_MEASURE_CHARS: f32 = 90.0;

/// The width of about [`TEXT_MEASURE_CHARS`] characters of body text.
#[must_use]
pub fn text_measure(ui: &Ui) -> f32 {
    let font = egui::TextStyle::Body.resolve(ui.style());
    ui.fonts_mut(|f| f.glyph_width(&font, 'o')) * TEXT_MEASURE_CHARS
}

/// Running text: wrapped at the free width and never wider than [`text_measure`].
pub fn prose(ui: &mut Ui, text: impl Into<egui::WidgetText>) -> Response {
    let w = text_measure(ui).min(ui.available_width());
    // the columns of a page justify their text, which would spread the words of a wrapped line apart
    ui.allocate_ui_with_layout(vec2(w, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
        ui.set_max_width(w);
        ui.add(egui::Label::new(text).wrap())
    })
    .inner
}

/// The width of `text` set on one line in `style`.
#[must_use]
pub fn text_width(ui: &Ui, text: &str, style: &egui::TextStyle) -> f32 {
    let font = style.resolve(ui.style());
    ui.fonts_mut(|f| f.layout_no_wrap(text.to_owned(), font, egui::Color32::PLACEHOLDER).size().x)
}

/// The header of a view: `title`, then `subtitle` (a short dim line, `""` for none) and the `trailing`
/// controls. All on one row when they fit; otherwise the subtitle and then the controls move below the
/// title. The subtitle is never wider than about 90 characters. Nothing overlaps and nothing is cut off.
pub fn page_header(ui: &mut Ui, t: &Tokens, title: &str, subtitle: &str, trailing: impl FnOnce(&mut Ui)) {
    let id = ui.make_persistent_id(("page-header", title));
    // the width the controls took last frame; unknown on the first, when they go below the title
    let known: Option<f32> = ui.data(|d| d.get_temp(id));
    let avail = ui.available_width();
    let gap = 12.0;
    let title_w = text_width(ui, title, &egui::TextStyle::Heading);
    let font = egui::FontId::proportional(theme::SIZE_CAPTION);
    let measure = ui.fonts_mut(|f| f.glyph_width(&font, 'o')) * TEXT_MEASURE_CHARS;
    let text_w = if subtitle.is_empty() {
        0.0
    } else {
        ui.fonts_mut(|f| f.layout_no_wrap(subtitle.to_owned(), font, egui::Color32::PLACEHOLDER).size().x)
    };
    let trail = known.unwrap_or(f32::INFINITY);
    let beside = title_w + gap + trail <= avail;
    let sub_beside = !subtitle.is_empty()
        && text_w <= measure
        && title_w + gap + text_w + if beside { gap + trail } else { 0.0 } <= avail;
    let sub = |ui: &mut Ui| {
        let w = measure.min(ui.available_width());
        ui.allocate_ui(vec2(w, 0.0), |ui| {
            ui.set_max_width(w);
            ui.add(egui::Label::new(RichText::new(subtitle).size(theme::SIZE_CAPTION).color(t.text_faint)).wrap());
        });
    };
    let top = ui.cursor().min;
    let width;
    let head = ui.horizontal(|ui| {
        ui.set_min_height(theme::BUTTON_HEIGHT);
        ui.add(egui::Label::new(RichText::new(title).heading()).wrap());
        if sub_beside {
            ui.add_space(gap - ui.spacing().item_spacing.x);
            ui.add(egui::Label::new(RichText::new(subtitle).size(theme::SIZE_CAPTION).color(t.text_faint)));
        }
    });
    if beside {
        let row = head.response.rect;
        let rect = egui::Rect::from_min_size(pos2(top.x + avail - trail, row.min.y), vec2(trail, row.height()));
        let r = ui.scope_builder(
            UiBuilder::new().max_rect(rect).layout(egui::Layout::left_to_right(egui::Align::Center)),
            trailing,
        );
        width = r.response.rect.width();
        // the controls sit in the title's row; whatever follows starts below the whole row
        ui.advance_cursor_after_rect(row.union(r.response.rect));
        if !subtitle.is_empty() && !sub_beside {
            sub(ui);
        }
    } else {
        if !subtitle.is_empty() && !sub_beside {
            sub(ui);
        }
        let r = ui.horizontal_wrapped(trailing);
        // Controls that wrapped are narrower than on one line, and that width would send them back beside the
        // title and off the edge. Their real width is unknown until they fit on one row.
        let rows = r.response.rect.height() > 1.5 * ui.spacing().interact_size.y;
        width = if rows { f32::INFINITY } else { r.response.rect.width() };
    }
    let changed = known.is_none_or(|k| (k - width).abs() > 0.5);
    ui.data_mut(|d| d.insert_temp(id, width));
    if changed {
        ui.ctx().request_repaint();
    }
}

/// Which half of a [`master_detail`] is being drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    /// The list.
    List,
    /// The details of the selected item.
    Details,
}

/// What a [`master_detail`] closure can do about the narrow layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetailCtl {
    open: bool,
    narrow: bool,
}

impl DetailCtl {
    /// Show the details (call it when the USER picks a row, not for an automatic first selection). Without
    /// effect when side by side.
    pub fn open(&mut self) {
        self.open = true;
    }

    /// Go back to the list.
    pub fn close(&mut self) {
        self.open = false;
    }

    /// `true` when the list and the details are not side by side.
    #[must_use]
    pub fn is_narrow(&self) -> bool {
        self.narrow
    }
}

/// The side panel of a [`master_detail`] on a large window: this share of the width, up to the most.
const PANEL_SHARE: f32 = 0.28;
const PANEL_MOST: f32 = 400.0;

/// The shape of a [`master_detail`].
#[derive(Debug, Clone, Copy)]
pub struct MasterDetail<'a> {
    id_salt: &'a str,
    selected_name: Option<&'a str>,
    panel_width: f32,
    min_list_width: f32,
}

impl<'a> MasterDetail<'a> {
    /// `id_salt` names this list in the whole application; `selected_name` is the selected item, `None` when
    /// nothing is selected. The side panel is 300 wide and the list needs 440.
    #[must_use]
    pub fn new(id_salt: &'a str, selected_name: Option<&'a str>) -> Self {
        Self { id_salt, selected_name, panel_width: 300.0, min_list_width: 440.0 }
    }

    /// Width of the side panel; on a large window it grows with the window.
    #[must_use]
    pub fn panel_width(mut self, w: f32) -> Self {
        self.panel_width = w;
        self
    }

    /// The narrowest the list may get beside the panel.
    #[must_use]
    pub fn min_list_width(mut self, w: f32) -> Self {
        self.min_list_width = w;
        self
    }

    /// Whether `width` holds the list and the panel side by side.
    #[must_use]
    pub fn side_by_side(&self, width: f32) -> bool {
        width >= self.min_list_width + self.panel_width + SPLIT_GAP
    }

    /// The panel's width beside the list in `width` points. The list's minimum comes first.
    fn panel_in(&self, width: f32) -> f32 {
        let room = width - self.min_list_width - SPLIT_GAP;
        (width * PANEL_SHARE).min(PANEL_MOST).min(room).max(self.panel_width)
    }
}

const SPLIT_GAP: f32 = 8.0;

/// The least height the list of a narrow [`master_detail`] gets before the area scrolls instead.
const LIST_MIN_HEIGHT: f32 = 240.0;

fn detail_id(id_salt: &str) -> Id {
    Id::unique(("master-detail", id_salt))
}

/// Opens the details of the list `id_salt` (for a selection made from outside, such as an evidence link).
/// The request waits until the list has a selection, so it may be made while the rows are still loading; it
/// is dropped when the user presses in the list.
pub fn open_details(ctx: &egui::Context, id_salt: &str) {
    ctx.data_mut(|d| d.insert_temp(detail_id(id_salt).with("pending"), true));
}

/// Where the id of the "Back to the list" bar in use is remembered.
fn back_focus_id() -> Id {
    Id::unique("hypsicare-back-to-list")
}

fn escape_owner_id() -> Id {
    Id::unique("hypsicare-escape-owner")
}

fn dialog_or_menu_id() -> Id {
    Id::unique("hypsicare-dialog-or-menu")
}

/// Whether a dialog or menu was open at the end of the last frame, and so takes this frame's `Esc`.
pub fn dialog_or_menu_was_open(ctx: &egui::Context) -> bool {
    ctx.data(|d| d.get_temp(dialog_or_menu_id())).unwrap_or(false)
}

/// Call at the end of every frame: remembers whether a dialog, menu or focused widget would take the next
/// `Esc`. egui drops the focus on `Esc` before the views run, and a menu of the top bar has closed by then,
/// so only the previous frame can tell.
pub fn note_escape_owner(ctx: &egui::Context) {
    // "Back to the list" having the focus does not take `Esc` from itself
    let back: Option<Id> = ctx.data(|d| d.get_temp(back_focus_id()));
    let open = ctx.memory(|m| m.top_modal_layer().is_some()) || egui::Popup::is_any_open(ctx);
    let owned = open || ctx.memory(|m| m.focused().is_some_and(|f| Some(f) != back));
    ctx.data_mut(|d| {
        d.insert_temp(dialog_or_menu_id(), open);
        d.insert_temp(escape_owner_id(), owned);
    });
}

/// Call when `Ctrl+F` was pressed, before the view draws: [`follow_focus`] then brings the search field that takes
/// the focus into view. Without such a field nothing moves.
pub fn follow_search(ctx: &egui::Context) {
    // the field takes the focus in this frame or, where the list has to come back first, in the next one
    ctx.data_mut(|d| d.insert_temp(search_wait_id(), 2_u8));
    ctx.request_repaint();
}

/// How many more frames may give a search field the focus after `Ctrl+F`.
fn search_wait_id() -> Id {
    Id::unique("hypsicare-follow-search")
}

/// Whether the search field that `Ctrl+F` asked for has taken the focus since the last frame.
fn search_arrived(ctx: &egui::Context) -> bool {
    let wait: u8 = ctx.data(|d| d.get_temp(search_wait_id())).unwrap_or(0);
    let arrived = wait > 0 && ctx.text_edit_focused();
    if wait > 0 {
        ctx.data_mut(|d| d.insert_temp(search_wait_id(), if arrived { 0 } else { wait - 1 }));
    }
    arrived
}

/// Call at the start of every frame: when `Tab` or `Ctrl+F` has moved the focus to a control that is out of sight
/// (below the fold of a small window, say), asks for it to be scrolled into view in this frame. (The events of a
/// frame are replaced when the next one begins, so asking at the end of a frame would be lost.)
pub fn follow_focus(ctx: &egui::Context) {
    let id = follow_id();
    let (mut frames, mut last): (u8, Option<Id>) = ctx.data(|d| d.get_temp(id)).unwrap_or_default();
    if ctx.input(|i| i.key_pressed(egui::Key::Tab)) {
        // the focus settles within a few frames of the key; the last two are left to [`follow_into`]
        frames = 6;
    }
    if search_arrived(ctx) {
        // the field may have had the focus before and been scrolled away since
        (frames, last) = (6, None);
    }
    let focused = ctx.memory(|m| m.focused());
    if frames > 0 {
        frames -= 1;
        if let Some(w) = focused
            && focused != last
            && let Some(r) = ctx.read_response(w)
            && !r.interact_rect.expand(0.5).contains_rect(r.rect)
        {
            // the widget answers this itself, so the scroll area that holds it gets the request
            ctx.input_mut(|i| {
                i.events.push(egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::ScrollIntoView,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: w.accesskit_id(),
                    data: None,
                }));
            });
        }
    }
    if frames > 0 {
        ctx.request_repaint();
    }
    ctx.data_mut(|d| d.insert_temp(id, (frames, focused)));
}

/// A list with the details of the selected item.
///
/// Wide enough (see [`MasterDetail::side_by_side`]) they are side by side. Otherwise the list has the whole
/// width under a "Show details" bar that names the selection, and the details take the whole width under a
/// "Back to the list" button; `Esc` also goes back. `content` draws one [`Pane`] per call.
pub fn master_detail(
    ui: &mut Ui,
    t: &Tokens,
    spec: MasterDetail<'_>,
    mut content: impl FnMut(&mut Ui, Pane, &mut DetailCtl),
) {
    let id = detail_id(spec.id_salt);
    let narrow = !spec.side_by_side(ui.available_width());
    let pending_id = id.with("pending");
    let pending = ui.data(|d| d.get_temp::<bool>(pending_id)).unwrap_or(false);
    let consumed = pending && spec.selected_name.is_some();
    if consumed {
        ui.data_mut(|d| d.remove::<bool>(pending_id));
    }
    let before: bool = ui.data(|d| d.get_temp(id)).unwrap_or(false);
    let stored = before || (consumed && narrow);
    let mut ctl = DetailCtl { open: stored, narrow };
    let shown_id = id.with("shown");
    let was_shown = ui.data(|d| d.get_temp::<bool>(shown_id)).unwrap_or(false);
    let shows = narrow && stored && spec.selected_name.is_some();
    ui.data_mut(|d| d.insert_temp(shown_id, shows));
    // A page scrolled down to the row must not open the details with "Back to the list" above the window; and
    // the way back returns to that row.
    let scrolled_id = id.with("scrolled");
    let to = |ui: &Ui, y: f32| {
        let at = egui::Rect::from_min_size(pos2(ui.cursor().min.x, y), vec2(1.0, 1.0));
        ui.scroll_to_rect_animation(at, Some(egui::Align::Min), egui::style::ScrollAnimation::none());
    };
    if shows && !was_shown {
        let past = ui.clip_rect().min.y - ui.cursor().min.y;
        if past > 0.0 {
            ui.data_mut(|d| d.insert_temp(scrolled_id, past));
            to(ui, ui.cursor().min.y);
        }
    } else if !shows
        && was_shown
        && let Some(past) = ui.data_mut(|d| d.remove_temp::<f32>(scrolled_id))
    {
        to(ui, ui.cursor().min.y + past);
    }
    // Opened by keyboard, the details take the focus to "Back to the list"; the way back returns it.
    let back_id = id.with("back");
    let show_id = id.with("show-details");
    let return_id = id.with("return-focus");
    if shows && !was_shown {
        let from = ui.ctx().memory(|m| m.focused());
        if let Some(from) = from.filter(|f| *f == show_id || crate::widgets::row_keys::is_row_stop(ui.ctx(), *f)) {
            ui.data_mut(|d| d.insert_temp(return_id, from));
            ui.ctx().memory_mut(|m| m.request_focus(back_id));
        } else {
            ui.data_mut(|d| d.remove::<Id>(return_id));
        }
    } else if !shows
        && was_shown
        && let Some(to) = ui.data_mut(|d| {
            let to = d.get_temp::<Id>(return_id);
            d.remove::<Id>(return_id);
            to
        })
        && ui.ctx().memory(|m| m.focused().is_none_or(|f| f == back_id))
    {
        ui.ctx().memory_mut(|m| m.request_focus(to));
        ui.ctx().request_repaint();
    }
    if !narrow {
        split(ui, t, spec.panel_in(ui.available_width()), &mut content, &mut ctl);
    } else if stored && spec.selected_name.is_some() {
        // `Esc` belongs to a dialog, a menu or a text field first
        let owned = ui.data(|d| d.get_temp::<bool>(escape_owner_id())).unwrap_or(false);
        ui.data_mut(|d| d.insert_temp(back_focus_id(), back_id));
        let free = !owned
            && ui.ctx().memory(|m| m.top_modal_layer().is_none() && m.focused().is_none_or(|f| f == back_id))
            && !egui::Popup::is_any_open(ui.ctx());
        if bar(ui, t, back_id, Glyph::ChevronLeft, "Back to the list", "")
            || (free && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)))
        {
            ctl.open = false;
            ui.ctx().request_repaint();
        }
        ui.add_space(theme::SPACE);
        content(ui, Pane::Details, &mut ctl);
    } else {
        ctl.open = false;
        // the user is using the list: a request still waiting for its row is stale
        if pending && !consumed {
            let list = ui.available_rect_before_wrap();
            if ui.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| list.contains(p))) {
                ui.data_mut(|d| d.remove::<bool>(pending_id));
            }
        }
        if let Some(name) = spec.selected_name
            && bar(ui, t, show_id, Glyph::ChevronRight, "Show details", name)
        {
            ctl.open = true;
            ui.ctx().request_repaint();
        }
        // on a very short window the list keeps a usable height and the whole of it scrolls
        if ui.available_height() < LIST_MIN_HEIGHT {
            egui::ScrollArea::vertical()
                .id_salt(("master-detail-list", spec.id_salt))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let size = vec2(ui.available_width(), LIST_MIN_HEIGHT);
                    ui.allocate_ui_with_layout(size, egui::Layout::top_down(egui::Align::Min), |ui| {
                        ui.set_min_height(LIST_MIN_HEIGHT);
                        content(ui, Pane::List, &mut ctl);
                    });
                });
        } else {
            content(ui, Pane::List, &mut ctl);
        }
    }
    if narrow && ctl.open != before {
        ui.ctx().request_repaint();
    }
    ui.data_mut(|d| d.insert_temp(id, ctl.open && narrow));
}

/// The full-width bar of the narrow layout: a chevron, `label` and, for "Show details", the selected item.
/// Its accessible name is `label` (plus `: name`).
fn bar(ui: &mut Ui, t: &Tokens, id: Id, g: Glyph, label: &str, name: &str) -> bool {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, 30.0), Sense::hover());
    let resp = ui.interact(rect, id, Sense::click());
    let full = if name.is_empty() { label.to_string() } else { format!("{label}: {name}") };
    let enabled = ui.is_enabled();
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, &full));
    if ui.is_rect_visible(rect) {
        let hot = resp.hovered() || resp.has_focus();
        let fill = if hot { t.bg_hover } else { t.bg_raised };
        let line = if hot { t.accent } else { t.line_control };
        ui.painter().rect(
            rect,
            CornerRadius::same(theme::CARD_RADIUS),
            fill,
            Stroke::new(1.0, line),
            egui::StrokeKind::Inside,
        );
        let icon = egui::Rect::from_center_size(pos2(rect.min.x + 16.0, rect.center().y), vec2(12.0, 12.0));
        paint_glyph(ui.painter(), icon, g, t.accent);
        let text = ui.painter().text(
            pos2(rect.min.x + 30.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            egui::TextStyle::Button.resolve(ui.style()),
            t.text,
        );
        if !name.is_empty() {
            let x = text.max.x + 10.0;
            let mut job = egui::text::LayoutJob::simple_singleline(
                name.to_string(),
                egui::TextStyle::Button.resolve(ui.style()),
                t.text_dim,
            );
            job.wrap = egui::text::TextWrapping::truncate_at_width((rect.max.x - 8.0 - x).max(0.0));
            let galley = ui.fonts_mut(|f| f.layout_job(job));
            ui.painter().galley(pos2(x, rect.center().y - galley.size().y / 2.0), galley, t.text_dim);
        }
    }
    resp.on_hover_text(full).clicked()
}

/// How many equal columns of at least `min_column_width` fit `available`, between 1 and `max_columns`.
#[must_use]
pub fn columns_for(available: f32, min_column_width: f32, max_columns: usize) -> usize {
    let gap = 2.0 * theme::SPACE;
    let fit = ((available + gap) / (min_column_width.max(1.0) + gap)).floor();
    let fit = if fit.is_finite() && fit > 0.0 { fit as usize } else { 1 };
    fit.clamp(1, max_columns.max(1))
}

/// The heights of the rows of a [`card_grid`], measured in the last frame.
#[derive(Debug, Clone, Default)]
struct GridRows {
    columns: usize,
    items: usize,
    tallest: Vec<f32>,
}

/// Where a [`card_grid`] leaves the height of the row for the card it is about to draw.
fn row_height_id() -> Id {
    Id::unique("hypsicare-card-row-height")
}

/// Where that card leaves the height of its own content.
fn card_height_id() -> Id {
    Id::unique("hypsicare-card-own-height")
}

/// Lays `items` cells out in rows of equal columns (see [`columns_for`]); `add` draws cell `i`. A short last
/// row keeps the column width of the others. The first card of each cell ([`card`], or a frame of the view's own
/// with [`grid_card`] in it) is as tall as the tallest one of its row.
pub fn card_grid(
    ui: &mut Ui,
    items: usize,
    min_column_width: f32,
    max_columns: usize,
    mut add: impl FnMut(&mut Ui, usize),
) {
    let n = columns_for(ui.available_width(), min_column_width, max_columns);
    // the grids of one `Ui` are told apart by their order
    let id = ui.make_persistent_id("card-grid");
    let pass = ui.ctx().cumulative_pass_nr();
    let nth = ui.data_mut(|d| {
        let seen: &mut (u64, usize) = d.get_temp_mut_or_default(id);
        *seen = if seen.0 == pass { (pass, seen.1 + 1) } else { (pass, 0) };
        seen.1
    });
    let id = id.with(nth);
    let last: GridRows = ui.data(|d| d.get_temp(id)).unwrap_or_default();
    let last = if last.columns == n && last.items == items { last.tallest } else { Vec::new() };
    let mut tallest = Vec::with_capacity(items.div_ceil(n));
    for (row, first) in (0..items).step_by(n).enumerate() {
        let height = last.get(row).copied().unwrap_or(0.0);
        let mut most = 0.0_f32;
        ui.columns(n, |cols| {
            for (col, i) in cols.iter_mut().zip(first..items) {
                col.data_mut(|d| {
                    d.insert_temp(row_height_id(), height);
                    d.remove::<f32>(card_height_id());
                });
                add(col, i);
                most = most.max(col.data_mut(|d| {
                    d.remove::<f32>(row_height_id());
                    d.remove_temp::<f32>(card_height_id()).unwrap_or(0.0)
                }));
            }
        });
        tallest.push(most);
    }
    let same = last.len() == tallest.len() && last.iter().zip(&tallest).all(|(a, b)| (a - b).abs() <= 0.5);
    if !same {
        ui.data_mut(|d| d.insert_temp(id, GridRows { columns: n, items, tallest }));
        ui.ctx().request_repaint();
    }
}

/// The content of a card with a frame of its own: call it inside the frame. In a [`card_grid`] it leaves room
/// below `add`, so that the card is as tall as the tallest one of its row; anywhere else it does nothing. [`card`]
/// does this itself.
pub fn grid_card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    // taken, so that a card inside this one does not get it too
    let height = ui.data_mut(|d| d.remove_temp::<f32>(row_height_id()));
    let r = add(ui);
    if let Some(height) = height {
        // measured before the room is added, or a row could only ever grow
        let own = ui.min_rect();
        ui.data_mut(|d| d.insert_temp(card_height_id(), own.height()));
        ui.expand_to_include_y(own.top() + height);
    }
    r
}

/// The main action of a view or dialog: an accent fill with a label colour chosen for contrast, label
/// centred.
pub fn primary_button(ui: &mut Ui, t: &Tokens, label: &str) -> Response {
    primary_button_enabled(ui, t, true, label)
}

/// [`primary_button`] that can be disabled. It is neutral then and its label stays readable: egui would fade the
/// accent fill and the label on it into each other.
pub fn primary_button_enabled(ui: &mut Ui, t: &Tokens, enabled: bool, label: &str) -> Response {
    let (fill, line, text) = if enabled {
        (t.accent, t.accent, RichText::new(label).color(t.on_fill(t.accent)).strong())
    } else {
        (t.bg_raised, t.line_control, RichText::new(label).color(t.text_faint))
    };
    let button = egui::Button::new((egui::Atom::grow(), text, egui::Atom::grow()))
        .fill(fill)
        .stroke(Stroke::new(1.0, line))
        .min_size(vec2(88.0, theme::BUTTON_HEIGHT));
    let fade = std::mem::replace(&mut ui.visuals_mut().disabled_alpha, 1.0);
    let r = ui.add_enabled(enabled, button);
    ui.visuals_mut().disabled_alpha = fade;
    r
}

/// For a view that fills the height (a header and filters above a table): under `min_height` points the view
/// is laid out `min_height` tall and the whole of it scrolls, so that nothing is squeezed out of reach.
pub fn page_scroll(ui: &mut Ui, id_salt: &str, min_height: f32, add: impl FnOnce(&mut Ui)) {
    if ui.available_height() >= min_height {
        add(ui);
        return;
    }
    egui::ScrollArea::vertical().id_salt(id_salt).auto_shrink([false, false]).show(ui, |ui| {
        let size = vec2(ui.available_width(), min_height);
        ui.allocate_ui_with_layout(size, egui::Layout::top_down(egui::Align::Min), |ui| {
            ui.set_min_height(min_height);
            add(ui);
        });
        follow_into(ui);
    });
}

/// For a scrolling page that holds other scrolling areas (a table, a details pane): call at the end of its
/// content. The innermost area takes the request of [`follow_focus`] and moves only its own rows, so the page
/// moves itself when the focused control is still out of its sight.
pub fn follow_into(ui: &Ui) {
    if let Some(row) = crate::widgets::row_keys::wanted_row(ui.ctx())
        && (row.top() < ui.clip_rect().top() - 0.5 || row.bottom() > ui.clip_rect().bottom() + 0.5)
    {
        ui.scroll_to_rect_animation(row, None, egui::style::ScrollAnimation::none());
        return;
    }
    let (frames, _): (u8, Option<Id>) = ui.data(|d| d.get_temp(follow_id())).unwrap_or_default();
    // only once the inner area has had its turn, so that the two scrolls do not add up
    if (1..=2).contains(&frames)
        && let Some(w) = ui.ctx().memory(|m| m.focused())
        // a table keeps its cursor row in sight itself; its stop lies on the header
        && !crate::widgets::row_keys::is_row_stop(ui.ctx(), w)
        && let Some(r) = ui.ctx().read_response(w)
        && r.layer_id == ui.layer_id()
        && ui.min_rect().contains(r.rect.center())
        && !ui.clip_rect().expand(0.5).contains_rect(r.rect)
    {
        // at once: an animation that is asked for again every frame starts again every frame
        ui.scroll_to_rect_animation(r.rect, None, egui::style::ScrollAnimation::none());
    }
}

fn follow_id() -> Id {
    Id::unique("hypsicare-follow-focus")
}

/// Call this first in a menu that holds controls (checkboxes, a search field, a scrolling list). egui draws the
/// widgets of a menu as bare text, without the outline that shows an unticked box or an empty field; this puts the
/// look of the page back, closer together, and keeps the scroll bar of a list visible beside its rows.
pub fn menu_controls_style(ui: &mut Ui) {
    let page = ui.ctx().global_style();
    let style = ui.style_mut();
    style.visuals.widgets = page.visuals.widgets.clone();
    style.spacing.button_padding = page.spacing.button_padding;
    style.spacing.item_spacing.y = theme::SPACE;
    let bar = &mut style.spacing.scroll;
    bar.bar_outer_margin = 0.0;
    bar.floating_width = 4.0;
    bar.floating_allocated_width = 2.0 * theme::SPACE;
    bar.dormant_handle_opacity = bar.active_handle_opacity;
    bar.dormant_background_opacity = bar.active_background_opacity;
}

/// Draws the mark of a selected control: an accent outline, so that the state does not rest on the tint.
pub fn mark_selected(ui: &Ui, r: &Response) {
    let t = theme::current(ui.ctx()).tokens;
    ui.painter().rect_stroke(r.rect, CornerRadius::same(4), Stroke::new(1.5, t.accent), egui::StrokeKind::Inside);
}

/// [`Ui::selectable_label`] with the selection mark ([`mark_selected`]). Use it instead of egui's.
pub fn selectable_label<'a>(ui: &mut Ui, checked: bool, text: impl egui::IntoAtoms<'a>) -> Response {
    let r = ui.add(egui::Button::selectable(checked, text));
    if checked && ui.is_rect_visible(r.rect) {
        mark_selected(ui, &r);
    }
    r
}

/// [`Ui::selectable_value`] with the selection mark. Use it instead of egui's.
pub fn selectable_value<'a, V: PartialEq>(
    ui: &mut Ui,
    current: &mut V,
    value: V,
    text: impl egui::IntoAtoms<'a>,
) -> Response {
    let mut r = selectable_label(ui, *current == value, text);
    if r.clicked() && *current != value {
        *current = value;
        r.mark_changed();
    }
    r
}

/// The mark of a selected table row: an accent bar at its left edge. Call it in the FIRST cell of the
/// selected row of a table built directly on `egui_extras` ([`super::VirtualTable`] does it itself).
pub fn selected_row_mark(ui: &Ui) {
    let t = theme::current(ui.ctx()).tokens;
    let (clip, cell) = (ui.clip_rect(), ui.max_rect());
    let bar = egui::Rect::from_min_max(pos2(clip.min.x, cell.min.y), pos2(clip.min.x + 3.0, cell.max.y));
    ui.painter().rect_filled(bar, CornerRadius::same(1), t.accent);
}

/// A raised card with the standard padding, radius and border, as wide as the space left. Returns what `add`
/// returns.
pub fn card<R>(ui: &mut Ui, t: &Tokens, add: impl FnOnce(&mut Ui) -> R) -> R {
    Frame::new()
        .fill(t.bg_raised)
        .stroke(Stroke::new(1.0, t.line))
        .corner_radius(CornerRadius::same(theme::CARD_RADIUS))
        .inner_margin(Margin::same(theme::CARD_PADDING as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            grid_card(ui, add)
        })
        .inner
}

/// The time between two frames of a turning [`spinner`].
const SPINNER_FRAME: std::time::Duration = std::time::Duration::from_millis(50);

/// A turning ring, as big as a control. Use this and not `ui.spinner()`, which redraws the whole window as
/// often as the screen can show it for as long as something loads.
pub fn spinner(ui: &mut Ui) -> Response {
    let size = ui.spacing().interact_size.y;
    ui.add(spinner_sized(size))
}

/// [`spinner`] with `size` points a side.
pub fn spinner_sized(size: f32) -> impl egui::Widget {
    move |ui: &mut Ui| {
        let (rect, response) = ui.allocate_exact_size(egui::Vec2::splat(size), Sense::hover());
        response.widget_info(|| egui::WidgetInfo::new(egui::Role::ProgressIndicator));
        if ui.is_rect_visible(rect) {
            ui.ctx().request_repaint_after(SPINNER_FRAME);
            let color = theme::current(ui.ctx()).tokens.text_dim;
            let radius = size * 0.5 - 2.0;
            let start = (ui.input(|i| i.time) % 1.0) as f32 * std::f32::consts::TAU;
            let points = (0..=20).map(|i| {
                rect.center() + radius * egui::Vec2::angled(start + i as f32 / 20.0 * 1.5 * std::f32::consts::PI)
            });
            ui.painter().add(egui::Shape::line(points.collect(), Stroke::new((size / 9.0).clamp(1.5, 3.0), color)));
        }
        response
    }
}

/// The one look of "still reading": a spinner, the data state "waiting" (UI_DESIGN section 3) and `what`
/// (such as "Reading the device list…").
pub fn loading(ui: &mut Ui, what: &str) {
    let color = theme::current(ui.ctx()).tokens.text_dim;
    ui.horizontal_wrapped(|ui| {
        spinner(ui);
        state_label(ui, &describe_state(DataState::Waiting, None, &StateHints::default()));
        ui.add(egui::Label::new(RichText::new(what).color(color)).wrap());
    });
}

/// The one look of a view's headline count ("Showing 36 of 41 processes"): body text, held to the measure.
pub fn summary_line(ui: &mut Ui, text: impl Into<String>) {
    let color = theme::current(ui.ctx()).tokens.text;
    prose(ui, RichText::new(text.into()).color(color));
}

/// A caption-sized line in the dim text colour.
pub fn dim(ui: &mut Ui, t: &Tokens, text: impl Into<String>) {
    ui.label(RichText::new(text).size(theme::SIZE_CAPTION).color(t.text_dim));
}

/// How far a scroll bar runs outside its scroll area, in the margin at the right (`spacing.scroll` in the theme),
/// and a little more.
const SCROLL_BAR_ROOM: f32 = 8.0;

/// Lets the scroll bar of the area drawn next in `ui` show in the margin at its right. Needed where `ui` cuts its
/// content off at its own edge, as a nested `egui::Panel` does: the bar would be cut off too.
pub fn scroll_bar_room(ui: &mut Ui) {
    let mut clip = ui.clip_rect();
    clip.max.x = clip.max.x.max(ui.max_rect().max.x + SCROLL_BAR_ROOM);
    ui.set_clip_rect(clip);
}

/// The rectangles of a list and of the side panel at its right, which stays clear of the status bar.
fn split_rects(avail: egui::Rect, panel_w: f32) -> (egui::Rect, egui::Rect) {
    let w = panel_w.min(avail.width() * 0.45).max(120.0);
    let left = egui::Rect::from_min_max(avail.min, pos2((avail.max.x - w - SPLIT_GAP).max(avail.min.x), avail.max.y));
    let foot = (avail.max.y - SPLIT_GAP).max(avail.min.y);
    let right = egui::Rect::from_min_max(pos2(avail.max.x - w, avail.min.y), pos2(avail.max.x, foot));
    (left, right)
}

/// The list beside a side panel. Its scroll bar runs in the gap between them.
fn main_area(ui: &mut Ui, rect: egui::Rect, add: impl FnOnce(&mut Ui)) {
    ui.scope_builder(UiBuilder::new().max_rect(rect), |ui| {
        ui.shrink_clip_rect(rect.with_max_x(rect.max.x + SPLIT_GAP));
        add(ui);
    });
}

fn side_panel(ui: &mut Ui, t: &Tokens, rect: egui::Rect, add: impl FnOnce(&mut Ui)) {
    ui.scope_builder(UiBuilder::new().max_rect(rect), |ui| {
        ui.shrink_clip_rect(rect);
        let margin = 10.0;
        Frame::new()
            .fill(t.bg_panel)
            .stroke(Stroke::new(1.0, t.line))
            .corner_radius(CornerRadius::same(theme::CARD_RADIUS))
            .inner_margin(Margin::same(margin as i8))
            .show(ui, |ui| {
                ui.set_min_size(vec2(rect.width() - 2.0 * margin - 2.0, (rect.height() - 2.0 * margin - 2.0).max(0.0)));
                ui.set_max_size(ui.min_size());
                add(ui);
            });
    });
}

fn split(
    ui: &mut Ui,
    t: &Tokens,
    panel_w: f32,
    content: &mut impl FnMut(&mut Ui, Pane, &mut DetailCtl),
    ctl: &mut DetailCtl,
) {
    let (left, right) = split_rects(ui.available_rect_before_wrap(), panel_w);
    main_area(ui, left, |ui| content(ui, Pane::List, ctl));
    side_panel(ui, t, right, |ui| content(ui, Pane::Details, ctl));
}

/// Splits the remaining space into a main area on the left and a framed side panel of `panel_w` on the
/// right. The panels of `egui::Panel` only work at the root of a layout; this works inside any `Ui`. It does
/// not adapt to narrow areas: views use [`master_detail`].
pub fn split_right(ui: &mut Ui, t: &Tokens, panel_w: f32, main: impl FnOnce(&mut Ui), side: impl FnOnce(&mut Ui)) {
    let (left, right) = split_rects(ui.available_rect_before_wrap(), panel_w);
    main_area(ui, left, main);
    side_panel(ui, t, right, side);
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;
    use egui_kittest::kittest::{NodeT, Queryable};

    #[test]
    fn width_classes_and_columns() {
        assert_eq!(WidthClass::of(599.9), WidthClass::Compact);
        assert_eq!(WidthClass::of(600.0), WidthClass::Medium);
        assert_eq!(WidthClass::of(960.0), WidthClass::Wide);
        assert_eq!(columns_for(460.0, 300.0, 3), 1);
        assert_eq!(columns_for(620.0, 300.0, 3), 2);
        assert_eq!(columns_for(3000.0, 300.0, 3), 3);
        assert_eq!(columns_for(10.0, 300.0, 3), 1);
        assert_eq!(columns_for(f32::NAN, 300.0, 3), 1);
        assert_eq!(columns_for(100.0, 0.0, 0), 1);
    }

    #[test]
    fn master_detail_is_side_by_side_only_when_both_fit() {
        let md = MasterDetail::new("x", None).panel_width(272.0);
        assert!(md.side_by_side(720.0) && !md.side_by_side(719.0));
    }

    #[test]
    fn a_wrapped_subtitle_starts_below_the_title_without_controls() {
        for width in [200.0, 300.0, 400.0, 480.0] {
            let sub = "Appearance and display units. Changes apply at once and are saved automatically.";
            let mut h = Harness::builder().with_size(egui::vec2(width, 300.0)).build_ui(move |ui| {
                let t = theme::Theme::dark().tokens;
                page_header(ui, &t, "Settings", sub, |_| {});
            });
            h.run_steps(4);
            let (title, sub) = (h.get_by_label("Settings").rect(), h.get_by_label(sub).rect());
            let apart = sub.min.y >= title.max.y - 0.5 || sub.min.x >= title.max.x;
            assert!(apart && sub.max.x <= width + 0.5, "{width}: {sub:?} over {title:?}");
        }
    }

    #[test]
    fn many_controls_stay_inside_and_stay_put_at_every_width() {
        const NAMES: [&str; 5] = ["Refresh list", "Export table", "Compare runs", "Open folder", "Clear all"];
        let mut h = Harness::builder().with_size(egui::vec2(1200.0, 300.0)).build_ui(|ui| {
            let t = theme::Theme::dark().tokens;
            page_header(ui, &t, "Net", "", |ui| {
                for n in NAMES {
                    let _ = ui.button(n);
                }
            });
        });
        let rects = |h: &Harness<'_>| NAMES.map(|n| h.get_by_label(n).rect());
        for step in (0..=100).rev().chain(0..=100) {
            let width = 200.0 + step as f32 * 10.0;
            h.set_size(egui::vec2(width, 300.0));
            h.run_steps(4);
            let first = rects(&h);
            h.run_steps(1);
            assert_eq!(first, rects(&h), "{width}: the controls move between frames");
            for r in first {
                assert!(r.min.x >= 0.0 && r.max.x <= width + 0.5, "{width}: {r:?}");
            }
        }
    }

    fn header_harness(width: f32) -> Harness<'static> {
        let mut h = Harness::builder().with_size(egui::vec2(width, 300.0)).build_ui(|ui| {
            let t = theme::Theme::dark().tokens;
            page_header(ui, &t, "A rather long title", "with a subtitle of some length", |ui| {
                let _ = ui.button("First action");
                let _ = ui.button("Second action");
            });
        });
        h.run_steps(4);
        h
    }

    #[test]
    fn the_header_keeps_everything_inside_and_apart_at_any_width() {
        for width in [200.0, 320.0, 480.0, 640.0, 1200.0] {
            let h = header_harness(width);
            let title = h.get_by_label("A rather long title").rect();
            let buttons: Vec<egui::Rect> =
                ["First action", "Second action"].iter().map(|l| h.get_by_label(l).rect()).collect();
            for b in &buttons {
                assert!(b.max.x <= width + 0.5 && b.min.x >= 0.0, "{width}: {b:?}");
                assert!(!b.intersects(title), "{width}: {b:?} over the title {title:?}");
            }
            assert!(!buttons[0].intersects(buttons[1]), "{width}");
        }
        let wide = header_harness(1200.0);
        let (t, b) = (wide.get_by_label("A rather long title").rect(), wide.get_by_label("Second action").rect());
        assert!((t.center().y - b.center().y).abs() < 4.0 && b.max.x > 1100.0, "one row, controls at the right");
    }

    #[test]
    fn narrow_master_detail_opens_on_request_and_goes_back() {
        let mut h = Harness::builder().with_size(egui::vec2(400.0, 300.0)).build_ui(|ui| {
            let t = theme::Theme::dark().tokens;
            master_detail(ui, &t, MasterDetail::new("test", Some("the item")), |ui, pane, ctl| match pane {
                Pane::List => {
                    if ui.button("a row").clicked() {
                        ctl.open();
                    }
                }
                Pane::Details => {
                    ui.label("the details");
                }
            });
        });
        h.run_steps(3);
        assert!(h.query_by_label("the details").is_none(), "a selection alone does not open them");
        h.get_by_label("a row").click();
        h.run_steps(3);
        h.get_by_label("the details");
        h.get_by_label("Back to the list").click();
        h.run_steps(3);
        h.get_by_label("Show details: the item").click();
        h.run_steps(3);
        h.get_by_label("the details");
        h.key_press(egui::Key::Escape);
        h.run_steps(3);
        h.get_by_label("a row");
    }

    #[test]
    fn wide_master_detail_shows_both() {
        let mut h = Harness::builder().with_size(egui::vec2(900.0, 300.0)).build_ui(|ui| {
            let t = theme::Theme::dark().tokens;
            master_detail(ui, &t, MasterDetail::new("test2", Some("x")), |ui, pane, _| {
                ui.label(if pane == Pane::List { "the list" } else { "the details" });
            });
        });
        h.run_steps(3);
        h.get_by_label("the list");
        h.get_by_label("the details");
        assert!(h.query_by_label_contains("Show details").is_none());
    }

    #[test]
    fn tab_scrolls_the_focused_control_into_view() {
        let mut h = Harness::builder().with_size(vec2(300.0, 120.0)).build_ui(|ui| {
            follow_focus(ui.ctx());
            egui::ScrollArea::vertical().show(ui, |ui| {
                for i in 0..20 {
                    let _ = ui.button(format!("button {i}"));
                }
            });
        });
        h.run_steps(2);
        for i in 0..20 {
            h.key_press(egui::Key::Tab);
            h.run_steps(8);
            let r = h.get_by_label(&format!("button {i}")).rect();
            assert!(r.min.y >= -0.5 && r.max.y <= 120.5, "button {i} has the focus and is out of sight: {r:?}");
        }
    }

    #[test]
    fn card_grid_uses_equal_columns_and_every_cell() {
        let mut h = Harness::builder().with_size(egui::vec2(700.0, 300.0)).build_ui(|ui| {
            card_grid(ui, 3, 300.0, 3, |ui, i| {
                let _ = ui.button(format!("cell {i}"));
            });
        });
        h.run_steps(2);
        let r: Vec<egui::Rect> = (0..3).map(|i| h.get_by_label(&format!("cell {i}")).rect()).collect();
        assert!((r[0].min.y - r[1].min.y).abs() < 1.0 && r[1].min.x > 300.0, "two in the first row");
        assert!(r[2].min.y > r[0].max.y && (r[2].min.x - r[0].min.x).abs() < 1.0, "the third below the first");
    }

    #[test]
    fn a_primary_button_is_clickable_and_can_be_disabled() {
        let mut h = Harness::new_ui(|ui| {
            let t = theme::Theme::light().tokens;
            let _ = primary_button(ui, &t, "Run");
            let _ = primary_button_enabled(ui, &t, false, "Cannot");
        });
        h.run_steps(2);
        h.get_by_label("Run");
        assert!(h.get_by_label("Cannot").accesskit_node().is_disabled());
    }

    #[test]
    fn a_disabled_primary_button_is_neutral_and_readable() {
        for kind in theme::ThemeKind::ALL {
            let t = theme::Theme::of(kind).tokens;
            assert!(theme::contrast(t.text_faint, t.bg_raised) >= 4.5, "{kind:?}");
            let ctx = egui::Context::default();
            theme::Theme::of(kind).apply(&ctx);
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                let _ = primary_button_enabled(ui, &t, false, "Cannot");
                assert!(ui.visuals().disabled_alpha < 1.0, "what follows still fades");
            });
            out.textures_delta.clear();
            let drawn = out.shapes.iter().any(|s| match &s.shape {
                egui::Shape::Rect(r) => r.fill == t.bg_raised && r.stroke.color == t.line_control,
                _ => false,
            });
            assert!(drawn, "{kind:?}: the neutral fill and outline are not faded");
        }
    }

    /// The rectangles of cards whose number of lines the test sets, from the labels in them.
    fn grid_harness(lines: Vec<usize>) -> Harness<'static, (Vec<usize>, Vec<egui::Rect>)> {
        Harness::builder().with_size(vec2(700.0, 700.0)).build_ui_state(
            |ui, (lines, rects): &mut (Vec<usize>, Vec<egui::Rect>)| {
                let t = theme::Theme::dark().tokens;
                rects.clear();
                for _ in 0..2 {
                    card_grid(ui, lines.len(), 300.0, 3, |ui, i| {
                        let top = ui.cursor().min;
                        card(ui, &t, |ui| {
                            for k in 0..lines[i] {
                                ui.label(format!("line {k}"));
                            }
                            // a grid of cards inside a card is a grid of its own
                            card_grid(ui, 1, 300.0, 1, |ui, _| card(ui, &t, |_| {}));
                        });
                        rects.push(egui::Rect::from_min_max(top, ui.min_rect().max));
                    });
                }
            },
            (lines, Vec::new()),
        )
    }

    #[test]
    fn the_cards_of_a_row_are_equally_tall_and_shrink_again() {
        let mut h = grid_harness(vec![1, 6, 2]);
        h.run_steps(3);
        let first = h.state().1.clone();
        assert_eq!(first.len(), 6);
        for grid in first.chunks(3) {
            assert!((grid[0].height() - grid[1].height()).abs() < 0.5, "one row, one height: {grid:?}");
            assert!(grid[2].height() < grid[1].height() - 20.0, "the next row has its own: {grid:?}");
        }
        for _ in 0..3 {
            h.run_steps(1);
            assert_eq!(h.state().1, first, "nothing moves once it has settled");
        }
        h.state_mut().0 = vec![1, 2, 2];
        h.run_steps(3);
        let small = h.state().1.clone();
        assert!(small[0].height() < first[0].height() - 40.0, "shorter content makes the row shorter");
        assert!((small[0].height() - small[1].height()).abs() < 0.5);
        h.state_mut().0 = vec![9, 2, 2, 4];
        h.run_steps(3);
        let grown = h.state().1.clone();
        assert!((grown[0].height() - grown[1].height()).abs() < 0.5 && grown[1].height() > first[1].height());
        // it stops asking for frames
        h.run();
    }

    #[test]
    fn a_large_window_gives_the_details_more_room_but_never_the_lists() {
        let md = MasterDetail::new("x", None).panel_width(272.0).min_list_width(520.0);
        assert_eq!(md.panel_in(800.0), 272.0, "just side by side");
        assert_eq!(md.panel_in(1052.0), 1052.0 * PANEL_SHARE);
        assert_eq!(md.panel_in(3000.0), PANEL_MOST);
        let greedy = MasterDetail::new("x", None).panel_width(280.0).min_list_width(900.0);
        assert_eq!(greedy.panel_in(1200.0), 292.0, "the list keeps its minimum");
        assert_eq!(
            MasterDetail::new("x", None).panel_width(600.0).panel_in(1600.0),
            600.0,
            "never under its own width"
        );
        let area = egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(1000.0, 500.0));
        let (list, panel) = split_rects(area, 300.0);
        assert_eq!((list.max.y, panel.max.y), (500.0, 492.0), "the panel's border is clear of the status bar");
    }

    #[test]
    fn the_scroll_bar_of_a_list_runs_in_the_gap_beside_it() {
        let mut h = Harness::builder().with_size(vec2(1000.0, 300.0)).build_ui(|ui| {
            theme::Theme::dark().apply(ui.ctx());
            let t = theme::Theme::dark().tokens;
            split_right(
                ui,
                &t,
                300.0,
                |ui| {
                    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                        for i in 0..60 {
                            ui.add_sized(vec2(ui.available_width(), 20.0), egui::Button::new(format!("row {i}")));
                        }
                    });
                },
                |ui| {
                    ui.label("side");
                },
            );
        });
        h.run_steps(4);
        let row = h.get_by_label("row 1").rect();
        let bar = h.get_by_role(egui::accesskit::Role::ScrollBar).rect();
        assert!(bar.max.x > row.max.x + 4.0 && bar.max.x <= row.max.x + SPLIT_GAP, "{bar:?} beside {row:?}");
        let handle = |s: &egui::epaint::ClippedShape| match &s.shape {
            egui::Shape::Rect(r) => (r.rect.max.x - bar.max.x).abs() < 0.5 && s.clip_rect.max.x >= r.rect.max.x,
            _ => false,
        };
        h.hover_at(row.center());
        h.run_steps(10);
        assert!(h.output().shapes.iter().any(handle), "the bar is not cut off at the edge of the list");
    }

    #[test]
    fn a_page_in_a_panel_of_its_own_can_make_room_for_the_bar() {
        for room in [false, true] {
            let mut h = Harness::builder().with_size(vec2(600.0, 300.0)).build_ui(move |ui| {
                theme::Theme::dark().apply(ui.ctx());
                egui::Panel::left("own").exact_size(300.0).resizable(false).frame(Frame::new()).show(ui, |ui| {
                    if room {
                        scroll_bar_room(ui);
                    }
                    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                        for i in 0..60 {
                            ui.label(format!("line {i}"));
                        }
                    });
                });
            });
            h.hover_at(pos2(100.0, 100.0));
            h.run_steps(12);
            let bar = h.get_by_role(egui::accesskit::Role::ScrollBar).rect();
            let whole = h.output().shapes.iter().any(|s| match &s.shape {
                egui::Shape::Rect(r) => (r.rect.max.x - bar.max.x).abs() < 0.5 && s.clip_rect.max.x >= r.rect.max.x,
                _ => false,
            });
            assert_eq!(whole, room, "{bar:?}");
        }
    }

    #[test]
    fn controls_in_a_menu_get_their_outline_back() {
        let ctx = egui::Context::default();
        theme::Theme::dark().apply(&ctx);
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::containers::menu::menu_style(ui.style_mut());
            menu_controls_style(ui);
            let t = theme::Theme::dark().tokens;
            assert_eq!(ui.visuals().widgets.inactive.bg_stroke, Stroke::new(1.0, t.line_control));
            assert_eq!(ui.visuals().widgets.hovered.bg_stroke, Stroke::new(1.0, t.accent));
            assert_eq!(ui.visuals().widgets.inactive.weak_bg_fill, t.bg_raised);
            assert!(ui.spacing().scroll.dormant_handle_opacity > 0.0);
        });
        out.textures_delta.clear();
    }

    fn two_panes(ui: &mut Ui, name: Option<&str>, field: &mut String) {
        let t = theme::current(ui.ctx()).tokens;
        master_detail(ui, &t, MasterDetail::new("t", name), |ui, pane, _| match pane {
            Pane::List => {
                ui.label("the list");
            }
            Pane::Details => {
                ui.add(egui::TextEdit::singleline(field).id_salt("field"));
            }
        });
        note_escape_owner(ui.ctx());
    }

    #[test]
    fn a_request_for_details_waits_for_the_selection() {
        let mut h = Harness::builder()
            .with_size(vec2(300.0, 300.0))
            .build_ui_state(|ui, name: &mut Option<String>| two_panes(ui, name.as_deref(), &mut String::new()), None);
        open_details(&h.ctx, "t");
        h.run_steps(2);
        assert!(h.query_by_label("Back to the list").is_none());
        *h.state_mut() = Some("late".into());
        h.run_steps(3);
        h.get_by_label("Back to the list").click();
        h.run_steps(3);
        assert!(h.query_by_label("Back to the list").is_none(), "the request was used up");

        // a press in the list drops a request that still waits
        *h.state_mut() = None;
        open_details(&h.ctx, "t");
        h.run_steps(2);
        h.get_by_label("the list").click();
        h.run_steps(2);
        *h.state_mut() = Some("late".into());
        h.run_steps(3);
        assert!(h.query_by_label("Back to the list").is_none());
    }

    #[test]
    fn esc_leaves_a_text_field_in_the_details_before_going_back() {
        let mut h = Harness::builder()
            .with_size(vec2(300.0, 300.0))
            .build_ui_state(|ui, text: &mut String| two_panes(ui, Some("x"), text), String::new());
        open_details(&h.ctx, "t");
        h.run_steps(3);
        h.get_by_role(egui::accesskit::Role::TextInput).click();
        h.run_steps(3);
        assert!(h.ctx.memory(|m| m.focused().is_some()));
        h.key_press(egui::Key::Escape);
        h.run_steps(3);
        h.get_by_label("Back to the list");
        h.key_press(egui::Key::Escape);
        h.run_steps(3);
        assert!(h.query_by_label("Back to the list").is_none());
    }
}

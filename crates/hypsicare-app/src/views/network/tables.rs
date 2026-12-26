//! The routes table, the local connections table and the per-process bandwidth panel.
//!
//! Only metadata is shown (addresses, ports, state, queue sizes, owner): packet contents are never read.

use super::super::ViewCtx;
use super::paint::{card, key};
use super::{detail_prose, small_prose};
use crate::theme;
use crate::units::UnitPrefs;
use crate::widgets::{
    Column, StateHints, TableState, VirtualTable, caption, describe_missing, reading_label, reading_value,
    sanitize_inline, section_heading, state_label, text_width,
};
use egui::{Align, Layout, RichText, Ui, vec2};
use hypsicare_core::{Reading, Unavailable, Unit};
use hypsicare_net::NetworkSnapshot;
use hypsicare_net::conns::{Connection, ProcessRef, Proto, SockState};
use hypsicare_net::routes::Route;
use std::cmp::Ordering;

/// Rows a table shows before it scrolls.
const ROWS_SHOWN: usize = 9;
/// Height of a row of both tables, without the margin of its cells.
const ROW_HEIGHT: f32 = 20.0;

/// One route.
pub(super) struct RouteRow {
    iface: String,
    dest: String,
    prefix: u8,
    gateway: String,
    metric: u32,
    is_default: bool,
    v6: bool,
}

impl RouteRow {
    fn new(r: &Route, v6: bool) -> Self {
        Self {
            iface: sanitize_inline(&r.iface, 24),
            dest: if r.prefix_len == 0 { "default".to_string() } else { format!("{}/{}", r.destination, r.prefix_len) },
            prefix: r.prefix_len,
            gateway: r.gateway.map_or_else(|| "on-link".to_string(), |g| g.to_string()),
            metric: r.metric,
            is_default: r.is_default_gateway(),
            v6,
        }
    }
}

/// One local socket.
pub(super) struct ConnRow {
    proto: Proto,
    local: String,
    remote: String,
    state: SockState,
    owner: Reading<ProcessRef>,
    tx_queue: u64,
    rx_queue: u64,
}

impl ConnRow {
    fn new(c: &Connection) -> Self {
        Self {
            proto: c.proto,
            local: c.local.to_string(),
            remote: if c.remote.port() == 0 && c.remote.ip().is_unspecified() {
                "any".to_string()
            } else {
                c.remote.to_string()
            },
            state: c.state,
            owner: c.owner.clone(),
            tx_queue: c.tx_queue,
            rx_queue: c.rx_queue,
        }
    }
}

fn proto_words(p: Proto) -> &'static str {
    match p {
        Proto::Tcp4 => "TCP",
        Proto::Tcp6 => "TCP6",
        Proto::Udp4 => "UDP",
        Proto::Udp6 => "UDP6",
    }
}

fn state_words(s: SockState) -> String {
    match s {
        SockState::Established => "established".into(),
        SockState::SynSent => "syn sent".into(),
        SockState::SynRecv => "syn received".into(),
        SockState::FinWait1 => "fin wait 1".into(),
        SockState::FinWait2 => "fin wait 2".into(),
        SockState::TimeWait => "time wait".into(),
        SockState::Close => "unconnected".into(),
        SockState::CloseWait => "close wait".into(),
        SockState::LastAck => "last ack".into(),
        SockState::Listen => "listening".into(),
        SockState::Closing => "closing".into(),
        SockState::Other(n) => format!("state {n}"),
    }
}

/// Which sockets the connections table lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum ConnFilter {
    /// Everything.
    #[default]
    All,
    /// Established connections.
    Established,
    /// Listening sockets.
    Listening,
}

impl ConnFilter {
    fn matches(self, s: SockState) -> bool {
        match self {
            Self::All => true,
            Self::Established => s == SockState::Established,
            Self::Listening => s == SockState::Listen,
        }
    }
}

/// Table cells cut their text with an ellipsis instead of wrapping or running on, and keep its colour in the
/// marked row.
fn cut(ui: &mut Ui) {
    ui.visuals_mut().override_text_color = Some(theme::current(ui.ctx()).tokens.text);
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
}

/// In a wrapping row: a gap before `name` and the `width` points that belong to it, or a new line for both.
fn keep_together(ui: &mut Ui, name: &str, width: f32) {
    const GAP: f32 = 10.0;
    let need = text_width(ui, name, &egui::TextStyle::Small) + ui.spacing().item_spacing.x + width;
    if ui.available_size_before_wrap().x >= GAP + need {
        ui.add_space(GAP);
    } else {
        ui.end_row();
        // the height of a field, so that the name before it is centred on it
        ui.set_row_height(theme::BUTTON_HEIGHT);
    }
}

/// The metric of a route in words. The kernel gives its own fallback routes the largest number there is.
fn metric_words(metric: u32) -> String {
    if metric == u32::MAX { format!("lowest priority ({metric})") } else { format!("metric {metric}") }
}

fn routes_table() -> VirtualTable<RouteRow> {
    VirtualTable::new(
        vec![
            Column {
                title: "Interface",
                width: 110.0,
                cmp: Some(|a: &RouteRow, b: &RouteRow| a.iface.cmp(&b.iface)),
                cell: |ui: &mut Ui, r: &RouteRow| {
                    cut(ui);
                    ui.label(&r.iface).on_hover_ui(|ui| {
                        let (dest, metric) = (&r.dest, metric_words(r.metric));
                        ui.label(format!("{dest} on {} via {}, {metric}", r.iface, r.gateway));
                    });
                },
                right: false,
            },
            Column {
                title: "Destination",
                width: 190.0,
                cmp: Some(|a: &RouteRow, b: &RouteRow| a.prefix.cmp(&b.prefix).then_with(|| a.dest.cmp(&b.dest))),
                cell: |ui: &mut Ui, r: &RouteRow| {
                    cut(ui);
                    let t = theme::current(ui.ctx()).tokens;
                    let text = RichText::new(&r.dest).monospace();
                    ui.label(if r.is_default { text.color(t.accent).strong() } else { text });
                    if r.v6 {
                        ui.label(RichText::new("IPv6").size(theme::SIZE_CAPTION).color(t.text_faint));
                    }
                },
                right: false,
            },
            Column {
                title: "Gateway",
                width: 170.0,
                cmp: Some(|a: &RouteRow, b: &RouteRow| a.gateway.cmp(&b.gateway)),
                cell: |ui: &mut Ui, r: &RouteRow| {
                    cut(ui);
                    ui.label(RichText::new(&r.gateway).monospace());
                },
                right: false,
            },
            Column {
                title: "Metric",
                width: 70.0,
                cmp: Some(|a: &RouteRow, b: &RouteRow| a.metric.cmp(&b.metric)),
                cell: |ui: &mut Ui, r: &RouteRow| {
                    cut(ui);
                    if r.metric == u32::MAX {
                        let t = theme::current(ui.ctx()).tokens;
                        ui.label(RichText::new("none").color(t.text_faint)).on_hover_text(metric_words(r.metric));
                    } else {
                        ui.label(RichText::new(r.metric.to_string()).monospace());
                    }
                },
                right: true,
            },
        ],
        |r| format!("{} {} {} {}", r.iface, r.dest, r.gateway, if r.is_default { "default" } else { "" }),
    )
    .with_row_name(|r: &RouteRow| format!("{} {}", r.iface, r.dest))
    .with_row_height(ROW_HEIGHT)
    .with_priorities(&[u8::MAX, u8::MAX, 5, 1])
    .with_max_widths(&[220.0, 380.0, 340.0, 120.0])
}

fn owner_text(p: &ProcessRef) -> String {
    format!("{} ({})", sanitize_inline(&p.comm, 24), p.pid)
}

fn conn_table() -> VirtualTable<ConnRow> {
    VirtualTable::new(
        vec![
            Column {
                title: "Proto",
                width: 56.0,
                cmp: Some(|a: &ConnRow, b: &ConnRow| proto_words(a.proto).cmp(proto_words(b.proto))),
                cell: |ui: &mut Ui, r: &ConnRow| {
                    cut(ui);
                    ui.label(proto_words(r.proto));
                },
                right: false,
            },
            Column {
                title: "Local",
                width: 170.0,
                cmp: Some(|a: &ConnRow, b: &ConnRow| a.local.cmp(&b.local)),
                cell: |ui: &mut Ui, r: &ConnRow| {
                    cut(ui);
                    ui.label(RichText::new(&r.local).monospace()).on_hover_ui(|ui| {
                        let owner = match &r.owner {
                            Reading::Value(p) => owner_text(p),
                            Reading::Unavailable(m) => describe_missing(m, &StateHints::thing("socket owner")).words,
                        };
                        ui.label(format!(
                            "{} {} to {} \u{b7} {} \u{b7} {owner} \u{b7} queued tx {} / rx {}",
                            proto_words(r.proto),
                            r.local,
                            r.remote,
                            state_words(r.state),
                            r.tx_queue,
                            r.rx_queue
                        ));
                    });
                },
                right: false,
            },
            Column {
                title: "Remote",
                width: 170.0,
                cmp: Some(|a: &ConnRow, b: &ConnRow| a.remote.cmp(&b.remote)),
                cell: |ui: &mut Ui, r: &ConnRow| {
                    cut(ui);
                    ui.label(RichText::new(&r.remote).monospace());
                },
                right: false,
            },
            Column {
                title: "State",
                width: 100.0,
                cmp: Some(|a: &ConnRow, b: &ConnRow| state_words(a.state).cmp(&state_words(b.state))),
                cell: |ui: &mut Ui, r: &ConnRow| {
                    cut(ui);
                    ui.label(state_words(r.state));
                },
                right: false,
            },
            Column {
                title: "Process",
                width: 230.0,
                cmp: Some(|a: &ConnRow, b: &ConnRow| match (&a.owner, &b.owner) {
                    (Reading::Value(x), Reading::Value(y)) => x.comm.cmp(&y.comm),
                    (Reading::Value(_), _) => Ordering::Less,
                    (_, Reading::Value(_)) => Ordering::Greater,
                    _ => Ordering::Equal,
                }),
                cell: |ui: &mut Ui, r: &ConnRow| {
                    cut(ui);
                    reading_label(ui, &r.owner, &StateHints::thing("socket owner"), owner_text);
                },
                right: false,
            },
            Column {
                title: "Queued tx/rx",
                width: 100.0,
                cmp: Some(|a: &ConnRow, b: &ConnRow| (a.tx_queue + a.rx_queue).cmp(&(b.tx_queue + b.rx_queue))),
                cell: |ui: &mut Ui, r: &ConnRow| {
                    cut(ui);
                    ui.label(RichText::new(format!("{} / {}", r.tx_queue, r.rx_queue)).monospace());
                },
                right: true,
            },
        ],
        |r| {
            let owner = match &r.owner {
                Reading::Value(p) => owner_text(p),
                Reading::Unavailable(_) => String::new(),
            };
            format!("{} {} {} {} {}", proto_words(r.proto), r.local, r.remote, state_words(r.state), owner)
        },
    )
    .with_row_name(|r: &ConnRow| format!("{} {} {}", proto_words(r.proto), r.local, r.remote))
    .with_row_height(ROW_HEIGHT)
    .with_priorities(&[2, u8::MAX, 4, 5, u8::MAX, 1])
    .with_max_widths(&[80.0, 340.0, 340.0, 150.0, 380.0, 150.0])
}

/// The three tables of the lower half of the view with their state.
pub(super) struct Tables {
    routes: VirtualTable<RouteRow>,
    route_state: TableState,
    conns: VirtualTable<ConnRow>,
    conn_state: TableState,
    filter: ConnFilter,
    built_for: Option<(i64, ConnFilter)>,
    /// Whether each table names columns it has no room for: a line above its header.
    hides: [bool; 2],
}

impl Default for Tables {
    fn default() -> Self {
        Self {
            routes: routes_table(),
            route_state: TableState::default(),
            conns: conn_table(),
            conn_state: TableState::default(),
            filter: ConnFilter::All,
            built_for: None,
            hides: [false; 2],
        }
    }
}

impl Tables {
    /// Rebuilds the rows when the snapshot or the socket filter changed.
    fn sync(&mut self, snap: &NetworkSnapshot) {
        let key = (snap.taken.wall_ms, self.filter);
        if self.built_for == Some(key) {
            return;
        }
        let mut rows: Vec<RouteRow> = Vec::new();
        if let Reading::Value(v) = &snap.routes.v4 {
            rows.extend(v.iter().map(|r| RouteRow::new(r, false)));
        }
        if let Reading::Value(v) = &snap.routes.v6 {
            rows.extend(v.iter().map(|r| RouteRow::new(r, true)));
        }
        self.routes.set_rows(rows);
        let conns: Vec<ConnRow> = match &snap.connections {
            Some(Reading::Value(c)) => c.iter().filter(|c| self.filter.matches(c.state)).map(ConnRow::new).collect(),
            _ => Vec::new(),
        };
        self.conns.set_rows(conns);
        self.built_for = Some(key);
    }

    /// Draws `table` with room for whole rows: as many as match, up to [`ROWS_SHOWN`].
    fn table_area<R>(ui: &mut Ui, id: &str, table: &mut VirtualTable<R>, state: &mut TableState, hides: &mut bool) {
        table.refresh_view(state);
        let rows = table.visible_len();
        let style = &ui.visuals().table;
        let margin = style.cell_margin.sum().y;
        let line =
            if *hides { ui.text_style_height(&egui::TextStyle::Small) + ui.spacing().item_spacing.y } else { 0.0 };
        let shown = rows.min(ROWS_SHOWN) as f32;
        let header = ROW_HEIGHT + 4.0 + margin + style.header_stroke.width;
        let body = shown * (ROW_HEIGHT + margin + style.row_stroke.width);
        let size = vec2(ui.available_width(), line + header + body);
        let hidden = ui
            .allocate_ui_with_layout(size, Layout::top_down(Align::Min), |ui| {
                // a table without rows takes no height of its own
                ui.set_min_height(line + header);
                table.show(ui, id, state).hidden
            })
            .inner;
        if *hides == hidden.is_empty() {
            *hides = !hidden.is_empty();
            ui.ctx().request_repaint();
        }
        if rows == 0 {
            caption(ui, "Nothing matches this filter.");
        }
    }

    /// Routes table with its IPv4 / IPv6 availability.
    pub(super) fn show_routes(&mut self, ui: &mut Ui, ctx: &ViewCtx<'_>, snap: &NetworkSnapshot) {
        self.sync(snap);
        let t = ctx.tokens();
        card(ui, &t, |ui| {
            ui.horizontal_wrapped(|ui| {
                section_heading(ui, "Routes");
                keep_together(ui, "Filter", 220.0);
                let label = ui.label(RichText::new("Filter").size(theme::SIZE_CAPTION).color(t.text_dim));
                ui.add(
                    egui::TextEdit::singleline(&mut self.route_state.filter)
                        .hint_text("interface, destination or gateway")
                        .desired_width(ui.available_width().min(220.0)),
                )
                .labelled_by(label.id);
            });
            caption(ui, "Where traffic goes: the default route leads to everything outside your local network.");
            for (name, r) in [("IPv4 routes", &snap.routes.v4), ("IPv6 routes", &snap.routes.v6)] {
                if let Reading::Unavailable(m) = r {
                    ui.horizontal_wrapped(|ui| {
                        key(ui, &t, name);
                        state_label(ui, &describe_missing(m, &StateHints::thing(name)));
                    });
                }
            }
            let gw =
                snap.default_gateway.clone().map(|g| format!("{} via {}", g.address, sanitize_inline(&g.iface, 24)));
            ui.horizontal_wrapped(|ui| {
                key(ui, &t, "Default gateway");
                reading_label(ui, &gw, &StateHints::thing("default gateway"), Clone::clone);
                keep_together(ui, "Gateway MAC", text_width(ui, "00:00:00:00:00:00", &egui::TextStyle::Monospace));
                key(ui, &t, "Gateway MAC");
                reading_label(ui, &snap.gateway_mac, &StateHints::thing("gateway hardware address"), |m| {
                    sanitize_inline(m, 24)
                });
            });
            if self.routes.is_empty() {
                caption(ui, "No route could be read.");
            } else {
                Self::table_area(ui, "net-routes", &mut self.routes, &mut self.route_state, &mut self.hides[0]);
            }
        });
    }

    /// Local connections with the socket filter chips.
    pub(super) fn show_connections(&mut self, ui: &mut Ui, ctx: &ViewCtx<'_>, snap: &NetworkSnapshot) {
        self.sync(snap);
        let t = ctx.tokens();
        card(ui, &t, |ui| {
            ui.horizontal_wrapped(|ui| {
                section_heading(ui, "Local connections");
                ui.add_space(8.0);
                for (f, name) in [
                    (ConnFilter::All, "All"),
                    (ConnFilter::Established, "Established"),
                    (ConnFilter::Listening, "Listening"),
                ] {
                    if crate::widgets::selectable_label(ui, self.filter == f, name).clicked() {
                        self.filter = f;
                    }
                }
                keep_together(ui, "Filter", 220.0);
                let label = ui.label(RichText::new("Filter").size(theme::SIZE_CAPTION).color(t.text_dim));
                ui.add(
                    egui::TextEdit::singleline(&mut self.conn_state.filter)
                        .hint_text("address, port, process or state")
                        .desired_width(ui.available_width().min(220.0)),
                )
                .labelled_by(label.id);
            });
            match &snap.connections {
                None => {
                    caption(ui, "Connections were not read.");
                }
                Some(Reading::Unavailable(m)) => {
                    state_label(ui, &describe_missing(m, &StateHints::thing("local connections")));
                }
                Some(Reading::Value(all)) => {
                    self.conns.refresh_view(&self.conn_state);
                    caption(
                        ui,
                        format!(
                            "{} sockets read, {} shown. Only addresses, ports, state and owner are read; packet contents never are.",
                            all.len(),
                            self.conns.visible_len()
                        ),
                    );
                    if self.conns.is_empty() {
                        caption(ui, "No socket matches this filter.");
                    } else {
                        Self::table_area(ui, "net-conns", &mut self.conns, &mut self.conn_state, &mut self.hides[1]);
                    }
                }
            }
        });
    }
}

/// Width of a column of rates.
const RATE_WIDTH: f32 = 96.0;

/// One cell of a column of rates, its content at the right edge under the heading.
fn rate_cell(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    let size = vec2(RATE_WIDTH, ui.spacing().interact_size.y);
    ui.allocate_ui_with_layout(size, Layout::right_to_left(Align::Center), |ui| {
        ui.set_min_width(RATE_WIDTH);
        add(ui);
    });
}

/// A table of down and up rates; `first` names what they belong to.
fn rates(ui: &mut Ui, id: &str, first: &str, rows: impl FnOnce(&mut Ui)) {
    let t = theme::current(ui.ctx()).tokens;
    egui::Grid::new(id).num_columns(3).spacing([16.0, 3.0]).striped(true).show(ui, |ui| {
        key(ui, &t, first);
        rate_cell(ui, |ui| key(ui, &t, "Down"));
        rate_cell(ui, |ui| key(ui, &t, "Up"));
        ui.end_row();
        rows(ui);
    });
}

/// Per-process bandwidth with its honest state, and the per-interface rates that are available instead.
pub(super) fn show_process_bandwidth(ui: &mut Ui, ctx: &ViewCtx<'_>, snap: &NetworkSnapshot) {
    let t = ctx.tokens();
    let prefs: UnitPrefs = ctx.prefs();
    card(ui, &t, |ui| {
        section_heading(ui, "Per-process bandwidth");
        match &snap.process_bandwidth {
            Reading::Unavailable(m) => {
                state_label(ui, &describe_missing(m, &StateHints::thing("per-process network bandwidth")));
                if m.kind == Unavailable::Unsupported {
                    // the technical reason is the tooltip of the state
                    let text =
                        "Linux counts traffic per interface, not per program; only a tool with root rights can tell.";
                    small_prose(ui, t.text_faint, text);
                } else {
                    detail_prose(ui, sanitize_inline(&m.detail, 260));
                }
            }
            Reading::Value(list) => rates(ui, "net-proc-bw", "Process", |ui| {
                for p in list {
                    ui.label(owner_text(&p.process));
                    for v in [p.rx_bps, p.tx_bps] {
                        let text = crate::units::format_value(Unit::BytesPerSec, v, prefs);
                        rate_cell(ui, |ui| {
                            ui.label(RichText::new(text).monospace());
                        });
                    }
                    ui.end_row();
                }
            }),
        }
        let h = &ctx.services.histories;
        if let Reading::Value(ifs) = &snap.interfaces {
            ui.add_space(theme::SPACE);
            ui.label(RichText::new("Rates per interface").strong());
            rates(ui, "net-if-rates", "Interface", |ui| {
                for i in ifs.iter().filter(|i| i.name != "lo") {
                    ui.label(sanitize_inline(&i.name, 24));
                    let id = hypsicare_core::MetricId::net_segment(&i.name);
                    for (which, thing) in [("rx_bps", "receive rate"), ("tx_bps", "transmit rate")] {
                        let now = h.latest(&format!("net.{id}.{which}"));
                        rate_cell(ui, |ui| {
                            reading_value(ui, &now, Unit::BytesPerSec, prefs, &StateHints::thing(thing));
                        });
                    }
                    ui.end_row();
                }
            });
        }
    });
}

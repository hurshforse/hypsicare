//! The routes table, the local connections table and the per-process bandwidth panel.
//!
//! Only metadata is shown (addresses, ports, state, queue sizes, owner): packet contents are never read.

use super::super::ViewCtx;
use super::detail_prose;
use super::paint::{card, key};
use crate::theme;
use crate::units::UnitPrefs;
use crate::widgets::{
    Column, StateHints, TableState, VirtualTable, caption, describe_missing, reading_label, reading_value,
    sanitize_inline, section_heading, state_label,
};
use egui::{Align, Layout, RichText, Ui, vec2};
use hypsicare_core::{Reading, Unit};
use hypsicare_net::NetworkSnapshot;
use hypsicare_net::conns::{Connection, ProcessRef, Proto, SockState};
use hypsicare_net::routes::Route;
use std::cmp::Ordering;

/// Height of each table area; the table scrolls inside it.
const TABLE_HEIGHT: f32 = 210.0;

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

/// Table cells cut their text with an ellipsis instead of wrapping or running on.
fn cut(ui: &mut Ui) {
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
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
                        ui.label(format!("{} on {} via {}, metric {}", r.dest, r.iface, r.gateway, r.metric));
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
                    ui.label(RichText::new(r.metric.to_string()).monospace());
                },
                right: false,
            },
        ],
        |r| format!("{} {} {} {}", r.iface, r.dest, r.gateway, if r.is_default { "default" } else { "" }),
    )
    .with_row_name(|r: &RouteRow| format!("{} {}", r.iface, r.dest))
    .with_row_height(20.0)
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
    .with_row_height(20.0)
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

    fn table_area<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
        ui.allocate_ui_with_layout(vec2(ui.available_width(), TABLE_HEIGHT), Layout::top_down(Align::Min), |ui| {
            ui.set_min_height(TABLE_HEIGHT);
            add(ui)
        })
        .inner
    }

    /// Routes table with its IPv4 / IPv6 availability.
    pub(super) fn show_routes(&mut self, ui: &mut Ui, ctx: &ViewCtx<'_>, snap: &NetworkSnapshot) {
        self.sync(snap);
        let t = ctx.tokens();
        card(ui, &t, |ui| {
            ui.horizontal_wrapped(|ui| {
                section_heading(ui, "Routes");
                ui.add_space(8.0);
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
                ui.add_space(12.0);
                key(ui, &t, "Gateway MAC");
                reading_label(ui, &snap.gateway_mac, &StateHints::thing("gateway hardware address"), |m| {
                    sanitize_inline(m, 24)
                });
            });
            if self.routes.is_empty() {
                caption(ui, "No route could be read.");
            } else {
                Self::table_area(ui, |ui| {
                    self.routes.show(ui, "net-routes", &mut self.route_state);
                });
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
                ui.add_space(8.0);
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
                    caption(
                        ui,
                        format!(
                            "{} sockets read, {} shown. Only addresses, ports, state and owner are read; packet contents never are.",
                            all.len(),
                            self.conns.len()
                        ),
                    );
                    if self.conns.is_empty() {
                        caption(ui, "No socket matches this filter.");
                    } else {
                        Self::table_area(ui, |ui| {
                            self.conns.show(ui, "net-conns", &mut self.conn_state);
                        });
                    }
                }
            }
        });
    }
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
                detail_prose(ui, sanitize_inline(&m.detail, 260));
            }
            Reading::Value(list) => {
                egui::Grid::new("net-proc-bw").num_columns(3).spacing([16.0, 3.0]).striped(true).show(ui, |ui| {
                    for h in ["Process", "Down", "Up"] {
                        key(ui, &t, h);
                    }
                    ui.end_row();
                    for p in list {
                        ui.label(owner_text(&p.process));
                        ui.label(
                            RichText::new(crate::units::format_value(Unit::BytesPerSec, p.rx_bps, prefs)).monospace(),
                        );
                        ui.label(
                            RichText::new(crate::units::format_value(Unit::BytesPerSec, p.tx_bps, prefs)).monospace(),
                        );
                        ui.end_row();
                    }
                });
            }
        }
        ui.add_space(theme::SPACE);
        key(ui, &t, "Per-interface rates (available)");
        let h = &ctx.services.histories;
        if let Reading::Value(ifs) = &snap.interfaces {
            egui::Grid::new("net-if-rates").num_columns(3).spacing([16.0, 3.0]).show(ui, |ui| {
                for i in ifs.iter().filter(|i| i.name != "lo") {
                    ui.label(sanitize_inline(&i.name, 24));
                    reading_value(
                        ui,
                        &h.latest(&format!("net.{}.rx_bps", hypsicare_core::MetricId::net_segment(&i.name))),
                        Unit::BytesPerSec,
                        prefs,
                        &StateHints::thing("receive rate"),
                    );
                    reading_value(
                        ui,
                        &h.latest(&format!("net.{}.tx_bps", hypsicare_core::MetricId::net_segment(&i.name))),
                        Unit::BytesPerSec,
                        prefs,
                        &StateHints::thing("transmit rate"),
                    );
                    ui.end_row();
                }
            });
        }
    });
}

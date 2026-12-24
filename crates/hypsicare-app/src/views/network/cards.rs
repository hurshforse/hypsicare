//! Interface cards: Ethernet (link, negotiated speed and duplex, errors, drops) and Wi-Fi (SSID with a
//! redact toggle, signal, bitrate, channel, reconnect count). Every attribute is a reading, so a down link,
//! a bridge or a missing `iw` is drawn as its data state.

use super::super::ViewCtx;
use super::paint::{card, value_or_state};
use crate::services::history::Histories;
use crate::theme::{self, Tokens};
use crate::units::{UnitPrefs, format_value};
use crate::widgets::{
    StateHints, chip, describe_missing, reading_label, reading_value, sanitize_inline, section_heading, state_label,
};
use egui::{RichText, Ui};
use hypsicare_core::{Reading, Unit};
use hypsicare_net::NetworkSnapshot;
use hypsicare_net::iface::{InterfaceInfo, InterfaceKind, OperState};
use hypsicare_net::wifi::WifiInfo;

/// What the cards are drawn with.
#[derive(Clone, Copy)]
pub(super) struct CardOptions {
    /// Show the network name instead of a mask.
    pub show_ssid: bool,
    /// Include loopback and virtual interfaces.
    pub show_virtual: bool,
}

/// Interfaces worth a card with the current options.
fn wanted(i: &InterfaceInfo, show_virtual: bool) -> bool {
    show_virtual
        || !matches!(
            i.kind,
            InterfaceKind::Loopback | InterfaceKind::Virtual | InterfaceKind::Bridge | InterfaceKind::Vlan
        )
}

/// The words for an operational state.
fn oper_words(s: OperState) -> &'static str {
    match s {
        OperState::Up => "up",
        OperState::Down => "down",
        OperState::Unknown => "state unknown",
        OperState::Dormant => "dormant",
        OperState::LowerLayerDown => "lower layer down",
        OperState::NotPresent => "not present",
        OperState::Testing => "testing",
    }
}

fn kind_words(k: InterfaceKind) -> &'static str {
    match k {
        InterfaceKind::Ethernet => "Ethernet",
        InterfaceKind::Wifi => "Wi-Fi",
        InterfaceKind::Bridge => "Bridge",
        InterfaceKind::Bond => "Bond",
        InterfaceKind::Vlan => "VLAN",
        InterfaceKind::Vpn => "VPN",
        InterfaceKind::Loopback => "Loopback",
        InterfaceKind::Virtual => "Virtual",
        InterfaceKind::Unknown => "Interface",
    }
}

fn count(r: &Reading<u64>) -> Reading<f64> {
    r.clone().map(|v| v as f64)
}

/// Two readings side by side (`rx` and `tx`). When both are missing for the same reason the reason is
/// stated once: the card is narrow and two identical state labels would only repeat each other.
fn pair(
    ui: &mut Ui,
    t: &Tokens,
    a: (&str, &Reading<f64>),
    b: (&str, &Reading<f64>),
    hints: (&str, &str),
    fmt: impl Fn(f64) -> String,
) {
    if let (Reading::Unavailable(x), Reading::Unavailable(y)) = (a.1, b.1)
        && x.kind == y.kind
    {
        state_label(ui, &describe_missing(x, &StateHints::thing(&format!("{} and {}", hints.0, hints.1))));
        return;
    }
    for ((label, r), hint) in [(a, hints.0), (b, hints.1)] {
        ui.label(RichText::new(label).size(theme::SIZE_CAPTION).color(t.text_dim));
        value_or_state(ui, r, t.text, &StateHints::thing(hint), &fmt);
    }
}

fn row(ui: &mut Ui, t: &Tokens, label: &str, add: impl FnOnce(&mut Ui)) {
    let name = ui.label(RichText::new(label).size(theme::SIZE_CAPTION).color(t.text_dim));
    let help = match label {
        "Link" => "Whether a cable or radio link is up",
        "Errors" => "Frames received (rx) or sent (tx) with errors since the interface came up",
        "Drops" => "Packets thrown away before delivery, received (rx) or sent (tx)",
        "Reconnects" => "How often the link changed between up and down",
        "Driver" => "The kernel driver; MTU is the largest packet the interface sends",
        "Access point" => "The radio this machine is connected to (its BSSID)",
        "Signal" => "Closer to 0 dBm is stronger; below about -75 dBm is weak",
        _ => "",
    };
    if !help.is_empty() {
        name.on_hover_text(help);
    }
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        add(ui);
    });
    ui.end_row();
}

/// The text of a masked or visible network identifier.
fn masked(show: bool, s: &str) -> String {
    if show { sanitize_inline(s, 40) } else { "******** (hidden)".to_string() }
}

fn wifi_rows(ui: &mut Ui, t: &Tokens, w: &WifiInfo, show_ssid: bool, prefs: UnitPrefs) {
    let mbit = |v: f64| format_value(Unit::BitsPerSec, v * 1e6, prefs);
    row(ui, t, "Association", |ui| {
        reading_label(ui, &w.connected, &StateHints::thing("association state"), |c| {
            if *c { "associated".to_string() } else { "not associated".to_string() }
        });
    });
    row(ui, t, "Network name", |ui| {
        reading_label(ui, &w.ssid, &StateHints::thing("network name"), |s| masked(show_ssid, s));
    });
    row(ui, t, "Access point", |ui| {
        reading_label(ui, &w.bssid, &StateHints::thing("access point address"), |s| masked(show_ssid, s));
    });
    row(ui, t, "Signal", |ui| {
        value_or_state(ui, &w.signal_dbm, t.text, &StateHints::thing("signal level"), |v| format!("{v:.0} dBm"));
        if let Reading::Value(q) = &w.link_quality_pct {
            ui.label(RichText::new(format!("quality {q:.0} %")).size(theme::SIZE_CAPTION).color(t.text_dim));
        }
    });
    row(ui, t, "Bitrate", |ui| {
        pair(
            ui,
            t,
            ("rx", &w.rx_bitrate_mbps),
            ("tx", &w.tx_bitrate_mbps),
            ("receive bitrate", "transmit bitrate"),
            mbit,
        );
    });
    row(ui, t, "Channel", |ui| {
        let ch = w.channel.clone().map(f64::from);
        let mhz = w.frequency_mhz.clone().map(f64::from);
        if ch.is_unavailable() && mhz.is_unavailable() {
            pair(ui, t, ("", &ch), ("", &mhz), ("channel", "frequency"), |v| format!("{v:.0}"));
        } else {
            value_or_state(ui, &ch, t.text, &StateHints::thing("channel"), |c| format!("ch {c:.0}"));
            value_or_state(ui, &mhz, t.text, &StateHints::thing("frequency"), |f| format!("{f:.0} MHz"));
        }
    });
}

fn interface_card(ui: &mut Ui, ctx: &ViewCtx<'_>, i: &InterfaceInfo, wifi: Option<&WifiInfo>, opts: CardOptions) {
    let t = ctx.tokens();
    let prefs = ctx.prefs();
    let h: &Histories = &ctx.services.histories;
    card(ui, &t, |ui| {
        ui.horizontal(|ui| {
            section_heading(ui, &sanitize_inline(&i.name, 24));
            chip(ui, kind_words(i.kind), t.accent_2, false);
            match &i.operstate {
                Reading::Value(s) => {
                    let color = match s {
                        OperState::Up => t.ok,
                        OperState::Dormant | OperState::LowerLayerDown | OperState::Testing => t.warn,
                        _ => t.text_faint,
                    };
                    chip(ui, oper_words(*s), color, false);
                }
                Reading::Unavailable(m) => {
                    state_label(ui, &describe_missing(m, &StateHints::thing("operational state")));
                }
            }
        });
        ui.add_space(theme::SPACE);
        egui::Grid::new(("net-card", &i.name)).num_columns(2).spacing([12.0, 3.0]).show(ui, |ui| {
            row(ui, &t, "Link", |ui| {
                reading_label(ui, &i.carrier, &StateHints::thing("carrier state"), |c| {
                    if *c { "connected".to_string() } else { "no carrier".to_string() }
                });
            });
            match (i.kind, wifi) {
                (InterfaceKind::Wifi, Some(w)) => wifi_rows(ui, &t, w, opts.show_ssid, prefs),
                (InterfaceKind::Wifi, None) => {
                    row(ui, &t, "Wi-Fi details", |ui| {
                        state_label(
                            ui,
                            &describe_missing(
                                &hypsicare_core::Missing::not_present("no wireless information for this interface"),
                                &StateHints::thing("Wi-Fi details"),
                            ),
                        );
                    });
                }
                _ => {
                    let hints = StateHints {
                        thing: Some("negotiated speed"),
                        source: Some("/sys/class/net/<if>/speed"),
                        ..Default::default()
                    };
                    row(ui, &t, "Speed", |ui| {
                        reading_value(
                            ui,
                            &i.speed_mbps.clone().map(|v| v as f64 * 1e6),
                            Unit::BitsPerSec,
                            prefs,
                            &hints,
                        );
                        reading_label(ui, &i.duplex, &StateHints::thing("duplex setting"), |d| {
                            format!("{} duplex", sanitize_inline(d, 12))
                        });
                    });
                }
            }
            let n = |v: f64| format_value(Unit::Count, v, prefs);
            let rate = |v: f64| format_value(Unit::BytesPerSec, v, prefs);
            let ct = &i.counters;
            row(ui, &t, "Errors", |ui| {
                pair(
                    ui,
                    &t,
                    ("rx", &count(&ct.rx_errors)),
                    ("tx", &count(&ct.tx_errors)),
                    ("receive error counter", "transmit error counter"),
                    n,
                );
            });
            row(ui, &t, "Drops", |ui| {
                pair(
                    ui,
                    &t,
                    ("rx", &count(&ct.rx_dropped)),
                    ("tx", &count(&ct.tx_dropped)),
                    ("receive drop counter", "transmit drop counter"),
                    n,
                );
            });
            row(ui, &t, "Reconnects", |ui| {
                value_or_state(ui, &count(&i.carrier_changes), t.text, &StateHints::thing("link change counter"), n);
            });
            row(ui, &t, "Traffic", |ui| {
                pair(
                    ui,
                    &t,
                    ("down", &h.latest(&format!("net.{}.rx_bps", hypsicare_core::MetricId::net_segment(&i.name)))),
                    ("up", &h.latest(&format!("net.{}.tx_bps", hypsicare_core::MetricId::net_segment(&i.name)))),
                    ("receive rate", "transmit rate"),
                    rate,
                );
            });
            row(ui, &t, "Address", |ui| {
                if i.addresses.is_empty() {
                    ui.label(RichText::new("none assigned").color(t.text_faint));
                } else {
                    let a = &i.addresses[0];
                    let more =
                        if i.addresses.len() > 1 { format!(" +{}", i.addresses.len() - 1) } else { String::new() };
                    let p = a.prefix_len.map_or(String::new(), |p| format!("/{p}"));
                    ui.label(RichText::new(format!("{}{p}{more}", a.address)).monospace());
                }
            });
            row(ui, &t, "Driver", |ui| {
                reading_label(ui, &i.driver, &StateHints::thing("driver link"), |d| sanitize_inline(d, 24));
                reading_label(ui, &i.mtu, &StateHints::thing("MTU"), |m| format!("MTU {m}"));
            });
        });
    });
}

/// Narrowest an interface card may get before a column is dropped: the widest row (Wi-Fi bitrate, traffic)
/// needs about this much.
const MIN_CARD_WIDTH: f32 = 340.0;

/// How many cards fit side by side in `width` points: three at most, one at least.
fn columns_for(width: f32) -> usize {
    ((width / MIN_CARD_WIDTH).floor() as usize).clamp(1, 3)
}

/// The interface cards, as many per row as fit at their minimum width (three at most).
pub(super) fn show(ui: &mut Ui, ctx: &ViewCtx<'_>, snap: &NetworkSnapshot, opts: CardOptions) {
    let t = ctx.tokens();
    match &snap.interfaces {
        Reading::Unavailable(m) => {
            state_label(ui, &describe_missing(m, &StateHints::thing("network interfaces")));
            return;
        }
        Reading::Value(list) => {
            let shown: Vec<&InterfaceInfo> = list.iter().filter(|i| wanted(i, opts.show_virtual)).collect();
            if shown.is_empty() {
                ui.label(RichText::new("No physical network interface was found.").color(t.text_faint));
                ui.label(RichText::new("Tick Show virtual interfaces to see the others.").color(t.text_faint));
                return;
            }
            let n = columns_for(ui.available_width());
            for chunk in shown.chunks(n) {
                ui.columns(n, |cols| {
                    for (col, i) in cols.iter_mut().zip(chunk) {
                        let w = snap.wifi.value().and_then(|ws| ws.iter().find(|w| w.iface == i.name));
                        interface_card(col, ctx, i, w, opts);
                    }
                });
                ui.add_space(theme::SPACE * 2.0);
            }
        }
    }
    if let Reading::Unavailable(m) = &snap.wifi {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Wi-Fi details:").color(t.text_dim));
            state_label(ui, &describe_missing(m, &StateHints::thing("Wi-Fi details")));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cards_drop_to_fewer_columns_instead_of_overlapping() {
        assert_eq!(columns_for(1400.0), 3);
        assert_eq!(columns_for(1020.0), 3);
        assert_eq!(columns_for(880.0), 2, "the content width of a 1100 px window");
        assert_eq!(columns_for(500.0), 1);
        assert_eq!(columns_for(0.0), 1, "never zero columns");
        assert_eq!(columns_for(f32::NAN), 1);
    }
}

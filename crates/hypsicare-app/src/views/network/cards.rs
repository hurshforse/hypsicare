//! Interface cards: Ethernet (link, negotiated speed and duplex, errors, drops) and Wi-Fi (SSID with a
//! redact toggle, signal, bitrate, channel, reconnect count). Every attribute is a reading, so a down link,
//! a bridge or a missing `iw` is drawn as its data state.

use super::super::ViewCtx;
use super::paint::{card, value_or_state};
use crate::services::history::Histories;
use crate::theme::{self, Tokens};
use crate::units::{UnitPrefs, format_value};
use crate::widgets::{
    StateHints, card_grid, chip, describe_missing, reading_label, reading_value, sanitize_inline, section_heading,
    state_label, text_width,
};
use egui::{Align, Layout, RichText, TextStyle, Ui, vec2};
use hypsicare_core::{Reading, Unit};
use hypsicare_net::NetworkSnapshot;
use hypsicare_net::iface::{IfAddr, InterfaceInfo, InterfaceKind, OperState};
use hypsicare_net::wifi::WifiInfo;
use std::net::IpAddr;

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

/// The row of a [`pair`] of rates, or a row for each of them in a `narrow` card.
fn rate_rows(
    ui: &mut Ui,
    t: &Tokens,
    label: &str,
    narrow: bool,
    [a, b]: [(&str, &Reading<f64>, &str); 2],
    fmt: impl Fn(f64) -> String,
) {
    let one_state = matches!((a.1, b.1), (Reading::Unavailable(x), Reading::Unavailable(y)) if x.kind == y.kind);
    if !narrow || one_state {
        row(ui, t, label, |ui| pair(ui, t, (a.0, a.1), (b.0, b.1), (a.2, b.2), fmt));
        return;
    }
    for (label, (name, r, hint)) in [(label, a), ("", b)] {
        row(ui, t, label, |ui| {
            ui.label(RichText::new(name).size(theme::SIZE_CAPTION).color(t.text_dim));
            value_or_state(ui, r, t.text, &StateHints::thing(hint), &fmt);
        });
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

/// How little an address says about the way out of this machine: 0 for a global (or private) IPv4 address, then
/// global IPv6, then the link-local ones and loopback.
fn address_rank(a: &IpAddr) -> u8 {
    match a {
        a if a.is_loopback() => 4,
        IpAddr::V4(v4) => 2 * u8::from(v4.is_link_local()),
        IpAddr::V6(v6) => 1 + 2 * u8::from(v6.is_unicast_link_local()),
    }
}

fn address_text(a: &IfAddr) -> String {
    a.prefix_len.map_or_else(|| a.address.to_string(), |p| format!("{}/{p}", a.address))
}

/// The address a person looks for, how many more there are, and all of them in the tooltip.
fn address_cell(ui: &mut Ui, t: &Tokens, addresses: &[IfAddr]) {
    let mut sorted: Vec<&IfAddr> = addresses.iter().collect();
    sorted.sort_by_key(|a| address_rank(&a.address));
    let Some(first) = sorted.first().map(|a| address_text(a)) else {
        ui.label(RichText::new("none assigned").color(t.text_faint));
        return;
    };
    let all = sorted.iter().map(|a| address_text(a)).collect::<Vec<_>>().join("\n");
    let more = if sorted.len() > 1 { format!("+{} more", sorted.len() - 1) } else { String::new() };
    // a long IPv6 address is cut rather than widening the card
    let beside = if more.is_empty() { 0.0 } else { text_width(ui, &more, &TextStyle::Small) + 12.0 };
    let width = text_width(ui, &first, &TextStyle::Monospace).ceil().min(ui.available_width() - beside).max(40.0);
    let size = vec2(width, ui.spacing().interact_size.y);
    ui.allocate_ui_with_layout(size, Layout::left_to_right(Align::Center), |ui| {
        let text = RichText::new(first).monospace();
        ui.add(egui::Label::new(text).truncate().show_tooltip_when_elided(false)).on_hover_text(&all);
    });
    if !more.is_empty() {
        ui.label(RichText::new(more).size(theme::SIZE_CAPTION).color(t.text_dim)).on_hover_text(all);
    }
}

fn wifi_rows(ui: &mut Ui, t: &Tokens, w: &WifiInfo, show_ssid: bool, narrow: bool, prefs: UnitPrefs) {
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
    let bitrates = [("rx", &w.rx_bitrate_mbps, "receive bitrate"), ("tx", &w.tx_bitrate_mbps, "transmit bitrate")];
    rate_rows(ui, t, "Bitrate", narrow, bitrates, mbit);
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
    // by the width of the card, not of the figures: a row that changed its height with them would move the rest
    let narrow = ui.available_width() < MIN_CARD_WIDTH;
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
            // a radio without a network has nothing to say about name, signal and channel; some drivers
            // report a carrier all the same
            let unconnected = wifi.is_some_and(|w| w.connected.value() == Some(&false));
            row(ui, &t, "Link", |ui| {
                if unconnected {
                    ui.label(RichText::new("Not connected to a network").color(t.text_dim));
                    return;
                }
                reading_label(ui, &i.carrier, &StateHints::thing("carrier state"), |c| {
                    if *c { "connected".to_string() } else { "no carrier".to_string() }
                });
            });
            match (i.kind, wifi) {
                (InterfaceKind::Wifi, Some(_)) if unconnected => {}
                (InterfaceKind::Wifi, Some(w)) => wifi_rows(ui, &t, w, opts.show_ssid, narrow, prefs),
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
            let segment = hypsicare_core::MetricId::net_segment(&i.name);
            let (down, up) = (h.latest(&format!("net.{segment}.rx_bps")), h.latest(&format!("net.{segment}.tx_bps")));
            let traffic = [("down", &down, "receive rate"), ("up", &up, "transmit rate")];
            rate_rows(ui, &t, "Traffic", narrow, traffic, rate);
            row(ui, &t, "Address", |ui| address_cell(ui, &t, &i.addresses));
            row(ui, &t, "Driver", |ui| {
                reading_label(ui, &i.driver, &StateHints::thing("driver link"), |d| sanitize_inline(d, 24));
                reading_label(ui, &i.mtu, &StateHints::thing("MTU"), |m| format!("MTU {m}"));
            });
        });
    });
}

/// Narrowest an interface card may get before a column is dropped: the widest row (Wi-Fi bitrate, traffic)
/// needs about this much. In a window narrower than this the two rates of such a row get a row each.
const MIN_CARD_WIDTH: f32 = 334.0;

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
            // two cards share the row; one alone does not stretch over all of it
            card_grid(ui, shown.len(), MIN_CARD_WIDTH, shown.len().clamp(2, 3), |ui, n| {
                let i = shown[n];
                let w = snap.wifi.value().and_then(|ws| ws.iter().find(|w| w.iface == i.name));
                interface_card(ui, ctx, i, w, opts);
            });
            ui.add_space(theme::SPACE * 2.0);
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
        let columns_for = |width| crate::widgets::columns_for(width, MIN_CARD_WIDTH, 3);
        assert_eq!(columns_for(1400.0), 3);
        assert_eq!(columns_for(1020.0), 3);
        assert_eq!(columns_for(880.0), 2, "the content width of a 1100 px window");
        assert_eq!(columns_for(500.0), 1);
        assert_eq!(columns_for(0.0), 1, "never zero columns");
        assert_eq!(columns_for(f32::NAN), 1);
    }

    #[test]
    fn a_radio_without_a_network_says_so_once() {
        let texts = super::super::drawn(400.0, |ui, ctx| {
            let snap = super::super::demo::demo_snapshot(0);
            let i = snap.interfaces.value().and_then(|l| l.iter().find(|i| i.name == "wlp3s0")).expect("the demo");
            let mut w = snap.wifi.value().and_then(|l| l.iter().find(|w| w.iface == i.name)).expect("the demo").clone();
            w.connected = Reading::Value(false);
            // what a driver answers when there is no channel to read
            w.channel = Reading::missing_with(hypsicare_core::Unavailable::Error, "wext: EINVAL");
            interface_card(ui, ctx, i, Some(&w), CardOptions { show_ssid: false, show_virtual: false });
        });
        let all: Vec<&str> = texts.iter().map(|(s, _)| s.as_str()).collect();
        assert!(all.contains(&"Not connected to a network"), "{all:?}");
        assert!(!all.iter().any(|s| s.contains("read failed") || *s == "Channel" || *s == "Network name"), "{all:?}");
    }

    #[test]
    fn two_rates_stand_under_each_other_in_a_narrow_card() {
        // the card of a window of 320 points; 16 are the margin of the harness
        for (width, stacked) in [(296.0, true), (400.0, false)] {
            let texts = super::super::drawn(width + 16.0, |ui, ctx| {
                let snap = super::super::demo::demo_snapshot(0);
                let i = snap.interfaces.value().and_then(|l| l.iter().find(|i| i.name == "wlp3s0")).expect("the demo");
                let w = snap.wifi.value().and_then(|l| l.iter().find(|w| w.iface == i.name)).expect("the demo");
                interface_card(ui, ctx, i, Some(w), CardOptions { show_ssid: false, show_virtual: false });
            });
            for (s, r) in &texts {
                assert!(r.right() <= 8.0 + width + 0.5, "{s:?} ends at {} of {}", r.right(), 8.0 + width);
            }
            let mut rates: Vec<egui::Rect> =
                texts.iter().filter(|(s, _)| s.ends_with(" Mbit/s")).map(|(_, r)| *r).collect();
            // a label and the text run inside it are both in the list
            rates.dedup();
            let [rx, tx] = rates[..] else { panic!("the bitrates: {texts:?}") };
            assert_eq!(tx.top() >= rx.bottom(), stacked, "{rx:?} {tx:?} in {width}");
            // clear of the rows above and below
            let place = |name: &str| texts.iter().find(|(s, _)| s == name).expect(name).1;
            assert!(rx.top() >= place("Signal").bottom() && tx.bottom() <= place("Channel").top(), "{texts:?}");
        }
    }

    #[test]
    fn the_address_that_leads_out_comes_first() {
        let mut list: Vec<IpAddr> = ["::1", "fe80::1", "169.254.3.4", "2001:db8::7", "192.168.50.9"]
            .iter()
            .map(|a| a.parse().expect("an address"))
            .collect();
        list.sort_by_key(address_rank);
        let sorted: Vec<String> = list.iter().map(ToString::to_string).collect();
        assert_eq!(sorted, ["192.168.50.9", "2001:db8::7", "169.254.3.4", "fe80::1", "::1"]);
    }
}

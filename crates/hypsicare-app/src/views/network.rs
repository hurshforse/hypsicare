//! The Network view (`docs/UI_DESIGN.md` section 5): interface cards, routes, local connections,
//! per-process bandwidth, and the Guided test with its throughput companion.
//!
//! Reading the network state sends no packet. Probing starts only after the user confirmed a dialog that names
//! every target; nothing is contacted by default. All backend calls run as background jobs through a
//! [`provider::NetProvider`]: the real one uses `hypsicare-net`, the demo one (`--demo`, tests) is synthetic and
//! deterministic.

#[path = "network/cards.rs"]
mod cards;
#[path = "network/demo.rs"]
mod demo;
#[path = "network/forward.rs"]
mod forward;
#[path = "network/guided.rs"]
mod guided;
pub(super) use guided::known_metric;
#[path = "network/live.rs"]
mod live;
#[path = "network/paint.rs"]
mod paint;
#[path = "network/provider.rs"]
mod provider;
#[path = "network/runner.rs"]
mod runner;
#[path = "network/tables.rs"]
mod tables;
#[path = "network/throughput.rs"]
mod throughput;

use super::{View, ViewCtx};
use crate::nav::ViewId;
use crate::services::jobs::Async;
use crate::theme;
use crate::units::format_utc_clock;
use crate::widgets::{StateHints, WidthClass, caption, describe_missing, page_header, state_label, text_measure};
use egui::{RichText, Ui};
use hypsicare_net::NetworkSnapshot;
use provider::{Env, NetProvider};
use std::sync::Arc;
use std::time::Duration;

/// A faint caption that may be long (the free text of a reason), held to the text measure.
fn detail_prose(ui: &mut Ui, text: impl Into<String>) {
    let color = theme::current(ui.ctx()).tokens.text_faint;
    small_prose(ui, color, text);
}

/// Caption-sized running text, held to the text measure.
fn small_prose(ui: &mut Ui, color: egui::Color32, text: impl Into<String>) {
    let w = (text_measure(ui) * theme::SIZE_CAPTION / theme::SIZE_BODY).min(ui.available_width());
    ui.allocate_ui(egui::vec2(w, 0.0), |ui| {
        ui.set_max_width(w);
        ui.add(egui::Label::new(RichText::new(text).size(theme::SIZE_CAPTION).color(color)).wrap());
    });
}

/// How often the interface, route and socket snapshot is re-read while the view is open, in seconds.
const REFRESH_SECS: f64 = 10.0;

/// The Network view.
#[derive(Default)]
pub struct NetworkView {
    provider: Option<Arc<dyn NetProvider>>,
    snapshot: Async<NetworkSnapshot>,
    snapshot_at: Option<f64>,
    show_ssid: bool,
    show_virtual: bool,
    tables: tables::Tables,
    guided: guided::GuidedPanel,
    throughput: throughput::ThroughputPanel,
}

impl std::fmt::Debug for NetworkView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetworkView")
            .field("provider", &self.provider.as_ref().map(|p| p.label()))
            .field("show_ssid", &self.show_ssid)
            .finish_non_exhaustive()
    }
}

impl NetworkView {
    /// A view backed by the synthetic provider, whose "now" is `now_ms`. Used by `--demo` and by tests that
    /// need to look at what the view asked the provider to do (see [`NetworkView::calls`]).
    #[must_use]
    pub fn demo(now_ms: i64) -> Self {
        Self { provider: Some(Arc::new(demo::DemoNet::new(now_ms))), ..Self::default() }
    }

    /// Like [`NetworkView::demo`], but each synthetic test takes `delay` before it reports, so a running
    /// test (progress, Stop) can be observed.
    #[must_use]
    pub fn demo_with_delay(now_ms: i64, delay: Duration) -> Self {
        Self { provider: Some(Arc::new(demo::DemoNet::new(now_ms).with_delay(delay))), ..Self::default() }
    }

    /// Like [`NetworkView::demo`], but reading the network state fails, to show the page's error state.
    #[must_use]
    pub fn demo_unreadable(now_ms: i64) -> Self {
        Self { provider: Some(Arc::new(demo::DemoNet::new(now_ms).with_failing_snapshot())), ..Self::default() }
    }

    /// What the synthetic provider was asked to do, oldest first (empty for the real provider).
    #[must_use]
    pub fn calls(&self) -> Vec<String> {
        self.provider.as_ref().map(|p| p.calls()).unwrap_or_default()
    }

    fn ensure_provider(&mut self, ctx: &ViewCtx<'_>) -> Arc<dyn NetProvider> {
        if let Some(p) = &self.provider {
            return Arc::clone(p);
        }
        let p: Arc<dyn NetProvider> = if ctx.state.synthetic || ctx.services.source.synthetic() {
            // The demo starts with an earlier synthetic run on screen, so every part of the view has
            // something to show. Nothing is forwarded for it.
            let now = ctx.now_ms();
            if let Some(g) = demo::seeded_guided(now) {
                self.guided.seed(g, demo::SEED_DESTINATION);
            }
            if let Some(t) = demo::seeded_throughput(now) {
                self.throughput.seed(t, demo::SEED_DOWNLOAD, demo::SEED_UPLOAD);
            }
            Arc::new(demo::DemoNet::new(now))
        } else {
            Arc::new(live::LiveNet::real())
        };
        self.provider = Some(Arc::clone(&p));
        p
    }

    fn refresh(&mut self, ctx: &ViewCtx<'_>, now: f64) {
        let p = self.ensure_provider(ctx);
        self.snapshot_at = Some(now);
        self.snapshot.start(&ctx.services.jobs, "net-snapshot", move |_| p.snapshot());
    }

    fn header(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, now: f64) {
        let t = ctx.tokens();
        // In a compact window the boxes go on their own row, so that Refresh stays beside the title as on every
        // other screen.
        let compact = WidthClass::of_ui(ui).is_compact();
        let boxes = |ui: &mut Ui, ssid: &mut bool, virt: &mut bool| {
            ui.checkbox(ssid, "Show Wi-Fi network names")
                .on_hover_text("Network names and access point addresses are hidden until you ask");
            ui.checkbox(virt, "Show virtual interfaces")
                .on_hover_text("Also show loopback, bridge, VLAN and other virtual interfaces");
        };
        let (mut ssid, mut virt) = (self.show_ssid, self.show_virtual);
        page_header(ui, &t, "Network", "Is the connection working, and where does it break?", |ui| {
            if !compact {
                boxes(ui, &mut ssid, &mut virt);
            }
            if ui.button("Refresh").on_hover_text("Reads the network state again; no packet is sent").clicked() {
                self.refresh(ctx, now);
            }
        });
        if compact {
            ui.horizontal_wrapped(|ui| boxes(ui, &mut ssid, &mut virt));
        }
        (self.show_ssid, self.show_virtual) = (ssid, virt);
        ui.horizontal_wrapped(|ui| {
            let label = self.provider.as_ref().map_or("", |p| p.label());
            if label == "demo" {
                ui.label(
                    RichText::new("Synthetic demo data: documentation addresses, nothing is read or sent.")
                        .size(theme::SIZE_CAPTION)
                        .color(t.info),
                );
            }
            match self.snapshot.value() {
                Some(s) => {
                    caption(
                        ui,
                        format!(
                            "Read {} UTC \u{b7} reading sends no packets \u{b7} refreshes every {REFRESH_SECS:.0} s",
                            format_utc_clock(s.taken.wall_ms)
                        ),
                    );
                }
                None => {
                    crate::widgets::loading(ui, "Reading the network state\u{2026}");
                }
            }
        });
    }
}

impl View for NetworkView {
    fn id(&self) -> ViewId {
        ViewId::Network
    }

    fn on_show(&mut self, ctx: &mut ViewCtx<'_>) {
        self.snapshot_at = None;
        self.ensure_provider(ctx);
    }

    fn on_hide(&mut self, _ctx: &mut ViewCtx<'_>) {
        // A running test keeps running; only the cheap snapshot refresh is dropped.
        self.snapshot.cancel();
    }

    fn ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let now = ui.input(|i| i.time);
        let provider = self.ensure_provider(ctx);
        self.snapshot.poll();
        if !self.snapshot.is_loading() && self.snapshot_at.is_none_or(|t0| now - t0 >= REFRESH_SECS) {
            self.refresh(ctx, now);
        }
        ui.ctx().request_repaint_after(Duration::from_secs(1));
        self.guided.poll(ctx);
        self.throughput.poll(ctx);
        let t = ctx.tokens();
        egui::ScrollArea::vertical().id_salt("network-page").auto_shrink([false, false]).show(ui, |ui| {
            ui.add_space(theme::SPACE);
            self.header(ui, ctx, now);
            ui.add_space(theme::SPACE);
            self.guided.conclusion(ui, ctx);
            let opts = cards::CardOptions { show_ssid: self.show_ssid, show_virtual: self.show_virtual };
            match (self.snapshot.value(), self.snapshot.error()) {
                (Some(snap), _) => {
                    let env = Env { provider: &provider, snapshot: Some(snap) };
                    let (g_busy, t_busy) = (self.guided.running(), self.throughput.running());
                    self.guided.show(ui, ctx, &env, t_busy);
                    ui.add_space(2.0 * theme::SPACE);
                    cards::show(ui, ctx, snap, opts);
                    self.throughput.show(ui, ctx, &env, g_busy);
                    ui.add_space(2.0 * theme::SPACE);
                    self.tables.show_routes(ui, ctx, snap);
                    ui.add_space(2.0 * theme::SPACE);
                    self.tables.show_connections(ui, ctx, snap);
                    ui.add_space(2.0 * theme::SPACE);
                    tables::show_process_bandwidth(ui, ctx, snap);
                }
                (None, Some(e)) => {
                    state_label(ui, &describe_missing(e, &StateHints::thing("network state")));
                    ui.label(RichText::new(&e.detail).color(t.text_dim));
                    if ui.button("Try again").clicked() {
                        self.refresh(ctx, now);
                    }
                    // The tests do not depend on the snapshot: they stay available.
                    let env = Env { provider: &provider, snapshot: None };
                    let (g_busy, t_busy) = (self.guided.running(), self.throughput.running());
                    self.guided.show(ui, ctx, &env, t_busy);
                    ui.add_space(2.0 * theme::SPACE);
                    self.throughput.show(ui, ctx, &env, g_busy);
                }
                (None, None) => paint::waiting_label(ui),
            }
            ui.add_space(theme::SPACE);
            crate::widgets::layout::follow_into(ui);
        });
    }
}

/// Draws a part of the page `width` points wide and returns its texts with their places.
#[cfg(test)]
fn drawn(width: f32, mut add: impl FnMut(&mut Ui, &mut ViewCtx<'_>) + 'static) -> Vec<(String, egui::Rect)> {
    use crate::services::{ServiceParts, Services, demo::ManualClock};
    use crate::state::{AppState, Settings};
    use egui_kittest::kittest::{By, NodeT, Queryable};
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = hypsicare_core::Paths::under(dir.path());
    let mut state = AppState::new(paths.clone(), Settings::load(&paths));
    let clock = ManualClock::new(1_797_735_600_000);
    let mut services = Services::new(ServiceParts::demo(clock.as_clock()), Duration::from_secs(1), None);
    let mut styled = false;
    let mut h = egui_kittest::Harness::builder().with_size(egui::vec2(width, 900.0)).build_ui(move |ui| {
        crate::theme::Theme::dark().apply(ui.ctx());
        if !styled {
            // the theme takes effect on the next pass
            styled = true;
            ui.ctx().request_repaint();
            return;
        }
        add(ui, &mut ViewCtx::new(&mut state, &mut services));
        let _ = &dir;
    });
    h.run_steps(4);
    let texts = h.query_all(By::new()).filter_map(|n| {
        let node = n.accesskit_node();
        Some((node.label().or_else(|| node.value())?, n.rect()))
    });
    texts.collect()
}

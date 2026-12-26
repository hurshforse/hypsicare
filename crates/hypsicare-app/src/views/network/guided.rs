//! The Guided test panel: Gateway, DNS and Destination lanes with latency, jitter, loss and an outage
//! timeline, the connection stages as a stacked bar, the findings with their evidence links and the
//! plain-language conclusion line.
//!
//! Starting the test goes through a confirmation that names every target. Nothing is probed before that,
//! and nothing outside the machine's own gateway and resolvers is contacted unless the user typed a
//! destination.

use super::super::ViewCtx;
use super::forward::Forwarder;
use super::paint::{card, key, ms, outage_text, span_text, stage_bar, timeline_strip, value_or_state, waiting_label};
use super::provider::{Env, GuidedOutcome, Progress, UrlCheck, check_url, url_authority};
use super::runner::{NetRunHandle, Tee, rebind_evidence};
use super::{detail_prose, small_prose};
use crate::nav::EvidenceTarget;
use crate::theme::{self, Theme};
use crate::widgets::chips::severity_color;
use crate::widgets::{
    ConfirmRequest, Glyph, PasswordPrompt, StateHints, WidthClass, caption, card_grid, columns_for, confidence_chip,
    count, describe_missing, evidence_link, glyph, primary_button_enabled, prose, sanitize_inline, section_heading,
    state_label, verdict_chip,
};
use egui::{RichText, Ui};
use hypsicare_core::{Confidence, Evidence, Finding, Reading, TestKind, TestSpec, Unavailable};
use hypsicare_net::GuidedConfig;
use hypsicare_net::conclude::{LOSS_BAD_PCT, LOSS_WARN_PCT};
use hypsicare_net::guided::{GuidedReport, ProbeRun, ResolverReport};
use std::sync::Arc;
use std::time::Duration;

/// The id of the confirmation dialog.
pub(super) const CONFIRM_ID: &str = "network-guided";

/// Durations the user can choose, in seconds.
const DURATIONS: [u32; 3] = [10, 20, 60];

/// State of the panel.
pub(super) struct GuidedPanel {
    dest: String,
    secs: u32,
    run: NetRunHandle<GuidedOutcome>,
    result: Option<GuidedOutcome>,
    progress: Arc<Progress>,
    pending: Option<GuidedConfig>,
    stopped: bool,
    forward: Forwarder,
    /// The conclusion's "details" link was pressed: bring the test card into view.
    reveal: bool,
}

impl Default for GuidedPanel {
    fn default() -> Self {
        Self {
            dest: String::new(),
            secs: 20,
            run: NetRunHandle::default(),
            result: None,
            progress: Arc::new(Progress::default()),
            pending: None,
            stopped: false,
            forward: Forwarder::default(),
            reveal: false,
        }
    }
}

/// The sentence for a finding. Known findings get the plain wording of the design; the others use the
/// backend's own title.
fn headline(f: &Finding) -> String {
    match f.id.as_str() {
        "net.guided.local_link" => "Loss starts at the gateway: local link or Wi-Fi".to_string(),
        "net.guided.no_fault_observed" => "No fault observed during this test".to_string(),
        "net.guided.destination_name_not_found" => {
            "The destination name does not exist: check the spelling".to_string()
        }
        "net.guided.dns" => "DNS lookups fail while the network itself works: resolver problem".to_string(),
        _ => sanitize_inline(&f.title, 140),
    }
}

/// What an evidence link to one of this test's metrics is called.
fn metric_name(id: &str) -> String {
    known_metric(id).map_or_else(|| format!("Metric {id}"), str::to_string)
}

/// The words for a metric of the guided test, if `id` is one.
pub(in crate::views) fn known_metric(id: &str) -> Option<&'static str> {
    Some(match id {
        "net.guided.gateway.rtt" => "Gateway latency",
        "net.guided.destination.rtt" => "Destination latency",
        "net.guided.dns.resolve_time" => "DNS lookup time",
        "net.guided.destination.stage" => "Connection stages",
        "net.guided.route_changes" => "Route changes",
        _ => return None,
    })
}

/// The text of a report as a sentence on screen: `17.5%` with the space the rest of the page has, and
/// `+8000 ms:` as the time into the test.
fn tidy(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    let mut words = text.split(' ').peekable();
    while let Some(word) = words.next() {
        if !out.is_empty() {
            out.push(' ');
        }
        let (open, rest) = word.split_at(word.len() - word.trim_start_matches('(').len());
        if let (Some(ms), Some("ms:")) = (rest.strip_prefix('+').and_then(|n| n.parse().ok()), words.peek().copied()) {
            words.next();
            out.push_str(&format!("{open}at {}:", span_text(ms)));
        } else if let Some((figure, tail)) = word.split_once('%').filter(|(figure, tail)| {
            // `fe80::1%2` is an address with its interface
            figure.ends_with(|c: char| c.is_ascii_digit()) && !tail.starts_with(|c: char| c.is_ascii_alphanumeric())
        }) {
            out.push_str(&format!("{figure} %{tail}"));
        } else {
            out.push_str(word);
        }
    }
    out
}

/// What stands beside the links of a piece of evidence; nothing when the summary says it already.
fn evidence_text(summary: &str, ev: &Evidence) -> Option<String> {
    let text = tidy(&ev.description);
    (!text.is_empty() && !summary.contains(&text)).then_some(text)
}

fn evidence_links(ui: &mut Ui, ctx: &mut ViewCtx<'_>, f: &Finding, summary: &str) {
    if f.evidence.is_empty() {
        caption(ui, "No linked evidence beyond the probe results shown here.");
        return;
    }
    for ev in f.evidence.iter().take(3) {
        let text = evidence_text(summary, ev).map(|text| sanitize_inline(&text, 600));
        let below = ui.horizontal_wrapped(|ui| {
            for (metric, range) in ev.metrics.iter().take(2) {
                ctx.evidence_link(
                    ui,
                    &metric_name(&metric.0),
                    &EvidenceTarget::Metric { metric: metric.clone(), range: *range },
                );
            }
            for origin in ev.events.iter().take(2) {
                ctx.evidence_link(ui, "Event", &EvidenceTarget::Event(origin.clone()));
            }
            if let Some(run) = &ev.test {
                ctx.evidence_link(ui, "Test record", &EvidenceTarget::TestRun(run.clone()));
            }
            // beside the links where it fits, else on lines of its own instead of running on under them
            let text = text?;
            let width = crate::widgets::text_width(ui, &text, &egui::TextStyle::Small);
            if width > ui.available_size_before_wrap().x {
                return Some(text);
            }
            caption(ui, text);
            None
        });
        if let Some(text) = below.inner {
            caption(ui, text);
        }
    }
}

fn loss_color(t: &crate::theme::Tokens, v: f64) -> egui::Color32 {
    if v >= LOSS_BAD_PCT {
        t.crit
    } else if v > LOSS_WARN_PCT {
        t.warn
    } else {
        t.text
    }
}

/// Space between the rows of figures in a lane.
const LANE_ROW_GAP: f32 = 3.0;

/// Metrics grid shared by the gateway and destination lanes.
fn probe_metrics(ui: &mut Ui, t: &crate::theme::Tokens, id: &str, run: &ProbeRun) {
    let s = &run.summary;
    egui::Grid::new(("lane-metrics", id)).num_columns(2).spacing([12.0, LANE_ROW_GAP]).show(ui, |ui| {
        // one value per row: three lanes side by side leave each about 250 points
        key(ui, t, "Latency avg");
        value_or_state(ui, &s.avg_ms, t.text, &StateHints::thing("average latency"), ms);
        ui.end_row();
        key(ui, t, "Latency p95");
        value_or_state(ui, &s.p95_ms, t.text, &StateHints::thing("95th percentile latency"), ms);
        ui.end_row();
        key(ui, t, "Jitter");
        value_or_state(ui, &s.jitter_ms, t.text, &StateHints::thing("jitter"), ms);
        ui.end_row();
        key(ui, t, "Loss");
        value_or_state(
            ui,
            &s.loss_pct,
            loss_color(t, s.loss_pct.value().copied().unwrap_or(0.0)),
            &StateHints::thing("packet loss"),
            |v| format!("{v:.1} %"),
        );
        ui.end_row();
        key(ui, t, "Probes");
        ui.label(RichText::new(format!("{} sent, {} answered", s.sent, s.received)).monospace());
        ui.end_row();
        key(ui, t, "Outages");
        if run.outages.is_empty() {
            ui.label(RichText::new("none").color(t.ok));
        } else {
            let total: u64 = run.outages.iter().map(|o| o.duration_ms).sum();
            ui.label(RichText::new(format!("{} ({} in total)", run.outages.len(), span_text(total))).color(t.crit));
        }
        ui.end_row();
    });
}

fn probe_lane(
    ui: &mut Ui,
    ctx: &ViewCtx<'_>,
    th: &Theme,
    title: &str,
    sub: &str,
    run: &Reading<ProbeRun>,
    span_ms: f64,
) {
    let t = th.tokens;
    card(ui, &t, |ui| {
        ui.horizontal(|ui| {
            section_heading(ui, title);
            if !sub.is_empty() {
                // cut rather than wrapped: a second line would push the figures out of line with the other lanes
                let text = RichText::new(sanitize_inline(sub, 60)).monospace().color(t.text_dim);
                ui.add(egui::Label::new(text).truncate());
            }
        });
        match run {
            Reading::Value(r) => {
                let how = caption(ui, format!("{} to {}", r.method.label(), r.address))
                    .on_hover_text(sanitize_inline(&r.method_note, 200));
                // as tall as the row of servers in the DNS lane, so that the figures of the lanes line up
                let row = ui.spacing().interact_size.y + LANE_ROW_GAP;
                ui.add_space((row - how.rect.height() - ui.spacing().item_spacing.y).max(0.0));
                probe_metrics(ui, &t, title, r);
                ui.add_space(theme::SPACE);
                timeline_strip(ui, th, title, &r.samples, &r.outages, span_ms);
                for o in r.outages.iter().take(2) {
                    caption(ui, format!("Outage {}", outage_text(o)));
                }
                if r.outages.len() > 2 {
                    caption(ui, format!("+{} more outages (hover the timeline)", r.outages.len() - 2));
                }
            }
            Reading::Unavailable(m) => {
                state_label(ui, &describe_missing(m, &StateHints::thing(&title.to_lowercase())));
                if !m.detail.is_empty() {
                    detail_prose(ui, sanitize_inline(&m.detail, 200));
                }
            }
        }
    });
    let _ = ctx;
}

/// An address in a column `width` points wide. Its end tells two servers of one network apart, so a long one
/// loses its beginning.
fn server_text(ui: &Ui, server: &std::net::SocketAddr, font: &egui::FontId, width: f32) -> String {
    let whole = server.ip().to_string();
    ui.fonts_mut(|f| {
        let mut fits =
            |s: &str| f.layout_no_wrap(s.to_owned(), font.clone(), egui::Color32::PLACEHOLDER).size().x <= width;
        if fits(&whole) {
            return whole;
        }
        let cuts = whole.char_indices().skip(1).map(|(i, _)| format!("\u{2026}{}", &whole[i..]));
        cuts.into_iter().find(|s| fits(s)).unwrap_or_default()
    })
}

/// A figure of one resolver in its colour. Without one: the state in `words`, or a dash with the state as its
/// tooltip where the columns are too narrow for them.
fn figure(
    ui: &mut Ui,
    t: &crate::theme::Tokens,
    font: &egui::FontId,
    r: &Reading<f64>,
    thing: &str,
    words: bool,
    show: impl Fn(f64) -> (String, egui::Color32),
) {
    match r {
        Reading::Value(v) => {
            let (text, color) = show(*v);
            ui.label(RichText::new(text).font(font.clone()).color(color));
        }
        Reading::Unavailable(m) if words => {
            state_label(ui, &describe_missing(m, &StateHints::thing(thing)));
        }
        Reading::Unavailable(m) => {
            let state = describe_missing(m, &StateHints::thing(thing));
            ui.label(RichText::new("\u{2014}").color(t.text_faint))
                .on_hover_text(format!("{}: {}\n{}", thing, state.words, state.tooltip));
        }
    }
}

/// The resolvers side by side: one column each, with the rows of the lanes beside it.
fn resolver_table(ui: &mut Ui, t: &crate::theme::Tokens, list: &[ResolverReport]) {
    let plain = |v: f64| (ms(v), t.text);
    let words = list.len() == 1;
    let keys = crate::widgets::text_width(ui, "Lookup p95", &egui::TextStyle::Small);
    let column = |gap: f32| (ui.available_width() - keys) / list.len().max(1) as f32 - gap;
    let small = egui::FontId::monospace(theme::SIZE_CAPTION);
    // three columns in a narrow lane: smaller figures, closer together, rather than figures over the edge
    let tight = column(12.0) < crate::widgets::text_width(ui, "000.0 ms", &egui::TextStyle::Monospace);
    let gap = if tight { 8.0 } else { 12.0 };
    let column = column(gap);
    let font = if tight { small.clone() } else { egui::TextStyle::Monospace.resolve(ui.style()) };
    egui::Grid::new("dns-metrics").num_columns(list.len() + 1).spacing([gap, LANE_ROW_GAP]).show(ui, |ui| {
        key(ui, t, if list.len() == 1 { "Server" } else { "Servers" });
        for r in list {
            let text = RichText::new(server_text(ui, &r.server, &small, column)).font(small.clone());
            let stub = if r.is_local_stub {
                "\nA resolver on this machine: it measures the cache, not the network."
            } else {
                ""
            };
            ui.label(text).on_hover_text(format!("{}{stub}", r.server));
        }
        ui.end_row();
        key(ui, t, "Lookup avg");
        for r in list {
            figure(ui, t, &font, &r.summary.avg_ms, "average lookup time", words, plain);
        }
        ui.end_row();
        key(ui, t, "Lookup p95");
        for r in list {
            figure(ui, t, &font, &r.summary.p95_ms, "95th percentile lookup time", words, plain);
        }
        ui.end_row();
        key(ui, t, "Jitter");
        for r in list {
            figure(ui, t, &font, &r.summary.jitter_ms, "jitter", words, plain);
        }
        ui.end_row();
        key(ui, t, "Failures");
        for r in list {
            figure(ui, t, &font, &r.summary.loss_pct, "lookup failure rate", words, |v| {
                (format!("{v:.1} %"), loss_color(t, v))
            });
        }
        ui.end_row();
        key(ui, t, "Answered");
        for r in list {
            ui.label(RichText::new(format!("{} / {}", r.answered, r.queries)).font(font.clone()))
                .on_hover_text(format!("{} of {} queries were answered.", r.answered, r.queries));
        }
        ui.end_row();
        key(ui, t, "Timed out");
        for r in list {
            ui.label(RichText::new(r.timeouts.to_string()).font(font.clone()));
        }
        ui.end_row();
    });
}

fn dns_lane(ui: &mut Ui, th: &Theme, rep: &GuidedReport, span_ms: f64) {
    let t = th.tokens;
    card(ui, &t, |ui| {
        ui.horizontal(|ui| {
            section_heading(ui, "DNS");
            if let [only] = rep.resolvers.as_slice()
                && only.is_local_stub
            {
                ui.label(RichText::new("local stub").color(t.text_dim));
            }
        });
        if let Some(m) = &rep.dns_unavailable {
            state_label(ui, &describe_missing(m, &StateHints::thing("DNS resolvers")));
            detail_prose(ui, sanitize_inline(&m.detail, 200));
        }
        let list = &rep.resolvers[..rep.resolvers.len().min(3)];
        if !list.is_empty() {
            resolver_table(ui, &t, list);
        }
        for r in list.iter().filter(|r| !r.outages.is_empty()) {
            let server = r.server.ip();
            ui.add_space(theme::SPACE);
            timeline_strip(ui, th, &format!("DNS {server}"), &[], &r.outages, span_ms);
            for o in r.outages.iter().take(1) {
                let whose = if list.len() > 1 { format!("{server}: outage") } else { "Outage".to_string() };
                caption(ui, format!("{whose} {}", outage_text(o)));
            }
        }
        if rep.resolvers.len() > 3 {
            caption(ui, format!("+{}", count((rep.resolvers.len() - 3) as u64, "more resolver", "more resolvers")));
        }
        for n in rep.dns_notes.iter().take(2) {
            caption(ui, sanitize_inline(n, 160));
        }
    });
}

fn finding_row(ui: &mut Ui, ctx: &mut ViewCtx<'_>, f: &Finding) {
    let t = ctx.tokens();
    let th = ctx.theme();
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        glyph(ui, Glyph::Dot, severity_color(f.severity, &th), 10.0).on_hover_text(f.severity.name());
        ui.label(RichText::new(sanitize_inline(&f.title, 120)).strong());
        confidence_chip(ui, f.confidence);
    });
    let summary = tidy(&f.summary);
    prose(ui, RichText::new(sanitize_inline(&summary, 600)).color(t.text_dim));
    evidence_links(ui, ctx, f, &summary);
    for m in f.missing.iter().take(3) {
        detail_prose(ui, format!("Missing: {}", sanitize_inline(&tidy(m), 200)));
    }
    for n in f.next_tests.iter().take(2) {
        detail_prose(ui, format!("Next: {}", sanitize_inline(n, 200)));
    }
}

impl GuidedPanel {
    /// `true` while the test runs.
    pub(super) fn running(&self) -> bool {
        self.run.is_active()
    }

    /// Collects a finished run; call every frame. The runner has already adopted the result (Results,
    /// badge, toast, recorder); this takes the full report the lanes are drawn from.
    pub(super) fn poll(&mut self, ctx: &mut ViewCtx<'_>) {
        if self.run.poll(ctx.services, |out, runner_result| {
            // the panel shows the record Results holds, with evidence links that name its run
            let mut result = runner_result.clone();
            rebind_evidence(&mut result.findings, &result.run);
            rebind_evidence(&mut out.report.findings, &result.run);
            out.report.run = result.run.clone();
            out.result = result;
        }) {
            if let Some(out) = self.run.take_value() {
                self.forward.observe(ctx, &out.result);
                self.result = Some(out);
            } else if let Some(e) = self.run.error() {
                ctx.toast_error(format!("The guided network test produced no result: {e}"));
            }
        }
    }

    /// Shows `outcome` as if a run had just finished, without forwarding it (the synthetic demo result).
    pub(super) fn seed(&mut self, outcome: GuidedOutcome, destination: &str) {
        self.dest = destination.to_string();
        self.result = Some(outcome);
    }

    /// Answers of the confirmation dialog.
    fn answer(&mut self, ctx: &mut ViewCtx<'_>, env: &Env<'_>) {
        match ctx.confirmed(CONFIRM_ID) {
            Some(true) => {
                if let Some(cfg) = self.pending.take() {
                    self.progress.reset();
                    self.stopped = false;
                    self.result = None;
                    self.forward.clear();
                    let provider = Arc::clone(env.provider);
                    let progress = Arc::clone(&self.progress);
                    let config = serde_json::to_value(&cfg).unwrap_or(serde_json::Value::Null);
                    let mut spec = TestSpec::new(TestKind::NetGuided, "Guided network test");
                    spec.duration_limit = Some(Duration::from_secs_f64(cfg.duration_secs.clamp(2.0, 300.0) + 30.0));
                    spec.budget.workers = Some(1);
                    self.forward.arm(ctx);
                    self.run.start(
                        ctx.services,
                        spec,
                        config,
                        Box::new(move |cancel, runner_sink| {
                            provider.run_guided(cfg, cancel, &Tee(runner_sink, progress.as_ref()))
                        }),
                        |o| &o.result,
                    );
                }
            }
            Some(false) => self.pending = None,
            None => {}
        }
    }

    /// Opens the confirmation that names every target.
    fn ask(&mut self, ctx: &mut ViewCtx<'_>, env: &Env<'_>, dest: Option<String>) {
        let mut cfg = env.provider.guided_base();
        cfg.destination = dest.clone();
        cfg.duration_secs = f64::from(self.secs);
        let gateway = match env.snapshot.map(|s| &s.default_gateway) {
            Some(Reading::Value(g)) => {
                format!("your default gateway {} ({})", g.address, sanitize_inline(&g.iface, 24))
            }
            _ => "your default gateway (none was found, so it will be skipped)".to_string(),
        };
        let resolvers: Vec<String> = env
            .snapshot
            .map(|s| s.dns.probe_targets().iter().take(4).map(ToString::to_string).collect())
            .unwrap_or_default();
        let dns = if resolvers.is_empty() {
            "no DNS server could be found, so DNS will be skipped".to_string()
        } else {
            format!("the DNS servers {}", resolvers.join(", "))
        };
        let dest_text = match &dest {
            Some(d) => format!(
                "It will also resolve and connect to {} (a {} request).",
                url_authority(d),
                if d.starts_with("https") { "HTTPS" } else { "HTTP" }
            ),
            None => {
                "No external destination was entered, so nothing outside your own gateway and DNS servers is contacted."
                    .to_string()
            }
        };
        let rate = 1000 / cfg.probe_interval_ms.clamp(50, 5000).max(1);
        self.pending = Some(cfg);
        ctx.confirm(ConfirmRequest {
            id: CONFIRM_ID.into(),
            title: "Start the guided network test?".into(),
            summary: format!(
                "For {} s Hypsicare will send about {rate} small probes per second to {gateway} and query {dns}. {dest_text} Packet contents are never captured.",
                self.secs
            ),
            command: None,
            password: PasswordPrompt::None,
            confirm_label: "Start test".into(),
            destructive: false,
        });
    }

    /// The conclusion line: the headline of the primary finding with confidence, verdict and evidence.
    pub(super) fn conclusion(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let (Some(out), false) = (self.result.as_ref(), self.run.is_active()) else { return };
        let Some(f) = out.report.findings.first() else { return };
        let th = ctx.theme();
        let t = th.tokens;
        let color = severity_color(f.severity, &th);
        let mut reveal = false;
        egui::Frame::new()
            .fill(Theme::alpha(color, 20))
            .stroke(egui::Stroke::new(1.0, Theme::alpha(color, 110)))
            .corner_radius(egui::CornerRadius::same(theme::CARD_RADIUS))
            .inner_margin(egui::Margin::same(theme::CARD_PADDING as i8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                // the sentence has its own line: after it, the chips would be squeezed into a letter column
                ui.label(RichText::new("Conclusion").size(theme::SIZE_CAPTION).color(t.text_dim));
                prose(ui, RichText::new(headline(f)).size(theme::SIZE_SECTION).color(t.text).strong());
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    confidence_chip(ui, f.confidence);
                    verdict_chip(ui, &out.result.verdict);
                });
                if let Some(ev) = f.evidence.first() {
                    ui.horizontal_wrapped(|ui| {
                        caption(ui, "Evidence");
                        for (metric, range) in ev.metrics.iter().take(2) {
                            ctx.evidence_link(
                                ui,
                                &metric_name(&metric.0),
                                &EvidenceTarget::Metric { metric: metric.clone(), range: *range },
                            );
                        }
                        // the details are on this page: the link scrolls to them
                        let here = EvidenceTarget::View(crate::nav::ViewId::Network);
                        reveal = evidence_link(ui, "Guided test details", &here).is_some();
                    });
                }
            });
        self.reveal |= reveal;
        ui.add_space(2.0 * theme::SPACE);
    }

    fn inputs(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, env: &Env<'_>, busy_other: bool) {
        let t = ctx.tokens();
        let check = check_url(&self.dest);
        let running = self.run.is_active();
        let compact = WidthClass::of_ui(ui).is_compact();
        let field = if compact { ui.available_width() } else { 330.0 };
        if compact {
            // label over field: side by side they do not fit
            self.destination_field(ui, field, running);
        }
        ui.horizontal_wrapped(|ui| {
            if !compact {
                self.destination_field(ui, field, running);
            }
            let label = ui.label("Duration");
            egui::ComboBox::from_id_salt("guided-duration")
                .selected_text(format!("{} s", self.secs))
                .show_ui(ui, |ui| {
                    for d in DURATIONS {
                        crate::widgets::selectable_value(ui, &mut self.secs, d, format!("{d} s"));
                    }
                })
                .response
                .labelled_by(label.id);
            let can = !running && !busy_other && !matches!(check, UrlCheck::Invalid(_));
            if primary_button_enabled(ui, &t, can, "Run guided test\u{2026}")
                .on_hover_text("Shows every target and asks before anything is sent")
                .clicked()
            {
                let dest = match &check {
                    UrlCheck::Valid(u) => Some(u.clone()),
                    _ => None,
                };
                self.ask(ctx, env, dest);
            }
            if running && ui.button("Stop").clicked() {
                self.run.stop(ctx.services);
                self.stopped = true;
                ctx.toast_info("Guided network test stopped.");
            }
        });
        if busy_other && !running {
            caption(ui, "The throughput test is running; wait for it to finish or stop it first.");
        }
        match &check {
            UrlCheck::Invalid(why) => {
                ui.label(RichText::new(format!("This destination cannot be used: {why}.")).color(t.crit));
            }
            UrlCheck::Empty => {
                small_prose(
                    ui,
                    t.text_faint,
                    "Optional. Leave it empty to probe only your gateway and DNS servers. Nothing outside your machine's own configuration is contacted without an address you typed.",
                );
            }
            UrlCheck::Valid(u) => {
                caption(ui, format!("Will resolve and connect to {} after you confirm.", url_authority(u)));
            }
        }
        let gw = match env.snapshot.map(|s| &s.default_gateway) {
            Some(Reading::Value(g)) => {
                format!("Gateway {} via {} (default route)", g.address, sanitize_inline(&g.iface, 24))
            }
            Some(Reading::Unavailable(m)) => {
                format!("Gateway: {}", describe_missing(m, &StateHints::thing("default gateway")).words)
            }
            None => "Gateway: waiting".to_string(),
        };
        let n_dns = env.snapshot.map_or(0, |s| s.dns.probe_targets().len());
        caption(
            ui,
            format!(
                "{gw} \u{b7} {n_dns} DNS server{} from the system configuration",
                if n_dns == 1 { "" } else { "s" }
            ),
        );
    }

    fn destination_field(&mut self, ui: &mut Ui, width: f32, running: bool) {
        let label = ui.label("Destination");
        ui.add(
            egui::TextEdit::singleline(&mut self.dest)
                .hint_text("https://your-server.example/ (optional)")
                .desired_width(width.min(ui.available_width()))
                .min_size(egui::vec2(0.0, ui.spacing().interact_size.y))
                .align(egui::Align2::LEFT_CENTER)
                .interactive(!running),
        )
        .labelled_by(label.id);
        if self.dest.len() > 2100 {
            self.dest = self.dest.chars().take(2100).collect();
        }
    }

    /// Draws the panel.
    pub(super) fn show(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, env: &Env<'_>, busy_other: bool) {
        self.answer(ctx, env);
        let th = ctx.theme();
        let t = th.tokens;
        if std::mem::take(&mut self.reveal) {
            ui.scroll_to_cursor(Some(egui::Align::TOP));
        }
        card(ui, &t, |ui| {
            ui.horizontal_wrapped(|ui| {
                section_heading(ui, "Guided test");
                ui.label(RichText::new("Gateway \u{b7} DNS \u{b7} Destination").color(t.text_dim));
            });
            small_prose(
                ui,
                t.text_faint,
                "Start here when something is slow or drops out: it checks your router (the gateway), name lookup \
                 (DNS) and, if you name one, a server on the internet, and says where the connection breaks.",
            );
            ui.add_space(theme::SPACE);
            self.inputs(ui, ctx, env, busy_other);
            ui.add_space(theme::SPACE);
            if self.run.is_active() {
                let p = self.progress.get();
                ui.horizontal_wrapped(|ui| {
                    match p.fraction {
                        Some(f) => {
                            ui.add(
                                egui::ProgressBar::new(f.clamp(0.0, 1.0))
                                    .fill(t.progress_fill(t.accent))
                                    .desired_width(ui.available_width().min(260.0))
                                    .show_percentage(),
                            );
                        }
                        None => {
                            crate::widgets::spinner(ui);
                        }
                    }
                    ui.label(if p.phase.is_empty() { "starting".to_string() } else { sanitize_inline(&p.phase, 80) });
                });
                ui.ctx().request_repaint_after(Duration::from_millis(250));
                return;
            }
            let Some(out) = self.result.as_ref() else {
                if let Some(e) = self.run.error() {
                    state_label(ui, &describe_missing(e, &StateHints::thing("guided test result")));
                    detail_prose(ui, sanitize_inline(&e.detail, 240));
                } else if self.stopped {
                    caption(ui, "The test was stopped. Results lists it as interrupted; no report was kept.");
                } else {
                    caption(ui, "No test has run in this session. Press Run guided test to localise a problem.");
                }
                return;
            };
            ui.horizontal_wrapped(|ui| {
                verdict_chip(ui, &out.result.verdict);
                caption(
                    ui,
                    format!(
                        "planned {:.0} s \u{b7} {} finding{}",
                        out.report.planned_secs,
                        out.report.findings.len(),
                        if out.report.findings.len() == 1 { "" } else { "s" }
                    ),
                );
            });
            if let Some(e) = self.run.error() {
                ui.label(
                    RichText::new(format!(
                        "The last run produced no result ({}); this is the previous one.",
                        sanitize_inline(&e.detail, 140)
                    ))
                    .color(t.warn),
                );
            }
            ui.add_space(theme::SPACE);
            let span_ms = out.report.planned_secs.max(1.0) * 1000.0;
            let rep = &out.report;
            let lane = |ui: &mut Ui, ctx: &mut ViewCtx<'_>, i: usize| match i {
                0 => {
                    let sub = rep.gateway_iface.clone().unwrap_or_default();
                    probe_lane(ui, ctx, &th, "Gateway", &sub, &rep.gateway, span_ms);
                }
                1 => dns_lane(ui, &th, rep, span_ms),
                _ => {
                    let sub = rep.stages.value().map_or(String::new(), |s| s.host.clone());
                    probe_lane(ui, ctx, &th, "Destination", &sub, &rep.destination, span_ms);
                }
            };
            // where two fit side by side the third has a row of its own, over the whole width
            // three resolvers need a wider lane
            let min = if rep.resolvers.len() > 2 { 300.0 } else { 260.0 };
            let two = columns_for(ui.available_width(), min, 3) == 2;
            card_grid(ui, if two { 2 } else { 3 }, min, 3, |ui, i| lane(ui, ctx, i));
            if two {
                lane(ui, ctx, 2);
            }
            ui.add_space(theme::SPACE * 2.0);
            section_heading(ui, "Connection stages");
            match &rep.stages {
                Reading::Value(s) => {
                    caption(
                        ui,
                        format!(
                            "{} port {}{}",
                            sanitize_inline(&s.host, 80),
                            s.port,
                            if s.tls_requested { " (TLS)" } else { "" }
                        ),
                    );
                    stage_bar(ui, &th, s);
                    if let Some(st) = s.failed_stage {
                        ui.label(RichText::new(format!("Failed at the {} stage.", st.label())).color(t.crit));
                    }
                }
                Reading::Unavailable(m) => {
                    if m.kind == Unavailable::NotSampled {
                        waiting_label(ui);
                    } else {
                        state_label(ui, &describe_missing(m, &StateHints::thing("connection stages")));
                    }
                    detail_prose(ui, sanitize_inline(&m.detail, 200));
                }
            }
            ui.add_space(theme::SPACE * 2.0);
            section_heading(ui, "Findings");
            for (n, f) in rep.findings.iter().take(6).enumerate() {
                if n > 0 {
                    ui.add_space(theme::SPACE);
                }
                finding_row(ui, ctx, f);
            }
            if rep.findings.len() > 6 {
                caption(ui, format!("+{} more findings in the test record", rep.findings.len() - 6));
            }
            if rep.findings.iter().any(|f| f.confidence != Confidence::Verified) {
                ui.add_space(theme::SPACE);
                small_prose(
                    ui,
                    t.text_faint,
                    "A suspected finding is not proof: the evidence points this way but other causes remain possible.",
                );
            }
            // only what no finding above says
            let said = |detail: &str| {
                rep.findings.iter().take(6).flat_map(|f| &f.evidence).any(|e| e.description.contains(detail))
            };
            for c in rep.route_changes.iter().filter(|c| !said(&c.detail)).take(3) {
                detail_prose(
                    ui,
                    format!("Route change at {}: {}", span_text(c.at_ms), sanitize_inline(&c.detail, 140)),
                );
            }
            self.forward.show(ui, ctx);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_text_is_tidied_for_the_screen() {
        assert_eq!(tidy("loss 17.5%, jitter 0.7 ms, 1 outage"), "loss 17.5 %, jitter 0.7 ms, 1 outage");
        assert_eq!(tidy("1 of 3 configured resolvers failed 5% of"), "1 of 3 configured resolvers failed 5 % of");
        assert_eq!(tidy("(+8000 ms: default route; +400 ms: gone)"), "(at 8.0 s: default route; at 400 ms: gone)");
        assert_eq!(tidy("a%20b (s) + 3"), "a%20b (s) + 3");
        // the interface of a link-local address is part of it
        assert_eq!(tidy("resolver [fe80::1%2]:53: 20 queries"), "resolver [fe80::1%2]:53: 20 queries");
        assert_eq!(tidy("fe80::1%enp4s0 lost 5%"), "fe80::1%enp4s0 lost 5 %");
        assert_eq!(tidy(""), "");
    }

    #[test]
    fn three_resolvers_stay_inside_a_narrow_lane() {
        // the narrowest lane of three, and the one of a window of 320 points; 16 are the margin of the harness
        for width in [300.0 + 16.0, 278.0 + 16.0] {
            let texts = super::super::drawn(width, |ui, ctx| {
                let mut rep = super::super::demo::seeded_guided(0).expect("a demo run").report;
                rep.resolvers.push(rep.resolvers[1].clone());
                for (n, r) in rep.resolvers.iter_mut().enumerate() {
                    r.server = format!("[2001:db8:1111:2222:3333:4444:5555:{}]:53", n + 1).parse().expect("an address");
                }
                rep.resolvers[1].summary.jitter_ms = Reading::missing(Unavailable::NotSampled);
                rep.resolvers[2].summary.p95_ms = Reading::Value(142.0);
                dns_lane(ui, &ctx.theme(), &rep, 20_000.0);
            });
            let left = |end: &str| {
                let found = texts.iter().find(|(s, _)| s.starts_with('\u{2026}') && s.ends_with(end));
                found.unwrap_or_else(|| panic!("{end}: {texts:?}")).1.left()
            };
            // the end that tells them apart stays
            assert!(left(":1") < left(":2") && left(":2") < left(":3"), "{texts:?}");
            // the margin of the harness and of the card
            let edge = width - 8.0 - 13.0;
            for (s, r) in &texts {
                assert!(r.right() <= edge + 0.5, "{s:?} ends at {} of {edge}", r.right());
            }
            assert!(texts.iter().any(|(s, _)| s == "142.0 ms"), "{texts:?}");
            assert!(texts.iter().any(|(s, _)| s == "\u{2014}"), "a missing figure is a dash: {texts:?}");
        }
    }

    #[test]
    fn the_lanes_line_up() {
        let texts = super::super::drawn(700.0, |ui, ctx| {
            let rep = super::super::demo::seeded_guided(0).expect("a demo run").report;
            card_grid(ui, 2, 260.0, 2, |ui, i| match i {
                0 => probe_lane(ui, ctx, &ctx.theme(), "Gateway", "enp5s0", &rep.gateway, 20_000.0),
                _ => dns_lane(ui, &ctx.theme(), &rep, 20_000.0),
            });
        });
        let place = |name: &str| texts.iter().find(|(s, _)| s == name).unwrap_or_else(|| panic!("{name}: {texts:?}")).1;
        for (left, right) in [("Gateway", "DNS"), ("Latency avg", "Lookup avg"), ("Loss", "Failures")] {
            let (a, b) = (place(left).center().y, place(right).center().y);
            assert!((a - b).abs() < 0.1, "{left} at {a}, {right} at {b}");
        }
    }

    #[test]
    fn a_measurement_is_said_once() {
        let mut f = super::super::demo::seeded_guided(0).expect("a demo run").report.findings[0].clone();
        let summary = tidy(&f.summary);
        assert!(!summary.contains("80 sent"), "{summary}");
        assert!(evidence_text(&summary, &f.evidence[0]).is_some_and(|t| t.contains("80 sent")));
        // what the summary says already is not repeated beside the links
        f.evidence[0].description = "HTTP status 503".into();
        assert_eq!(evidence_text("The answer HTTP status 503 came from the server.", &f.evidence[0]), None);
    }
}

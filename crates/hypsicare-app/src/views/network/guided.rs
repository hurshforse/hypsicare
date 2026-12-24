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
    describe_missing, evidence_link, glyph, primary_button_enabled, prose, sanitize_inline, section_heading,
    state_label, verdict_chip,
};
use egui::{RichText, Ui};
use hypsicare_core::{Finding, Reading, Severity, TestKind, TestSpec, Unavailable};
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
        "net.guided.upstream_or_destination" => {
            "The gateway is fine but the destination is not reachable: upstream or the destination itself".to_string()
        }
        "net.guided.dns" => "DNS lookups fail while the network itself works: resolver problem".to_string(),
        _ => sanitize_inline(&f.title, 140),
    }
}

fn evidence_links(ui: &mut Ui, ctx: &mut ViewCtx<'_>, f: &Finding) {
    if f.evidence.is_empty() {
        caption(ui, "No linked evidence beyond the probe results shown here.");
        return;
    }
    for ev in f.evidence.iter().take(3) {
        ui.horizontal_wrapped(|ui| {
            for (metric, range) in ev.metrics.iter().take(2) {
                ctx.evidence_link(
                    ui,
                    &format!("Metric {}", metric.0),
                    &EvidenceTarget::Metric { metric: metric.clone(), range: *range },
                );
            }
            for origin in ev.events.iter().take(2) {
                ctx.evidence_link(ui, "Event", &EvidenceTarget::Event(origin.clone()));
            }
            if let Some(run) = &ev.test {
                ctx.evidence_link(ui, "Test record", &EvidenceTarget::TestRun(run.clone()));
            }
            caption(ui, sanitize_inline(&ev.description, 140));
        });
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

/// Metrics grid shared by the gateway and destination lanes.
fn probe_metrics(ui: &mut Ui, t: &crate::theme::Tokens, id: &str, run: &ProbeRun) {
    let s = &run.summary;
    egui::Grid::new(("lane-metrics", id)).num_columns(2).spacing([12.0, 3.0]).show(ui, |ui| {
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
        ui.horizontal_wrapped(|ui| {
            section_heading(ui, title);
            if !sub.is_empty() {
                ui.label(RichText::new(sanitize_inline(sub, 40)).monospace().color(t.text_dim));
            }
        });
        match run {
            Reading::Value(r) => {
                ui.label(
                    RichText::new(format!("{} to {}", r.method.label(), r.address))
                        .size(theme::SIZE_CAPTION)
                        .color(t.text_faint),
                )
                .on_hover_text(sanitize_inline(&r.method_note, 200));
                ui.add_space(theme::SPACE);
                probe_metrics(ui, &t, title, r);
                ui.add_space(theme::SPACE);
                timeline_strip(ui, th, title, title, &r.samples, &r.outages, span_ms);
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

fn resolver_block(ui: &mut Ui, th: &Theme, i: usize, r: &ResolverReport, span_ms: f64) {
    let t = th.tokens;
    ui.horizontal(|ui| {
        ui.label(RichText::new(r.server.to_string()).monospace());
        if r.is_local_stub {
            ui.label(RichText::new("local stub").size(theme::SIZE_CAPTION).color(t.text_faint));
        }
    });
    egui::Grid::new(("dns-metrics", i)).num_columns(2).spacing([12.0, 3.0]).show(ui, |ui| {
        key(ui, &t, "Lookup avg");
        value_or_state(ui, &r.summary.avg_ms, t.text, &StateHints::thing("average lookup time"), ms);
        ui.end_row();
        key(ui, &t, "Lookup p95");
        value_or_state(ui, &r.summary.p95_ms, t.text, &StateHints::thing("95th percentile lookup time"), ms);
        ui.end_row();
        key(ui, &t, "Jitter");
        value_or_state(ui, &r.summary.jitter_ms, t.text, &StateHints::thing("jitter"), ms);
        ui.end_row();
        key(ui, &t, "Failures");
        value_or_state(
            ui,
            &r.summary.loss_pct,
            loss_color(&t, r.summary.loss_pct.value().copied().unwrap_or(0.0)),
            &StateHints::thing("lookup failure rate"),
            |v| format!("{v:.1} %"),
        );
        ui.end_row();
        key(ui, &t, "Queries");
        ui.label(RichText::new(format!("{} sent, {} answered", r.queries, r.answered)).monospace());
        ui.end_row();
        key(ui, &t, "Timed out");
        ui.label(RichText::new(r.timeouts.to_string()).monospace());
        ui.end_row();
    });
    ui.add_space(2.0);
    timeline_strip(ui, th, ("dns", i), &format!("DNS {}", r.server.ip()), &[], &r.outages, span_ms);
    for o in r.outages.iter().take(1) {
        caption(ui, format!("Outage {}", outage_text(o)));
    }
}

fn dns_lane(ui: &mut Ui, th: &Theme, rep: &GuidedReport, span_ms: f64) {
    let t = th.tokens;
    card(ui, &t, |ui| {
        section_heading(ui, "DNS");
        if let Some(m) = &rep.dns_unavailable {
            state_label(ui, &describe_missing(m, &StateHints::thing("DNS resolvers")));
            detail_prose(ui, sanitize_inline(&m.detail, 200));
        }
        for (i, r) in rep.resolvers.iter().take(3).enumerate() {
            if i > 0 {
                ui.add_space(theme::SPACE);
                ui.separator();
            }
            resolver_block(ui, th, i, r, span_ms);
        }
        if rep.resolvers.len() > 3 {
            caption(ui, format!("+{} more resolvers", rep.resolvers.len() - 3));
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
    prose(ui, RichText::new(sanitize_inline(&f.summary, 600)).color(t.text_dim));
    evidence_links(ui, ctx, f);
    for m in f.missing.iter().take(3) {
        detail_prose(ui, format!("Missing: {}", sanitize_inline(m, 200)));
    }
    for n in f.next_tests.iter().take(2) {
        detail_prose(ui, format!("Next: {}", sanitize_inline(n, 200)));
    }
    ui.add_space(theme::SPACE);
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
                                &format!("Metric {}", metric.0),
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
                            ui.spinner();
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
            // in two columns the tall DNS card stands alone, beside the two short ones
            if columns_for(ui.available_width(), 260.0, 3) == 2 {
                ui.columns(2, |cols| {
                    lane(&mut cols[0], ctx, 0);
                    lane(&mut cols[0], ctx, 2);
                    lane(&mut cols[1], ctx, 1);
                });
            } else {
                card_grid(ui, 3, 260.0, 3, |ui, i| lane(ui, ctx, i));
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
            for f in rep.findings.iter().take(6) {
                finding_row(ui, ctx, f);
            }
            if rep.findings.len() > 6 {
                caption(ui, format!("+{} more findings in the test record", rep.findings.len() - 6));
            }
            if rep.findings.iter().any(|f| f.severity.is_at_least(Severity::Warning)) {
                small_prose(
                    ui,
                    t.text_faint,
                    "A suspected finding is not proof: the evidence points this way but other causes remain possible.",
                );
            }
            for c in rep.route_changes.iter().take(3) {
                detail_prose(
                    ui,
                    format!("Route change at {}: {}", span_text(c.at_ms), sanitize_inline(&c.detail, 140)),
                );
            }
            self.forward.show(ui, ctx);
        });
    }
}

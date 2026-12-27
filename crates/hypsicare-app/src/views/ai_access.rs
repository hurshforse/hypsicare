//! The AI access view (UI_DESIGN section 5): what an AI assistant may read, for how long, and what it did.
//!
//! * A big status line: `Sharing is OFF`, or `Sharing: <scope> until <time>` with **Revoke**.
//! * A grant wizard: scope (the current view built from the shell's selection, one whole session, or
//!   everything retained), expiry, the redaction choice (off for a new grant) with a preview from a real dry
//!   run, and an explicit confirmation.
//! * The active grants with Revoke and Revoke all, written atomically through `hypsicare-mcp`'s
//!   [`GrantStore`](hypsicare_mcp::grants::GrantStore); the MCP server re-reads the file on every call, so
//!   revocation is immediate. **This view is the only writer of `sharing.json`.**
//! * Connection help for Claude Desktop, Claude Code, a remote HTTP client and ChatGPT. Hypsicare starts no
//!   listener and makes no token itself: the commands are shown to be run in a terminal.
//! * The audit table of every MCP call, refreshed automatically, and a plain statement of what the AI can
//!   never do.
//!
//! Demo mode (`--demo`) keeps grants in memory and shows synthetic audit lines; it never writes a sharing
//! file, because demo session ids mean nothing to the real server.

mod files;

use super::scope::{Basis, Collected, DryRun, ShareData, provider, redaction_rows, scope_sentence};
use super::timeline::{labelled_combo, session_label};
use super::{View, ViewCtx};
use crate::nav::ViewId;
use crate::services::jobs::Async;
use crate::theme::{self, Tokens};
use crate::units::format_utc_datetime;
use crate::widgets::{
    ConfirmRequest, PasswordPrompt, WidthClass, card, chip, dim, page_header, primary_button, primary_button_enabled,
    sanitize_inline, section_heading,
};
use egui::{RichText, Ui};
use egui_extras::{Column, TableBuilder};
use files::{AccessFiles, DemoAccess, FileAccess, Snapshot, TokenState};
use hypsicare_analyze::Scope;
use hypsicare_analyze::query::SessionSummary;
use hypsicare_core::{Missing, SessionId};
use hypsicare_mcp::access::combined_redaction;
use hypsicare_mcp::audit::{AuditEntry, Outcome};
use hypsicare_mcp::grants::{Grant, Redaction};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often the grants and the audit trail are read again while the view is open.
const REFRESH: Duration = Duration::from_secs(2);
/// Rows the audit table draws at most.
const AUDIT_SHOWN: usize = 300;
/// Audit calls the narrow list shows before "Show more", and how many more that adds.
const BLOCKS_STEP: usize = 20;
/// Widest the page gets; beyond it lines of text get too long to follow.
const PAGE_MAX: f32 = 1200.0;
/// From this width the cards above the audit trail stand in two columns, and the page may be this much wider.
const TWO_COLUMNS_FROM: f32 = 1500.0;
const TWO_COLUMNS_MAX: f32 = 2000.0;
/// From this width the status and the limits of an assistant stand side by side.
const SIDE_BY_SIDE_FROM: f32 = 900.0;
/// Below this width an audit call is a short block of lines instead of a table row.
const AUDIT_TABLE_FROM: f32 = 700.0;
/// From this width the audit table also shows which grant allowed a call.
const AUDIT_GRANT_FROM: f32 = 940.0;
/// The id of the confirmation dialog of the wizard.
const CONFIRM_ID: &str = "ai-access-share";

/// The label of the redaction setting.
const HIDE_LABEL: &str = "Hide identifying details from AI clients";
/// What an AI client can read when the setting is off (the categories of the redactor, minus what
/// `hypsicare_mcp::shield::HIDDEN_WHEN_OFF` keeps).
const SHOWN_TEXT: &str = "An AI client will see these as recorded, also inside log text, test notes and device inventory: host names, user names, home folder paths, MAC and IP addresses, hardware serial numbers, UUIDs and machine ids, Wi-Fi network names and e-mail addresses. What it reads may be sent to the assistant's provider.";
/// What stays hidden when the setting is off.
const KEPT_TEXT: &str = "Passwords, tokens and keys that Hypsicare recognises are still hidden. Recognition goes by patterns, so an unusual one in log text can get through.";
/// What the setting does when it is on.
const HIDDEN_TEXT: &str = "Host names, user names, home folder paths, MAC and IP addresses, serial numbers, UUIDs, Wi-Fi names, e-mail addresses and recognised passwords, tokens and keys are replaced with placeholders such as <host-1>. This is best effort.";

/// How a grant's redaction is told in a list.
fn redaction_words(r: Redaction) -> &'static str {
    match r {
        Redaction::On => "identifying details hidden",
        Redaction::Off => "identifying details shown",
    }
}

/// The steps of the grant wizard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Step {
    #[default]
    Scope,
    Expiry,
    Redaction,
    Confirm,
}

impl Step {
    const ALL: [Step; 4] = [Step::Scope, Step::Expiry, Step::Redaction, Step::Confirm];

    fn title(self) -> &'static str {
        match self {
            Self::Scope => "1. Scope",
            Self::Expiry => "2. Expiry",
            Self::Redaction => "3. Redaction preview",
            Self::Confirm => "4. Confirm",
        }
    }
}

/// What the grant covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Kind {
    #[default]
    View,
    Session,
    All,
}

/// How long the grant lasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Expiry {
    Min15,
    #[default]
    Hour1,
    Hour24,
    UntilRevoked,
}

impl Expiry {
    const ALL: [Expiry; 4] = [Expiry::Min15, Expiry::Hour1, Expiry::Hour24, Expiry::UntilRevoked];

    fn label(self) -> &'static str {
        match self {
            Self::Min15 => "15 minutes",
            Self::Hour1 => "1 hour",
            Self::Hour24 => "24 hours",
            Self::UntilRevoked => "Until I revoke it",
        }
    }

    /// The end time for a grant made at `now_ms`; `None` = until revoked.
    fn ends_at(self, now_ms: i64) -> Option<i64> {
        let mins = match self {
            Self::Min15 => 15,
            Self::Hour1 => 60,
            Self::Hour24 => 24 * 60,
            Self::UntilRevoked => return None,
        };
        Some(now_ms + mins * 60_000)
    }
}

/// The connection help tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Tab {
    #[default]
    Desktop,
    Code,
    Remote,
    ChatGpt,
}

impl Tab {
    const ALL: [Tab; 4] = [Tab::Desktop, Tab::Code, Tab::Remote, Tab::ChatGpt];

    fn label(self) -> &'static str {
        match self {
            Self::Desktop => "Claude Desktop",
            Self::Code => "Claude Code",
            Self::Remote => "Remote (HTTP)",
            Self::ChatGpt => "ChatGPT",
        }
    }
}

#[derive(Debug, Default)]
struct Wizard {
    open: bool,
    step: Step,
    kind: Kind,
    session: Option<SessionId>,
    expiry: Expiry,
    label: String,
    /// The redaction setting: off for every new grant.
    hide: bool,
}

impl Wizard {
    fn redaction(&self) -> Redaction {
        if self.hide { Redaction::On } else { Redaction::Off }
    }
}

/// The result of a background change, shown as a line and a toast.
#[derive(Debug, Clone, PartialEq)]
struct Notice {
    ok: bool,
    text: String,
}

/// A grant waiting for the confirmation dialog.
#[derive(Debug, Clone)]
struct Pending {
    scope: Scope,
    label: String,
    expires_ms: Option<i64>,
    redaction: Redaction,
}

/// The AI access view.
pub struct AiAccessView {
    refresh_every: Duration,
    data: Option<Arc<dyn ShareData>>,
    files: Option<Arc<dyn AccessFiles>>,
    sessions: Async<Vec<SessionSummary>>,
    snapshot: Async<Arc<Snapshot>>,
    refreshed_at: Option<Instant>,
    act: Async<Notice>,
    pending: Option<Pending>,
    wizard: Wizard,
    dry: Async<DryRun>,
    dry_scope: Option<Scope>,
    tab: Tab,
    outcome_filter: Option<Outcome>,
    text_filter: String,
    notice: Option<Notice>,
    /// Audit calls the narrow list shows.
    blocks_shown: usize,
}

impl Default for AiAccessView {
    fn default() -> Self {
        Self::with_refresh(REFRESH)
    }
}

impl AiAccessView {
    /// A view that reads the grants and the audit trail every `every` (tests use a short interval).
    #[must_use]
    pub fn with_refresh(every: Duration) -> Self {
        Self {
            refresh_every: every,
            data: None,
            files: None,
            sessions: Async::default(),
            snapshot: Async::default(),
            refreshed_at: None,
            act: Async::default(),
            pending: None,
            wizard: Wizard::default(),
            dry: Async::default(),
            dry_scope: None,
            tab: Tab::default(),
            outcome_filter: None,
            text_filter: String::new(),
            notice: None,
            blocks_shown: BLOCKS_STEP,
        }
    }

    fn init(&mut self, ctx: &ViewCtx<'_>) {
        if self.data.is_none() {
            self.data = Some(provider(ctx.state, ctx.now_ms()));
        }
        if self.files.is_none() {
            let files: Arc<dyn AccessFiles> = if ctx.state.synthetic {
                let session = super::timeline::demo::World::new(ctx.now_ms()).defs()[0].id.clone();
                Arc::new(DemoAccess::new(ctx.now_ms(), session))
            } else {
                Arc::new(FileAccess::new(ctx.state.paths.clone()))
            };
            self.files = Some(files);
        }
    }

    fn reload_sessions(&mut self, ctx: &mut ViewCtx<'_>) {
        if let Some(data) = self.data.clone() {
            self.sessions.start(&ctx.services.jobs, "ai-access-sessions", move |cancel| data.sessions(cancel));
        }
    }

    fn reload_snapshot(&mut self, ctx: &mut ViewCtx<'_>) {
        if let Some(files) = self.files.clone() {
            let now = ctx.now_ms();
            self.snapshot.start(&ctx.services.jobs, "ai-access-snapshot", move |_| Ok(Arc::new(files.snapshot(now))));
            self.refreshed_at = Some(Instant::now());
        }
    }

    /// Collects finished jobs and starts the periodic refresh.
    fn poll(&mut self, ui: &Ui, ctx: &mut ViewCtx<'_>) {
        self.sessions.poll();
        self.snapshot.poll();
        self.dry.poll();
        if self.act.poll() {
            if let Some(n) = self.act.take_value() {
                if n.ok {
                    ctx.toast_ok(&n.text);
                    self.notice = None;
                } else {
                    ctx.toast_error(&n.text);
                    self.notice = Some(n);
                }
            } else if let Some(e) = self.act.error() {
                let text = format!(
                    "The change failed: {}",
                    if e.detail.is_empty() { "unknown error" } else { e.detail.as_str() }
                );
                ctx.toast_error(&text);
                self.notice = Some(Notice { ok: false, text });
            }
            self.reload_snapshot(ctx);
        }
        let due = self.refreshed_at.is_none_or(|t| t.elapsed() >= self.refresh_every);
        if due && !self.snapshot.is_loading() {
            self.reload_snapshot(ctx);
        }
        ui.ctx().request_repaint_after(self.refresh_every);
        if let Some(answer) = ctx.confirmed(CONFIRM_ID) {
            let pending = self.pending.take();
            if answer && let Some(p) = pending {
                self.create_grant(ctx, p);
            }
        }
    }

    fn create_grant(&mut self, ctx: &mut ViewCtx<'_>, p: Pending) {
        let Some(files) = self.files.clone() else { return };
        let now = ctx.now_ms();
        let described = format!("{}, {}", scope_sentence(&p.scope), redaction_words(p.redaction));
        self.act.start(&ctx.services.jobs, "ai-access-create", move |_| {
            Ok(match files.create(p.scope, &p.label, now, p.expires_ms, p.redaction) {
                Ok(g) => Notice {
                    ok: true,
                    text: format!(
                        "Sharing started: {described}, {}.",
                        g.expires_ms.map_or("until you revoke it".to_string(), |e| format!(
                            "until {} UTC",
                            format_utc_datetime(e)
                        ))
                    ),
                },
                Err(e) => Notice {
                    ok: false,
                    text: format!("Nothing was shared: the sharing file could not be written ({e})"),
                },
            })
        });
        self.wizard = Wizard::default();
        self.dry_scope = None;
    }

    /// Revokes the grant `id`, which the messages call `name` (its note, else what it covers).
    fn revoke(&mut self, ctx: &mut ViewCtx<'_>, id: String, name: String) {
        let Some(files) = self.files.clone() else { return };
        self.act.start(&ctx.services.jobs, "ai-access-revoke", move |_| {
            Ok(match files.revoke(&id) {
                Ok(true) => Notice { ok: true, text: format!("Revoked \"{name}\": AI clients can no longer read it.") },
                Ok(false) => Notice { ok: true, text: format!("\"{name}\" was already revoked.") },
                Err(e) => Notice { ok: false, text: format!("Could not revoke \"{name}\": {e}") },
            })
        });
    }

    fn revoke_all(&mut self, ctx: &mut ViewCtx<'_>) {
        let Some(files) = self.files.clone() else { return };
        let now = ctx.now_ms();
        self.act.start(&ctx.services.jobs, "ai-access-revoke-all", move |_| {
            Ok(match files.revoke_all(now) {
                Ok(n) => Notice {
                    ok: true,
                    text: format!("Revoked {}: sharing is off.", plural(n as u64, "grant", "grants")),
                },
                Err(e) => Notice { ok: false, text: format!("Could not revoke everything: {e}") },
            })
        });
    }

    fn prune(&mut self, ctx: &mut ViewCtx<'_>) {
        let Some(files) = self.files.clone() else { return };
        let now = ctx.now_ms();
        self.act.start(&ctx.services.jobs, "ai-access-prune", move |_| {
            Ok(match files.prune(now) {
                Ok(n) => Notice {
                    ok: true,
                    text: format!("Removed {} from the list.", plural(n as u64, "past grant", "past grants")),
                },
                Err(e) => Notice { ok: false, text: format!("Could not clean up: {e}") },
            })
        });
    }

    /// The scope the wizard would grant, or why it cannot be built.
    fn resolve(&self, collected: &Collected) -> Result<(Scope, Option<Basis>), String> {
        match self.wizard.kind {
            Kind::All => Ok((Scope::All, None)),
            Kind::View | Kind::Session => {
                let Some(list) = self.sessions.value() else {
                    return Err(match self.sessions.error() {
                        Some(e) => format!("The recordings could not be listed: {}", detail(e)),
                        None => "Reading the recordings\u{2026}".to_string(),
                    });
                };
                let Some((id, basis)) = collected.pick_session(list, self.wizard.session.as_ref()) else {
                    return Err("There is no recording yet, so there is nothing to share.".to_string());
                };
                if self.wizard.kind == Kind::Session {
                    return Ok((Scope::Session { id }, Some(basis)));
                }
                let span = list.iter().find(|s| s.id == id).and_then(|s| s.span);
                collected
                    .view(&id, span)
                    .map(|s| (s, Some(basis)))
                    .ok_or_else(|| "The recording is empty, so there is no view to share.".to_string())
            }
        }
    }

    fn status_card(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, snap: Option<&Snapshot>) {
        let t = ctx.tokens();
        let mut revoke: Option<(String, String)> = None;
        let mut revoke_all = false;
        card(ui, &t, |ui| {
            let compact = WidthClass::of_ui(ui).is_compact();
            let big = |text: String, color: egui::Color32| {
                let text = RichText::new(text).color(color);
                if compact { text.text_style(theme::section_style()) } else { text.heading() }
            };
            let Some(snap) = snap else {
                crate::widgets::loading(ui, "Reading the sharing state\u{2026}");
                return;
            };
            if let Err(e) = &snap.grants {
                ui.label(big("Sharing is OFF".to_string(), t.crit));
                ui.label(
                    RichText::new(format!(
                        "The sharing file cannot be trusted, so nothing is shared: {}",
                        sanitize_inline(e, 200)
                    ))
                    .color(t.warn),
                );
                return;
            }
            let active = snap.active();
            match active.as_slice() {
                [] => {
                    ui.label(big("Sharing is OFF".to_string(), t.ok));
                    ui.label("No AI client can read anything. Hypsicare listens on no network port.");
                }
                [g] => {
                    let until = until_short(g, ctx.now_ms());
                    let (covers, style) =
                        (grant_short(g), if compact { theme::section_style() } else { egui::TextStyle::Heading });
                    let mut headline = format!("Sharing: {covers} {until}");
                    // where one line is too short, it breaks before "until" and never inside the date
                    if crate::widgets::text_width(ui, &headline, &style) > ui.available_width() {
                        headline = format!("Sharing: {covers}\n{until}");
                    }
                    ui.label(big(headline, t.warn));
                    let note = sanitize_inline(&g.label, 80);
                    let end = g.expires_ms.map(|e| format!("ends {} UTC", format_utc_datetime(e)));
                    let more = [
                        Some(note).filter(|n| !n.is_empty()),
                        Some(scope_sentence(&g.scope)),
                        end,
                        Some(redaction_words(g.redaction).to_string()),
                    ];
                    dim(ui, &t, more.into_iter().flatten().collect::<Vec<_>>().join(" \u{b7} "));
                    if ui.button("Revoke").on_hover_text("Stops this sharing at once").clicked() {
                        revoke = Some((g.id.clone(), grant_name(g)));
                    }
                }
                many => {
                    ui.label(big(format!("Sharing: {} grants active", many.len()), t.warn));
                    dim(
                        ui,
                        &t,
                        format!("For all of them: {}.", redaction_words(combined_redaction(many.iter().copied()))),
                    );
                    if ui.button("Revoke all").on_hover_text("Stops all sharing at once").clicked() {
                        revoke_all = true;
                    }
                }
            }
            if let Ok(f) = &snap.grants
                && !f.rejected.is_empty()
            {
                dim(
                    ui,
                    &t,
                    format!(
                        "Ignored {} in the sharing file that could not be read (written by another version?).",
                        plural(f.rejected.len() as u64, "grant", "grants")
                    ),
                );
            }
            if let Some(n) = &self.notice {
                ui.label(RichText::new(sanitize_inline(&n.text, 300)).color(if n.ok { t.text_dim } else { t.crit }));
            }
        });
        if let Some((id, name)) = revoke {
            self.revoke(ctx, id, name);
        }
        if revoke_all {
            self.revoke_all(ctx);
        }
    }

    fn never_card(ui: &mut Ui, t: &Tokens) {
        card(ui, t, |ui| {
            section_heading(ui, "What an AI assistant can never do");
            for line in [
                "Run commands on this computer",
                "Read arbitrary files: only the recorded data you share here",
                "Control services or change any setting",
                "Start tests or put any load on the machine",
            ] {
                ui.add(egui::Label::new(format!("\u{2022} {line}")).wrap());
            }
            dim(
                ui,
                t,
                "It reads through read-only tools. Recognised passwords, tokens and keys are replaced. Host names, user names, addresses, serial numbers and other identifying details are shown as recorded unless you choose to hide them. Every call is logged below.",
            );
        });
    }

    fn wizard_card(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, collected: &Collected) {
        let t = ctx.tokens();
        card(ui, &t, |ui| {
            section_heading(ui, "Share with an AI assistant");
            if !self.wizard.open {
                dim(
                    ui,
                    &t,
                    "Choose what to share, for how long, and whether identifying details are hidden, before anything is allowed.",
                );
                if primary_button(ui, &t, "Start sharing\u{2026}").clicked() {
                    self.open_wizard(ctx);
                }
                return;
            }
            ui.horizontal_wrapped(|ui| {
                for s in Step::ALL {
                    let current = s == self.wizard.step;
                    let text = RichText::new(s.title()).color(if current { t.accent } else { t.text_faint });
                    ui.label(if current { text.strong().underline() } else { text });
                    if s != Step::Confirm {
                        ui.label(RichText::new(">").color(t.text_faint));
                    }
                }
            });
            ui.separator();
            match self.wizard.step {
                Step::Scope => self.step_scope(ui, ctx, &t, collected),
                Step::Expiry => self.step_expiry(ui, ctx, &t),
                Step::Redaction => self.step_redaction(ui, ctx, &t, collected),
                Step::Confirm => self.step_confirm(ui, ctx, &t, collected),
            }
        });
    }

    fn open_wizard(&mut self, ctx: &mut ViewCtx<'_>) {
        self.wizard = Wizard { open: true, ..Wizard::default() };
        self.dry_scope = None;
        self.reload_sessions(ctx);
    }

    fn nav_buttons(&mut self, ui: &mut Ui, t: &Tokens, can_next: bool, next_label: &str) {
        ui.add_space(theme::SPACE);
        ui.horizontal_wrapped(|ui| {
            if self.wizard.step != Step::Scope && ui.button("Back").clicked() {
                self.wizard.step = Step::ALL[Step::ALL.iter().position(|s| *s == self.wizard.step).unwrap_or(1) - 1];
            }
            if !next_label.is_empty() && primary_button_enabled(ui, t, can_next, next_label).clicked() {
                let i = Step::ALL.iter().position(|s| *s == self.wizard.step).unwrap_or(0);
                self.wizard.step = Step::ALL[(i + 1).min(3)];
            }
            if ui.button("Cancel").clicked() {
                self.wizard = Wizard::default();
                self.dry.cancel();
                self.dry_scope = None;
            }
        });
    }

    fn step_scope(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens, collected: &Collected) {
        ui.radio_value(&mut self.wizard.kind, Kind::View, "The current view");
        let resolved = self.resolve(collected);
        if self.wizard.kind == Kind::View {
            ui.indent("scope-view", |ui| match &resolved {
                Ok((Scope::CurrentView(v), basis)) => {
                    self.session_combo(ui, collected);
                    for l in collected.lines(Some(&v.session), false) {
                        ui.label(l);
                    }
                    if *basis == Some(Basis::Newest) {
                        dim(ui, t, "Nothing was open, so the newest recording is used.");
                    }
                    if !collected.events.is_empty() {
                        dim(
                            ui,
                            t,
                            "A grant covers a view (session, range, filter, metrics). It cannot name single events, so the whole range and filter is shared.",
                        );
                    }
                }
                Ok(_) => {}
                Err(why) => {
                    ui.label(RichText::new(why).color(t.warn));
                    self.session_combo(ui, collected);
                }
            });
        }
        if self.sessions.error().is_some() && !self.sessions.is_loading() && ui.button("Try again").clicked() {
            self.reload_sessions(ctx);
        }
        ui.radio_value(&mut self.wizard.kind, Kind::Session, "One whole session");
        if self.wizard.kind == Kind::Session {
            ui.indent("scope-session", |ui| self.session_combo(ui, collected));
        }
        ui.radio_value(&mut self.wizard.kind, Kind::All, "Everything retained");
        if self.wizard.kind == Kind::All {
            ui.indent("scope-all", |ui| {
                ui.label(
                    RichText::new("Every stored recording, including ones recorded later, until this grant ends.")
                        .color(t.warn),
                );
            });
        }
        let resolved = self.resolve(collected);
        self.nav_buttons(ui, t, resolved.is_ok(), "Next: expiry");
    }

    fn session_combo(&mut self, ui: &mut Ui, collected: &Collected) {
        let Some(list) = self.sessions.value() else { return };
        let current = collected.pick_session(list, self.wizard.session.as_ref()).map(|(id, _)| id);
        let text = current
            .as_ref()
            .and_then(|id| list.iter().find(|s| &s.id == id))
            .map_or_else(|| "no recording".to_string(), session_label);
        ui.horizontal_wrapped(|ui| {
            ui.label("Recording");
            let r = egui::ComboBox::from_id_salt("ai-recording")
                .width(ui.available_width().min(360.0))
                .wrap_mode(egui::TextWrapMode::Truncate)
                .selected_text(text)
                .show_ui(ui, |ui| {
                    for s in list {
                        let sel = current.as_ref() == Some(&s.id);
                        if crate::widgets::selectable_label(ui, sel, session_label(s)).clicked() {
                            self.wizard.session = Some(s.id.clone());
                        }
                    }
                });
            r.response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, true, "Recording"));
        });
    }

    fn step_expiry(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens) {
        for e in Expiry::ALL {
            ui.radio_value(&mut self.wizard.expiry, e, e.label());
        }
        match self.wizard.expiry.ends_at(ctx.now_ms()) {
            Some(end) => {
                dim(ui, t, format!("Ends {} UTC. After that no AI client can read anything.", format_utc_datetime(end)))
            }
            None => {
                ui.label(RichText::new("It stays active until you revoke it here.").color(t.warn));
            }
        }
        ui.horizontal_wrapped(|ui| {
            let l = ui.label("Note (optional)");
            let width = ui.available_width().min(280.0);
            ui.add(egui::TextEdit::singleline(&mut self.wizard.label).desired_width(width).char_limit(120))
                .labelled_by(l.id);
        });
        self.nav_buttons(ui, t, true, "Next: redaction preview");
    }

    fn step_redaction(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens, collected: &Collected) {
        let scope = self.resolve(collected).map(|(s, _)| s);
        let mut can_next = false;
        ui.checkbox(&mut self.wizard.hide, HIDE_LABEL);
        if self.wizard.hide {
            ui.add(egui::Label::new(HIDDEN_TEXT).wrap());
        } else {
            ui.add(egui::Label::new(RichText::new(SHOWN_TEXT).color(t.warn)).wrap());
            ui.add(egui::Label::new(KEPT_TEXT).wrap());
            self.older_grants_warning(ui, ctx, t);
        }
        ui.add_space(theme::SPACE);
        match scope {
            Err(why) => {
                ui.label(RichText::new(why).color(t.warn));
            }
            Ok(scope) => {
                if self.dry_scope.as_ref() != Some(&scope)
                    && let Some(data) = self.data.clone()
                {
                    let s = scope.clone();
                    self.dry
                        .start(&ctx.services.slow_jobs, "ai-access-dry-run", move |cancel| data.dry_run(&s, cancel));
                    self.dry_scope = Some(scope);
                }
                can_next = self.redaction_result(ui, t);
            }
        }
        self.nav_buttons(ui, t, can_next, "Next: confirm");
    }

    /// A new grant without redaction changes nothing while another active grant asks for it.
    fn older_grants_warning(&self, ui: &mut Ui, ctx: &ViewCtx<'_>, t: &Tokens) {
        let now = ctx.now_ms();
        let Some(Ok(file)) = self.snapshot.value().map(|s| &s.grants) else { return };
        let n = file.active(now).iter().filter(|g| g.redaction == Redaction::On).count();
        if n > 0 {
            let text = format!(
                "{} still {} identifying details. While any of them is active, AI clients get placeholders for everything, including what you share now. Revoke under Active grants to show values as recorded.",
                plural(n as u64, "active grant", "active grants"),
                if n == 1 { "hides" } else { "hide" }
            );
            ui.add(egui::Label::new(RichText::new(text).color(t.crit)).wrap());
        }
    }

    /// Draws the dry run; `true` when it is there to be read.
    fn redaction_result(&mut self, ui: &mut Ui, t: &Tokens) -> bool {
        if self.dry.is_loading() && self.dry.value().is_none() {
            ui.horizontal(|ui| {
                crate::widgets::spinner(ui);
                ui.label("Running the redaction on a sample of the shared data\u{2026}");
            });
            return false;
        }
        if let Some(e) = self.dry.error() {
            ui.label(
                RichText::new(format!("The dry run failed, so nothing can be shown or shared: {}", detail(e)))
                    .color(t.crit),
            );
            if ui.button("Try again").clicked() {
                // no scope tried yet: the next frame runs the dry run again
                self.dry_scope = None;
            }
            return false;
        }
        let Some(d) = self.dry.value() else { return false };
        let c = &d.preview.counts;
        ui.label(format!(
            "Dry run over the shared scope (at most {} events per session): {}, {}, {}, {}.",
            d.event_cap,
            plural(c.sessions, "session", "sessions"),
            plural(c.events, "event", "events"),
            plural(c.metric_series, "metric series", "metric series"),
            plural(c.tests, "test", "tests")
        ));
        let rows = redaction_rows(&d.preview);
        let hide = self.wizard.hide;
        if rows.is_empty() {
            ui.label(
                RichText::new(
                    "No identifiers were found in the sample. Other data in the shared scope can still hold some.",
                )
                .color(t.text_dim),
            );
        } else {
            let heading = if hide {
                "Replaced before an AI client sees the text"
            } else {
                "Found in the sample. An AI client sees these as recorded, except secrets."
            };
            ui.add(egui::Label::new(RichText::new(heading).strong()).wrap());
            egui::Grid::new("ai-redaction-counts").num_columns(3).spacing([14.0, 3.0]).show(ui, |ui| {
                ui.label(RichText::new("Category").color(t.text_faint));
                ui.label(RichText::new("Replacements").color(t.text_faint));
                ui.label(RichText::new("Distinct values").color(t.text_faint));
                ui.end_row();
                for (label, occurrences, unique) in rows {
                    ui.label(label);
                    ui.label(occurrences.to_string());
                    ui.label(unique.to_string());
                    ui.end_row();
                }
            });
        }
        if hide && !d.samples.is_empty() {
            ui.add_space(theme::SPACE);
            ui.label(RichText::new("Examples (recorded text, then what the AI client gets)").strong());
            for s in &d.samples {
                ui.label(
                    RichText::new(format!("before  {}", sanitize_inline(&s.before, 200))).monospace().color(t.text_dim),
                );
                ui.label(RichText::new(format!("after   {}", sanitize_inline(&s.after, 200))).monospace().color(t.ok));
                ui.add_space(2.0);
            }
        }
        if hide && d.gap.policy_differs {
            ui.add_space(theme::SPACE);
            ui.add(egui::Label::new(RichText::new(crate::privacy::MCP_LIMITATION).color(t.warn)).wrap());
            if d.gap.names_left_in_text.is_empty() {
                ui.label(
                    RichText::new("None of the names you added was found in the lines that were checked, but they are not removed from other text.")
                        .color(t.text_dim),
                );
            } else {
                let list = d
                    .gap
                    .names_left_in_text
                    .iter()
                    .map(|(n, c)| format!("{} ({})", sanitize_inline(n, 40), plural(*c, "line", "lines")))
                    .collect::<Vec<_>>()
                    .join(", ");
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("These names you added would stay visible to an AI client: {list}."))
                            .color(t.crit),
                    )
                    .wrap(),
                );
            }
        }
        for w in &d.preview.warnings {
            ui.label(RichText::new(sanitize_inline(w, 300)).color(t.warn));
        }
        if hide {
            dim(ui, t, format!("{} recent events were checked for the examples.", d.scanned));
        }
        true
    }

    fn step_confirm(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens, collected: &Collected) {
        let Ok((scope, _)) = self.resolve(collected) else {
            ui.label(RichText::new("The scope changed; go back and choose it again.").color(t.warn));
            self.nav_buttons(ui, t, false, "");
            return;
        };
        let expires = self.wizard.expiry.ends_at(ctx.now_ms());
        let until =
            expires.map_or("until you revoke it".to_string(), |e| format!("until {} UTC", format_utc_datetime(e)));
        ui.label(RichText::new(format!("Allow AI clients to read {}, {until}.", scope_sentence(&scope))).strong());
        let redaction = self.wizard.redaction();
        let details = match redaction {
            Redaction::On => "Identifying details are replaced by placeholders.",
            Redaction::Off => {
                "Identifying details are shown as recorded; recognised passwords, tokens and keys are still hidden."
            }
        };
        ui.add(egui::Label::new(details).wrap());
        if redaction == Redaction::Off {
            self.older_grants_warning(ui, ctx, t);
        }
        ui.label("You can revoke at any time; revoking takes effect on the next call.");
        ui.add_space(theme::SPACE);
        ui.horizontal_wrapped(|ui| {
            if ui.button("Back").clicked() {
                self.wizard.step = Step::Redaction;
            }
            if crate::widgets::primary_button(ui, t, "Share").clicked() {
                self.pending = Some(Pending {
                    scope: scope.clone(),
                    label: self.wizard.label.clone(),
                    expires_ms: expires,
                    redaction,
                });
                ctx.confirm(ConfirmRequest {
                    id: CONFIRM_ID.to_string(),
                    title: "Share with AI clients?".to_string(),
                    summary: format!(
                        "AI clients that connect to hypsicare-mcp will be able to read {}, {until}. {details} You can revoke it here at any time.",
                        scope_sentence(&scope)
                    ),
                    command: None,
                    password: PasswordPrompt::None,
                    confirm_label: "Allow sharing".to_string(),
                    destructive: false,
                });
            }
            if ui.button("Cancel").clicked() {
                self.wizard = Wizard::default();
            }
        });
    }

    fn grants_card(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, snap: Option<&Snapshot>) {
        let t = ctx.tokens();
        let Some(snap) = snap else { return };
        let active = snap.active();
        let past = snap.past();
        let mut revoke: Option<(String, String)> = None;
        let mut revoke_all = false;
        let mut prune = false;
        card(ui, &t, |ui| {
            // not in a row with the button: a wrapping row is as tall as a button and would set the heading low
            section_heading(ui, "Active grants");
            if active.is_empty() {
                dim(ui, &t, "None. Nothing is shared.");
            }
            for g in &active {
                ui.horizontal_wrapped(|ui| {
                    chip(ui, "active", t.warn, false);
                    ui.label(RichText::new(grant_title(g)).strong());
                    ui.label(RichText::new(until_text(g)).color(t.text_dim));
                    let r = ui.button("Revoke");
                    r.widget_info(|| {
                        egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Revoke grant {}", g.id))
                    });
                    if r.on_hover_text(format!("Revoke {}", g.id)).clicked() {
                        revoke = Some((g.id.clone(), grant_name(g)));
                    }
                });
                let covers = format!("{} \u{b7} {}", scope_sentence(&g.scope), redaction_words(g.redaction));
                ui.label(RichText::new(covers).size(theme::SIZE_CAPTION).color(t.text_dim))
                    .on_hover_text(format!("Grant {}", g.id));
            }
            if active.len() > 1 {
                let r = ui.button("Revoke all");
                r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Revoke all active grants"));
                if r.clicked() {
                    revoke_all = true;
                }
            }
            if !past.is_empty() {
                ui.add_space(theme::SPACE);
                egui::CollapsingHeader::new(format!("Past grants ({})", past.len())).show(ui, |ui| {
                    for g in &past {
                        let why = if g.revoked { "revoked" } else { "expired" };
                        let line = format!("{} \u{b7} {why} \u{b7} {}", grant_title(g), scope_sentence(&g.scope));
                        ui.label(RichText::new(line).size(theme::SIZE_CAPTION).color(t.text_dim))
                            .on_hover_text(format!("Grant {}", g.id));
                    }
                    if ui.button("Clear past grants").clicked() {
                        prune = true;
                    }
                });
            }
        });
        if let Some((id, name)) = revoke {
            self.revoke(ctx, id, name);
        }
        if revoke_all {
            self.revoke_all(ctx);
        }
        if prune {
            self.prune(ctx);
        }
    }

    fn help_card(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, snap: Option<&Snapshot>) {
        let t = ctx.tokens();
        let Some(snap) = snap else { return };
        card(ui, &t, |ui| {
            section_heading(ui, "Connect an assistant");
            ui.horizontal_wrapped(|ui| {
                for tab in Tab::ALL {
                    crate::widgets::selectable_value(ui, &mut self.tab, tab, tab.label());
                }
            });
            ui.separator();
            if !snap.binary.found {
                ui.label(
                    RichText::new(
                        "hypsicare-mcp was not found next to Hypsicare or in PATH. Install it, then replace the program name below with its full path.",
                    )
                    .color(t.warn),
                );
            }
            let exe = &snap.binary.path;
            let home = snap.home.as_deref();
            match self.tab {
                Tab::Desktop => {
                    ui.label("Claude Desktop starts the local bridge itself. Add this to its configuration file (Settings, Developer, Edit config):");
                    config_block_text(
                        ui,
                        ctx,
                        &printed(hypsicare_mcp::cli::print_config(
                            "claude-desktop",
                            exe,
                            hypsicare_mcp::http::DEFAULT_PORT,
                            home,
                        )),
                    );
                    dim(
                        ui,
                        &t,
                        "The bridge reads only what is shared here, when a call arrives. Without a grant every tool answers that sharing is off.",
                    );
                }
                Tab::Code => {
                    ui.label("Claude Code adds the bridge with one command:");
                    config_block_text(
                        ui,
                        ctx,
                        &printed(hypsicare_mcp::cli::print_config(
                            "claude-code",
                            exe,
                            hypsicare_mcp::http::DEFAULT_PORT,
                            home,
                        )),
                    );
                }
                Tab::Remote => self.remote_help(ui, ctx, &t, snap),
                Tab::ChatGpt => {
                    ui.label("ChatGPT can only use a remote MCP server, and Hypsicare has no public address. If you want it anyway:");
                    for l in [
                        "1. Start the local HTTP server (see the Remote tab). It listens on 127.0.0.1 only.",
                        "2. Expose that port through a tunnel you run and trust (for example a TLS tunnel or reverse proxy); Hypsicare provides none.",
                        "3. Add a custom connector in ChatGPT with the tunnel's address plus /mcp, and the token as a Bearer header.",
                    ] {
                        ui.label(l);
                    }
                    ui.label(RichText::new("Anyone who has the tunnel address and the token can read what you shared, and the tunnel provider carries the traffic, with whatever your grant shows. Share the shortest scope and expiry that works, and revoke when done.").color(t.warn));
                }
            }
        });
    }

    fn remote_help(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens, snap: &Snapshot) {
        let exe = shell_word(&snap.binary.path);
        ui.label(RichText::new("There is no public listener, and none by default.").strong());
        ui.label("Remote clients need the HTTP server, which only runs while you start it yourself in a terminal. It binds 127.0.0.1 and every request needs a bearer token. This window never starts it.");
        ui.add_space(theme::SPACE);
        match &snap.token {
            TokenState::Issued => {
                ui.label("A token has been issued. Only its hash is stored, so it cannot be shown again: rotate it to get a new one.");
            }
            TokenState::NotIssued => {
                ui.label("No token has been issued yet: the server refuses to start without one.");
            }
            TokenState::Unreadable(e) => {
                ui.label(
                    RichText::new(format!("The token file cannot be used: {}", sanitize_inline(e, 200))).color(t.warn),
                );
            }
        }
        let first = matches!(snap.token, TokenState::NotIssued);
        let token_cmd = if first { format!("{exe} token show") } else { format!("{exe} token rotate") };
        ui.label(if first {
            "Create the token (printed once, keep it):"
        } else {
            "Replace the token (the old one stops working at once):"
        });
        config_block_text(ui, ctx, &token_cmd);
        ui.label("Start the server on 127.0.0.1 (stop it with Ctrl+C):");
        config_block_text(ui, ctx, &format!("{exe} serve-http --port {}", hypsicare_mcp::http::DEFAULT_PORT));
        ui.label("Client configuration (the token goes in the environment variable, never in the file):");
        config_block_text(
            ui,
            ctx,
            &printed(hypsicare_mcp::cli::print_config(
                "generic-http",
                &snap.binary.path,
                hypsicare_mcp::http::DEFAULT_PORT,
                snap.home.as_deref(),
            )),
        );
    }

    fn audit_card(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, snap: Option<&Snapshot>) {
        let t = ctx.tokens();
        let Some(snap) = snap else { return };
        card(ui, &t, |ui| {
            section_heading(ui, "Audit trail");
            dim(
                ui,
                &t,
                format!(
                    "Every call an AI client made, newest first. Refreshes every {} s. Argument values and returned data are never logged.",
                    self.refresh_every.as_secs().max(1)
                ),
            );
            ui.horizontal_wrapped(|ui| {
                let current = outcome_label(self.outcome_filter);
                labelled_combo(ui, "Show", 160.0, current.to_string(), |ui| {
                    for o in [
                        None,
                        Some(Outcome::Ok),
                        Some(Outcome::Refused),
                        Some(Outcome::Error),
                        Some(Outcome::Cancelled),
                    ] {
                        if crate::widgets::selectable_value(ui, &mut self.outcome_filter, o, outcome_label(o)).changed()
                        {
                            self.blocks_shown = BLOCKS_STEP;
                        }
                    }
                });
                let width = ui.available_width().min(180.0);
                let field = ui.add(
                    egui::TextEdit::singleline(&mut self.text_filter).hint_text("client or tool").desired_width(width),
                );
                field
                    .widget_info(|| egui::WidgetInfo::labeled(egui::Role::TextInput, true, "Filter by client or tool"));
                if ctx.state.focus_search {
                    field.request_focus();
                }
            });
            let needle = self.text_filter.trim().to_lowercase();
            let labels: Vec<(&str, &str)> = match &snap.grants {
                Ok(f) => f.grants.iter().map(|g| (g.id.as_str(), g.label.as_str())).collect(),
                Err(_) => Vec::new(),
            };
            let rows: Vec<&AuditEntry> = snap
                .audit
                .iter()
                .filter(|e| self.outcome_filter.is_none_or(|o| e.outcome == o))
                .filter(|e| {
                    needle.is_empty()
                        || e.tool.to_lowercase().contains(&needle)
                        || e.client_name.as_deref().is_some_and(|c| c.to_lowercase().contains(&needle))
                })
                .take(AUDIT_SHOWN)
                .collect();
            if snap.audit.is_empty() {
                ui.label("No AI client has made a call yet.");
                return;
            }
            if rows.is_empty() {
                ui.label("No call matches this filter.");
                return;
            }
            let width = ui.available_width();
            let narrow = width < AUDIT_TABLE_FROM;
            // the narrow list is part of the page, so it shows a page's worth at a time; the table scrolls itself
            let shown = if narrow { rows.len().min(self.blocks_shown) } else { rows.len() };
            dim(ui, &t, format!("{shown} of {} calls shown", snap.audit.len()));
            if narrow {
                audit_blocks(ui, &t, &rows[..shown], &labels);
                if shown < rows.len() && ui.button("Show more").clicked() {
                    self.blocks_shown += BLOCKS_STEP;
                }
            } else {
                let with_grant = width >= AUDIT_GRANT_FROM;
                audit_table(ui, &t, &rows, &labels, with_grant);
                if !with_grant {
                    dim(ui, &t, "Hidden at this width: Grant. Point at an outcome to see it.");
                }
            }
        });
    }
}

/// The audit trail as a table, one call per row.
fn audit_table(ui: &mut Ui, t: &Tokens, rows: &[&AuditEntry], labels: &[(&str, &str)], with_grant: bool) {
    let cell = |ui: &mut Ui, text: String| {
        ui.add(egui::Label::new(text).truncate());
    };
    let titles: &[&str] = if with_grant {
        &["Time (UTC)", "Client", "Tool", "Grant", "Rows", "Outcome"]
    } else {
        &["Time (UTC)", "Client", "Tool", "Rows", "Outcome"]
    };
    ui.scope(|ui| {
        ui.style_mut().interaction.selectable_labels = false;
        let mut table = TableBuilder::new(ui)
            .id_salt(("ai-audit-table", with_grant))
            .striped(true)
            .max_scroll_height(260.0)
            .auto_shrink([false, true])
            .column(Column::exact(150.0))
            .column(Column::exact(140.0))
            .column(Column::exact(160.0));
        if with_grant {
            table = table.column(Column::exact(170.0));
        }
        table
            .column(Column::exact(44.0))
            .column(Column::remainder().clip(true))
            .header(22.0, |mut h| {
                for title in titles {
                    h.col(|ui| {
                        let text = RichText::new(*title).color(t.text_faint).size(theme::SIZE_CAPTION);
                        if *title == "Rows" {
                            // over its numbers
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| ui.label(text));
                        } else {
                            ui.label(text);
                        }
                    });
                }
            })
            .body(|body| {
                body.rows(20.0, rows.len(), |mut row| {
                    let e = rows[row.index()];
                    row.col(|ui| cell(ui, format_utc_datetime(e.time_ms)));
                    row.col(|ui| cell(ui, client_text(e)));
                    row.col(|ui| cell(ui, sanitize_inline(&e.tool, 40)));
                    if with_grant {
                        row.col(|ui| cell(ui, grant_column(e, labels)));
                    }
                    row.col(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                            ui.label(RichText::new(e.rows.to_string()).monospace());
                        });
                    });
                    row.col(|ui| {
                        let (text, color) = outcome_text(e, t);
                        let tip = format!("{text}\nGrant: {}", grant_column(e, labels));
                        ui.add(egui::Label::new(RichText::new(text).color(color)).truncate()).on_hover_text(tip);
                    });
                });
            });
    });
}

/// The audit trail for a narrow window: every value of a call, on a few wrapped lines.
fn audit_blocks(ui: &mut Ui, t: &Tokens, rows: &[&AuditEntry], labels: &[(&str, &str)]) {
    for (i, e) in rows.iter().enumerate() {
        if i > 0 {
            ui.separator();
        }
        ui.scope(|ui| {
            // the lines of one call stand closer than the calls
            ui.spacing_mut().item_spacing.y = 1.0;
            ui.spacing_mut().interact_size.y = 0.0;
            let (text, color) = outcome_text(e, t);
            ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
            ui.horizontal_wrapped(|ui| {
                ui.label(sanitize_inline(&e.tool, 40));
                ui.label(client_text(e));
            });
            dim(
                ui,
                t,
                format!(
                    "{} UTC \u{b7} {} \u{b7} grant {}",
                    format_utc_datetime(e.time_ms),
                    plural(e.rows, "row", "rows"),
                    grant_column(e, labels)
                ),
            );
        });
    }
}

/// A command or configuration in a selectable monospace block with a Copy button.
fn config_block_text(ui: &mut Ui, ctx: &mut ViewCtx<'_>, text: &str) {
    let t = ctx.tokens();
    egui::Frame::new()
        .fill(t.bg_window)
        .stroke(egui::Stroke::new(1.0, t.line))
        .corner_radius(egui::CornerRadius::same(4))
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(egui::Label::new(RichText::new(text).monospace()).wrap().selectable(true));
        });
    if ui.button("Copy").clicked() {
        ui.ctx().copy_text(text.to_string());
        ctx.toast_ok("Copied");
    }
    ui.add_space(theme::SPACE);
}

/// The text of a generated configuration, or the reason it could not be made.
fn printed(r: Result<String, hypsicare_mcp::cli::CliError>) -> String {
    r.unwrap_or_else(|e| format!("{e:?}"))
}

fn shell_word(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-=:@%+,".contains(&b)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn detail(m: &Missing) -> String {
    sanitize_inline(if m.detail.is_empty() { m.kind.label() } else { m.detail.as_str() }, 300)
}

/// What a grant covers, short enough for a headline.
fn grant_short(g: &Grant) -> &'static str {
    match &g.scope {
        Scope::All => "everything retained",
        Scope::Session { .. } => "one session",
        Scope::CurrentView(_) => "current view",
    }
}

/// What a message calls a grant: its note, else what it covers. The id is in the tooltips.
fn grant_name(g: &Grant) -> String {
    let label = sanitize_inline(&g.label, 60);
    if label.is_empty() { grant_short(g).to_string() } else { label }
}

fn until_text(g: &Grant) -> String {
    match g.expires_ms {
        Some(e) => format!("until {} UTC", format_utc_datetime(e)),
        None => "until revoked".to_string(),
    }
}

/// [`until_text`] for the headline: the time alone on the same day.
fn until_short(g: &Grant, now_ms: i64) -> String {
    let Some(e) = g.expires_ms else { return "until revoked".to_string() };
    let (end, today) = (format_utc_datetime(e), format_utc_datetime(now_ms));
    // "2026-12-25 21:25:00"
    let clock = end.get(11..16).unwrap_or(&end);
    if end.get(..10) == today.get(..10) {
        format!("until {clock} UTC")
    } else {
        format!("until {} {clock} UTC", end.get(..10).unwrap_or_default())
    }
}

fn grant_title(g: &Grant) -> String {
    let label = sanitize_inline(&g.label, 80);
    let covers = grant_short(g);
    if label.is_empty() { covers.to_string() } else { format!("{label} \u{b7} {covers}") }
}

fn client_text(e: &AuditEntry) -> String {
    match (&e.client_name, &e.client_version) {
        (Some(n), Some(v)) => sanitize_inline(&format!("{n} {v}"), 40),
        (Some(n), None) => sanitize_inline(n, 40),
        _ => "unknown client".to_string(),
    }
}

fn grant_column(e: &AuditEntry, labels: &[(&str, &str)]) -> String {
    if e.grants.is_empty() {
        return "\u{2014} (none)".to_string();
    }
    let names: Vec<String> = e
        .grants
        .iter()
        .map(|id| {
            let label = labels.iter().find(|(g, _)| g == id).map_or("", |(_, l)| *l);
            if label.is_empty() { sanitize_inline(id, 24) } else { sanitize_inline(label, 24) }
        })
        .collect();
    names.join(", ")
}

fn outcome_label(o: Option<Outcome>) -> &'static str {
    match o {
        None => "All outcomes",
        Some(Outcome::Ok) => "Returned data",
        Some(Outcome::Refused) => "Refused",
        Some(Outcome::Error) => "Errors",
        Some(Outcome::Cancelled) => "Cancelled",
    }
}

fn outcome_text(e: &AuditEntry, t: &Tokens) -> (String, egui::Color32) {
    let reason = e.reason.as_deref().map(|r| sanitize_inline(r, 80));
    match (e.outcome, reason) {
        (Outcome::Ok, _) => ("Returned data".to_string(), t.text),
        (Outcome::Refused, Some(r)) => (format!("Refused: {r}"), t.warn),
        (Outcome::Refused, None) => ("Refused".to_string(), t.warn),
        (Outcome::Error, Some(r)) => (format!("Error: {r}"), t.crit),
        (Outcome::Error, None) => ("Error".to_string(), t.crit),
        (Outcome::Cancelled, _) => ("Cancelled by the client".to_string(), t.text_dim),
    }
}

impl View for AiAccessView {
    fn id(&self) -> ViewId {
        ViewId::AiAccess
    }

    fn on_show(&mut self, ctx: &mut ViewCtx<'_>) {
        self.init(ctx);
        self.reload_sessions(ctx);
        self.reload_snapshot(ctx);
        // Arriving with something collected ("Share selection", "Share with AI"): start the wizard on it.
        if Collected::from_state(ctx.state).has_selection() {
            self.open_wizard(ctx);
        }
    }

    fn on_hide(&mut self, _ctx: &mut ViewCtx<'_>) {
        self.dry.cancel();
    }

    fn ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        self.init(ctx);
        self.poll(ui, ctx);
        let snap: Option<Arc<Snapshot>> = self.snapshot.value().cloned();
        let collected = Collected::from_state(ctx.state);
        let t = ctx.tokens();
        egui::ScrollArea::vertical().id_salt("ai-access-page").auto_shrink([false, false]).show(ui, |ui| {
            let wide = ui.available_width() >= TWO_COLUMNS_FROM;
            ui.set_max_width(ui.available_width().min(if wide { TWO_COLUMNS_MAX } else { PAGE_MAX }));
            ui.add_space(theme::SPACE);
            page_header(
                ui,
                &t,
                "AI access",
                "Let an AI assistant read your recordings, only what you choose and only for a while.",
                |_| {},
            );
            ui.add_space(theme::SPACE);
            if wide {
                ui.columns(2, |cols| {
                    // columns justify their text, which spreads the words of a wrapped line apart
                    let left = egui::Layout::top_down(egui::Align::Min);
                    cols[0].with_layout(left, |ui| {
                        self.status_card(ui, ctx, snap.as_deref());
                        ui.add_space(theme::SPACE);
                        self.wizard_card(ui, ctx, &collected);
                        ui.add_space(theme::SPACE);
                        self.grants_card(ui, ctx, snap.as_deref());
                    });
                    cols[1].with_layout(left, |ui| {
                        Self::never_card(ui, &t);
                        ui.add_space(theme::SPACE);
                        self.help_card(ui, ctx, snap.as_deref());
                    });
                });
            } else {
                if ui.available_width() >= SIDE_BY_SIDE_FROM {
                    crate::widgets::card_grid(ui, 2, 1.0, 2, |ui, i| {
                        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| match i {
                            0 => self.status_card(ui, ctx, snap.as_deref()),
                            _ => Self::never_card(ui, &t),
                        });
                    });
                } else {
                    self.status_card(ui, ctx, snap.as_deref());
                    ui.add_space(theme::SPACE);
                    Self::never_card(ui, &t);
                }
                ui.add_space(theme::SPACE);
                self.wizard_card(ui, ctx, &collected);
                ui.add_space(theme::SPACE);
                self.grants_card(ui, ctx, snap.as_deref());
                ui.add_space(theme::SPACE);
                self.help_card(ui, ctx, snap.as_deref());
            }
            ui.add_space(theme::SPACE);
            self.audit_card(ui, ctx, snap.as_deref());
            ui.add_space(theme::SPACE * 2.0);
        });
    }
}

/// "1 session", "2 sessions".
fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

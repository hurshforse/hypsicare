//! The Export view (UI_DESIGN section 5): Markdown files for people and assistants, written locally.
//!
//! Two cards choose what goes in: *Selected* (what the shell collected: events added in Events, the range
//! brushed in the Timeline, an incident's evidence) and *Everything retained*. Options choose the sections,
//! the redaction and the layout. A live **preview** is a real dry run of `hypsicare-report` on a job: scope,
//! estimated size, the exact file list, redactions by category, missing data and warnings. The destination
//! is a path (no native file dialog, which would need a display server); **Export** runs on a job with
//! progress and **Cancel**, and the result lists what was written with copyable paths. Errors show the
//! report crate's exact reason (unsafe destination, non-empty directory, ...).
//!
//! The preview and the export are built from the very same [`Spec`], so the file list in the preview is the
//! file list written. Export never starts a network connection.

use super::scope::{Collected, ShareData, provider, redaction_rows};
use super::timeline::{labelled_combo, session_label};
use super::{View, ViewCtx};
use crate::nav::ViewId;
use crate::services::jobs::Async;
use crate::state::ExportEntry;
use crate::theme::{self, Tokens};
use crate::units::format_bytes;
use crate::widgets::{
    ConfirmRequest, PasswordPrompt, WidthClass, card, chip, count, dim, page_header, primary_button,
    primary_button_enabled, sanitize_inline, section_heading,
};
use egui::{RichText, Ui};
use hypsicare_analyze::Scope;
use hypsicare_analyze::query::SessionSummary;
use hypsicare_core::{Missing, SessionId};
use hypsicare_report::{
    ExportFile, ExportOptions, ExportPreview, ExportResult, ExportScope, Layout, LayoutUsed, MissingItem, Phase,
    Progress, ReportError,
};
use parking_lot::Mutex;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How long the choices must stay unchanged before a new preview starts.
const DEBOUNCE: Duration = Duration::from_millis(200);
/// File rows shown in the preview and in the result.
const FILES_SHOWN: usize = 40;
/// Missing-data rows shown.
const MISSING_SHOWN: usize = 40;
/// The id of the confirmation shown before an unredacted export.
const CONFIRM_UNREDACTED: &str = "export-unredacted";

/// What goes in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Mode {
    Selected,
    #[default]
    Everything,
}

/// Everything that determines the files: preview and export are both built from this.
#[derive(Debug, Clone, PartialEq)]
struct Spec {
    scope: ExportScope,
    redact: bool,
    options: ExportOptions,
}

/// The finished preview of one [`Spec`].
#[derive(Debug, Clone)]
struct Previewed {
    spec: Spec,
    result: Result<ExportPreview, String>,
}

/// How an export ended.
#[derive(Debug, Clone)]
enum Outcome {
    Done(Box<ExportResult>),
    Cancelled,
    Failed(String),
}

/// The folders a default destination can be under.
#[derive(Debug, Clone, PartialEq, Default)]
struct Folders {
    documents: Option<PathBuf>,
    downloads: Option<PathBuf>,
    home: Option<PathBuf>,
}

impl Folders {
    /// The first of Documents, Downloads and the home folder that was found. Existence was decided in the
    /// job that resolved the folders ([`resolve_folders`]); this never touches the disk.
    fn base(&self) -> Option<&Path> {
        [&self.documents, &self.downloads, &self.home].into_iter().flatten().map(PathBuf::as_path).next()
    }
}

/// [`read_folders`] plus the existence check: Documents and Downloads are kept only if they are folders.
/// Runs on a job thread, so a hung network home stalls the job, not a frame.
fn resolve_folders(env: &dyn Fn(&str) -> Option<String>) -> Folders {
    let mut f = read_folders(env);
    f.documents = f.documents.filter(|d| d.is_dir());
    f.downloads = f.downloads.filter(|d| d.is_dir());
    f
}

/// Resolves the user's folders from the environment and `user-dirs.dirs` (read on a job thread).
fn read_folders(env: &dyn Fn(&str) -> Option<String>) -> Folders {
    let home = env("HOME").filter(|h| h.starts_with('/')).map(PathBuf::from);
    let config = env("XDG_CONFIG_HOME")
        .filter(|c| c.starts_with('/'))
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|h| h.join(".config")));
    let text = config.and_then(|c| std::fs::read_to_string(c.join("user-dirs.dirs")).ok()).unwrap_or_default();
    let from_file = |key: &str| -> Option<PathBuf> {
        let line = text.lines().map(str::trim).find(|l| l.starts_with(key))?;
        let value = line.split_once('=')?.1.trim().trim_matches('"');
        let expanded = match (value.strip_prefix("$HOME"), &home) {
            (Some(rest), Some(h)) => format!("{}{rest}", h.display()),
            _ => value.to_string(),
        };
        expanded.starts_with('/').then(|| PathBuf::from(expanded))
    };
    let pick = |key: &str, fallback: &str| {
        env(key)
            .filter(|p| p.starts_with('/'))
            .map(PathBuf::from)
            .or_else(|| from_file(key))
            .or_else(|| home.as_ref().map(|h| h.join(fallback)))
    };
    Folders {
        documents: pick("XDG_DOCUMENTS_DIR", "Documents"),
        downloads: pick("XDG_DOWNLOAD_DIR", "Downloads"),
        home,
    }
}

/// `20261220-030000` for a unix-ms time.
fn stamp(ms: i64) -> String {
    let s = hypsicare_core::time::format_rfc3339_ms(ms);
    let digits: String = s.chars().take_while(|c| *c != '.' && *c != 'Z' && *c != '+').collect();
    digits.replace(['-', ':'], "").replace('T', "-")
}

/// Checks a typed destination without touching the disk. `home` expands a leading `~/`.
fn validate_destination(text: &str, home: Option<&Path>) -> Result<PathBuf, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("Type the folder to write into.".into());
    }
    if text.contains('\0') || text.chars().any(char::is_control) {
        return Err("The path contains control characters.".into());
    }
    if text.len() > 4000 {
        return Err("The path is too long.".into());
    }
    let expanded: PathBuf = match (text.strip_prefix("~/"), home) {
        (Some(rest), Some(h)) => h.join(rest),
        (Some(_), None) => return Err("Cannot expand ~: the home folder is unknown. Type the full path.".into()),
        _ => PathBuf::from(text),
    };
    if !expanded.is_absolute() {
        return Err("Use a full path starting with /.".into());
    }
    // `Path::components` silently drops interior `.` parts, so look at the text itself.
    if expanded.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        || expanded.to_string_lossy().split('/').any(|p| p == "." || p == "..")
    {
        return Err("The path must not contain . or .. parts.".into());
    }
    if expanded.parent().is_none() {
        return Err("Choose a folder inside the file system, not its root.".into());
    }
    Ok(expanded)
}

/// The directories an export into `dest` would create, deepest first.
fn missing_dirs(dest: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut p = Some(dest);
    while let Some(d) = p {
        if std::fs::symlink_metadata(d).is_ok() {
            break;
        }
        out.push(d.to_path_buf());
        p = d.parent();
    }
    out
}

/// The Export view.
pub struct ExportView {
    debounce: Duration,
    data: Option<Arc<dyn ShareData>>,
    sessions: Async<Vec<SessionSummary>>,
    mode: Mode,
    session: Option<SessionId>,
    include_incident: bool,
    include_previous: bool,
    include_inventory: bool,
    redact: bool,
    layout: Layout,
    wanted: Option<Spec>,
    wanted_at: Instant,
    started: Option<Spec>,
    preview: Async<Previewed>,
    folders: Async<Folders>,
    dest: String,
    dest_edited: bool,
    run: Async<Outcome>,
    progress: Arc<Mutex<Option<Progress>>>,
    outcome: Option<Outcome>,
    /// The result just arrived: scroll to it once.
    show_outcome: bool,
    hold: Option<Arc<AtomicBool>>,
    stop: hypsicare_core::CancelToken,
    cancelling: bool,
    chooser: Option<FolderChooser>,
}

/// The folders under one directory, read on a job thread for the folder chooser.
#[derive(Debug, Clone, PartialEq)]
struct Listing {
    /// The directory that was read (the nearest existing one of what was asked for).
    dir: PathBuf,
    /// Its sub-folders, sorted, hidden ones and ones with unsafe names left out.
    subdirs: Vec<String>,
    /// More folders existed than the list holds.
    truncated: bool,
}

/// Most sub-folders the chooser lists.
const CHOOSER_MAX: usize = 400;

/// Reads the sub-folders of `want`, or of its nearest existing parent. Blocks on the disk: job threads only.
fn list_subdirs(want: &Path) -> Result<Listing, Missing> {
    let mut dir = want.to_path_buf();
    while !dir.is_dir() {
        if !dir.pop() {
            return Err(Missing::not_present("no folder to start from"));
        }
    }
    let rd = std::fs::read_dir(&dir).map_err(|e| Missing::error(format!("cannot read {}: {e}", dir.display())))?;
    let mut subdirs = Vec::new();
    let mut truncated = false;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let safe = !name.starts_with('.') && !name.chars().any(char::is_control) && !name.contains('/');
        if safe && entry.path().is_dir() {
            if subdirs.len() >= CHOOSER_MAX {
                truncated = true;
                break;
            }
            subdirs.push(name);
        }
    }
    subdirs.sort_by_key(|n| n.to_lowercase());
    Ok(Listing { dir, subdirs, truncated })
}

/// The in-app folder chooser: the app has no native dialog, so this lists folders one level at a time.
struct FolderChooser {
    listing: Async<Listing>,
}

/// Wraps a provider so that writing starts only after a gate opens (or the export is cancelled).
struct Hold {
    inner: Arc<dyn ShareData>,
    gate: Arc<AtomicBool>,
}

impl ShareData for Hold {
    fn sessions(&self, cancel: &hypsicare_core::CancelToken) -> Result<Vec<SessionSummary>, Missing> {
        self.inner.sessions(cancel)
    }

    fn request(&self, scope: ExportScope, redact: bool, options: ExportOptions) -> hypsicare_report::ExportRequest {
        self.inner.request(scope, redact, options)
    }

    fn preview(
        &self,
        req: &hypsicare_report::ExportRequest,
        cancel: &hypsicare_core::CancelToken,
    ) -> Result<ExportPreview, ReportError> {
        self.inner.preview(req, cancel)
    }

    fn export(
        &self,
        req: &hypsicare_report::ExportRequest,
        dest: &Path,
        cancel: &hypsicare_core::CancelToken,
        progress: &mut dyn FnMut(&Progress),
    ) -> Result<ExportResult, ReportError> {
        let give_up = Instant::now() + Duration::from_secs(20);
        while !self.gate.load(Ordering::SeqCst) && !cancel.is_cancelled() && Instant::now() < give_up {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.inner.export(req, dest, cancel, progress)
    }

    fn dry_run(&self, scope: &Scope, cancel: &hypsicare_core::CancelToken) -> Result<super::scope::DryRun, Missing> {
        self.inner.dry_run(scope, cancel)
    }

    fn writes_files(&self) -> bool {
        self.inner.writes_files()
    }
}

/// From this width of its card the options stand in two columns.
const OPTIONS_SIDE_BY_SIDE_FROM: f32 = 560.0;
/// Widest the page gets; beyond it lines of text and paths get too long to follow.
const PAGE_MAX: f32 = 1100.0;
/// From this width the steps and their results stand in two columns, and the page may be this much wider.
const TWO_COLUMNS_FROM: f32 = 1500.0;
const TWO_COLUMNS_MAX: f32 = 2000.0;
/// Widest the destination field gets.
const FIELD_MAX: f32 = 640.0;
/// From this width the file lists are aligned in columns; below it each file is a wrapped line.
const COLUMNS_FROM: f32 = 500.0;
/// What the columns after a file's path need beside it.
const VALUE_COLUMNS: f32 = 290.0;

impl Default for ExportView {
    fn default() -> Self {
        Self::with_debounce(DEBOUNCE)
    }
}

impl ExportView {
    /// A view whose preview starts `debounce` after the last change (tests use a short one).
    #[must_use]
    pub fn with_debounce(debounce: Duration) -> Self {
        Self {
            debounce,
            data: None,
            sessions: Async::default(),
            mode: Mode::default(),
            session: None,
            include_incident: true,
            include_previous: true,
            include_inventory: true,
            redact: true,
            layout: Layout::Auto,
            wanted: None,
            wanted_at: Instant::now(),
            started: None,
            preview: Async::default(),
            folders: Async::default(),
            chooser: None,
            dest: String::new(),
            dest_edited: false,
            run: Async::default(),
            progress: Arc::new(Mutex::new(None)),
            outcome: None,
            show_outcome: false,
            hold: None,
            stop: hypsicare_core::CancelToken::new(),
            cancelling: false,
        }
    }

    /// Starts with `dest` typed into the destination field (as if the user had entered it).
    #[must_use]
    pub fn with_destination(mut self, dest: impl Into<String>) -> Self {
        self.dest = dest.into();
        self.dest_edited = true;
        self
    }

    /// For tests: the write of an export begins only once `gate` is set (or the export is cancelled), so a
    /// test can press Cancel at a known point of a real export.
    #[must_use]
    pub fn holding_exports_until(mut self, gate: Arc<AtomicBool>) -> Self {
        self.hold = Some(gate);
        self
    }

    fn init(&mut self, ctx: &ViewCtx<'_>) {
        if self.data.is_none() {
            let data = provider(ctx.state, ctx.now_ms());
            self.data = Some(match &self.hold {
                Some(gate) => Arc::new(Hold { inner: data, gate: gate.clone() }),
                None => data,
            });
        }
    }

    /// The spec the current choices describe, or why there is none yet.
    fn spec(&self, collected: &Collected) -> Result<Spec, String> {
        let scope = match self.mode {
            Mode::Everything => ExportScope::Everything,
            Mode::Selected => {
                let Some(list) = self.sessions.value() else {
                    return Err("Reading the recordings\u{2026}".into());
                };
                let Some((id, _)) = collected.pick_session(list, self.session.as_ref()) else {
                    return Err("There is no recording to export.".into());
                };
                let span = list.iter().find(|s| s.id == id).and_then(|s| s.span);
                let whole = collected.is_whole_session();
                let scope = if whole {
                    Scope::Session { id }
                } else {
                    collected.view(&id, span).ok_or_else(|| "The recording is empty.".to_string())?
                };
                ExportScope::Selected { scope, selection: collected.selection() }
            }
        };
        let options = ExportOptions {
            include_incident_report: self.include_incident,
            include_previous_run: self.include_previous,
            include_inventory: self.include_inventory,
            layout: self.layout,
            ..ExportOptions::default()
        };
        Ok(Spec { scope, redact: self.redact, options })
    }

    fn reload(&mut self, ctx: &mut ViewCtx<'_>) {
        if let Some(data) = self.data.clone() {
            self.sessions.start(&ctx.services.jobs, "export-sessions", move |cancel| data.sessions(cancel));
        }
    }

    fn poll(&mut self, ui: &Ui, ctx: &mut ViewCtx<'_>) {
        self.sessions.poll();
        self.preview.poll();
        if self.folders.poll()
            && !self.dest_edited
            && let Some(f) = self.folders.value()
        {
            self.dest = f
                .base()
                .map(|b| b.join(format!("hypsicare-export-{}", stamp(ctx.now_ms()))).to_string_lossy().into_owned())
                .unwrap_or_default();
        }
        if self.run.poll() {
            match self.run.take_value() {
                Some(o) => {
                    match &o {
                        Outcome::Done(r) => ctx.toast_ok(format!(
                            "Exported {}, {} to {}",
                            count(r.files.len(), "file", "files"),
                            format_bytes(r.total_bytes as f64),
                            r.dest.display()
                        )),
                        Outcome::Cancelled => ctx.toast_info("Export cancelled: nothing was written"),
                        Outcome::Failed(e) => ctx.toast_error(format!("Export failed: {e}")),
                    }
                    self.outcome = Some(o);
                    self.show_outcome = true;
                }
                None => {
                    let why = self.run.error().map_or("unknown error".to_string(), |e| e.detail.clone());
                    ctx.toast_error(format!("Export failed: {why}"));
                    self.outcome = Some(Outcome::Failed(why));
                    self.show_outcome = true;
                }
            }
        }
        if let Some(true) = ctx.confirmed(CONFIRM_UNREDACTED) {
            self.start_export(ctx);
        }
        // Keep the preview in step with the choices (debounced); restarting cancels the stale job.
        let collected = Collected::from_state(ctx.state);
        let wanted = self.spec(&collected).ok();
        if wanted != self.wanted {
            self.wanted = wanted;
            self.wanted_at = Instant::now();
        }
        if let Some(w) = self.wanted.clone()
            && self.started.as_ref() != Some(&w)
        {
            // The first preview of a visit starts at once; later changes wait for the choices to settle.
            if self.started.is_none() || self.wanted_at.elapsed() >= self.debounce {
                if let Some(data) = self.data.clone() {
                    let spec = w.clone();
                    self.preview.start(&ctx.services.jobs, "export-preview", move |cancel| {
                        let req = data.request(spec.scope.clone(), spec.redact, spec.options.clone());
                        let result = match data.preview(&req, cancel) {
                            Ok(p) => Ok(p),
                            Err(ReportError::Cancelled) => return Err(Missing::not_sampled()),
                            Err(e) => Err(e.to_string()),
                        };
                        Ok(Previewed { spec, result })
                    });
                    self.started = Some(w);
                }
            } else {
                ui.ctx().request_repaint_after(self.debounce);
            }
        }
        if self.run.is_loading() {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }
    }

    fn destination(&self, ctx: &ViewCtx<'_>) -> Result<PathBuf, String> {
        let home = self.folders.value().and_then(|f| f.home.clone());
        let _ = ctx;
        validate_destination(&self.dest, home.as_deref())
    }

    /// Opens the folder chooser at the folder named in the destination field (or the first default folder).
    fn open_chooser(&mut self, ctx: &mut ViewCtx<'_>) {
        let home = self.folders.value().and_then(|f| f.home.clone());
        let start = validate_destination(&self.dest, home.as_deref())
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .or_else(|| self.folders.value().and_then(|f| f.base().map(Path::to_path_buf)))
            .or(home)
            .unwrap_or_else(|| PathBuf::from("/"));
        let mut chooser = FolderChooser { listing: Async::default() };
        chooser.listing.start(&ctx.services.jobs, "export-chooser", move |_| list_subdirs(&start));
        self.chooser = Some(chooser);
    }

    /// Draws the chooser (a modal) and applies a choice.
    fn chooser_ui(&mut self, ui: &Ui, ctx: &mut ViewCtx<'_>) {
        let Some(chooser) = &mut self.chooser else { return };
        chooser.listing.poll();
        let t = ctx.tokens();
        let mut go: Option<PathBuf> = None;
        let mut use_dir: Option<PathBuf> = None;
        let mut close = false;
        let frame = crate::widgets::confirm::dialog_frame(&t);
        let modal = egui::Modal::new(egui::Id::unique("export-chooser")).frame(frame).show(ui.ctx(), |ui| {
            let screen = ui.ctx().content_rect().size();
            ui.set_width((screen.x - 48.0).min(440.0));
            ui.label(RichText::new("Choose a folder").text_style(theme::section_style()).strong());
            match (chooser.listing.value(), chooser.listing.error()) {
                (Some(l), _) => {
                    ui.add(egui::Label::new(RichText::new(l.dir.display().to_string()).monospace()).wrap());
                    ui.horizontal(|ui| {
                        if let Some(parent) = l.dir.parent()
                            && ui.button("Up").clicked()
                        {
                            go = Some(parent.to_path_buf());
                        }
                    });
                    egui::ScrollArea::vertical()
                        .max_height((screen.y - 220.0).clamp(80.0, 260.0))
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            if l.subdirs.is_empty() {
                                dim(ui, &t, "No sub-folders.");
                            }
                            for name in &l.subdirs {
                                if ui.add(egui::Button::new(name).truncate()).clicked() {
                                    go = Some(l.dir.join(name));
                                }
                            }
                            if l.truncated {
                                dim(ui, &t, format!("Only the first {CHOOSER_MAX} folders are listed."));
                            }
                        });
                    ui.add_space(theme::SPACE);
                    ui.horizontal(|ui| {
                        if primary_button(ui, &t, "Use this folder").clicked() {
                            use_dir = Some(l.dir.clone());
                        }
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                    });
                }
                (None, Some(e)) => {
                    ui.label(RichText::new(sanitize_inline(&e.detail, 200)).color(t.warn));
                    if ui.button("Close").clicked() {
                        close = true;
                    }
                }
                (None, None) => {
                    ui.horizontal(|ui| {
                        crate::widgets::spinner(ui);
                        dim(ui, &t, "Reading the folder\u{2026}");
                    });
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                }
            }
        });
        if modal.should_close() {
            close = true;
        }
        if let Some(dir) = go {
            chooser.listing.start(&ctx.services.jobs, "export-chooser", move |_| list_subdirs(&dir));
        }
        if let Some(dir) = use_dir {
            self.dest = dir.join(format!("hypsicare-export-{}", stamp(ctx.now_ms()))).to_string_lossy().into_owned();
            self.dest_edited = true;
            self.chooser = None;
        } else if close {
            self.chooser = None;
        }
    }

    fn start_export(&mut self, ctx: &mut ViewCtx<'_>) {
        let (Some(spec), Ok(dest), Some(data)) = (self.wanted.clone(), self.destination(ctx), self.data.clone()) else {
            return;
        };
        self.outcome = None;
        *self.progress.lock() = None;
        // The view's own token, not the job's: pressing Cancel must still deliver the result ("cancelled",
        // or "done" if the write had already been committed) instead of discarding it.
        self.stop = hypsicare_core::CancelToken::new();
        self.cancelling = false;
        let stop = self.stop.clone();
        let progress = self.progress.clone();
        self.run.start(&ctx.services.slow_jobs, "export-write", move |_| {
            let created = missing_dirs(&dest);
            let req = data.request(spec.scope, spec.redact, spec.options);
            let result = data.export(&req, &dest, &stop, &mut |p| *progress.lock() = Some(p.clone()));
            Ok(match result {
                Ok(r) => Outcome::Done(Box::new(r)),
                Err(e) => {
                    // The report crate leaves no file behind; the (empty) folders it created are ours to remove.
                    if data.writes_files() {
                        for d in &created {
                            let _ = std::fs::remove_dir(d);
                        }
                    }
                    match e {
                        ReportError::Cancelled => Outcome::Cancelled,
                        other => Outcome::Failed(other.to_string()),
                    }
                }
            })
        });
    }

    /// The four steps, in the order they are taken.
    fn steps(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens, collected: &Collected, narrowed: bool) {
        self.choose_card(ui, ctx, t, collected);
        ui.add_space(theme::SPACE);
        // the recording the first card names; without the list it names none, and nothing can be widened
        let named =
            self.sessions.value().and_then(|l| collected.pick_session(l, self.session.as_ref())).map(|(id, _)| id);
        if self.options_card(ui, t, narrowed, named.is_some())
            && let Some(id) = named
        {
            // Exactly that recording stays: picked entries, range and filter would each leave something out,
            // and a selection with nothing in it would fall back to everything retained.
            self.session = Some(id.clone());
            self.include_incident = true;
            self.include_previous = true;
            ctx.state.export.entries = vec![ExportEntry::Session(id)];
            ctx.state.export.range = None;
            ctx.state.export.event_filter = None;
            ctx.state.export.filters.clear();
            ctx.state.time_selection = None;
        }
        ui.add_space(theme::SPACE);
        self.destination_card(ui, ctx, t);
        ui.add_space(theme::SPACE);
        self.run_card(ui, ctx, t);
    }

    /// What was written, before the long file lists so that it is seen, then what would be written.
    fn results(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens) {
        if self.outcome.is_some() {
            self.outcome_card(ui, ctx, t);
            ui.add_space(theme::SPACE);
        }
        self.preview_card(ui, t);
    }

    fn choose_card(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens, collected: &Collected) {
        card(ui, t, |ui| {
            section_heading(ui, "1. What to export");
            if WidthClass::of_ui(ui).is_compact() {
                self.selected_choice(ui, ctx, t, collected);
                ui.add_space(theme::SPACE);
                self.everything_choice(ui, t);
            } else {
                ui.columns(2, |cols| {
                    let left = egui::Layout::top_down(egui::Align::Min);
                    cols[0].with_layout(left, |ui| self.selected_choice(ui, ctx, t, collected));
                    cols[1].with_layout(left, |ui| self.everything_choice(ui, t));
                });
            }
        });
    }

    fn selected_choice(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens, collected: &Collected) {
        let has = collected.has_selection();
        ui.add_enabled_ui(has, |ui| {
            ui.radio_value(&mut self.mode, Mode::Selected, RichText::new("Selected").strong());
        });
        if !has {
            dim(
                ui,
                t,
                "Nothing is selected. Add events in Events, brush a range in the Timeline, or open an incident, then come back here.",
            );
            return;
        }
        let session =
            self.sessions.value().and_then(|l| collected.pick_session(l, self.session.as_ref())).map(|(id, _)| id);
        ui.label(format!("{} collected entr{}", collected.entries, if collected.entries == 1 { "y" } else { "ies" }));
        for l in collected.lines(session.as_ref(), collected.is_whole_session()) {
            ui.label(RichText::new(l).color(t.text_dim));
        }
        if !collected.filter_notes.is_empty() {
            dim(ui, t, format!("Filters: {}", sanitize_inline(&collected.filter_notes.join("; "), 200)));
        }
        if collected.candidates.len() > 1
            && let Some(list) = self.sessions.value()
        {
            ui.horizontal_wrapped(|ui| {
                let text = session
                    .as_ref()
                    .and_then(|id| list.iter().find(|s| &s.id == id))
                    .map_or("choose".to_string(), session_label);
                ui.label("Recording");
                let r = egui::ComboBox::from_id_salt("export-recording")
                    .width(ui.available_width().min(320.0))
                    .wrap_mode(egui::TextWrapMode::Truncate)
                    .selected_text(text)
                    .show_ui(ui, |ui| {
                        for s in list.iter().filter(|s| collected.candidates.contains(&s.id)) {
                            let on = session.as_ref() == Some(&s.id);
                            if crate::widgets::selectable_label(ui, on, session_label(s)).clicked() {
                                self.session = Some(s.id.clone());
                            }
                        }
                    });
                r.response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, true, "Recording"));
            });
            dim(ui, t, "A selected export covers one recording at a time.");
        }
        if ui.button("Clear selection").clicked() {
            ctx.state.export.clear();
            ctx.state.time_selection = None;
            self.mode = Mode::Everything;
        }
    }

    fn everything_choice(&mut self, ui: &mut Ui, t: &Tokens) {
        ui.radio_value(&mut self.mode, Mode::Everything, RichText::new("Everything retained").strong());
        match self.sessions.value() {
            Some(list) => {
                let bytes: u64 = list.iter().filter_map(|s| s.size_bytes).sum();
                ui.label(format!(
                    "{} stored recording{}, {} on disk",
                    list.len(),
                    if list.len() == 1 { "" } else { "s" },
                    format_bytes(bytes as f64)
                ));
                dim(ui, t, "Every recording the retention policy still holds, with all events, metrics and tests.");
            }
            None if self.sessions.is_loading() => {
                crate::widgets::loading(ui, "Reading the recordings\u{2026}");
            }
            None => {
                ui.label(RichText::new("The recordings could not be listed.").color(t.warn));
            }
        }
    }

    /// Returns `true` when the user asks for the whole range instead of the hand-picked entries.
    fn options_card(&mut self, ui: &mut Ui, t: &Tokens, narrowed: bool, can_widen: bool) -> bool {
        let mut widen = false;
        card(ui, t, |ui| {
            section_heading(ui, "2. Options");
            // first, so that nobody sends files believing a report is in them
            if narrowed {
                ui.label(
                    RichText::new(
                        "Hand-picked entries narrow the export, so there is no incident report and no previous-run analysis in it: both read the whole range.",
                    )
                    .color(t.warn),
                );
                widen = ui
                    .add_enabled(can_widen, egui::Button::new("Export the whole recording, with these reports"))
                    .on_hover_text(
                        "Takes the whole of the recording named above, with both reports; drops the hand-picked entries, the time range and the filter",
                    )
                    .on_disabled_hover_text("No recording is named above, so there is none to take as a whole")
                    .clicked();
            }
            // side by side where the longest label fits half the card, so that Export stays on screen
            if ui.available_width() >= OPTIONS_SIDE_BY_SIDE_FROM {
                ui.columns(2, |cols| {
                    let left = egui::Layout::top_down(egui::Align::Min);
                    cols[0].with_layout(left, |ui| self.include_options(ui, narrowed));
                    cols[1].with_layout(left, |ui| self.file_options(ui, t));
                });
            } else {
                self.include_options(ui, narrowed);
                self.file_options(ui, t);
            }
            // the warning takes the card's width; the explanation stands under its box
            if !self.redact {
                ui.label(
                    RichText::new(
                        "Redaction is OFF: identifiers are written exactly as recorded. Do not share the files.",
                    )
                    .color(t.crit),
                );
            }
        });
        widen
    }

    fn include_options(&mut self, ui: &mut Ui, narrowed: bool) {
        // while they do not apply they are drawn unticked; the user's choice is kept for later
        let (mut incident, mut previous) = (self.include_incident && !narrowed, self.include_previous && !narrowed);
        ui.add_enabled_ui(!narrowed, |ui| {
            ui.checkbox(&mut incident, "Include the incident report");
            ui.checkbox(&mut previous, "Include the previous-run analysis");
        });
        if !narrowed {
            (self.include_incident, self.include_previous) = (incident, previous);
        }
        ui.checkbox(&mut self.include_inventory, "Include the hardware and software inventory");
    }

    fn file_options(&mut self, ui: &mut Ui, t: &Tokens) {
        ui.horizontal_wrapped(|ui| {
            let name = match self.layout {
                Layout::Auto => "Automatic",
                Layout::SingleFile => "One file",
                Layout::Directory => "Folder of files",
            };
            labelled_combo(ui, "Layout", 150.0, name.to_string(), |ui| {
                crate::widgets::selectable_value(ui, &mut self.layout, Layout::Auto, "Automatic");
                crate::widgets::selectable_value(ui, &mut self.layout, Layout::SingleFile, "One file");
                crate::widgets::selectable_value(ui, &mut self.layout, Layout::Directory, "Folder of files");
            });
        });
        ui.checkbox(&mut self.redact, "Redact identifiers (recommended)");
        if self.redact {
            dim(
                ui,
                t,
                "Host names, user names, addresses, serial numbers and secrets are replaced by stable placeholders. The policy is the one in Settings > Privacy.",
            );
        }
    }

    fn destination_card(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens) {
        card(ui, t, |ui| {
            section_heading(ui, "3. Where to save");
            let dest = self.destination(ctx);
            ui.label("Folder");
            let width = ui.available_width().min(FIELD_MAX);
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.dest)
                    .desired_width(width)
                    .hint_text("/home/you/Documents/hypsicare-export"),
            );
            r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::TextInput, true, "Destination folder"));
            if r.changed() {
                self.dest_edited = true;
            }
            ui.horizontal_wrapped(|ui| {
                if ui.button("Choose folder\u{2026}").on_hover_text("Browse this computer's folders").clicked() {
                    self.open_chooser(ctx);
                }
                if let Some(f) = self.folders.value() {
                    for (label, dir) in [("Documents", &f.documents), ("Downloads", &f.downloads), ("Home", &f.home)] {
                        if let Some(d) = dir.as_ref()
                            && ui.button(label).on_hover_text(d.display().to_string()).clicked()
                        {
                            self.dest = d
                                .join(format!("hypsicare-export-{}", stamp(ctx.now_ms())))
                                .to_string_lossy()
                                .into_owned();
                            self.dest_edited = true;
                        }
                    }
                }
            });
            match &dest {
                Ok(p) => dim(
                    ui,
                    t,
                    format!(
                        "Will write into {} (created if it does not exist). Nothing leaves this computer.",
                        p.display()
                    ),
                ),
                Err(why) => {
                    ui.label(RichText::new(why).color(t.warn));
                }
            }
            if self.data.as_ref().is_some_and(|d| !d.writes_files()) {
                ui.label(RichText::new("Demo data: Export only simulates the run; no file is written.").color(t.info));
            }
        });
    }

    /// Step 4: the one button that writes, why it is off, and how far a running export is.
    fn run_card(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens) {
        card(ui, t, |ui| {
            // the row takes its least height from here: as tall as a button, it would set this heading low
            ui.scope(|ui| {
                ui.spacing_mut().interact_size.y = 0.0;
                ui.horizontal_wrapped(|ui| {
                    section_heading(ui, "4. Check and export");
                    let stale = self.wanted != self.started || self.preview.is_loading();
                    if stale && self.wanted.is_some() {
                        crate::widgets::spinner(ui);
                        dim(ui, t, "updating\u{2026}");
                    }
                });
            });
            let unlisted =
                self.mode == Mode::Selected && !self.sessions.is_loading() && self.sessions.value().is_none();
            if let Some(e) = self.sessions.error().filter(|_| unlisted) {
                let text = format!("The recordings could not be listed: {}", sanitize_inline(&e.detail, 300));
                ui.add(egui::Label::new(RichText::new(text).color(t.crit)).wrap());
                if ui.button("Try again").clicked() {
                    self.reload(ctx);
                }
            } else {
                self.summary(ui, t);
            }
            let dest = self.destination(ctx);
            ui.add_space(theme::SPACE);
            let ready = self.wanted.is_some()
                && self.wanted == self.started
                && !self.preview.is_loading()
                && self.preview.value().is_some_and(|p| Some(&p.spec) == self.wanted.as_ref());
            let busy = self.run.is_loading();
            ui.horizontal_wrapped(|ui| {
                let can = dest.is_ok() && ready && !busy && self.preview.value().is_some_and(|p| p.result.is_ok());
                if primary_button_enabled(ui, t, can, "Export").clicked() {
                    if self.redact {
                        self.start_export(ctx);
                    } else {
                        ctx.confirm(ConfirmRequest {
                            id: CONFIRM_UNREDACTED.to_string(),
                            title: "Export without redaction?".to_string(),
                            summary: "The files will contain host names, user names, addresses, serial numbers and any secrets exactly as recorded. Do not share them.".to_string(),
                            command: None,
                            password: PasswordPrompt::None,
                            confirm_label: "Export unredacted".to_string(),
                            destructive: true,
                        });
                    }
                }
                if busy
                    && ui
                        .add_enabled(!self.cancelling, egui::Button::new("Cancel"))
                        .on_hover_text("Stops the export; nothing is left behind")
                        .clicked()
                {
                    self.stop.cancel();
                    self.cancelling = true;
                }
                if !can && !busy {
                    let why = if dest.is_err() {
                        "Fix the destination first."
                    } else if !ready {
                        "Waiting for the preview."
                    } else {
                        "The preview failed."
                    };
                    dim(ui, t, why);
                }
            });
            if busy {
                let p = self.progress.lock().clone();
                ui.horizontal_wrapped(|ui| {
                    crate::widgets::spinner(ui);
                    ui.label(match p {
                        Some(p) => format!(
                            "Exporting: {}, {}, {} so far",
                            match p.phase {
                                Phase::Preparing => "reading the recordings",
                                Phase::Rendering => "writing the text",
                                Phase::Writing => "saving the files",
                            },
                            count(p.files_done, "file", "files"),
                            format_bytes(p.bytes_done as f64)
                        ),
                        None => "Exporting: preparing\u{2026}".to_string(),
                    });
                });
            }
        });
    }

    /// What the export holds, in a few lines; the details are in the card below.
    fn summary(&mut self, ui: &mut Ui, t: &Tokens) {
        let mut retry = false;
        let Some(p) = self.preview.value() else {
            match (self.wanted.as_ref(), self.preview.error()) {
                (None, _) => dim(ui, t, "The preview appears once the recordings are read."),
                (_, Some(e)) => {
                    ui.label(
                        RichText::new(format!("The preview failed: {}", sanitize_inline(&e.detail, 300))).color(t.crit),
                    );
                    retry = ui.button("Try again").clicked();
                }
                _ => {
                    ui.label("Running a dry run of the export\u{2026}");
                }
            }
            if retry {
                self.started = None;
            }
            return;
        };
        match &p.result {
            Err(e) => {
                ui.label(RichText::new(format!("The preview failed: {}", sanitize_inline(e, 400))).color(t.crit));
                retry = ui.button("Try again").clicked();
            }
            Ok(pv) => preview_summary(ui, t, pv),
        }
        if retry {
            // a preview that has not been started runs at once
            self.started = None;
        }
    }

    /// The files, redactions and gaps of the last dry run.
    fn preview_card(&mut self, ui: &mut Ui, t: &Tokens) {
        let Some(Ok(pv)) = self.preview.value().map(|p| &p.result) else { return };
        card(ui, t, |ui| {
            section_heading(ui, "Preview details");
            preview_body(ui, t, pv);
        });
    }

    fn outcome_card(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens) {
        let Some(o) = self.outcome.clone() else { return };
        let top = ui.cursor().min;
        if std::mem::take(&mut self.show_outcome) {
            let rect = egui::Rect::from_min_size(top, egui::vec2(1.0, 120.0));
            ui.scroll_to_rect(rect, None);
        }
        card(ui, t, |ui| match o {
            Outcome::Cancelled => {
                section_heading(ui, "Export cancelled");
                ui.label("Nothing was written; any earlier export in the folder is untouched.");
            }
            Outcome::Failed(e) => {
                section_heading(ui, "Export failed");
                ui.label(RichText::new(sanitize_inline(&e, 500)).color(t.crit));
                dim(ui, t, "Nothing was written.");
            }
            Outcome::Done(r) => {
                section_heading(ui, "Exported");
                ui.label(format!(
                    "{}, {} written to {}",
                    count(r.files.len(), "file", "files"),
                    format_bytes(r.total_bytes as f64),
                    r.dest.display()
                ));
                if ui.button("Copy folder path").clicked() {
                    ui.ctx().copy_text(r.dest.to_string_lossy().into_owned());
                    ctx.toast_ok("Path copied");
                }
                for w in &r.warnings {
                    ui.label(RichText::new(sanitize_inline(w, 300)).color(t.warn));
                }
                file_list(ui, "export-result-files", r.files.iter().take(FILES_SHOWN), |ui, f, columns| {
                    number(ui, format_bytes(f.bytes as f64), 10, columns);
                    ui.label(RichText::new(f.section.label()).color(t.text_dim));
                    let b = ui.button("Copy path");
                    b.widget_info(|| {
                        egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Copy path of {}", f.path))
                    });
                    if b.clicked() {
                        ui.ctx().copy_text(r.dest.join(&f.path).to_string_lossy().into_owned());
                        ctx.toast_ok("Path copied");
                    }
                });
                if r.files.len() > FILES_SHOWN {
                    dim(ui, t, format!("and {}", count(r.files.len() - FILES_SHOWN, "more file", "more files")));
                }
            }
        });
    }
}

/// What is exported and how big it is, with the warnings.
fn preview_summary(ui: &mut Ui, t: &Tokens, pv: &ExportPreview) {
    ui.label(RichText::new(sanitize_inline(&pv.scope_summary, 400)).strong());
    let c = &pv.counts;
    let kinds = [
        (c.sessions, "session", "sessions"),
        (c.events, "event", "events"),
        (c.metric_series, "metric series", "metric series"),
        (c.tests, "test", "tests"),
        (c.findings, "finding", "findings"),
    ];
    let held: Vec<String> = kinds.into_iter().filter(|k| k.0 > 0).map(|(n, one, many)| count(n, one, many)).collect();
    ui.label(if held.is_empty() { "No recorded data in this scope.".to_string() } else { held.join(", ") });
    ui.horizontal_wrapped(|ui| {
        ui.label(format!(
            "About {} in {}, {}",
            format_bytes(pv.estimated_bytes as f64),
            count(pv.files.len(), "file", "files"),
            match pv.layout {
                LayoutUsed::SingleFile => "one Markdown file",
                LayoutUsed::Directory => "a folder of Markdown files",
            }
        ));
    });
    for w in &pv.warnings {
        ui.label(RichText::new(sanitize_inline(w, 400)).color(t.warn));
    }
}

/// The body of the preview details card.
fn preview_body(ui: &mut Ui, t: &Tokens, pv: &ExportPreview) {
    egui::CollapsingHeader::new(format!("Files to be written ({})", pv.files.len())).default_open(true).show(
        ui,
        |ui| {
            file_list(ui, "export-preview-files", pv.files.iter().take(FILES_SHOWN), |ui, f, columns| {
                number(ui, format_bytes(f.bytes as f64), 10, columns);
                ui.label(RichText::new(f.section.label()).color(t.text_dim));
                number(ui, count(f.rows, "row", "rows"), 9, columns);
            });
            if pv.files.len() > FILES_SHOWN {
                dim(ui, t, format!("and {}", count(pv.files.len() - FILES_SHOWN, "more file", "more files")));
            }
        },
    );
    ui.add_space(theme::SPACE);
    let rows = if pv.redaction_enabled { redaction_rows(pv) } else { Vec::new() };
    if !pv.redaction_enabled {
        ui.label(RichText::new("Redactions: OFF").color(t.crit));
    } else if rows.is_empty() {
        ui.label("Redactions: none were needed in this scope.");
    } else {
        // folds and is indented like its two neighbours
        let title = format!("Redactions ({})", count(pv.redactions.total(), "replacement", "replacements"));
        egui::CollapsingHeader::new(title).id_salt("export-redactions").default_open(true).show(ui, |ui| {
            egui::Grid::new("export-preview-redactions").num_columns(3).spacing([16.0, 3.0]).show(ui, |ui| {
                for (label, occurrences, unique) in rows {
                    ui.label(label);
                    ui.label(RichText::new(format!("{occurrences:>6}")).monospace());
                    ui.label(RichText::new(format!("{unique:>6} distinct")).monospace().color(t.text_dim));
                    ui.end_row();
                }
            });
        });
    }
    ui.add_space(theme::SPACE);
    missing_list(ui, t, &pv.missing);
}

/// A number in a column: monospace and padded to `width` characters, so that the digits line up at the right.
fn number(ui: &mut Ui, text: String, width: usize, columns: bool) {
    let text = if columns { format!("{text:>width$}") } else { text };
    ui.label(RichText::new(text).monospace());
}

/// `text` with its middle left out where it is longer than `max` characters: the folder and the file name stay.
fn middle_cut(text: &str, max: usize) -> String {
    let n = text.chars().count();
    if n <= max {
        return text.to_string();
    }
    let keep = max.saturating_sub(1);
    let head: String = text.chars().take(keep / 2).collect();
    let tail: String = text.chars().skip(n - (keep - keep / 2)).collect();
    format!("{head}\u{2026}{tail}")
}

/// Files with their values (drawn by `values`, one widget per column; its last argument says whether they stand
/// in columns): aligned columns when there is room, a long path cut in the middle; otherwise the path on its own
/// wrapped line with the values under it.
fn file_list<'a>(
    ui: &mut Ui,
    id: &str,
    files: impl Iterator<Item = &'a ExportFile>,
    mut values: impl FnMut(&mut Ui, &'a ExportFile, bool),
) {
    let mono = |text: String| RichText::new(text).monospace();
    let room = ui.available_width();
    if room < COLUMNS_FROM {
        for f in files {
            ui.scope(|ui| {
                // the two lines of a file stand closer than the files
                ui.spacing_mut().item_spacing.y = 1.0;
                ui.spacing_mut().interact_size.y = 0.0;
                ui.add(egui::Label::new(mono(sanitize_inline(&f.path, 80))).wrap());
                ui.horizontal_wrapped(|ui| values(ui, f, false));
            });
            ui.add_space(theme::SPACE);
        }
    } else {
        let letter = crate::widgets::text_width(ui, "0", &egui::TextStyle::Monospace).max(1.0);
        let most = (((room - VALUE_COLUMNS) / letter) as usize).max(16);
        egui::Grid::new(id).num_columns(4).spacing([16.0, 3.0]).show(ui, |ui| {
            for f in files {
                let whole = sanitize_inline(&f.path, 200);
                let shown = middle_cut(&whole, most);
                let cut = shown != whole;
                let path = ui.add(egui::Label::new(mono(shown)).extend());
                if cut {
                    path.on_hover_text(whole);
                }
                values(ui, f, true);
                ui.end_row();
            }
        });
    }
}

fn missing_list(ui: &mut Ui, t: &Tokens, missing: &[MissingItem]) {
    egui::CollapsingHeader::new(format!("Missing data ({})", missing.len())).default_open(true).show(ui, |ui| {
        if missing.is_empty() {
            ui.label("Nothing is missing in this scope.");
        }
        for m in missing.iter().take(MISSING_SHOWN) {
            ui.horizontal_wrapped(|ui| {
                chip(ui, m.kind.label(), t.warn, true);
                ui.label(sanitize_inline(&m.detail, 200));
            });
        }
        if missing.len() > MISSING_SHOWN {
            dim(ui, t, format!("and {} more", missing.len() - MISSING_SHOWN));
        }
    });
}

impl View for ExportView {
    fn id(&self) -> ViewId {
        ViewId::Export
    }

    fn on_show(&mut self, ctx: &mut ViewCtx<'_>) {
        self.init(ctx);
        self.reload(ctx);
        self.mode = if Collected::from_state(ctx.state).has_selection() { Mode::Selected } else { Mode::Everything };
        self.session = None;
        self.outcome = None;
        // Re-read everything the first frame: the recordings may have changed since the last visit.
        self.started = None;
        self.wanted = None;
        if self.folders.value().is_none() {
            self.folders
                .start(&ctx.services.jobs, "export-folders", |_| Ok(resolve_folders(&|k| std::env::var(k).ok())));
        }
    }

    fn on_hide(&mut self, _ctx: &mut ViewCtx<'_>) {
        self.preview.cancel();
    }

    fn ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        self.init(ctx);
        self.poll(ui, ctx);
        let t = ctx.tokens();
        let collected = Collected::from_state(ctx.state);
        if self.mode == Mode::Selected && !collected.has_selection() {
            self.mode = Mode::Everything;
        }
        let narrowed = self.mode == Mode::Selected && collected.selection().is_some();
        self.chooser_ui(ui, ctx);
        egui::ScrollArea::vertical().id_salt("export-page").auto_shrink([false, false]).show(ui, |ui| {
            let wide = ui.available_width() >= TWO_COLUMNS_FROM;
            ui.set_max_width(ui.available_width().min(if wide { TWO_COLUMNS_MAX } else { PAGE_MAX }));
            ui.add_space(theme::SPACE);
            page_header(ui, &t, "Export", "Write recordings as Markdown files, on this computer only.", |_| {});
            ui.add_space(theme::SPACE);
            if wide {
                ui.columns(2, |cols| {
                    let left = egui::Layout::top_down(egui::Align::Min);
                    cols[0].with_layout(left, |ui| self.steps(ui, ctx, &t, &collected, narrowed));
                    cols[1].with_layout(left, |ui| self.results(ui, ctx, &t));
                });
            } else {
                self.steps(ui, ctx, &t, &collected, narrowed);
                ui.add_space(theme::SPACE);
                self.results(ui, ctx, &t);
            }
            ui.add_space(theme::SPACE * 2.0);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| (*v).to_string())
    }

    #[test]
    fn destinations_must_be_full_clean_paths() {
        let home = Path::new("/home/u");
        assert_eq!(validate_destination("/tmp/x", None).unwrap(), PathBuf::from("/tmp/x"));
        assert_eq!(validate_destination("~/out", Some(home)).unwrap(), PathBuf::from("/home/u/out"));
        assert!(validate_destination("~/out", None).is_err());
        for bad in ["", "   ", "relative/dir", "/tmp/../etc", "/tmp/./x", "/", "/tmp/a\u{1b}b", "/tmp/a\0b"] {
            assert!(validate_destination(bad, Some(home)).is_err(), "{bad:?}");
        }
        assert!(validate_destination(&format!("/{}", "a".repeat(5000)), None).is_err());
    }

    #[test]
    fn the_folders_come_from_the_environment_then_user_dirs_then_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(
            cfg.join("user-dirs.dirs"),
            "# comment\nXDG_DOCUMENTS_DIR=\"$HOME/Papers\"\nXDG_DOWNLOAD_DIR=\"relative/ignored\"\n",
        )
        .unwrap();
        let home = dir.path().join("h");
        let (h, c) = (home.to_string_lossy().into_owned(), cfg.to_string_lossy().into_owned());
        let f = read_folders(&env(&[("HOME", &h), ("XDG_CONFIG_HOME", &c)]));
        assert_eq!(f.documents, Some(home.join("Papers")));
        assert_eq!(f.downloads, Some(home.join("Downloads")), "a relative entry is ignored");
        assert_eq!(f.home, Some(home.clone()));
        let f = read_folders(&env(&[("HOME", &h), ("XDG_CONFIG_HOME", &c), ("XDG_DOCUMENTS_DIR", "/srv/docs")]));
        assert_eq!(f.documents, Some(PathBuf::from("/srv/docs")));
        assert_eq!(read_folders(&env(&[])), Folders::default(), "no HOME: no guesses");
        assert_eq!(Folders::default().base(), None);
    }

    #[test]
    fn only_folders_that_exist_survive_resolving_and_base_never_stats() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("h");
        std::fs::create_dir_all(home.join("Downloads")).unwrap();
        let h = home.to_string_lossy().into_owned();
        let f = resolve_folders(&env(&[("HOME", &h), ("XDG_CONFIG_HOME", &h)]));
        assert_eq!(f.documents, None, "no Documents folder on disk");
        assert_eq!(f.downloads, Some(home.join("Downloads")));
        assert_eq!(f.base(), Some(home.join("Downloads").as_path()));
        // base() is pure: a path that cannot exist is still returned as is
        let ghost = Folders { documents: Some(PathBuf::from("/nonexistent-hyp/doc")), ..Folders::default() };
        assert_eq!(ghost.base(), Some(Path::new("/nonexistent-hyp/doc")));
    }

    #[test]
    fn the_chooser_lists_visible_sub_folders_and_falls_back_to_the_nearest_existing_parent() {
        let dir = tempfile::tempdir().unwrap();
        for d in ["beta", "Alpha", ".hidden"] {
            std::fs::create_dir(dir.path().join(d)).unwrap();
        }
        std::fs::write(dir.path().join("file.txt"), b"x").unwrap();
        let l = list_subdirs(dir.path()).unwrap();
        assert_eq!(l.subdirs, ["Alpha", "beta"], "sorted, no files, no hidden folders");
        assert!(!l.truncated);
        let missing = dir.path().join("beta").join("not").join("yet");
        assert_eq!(list_subdirs(&missing).unwrap().dir, dir.path().join("beta"));
    }

    #[test]
    fn the_stamp_is_a_file_name_safe_utc_time() {
        assert_eq!(stamp(1_797_735_600_000), "20261220-030000");
    }

    #[test]
    fn only_the_folders_an_export_would_create_are_listed() {
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("a").join("b");
        assert_eq!(missing_dirs(&deep), vec![deep.clone(), dir.path().join("a")]);
        assert!(missing_dirs(dir.path()).is_empty());
    }
}

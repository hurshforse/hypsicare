//! The Privacy section: the redaction policy and a live before/after preview made by the real
//! [`hypsicare_core::Redactor`].

use super::form::split_names;
use super::{SettingsView, card, form_row, note_line};
use crate::privacy::PrivacyPolicy;
use crate::theme::Tokens;
use crate::views::ViewCtx;
use crate::widgets::reading::describe_state;
use crate::widgets::{DataState, StateHints, caption, primary_button, section_heading, state_label};
use egui::text::{LayoutJob, TextFormat};
use egui::{Button, Color32, FontId, RichText, TextEdit, Ui};
use hypsicare_core::{IpPolicy, RedactionContext};

/// Longest sample text the preview works on (characters). The redactor is linear, but the preview runs on
/// the UI thread.
const SAMPLE_LIMIT: usize = 6_000;

/// The comma-separated name lists as typed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct NameFields {
    pub hosts: String,
    pub users: String,
    pub ssids: String,
}

impl NameFields {
    pub(super) fn from_policy(p: &PrivacyPolicy) -> Self {
        Self { hosts: p.hostnames.join(", "), users: p.usernames.join(", "), ssids: p.ssids.join(", ") }
    }

    fn apply(&self, p: &mut PrivacyPolicy) {
        p.hostnames = split_names(&self.hosts);
        p.usernames = split_names(&self.users);
        p.ssids = split_names(&self.ssids);
    }
}

/// The result of redacting the sample under the current policy.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Preview {
    /// What the preview was made from; a different key means it is stale.
    key: String,
    /// The redacted text.
    pub after: String,
    /// `(category label, replacements, distinct values)` for the non-empty categories.
    pub rows: Vec<(&'static str, u64, u64)>,
    /// All replacements.
    pub total: u64,
}

/// Redacts `sample` under `policy` and `identity`.
pub(super) fn make_preview(policy: &PrivacyPolicy, identity: &RedactionContext, sample: &str) -> Preview {
    let sample: String = sample.chars().take(SAMPLE_LIMIT).collect();
    let r = policy.redactor(identity);
    let after = r.redact(&sample).into_owned();
    let counts = r.counts();
    Preview {
        key: preview_key(policy, identity, &sample),
        after,
        rows: counts.rows().into_iter().map(|(c, n, u)| (c.label(), n, u)).collect(),
        total: counts.total(),
    }
}

fn preview_key(policy: &PrivacyPolicy, identity: &RedactionContext, sample: &str) -> String {
    format!("{policy:?}|{identity:?}|{sample}")
}

/// The text the preview starts with: log-like lines that contain what the redactor knows about, built
/// from this machine's own names so the preview shows what would really be replaced.
pub(super) fn default_sample(id: &RedactionContext) -> String {
    let host = id.hostnames.first().map_or("workstation", String::as_str);
    let user = id.usernames.first().map_or("robin", String::as_str);
    let home = id.home_dirs.first().cloned().unwrap_or_else(|| format!("/home/{user}"));
    let ssid = id.ssids.first().map_or("HomeNet-5G", String::as_str);
    format!(
        "Dec 20 03:00:01 {host} kernel: eth0: link up, MAC 52:54:00:12:34:56\n\
         Dec 20 03:00:02 {host} NetworkManager[812]: <info> connected to \"{ssid}\", address 192.168.1.20, gateway 192.168.1.1, public 203.0.113.9\n\
         Dec 20 03:00:09 {host} sshd[4411]: Accepted publickey for {user} from 198.51.100.23\n\
         Dec 20 03:01:12 {host} app[977]: opened {home}/.config/hypsicare/config.toml for {user}@example.org\n\
         Dec 20 03:01:15 {host} app[977]: api_key=0123456789abcdef0123 machine-id 4f1a7c3e9b2d4c58a6e0d1b3c5f79a82"
    )
}

/// `text` with every `<...>` placeholder in the accent colour.
fn highlighted(text: &str, normal: Color32, accent: Color32, font: &FontId) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.wrap.max_width = f32::INFINITY;
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        let Some(len) = rest[start..].find('>') else { break };
        let end = start + len + 1;
        let token = &rest[start..end];
        // a placeholder is short and holds no spaces; anything else is ordinary text such as "<info>"
        if token.len() <= 24 && !token.contains(' ') && token.contains('-') {
            job.append(&rest[..start], 0.0, TextFormat::simple(font.clone(), normal));
            job.append(token, 0.0, TextFormat::simple(font.clone(), accent));
        } else {
            job.append(&rest[..end], 0.0, TextFormat::simple(font.clone(), normal));
        }
        rest = &rest[end..];
    }
    job.append(rest, 0.0, TextFormat::simple(font.clone(), normal));
    job
}

impl SettingsView {
    pub(super) fn privacy_ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens) {
        let mut policy = self.privacy.clone();
        let mut names = self.names.clone();
        card(ui, t, |ui| {
            section_heading(ui, "Redaction policy");
            ui.label("Exports and Copy as Markdown go through the redactor with this policy first.");
            let gap = policy.mcp_gap();
            if gap.is_empty() {
                caption(
                    ui,
                    "AI clients get the same removal: hypsicare-mcp removes this machine's names and every address except loopback.",
                );
            } else {
                ui.add(egui::Label::new(RichText::new(crate::privacy::MCP_LIMITATION).color(t.warn)).wrap());
            }
            ui.add_space(4.0);
            ui.label(RichText::new("IP addresses").color(t.text_dim));
            ui.radio_value(&mut policy.ip, IpPolicy::MaskAll, "Mask every address except loopback (default)");
            ui.radio_value(
                &mut policy.ip,
                IpPolicy::KeepNonPublic,
                "Mask public addresses only; keep private and link-local ones readable",
            );
            ui.add_space(4.0);
            ui.label(RichText::new("Always remove these names").color(t.text_dim));
            caption(
                ui,
                "Separated by commas. This machine's own host name, user name and home folder are removed without being listed.",
            );
            for (label, text) in
                [("Host names", &mut names.hosts), ("User names", &mut names.users), ("Wi-Fi names", &mut names.ssids)]
            {
                form_row(ui, t, label, |ui, id| {
                    let width = ui.available_width().min(360.0);
                    ui.add(TextEdit::singleline(text).desired_width(width).id_salt(("settings-names", label)))
                        .labelled_by(id);
                });
            }
            names.apply(&mut policy);
            ui.add_space(4.0);
            let dirty = policy != self.privacy_saved;
            // what is shown is not what the file holds, also when the user has edited nothing
            let unsaved = dirty || self.privacy_problem.is_some();
            let writable = Self::privacy_can_write(ctx);
            ui.horizontal_wrapped(|ui| {
                let can = unsaved && writable && !self.privacy_save.is_loading();
                let save = if can {
                    primary_button(ui, t, "Save policy")
                } else {
                    ui.add_enabled(false, Button::new("Save policy"))
                };
                if save
                    .on_disabled_hover_text(if writable {
                        "Nothing has changed."
                    } else {
                        "Settings are not saved in this mode."
                    })
                    .clicked()
                {
                    let p = self.provider(ctx);
                    let (paths, pol) = (ctx.state.paths.clone(), policy.clone());
                    self.privacy_note = None;
                    self.privacy_pending = Some(pol.clone());
                    self.privacy_save
                        .start(&ctx.services.jobs, "settings-save-privacy", move |_| p.save_privacy(&paths, &pol));
                }
                if ui.add_enabled(dirty, Button::new("Revert")).clicked() {
                    policy = self.privacy_saved.clone();
                    names = NameFields::from_policy(&policy);
                }
            });
            if dirty {
                let text = "You have unsaved changes; exports still use the saved policy.";
                ui.add(egui::Label::new(RichText::new(text).color(t.warn)).wrap());
            }
            if !writable {
                caption(ui, "Saving is off: settings are not saved in this mode.");
            }
            if let Some((ok, text)) = &self.privacy_note {
                note_line(ui, t, *ok, text);
            }
            if let Some(n) = &self.privacy_problem {
                note_line(ui, t, false, n);
            }
        });
        self.privacy = policy;
        self.names = names;

        ui.add_space(8.0);
        let identity = self.identity.value().cloned().unwrap_or_default();
        if !self.sample_touched && self.identity.value().is_some() {
            let d = default_sample(&identity);
            if self.sample != d {
                self.sample = d;
            }
        }
        if self.sample.is_empty() && !self.sample_touched {
            self.sample = default_sample(&identity);
        }
        card(ui, t, |ui| {
            section_heading(ui, "Preview");
            caption(ui, "Edit the text under Before; After shows what would be sent.");
            if self.identity.is_loading() {
                state_label(ui, &describe_state(DataState::Waiting, None, &StateHints::thing("this machine's names")));
            }
            let font = egui::TextStyle::Monospace.resolve(ui.style());
            // side by side only where both texts stay readable
            let columns = if ui.available_width() < 700.0 { 1 } else { 2 };
            ui.columns(columns, |cols| {
                let before = cols[0].label(RichText::new("Before").color(t.text_dim));
                let r = cols[0]
                    .add(
                        TextEdit::multiline(&mut self.sample)
                            .desired_rows(8)
                            .desired_width(f32::INFINITY)
                            .font(egui::TextStyle::Monospace)
                            .id_salt("settings-sample"),
                    )
                    .labelled_by(before.id);
                if r.changed() {
                    self.sample_touched = true;
                }
                let right = columns - 1;
                if columns == 1 {
                    cols[0].add_space(crate::theme::SPACE);
                }
                cols[right].label(RichText::new("After").color(t.text_dim));
                let key =
                    preview_key(&self.privacy, &identity, &self.sample.chars().take(SAMPLE_LIMIT).collect::<String>());
                if self.preview.as_ref().is_none_or(|p| p.key != key) {
                    self.preview = Some(make_preview(&self.privacy, &identity, &self.sample));
                }
                if let Some(p) = &self.preview {
                    egui::Frame::new().fill(t.bg_window).inner_margin(egui::Margin::same(6)).corner_radius(4).show(
                        &mut cols[right],
                        |ui| {
                            // columns justify their text, which would stretch the monospace lines
                            ui.set_min_width(ui.available_width());
                            egui::ScrollArea::both()
                                .id_salt("settings-after")
                                .max_height(400.0)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                                        ui.add(
                                            egui::Label::new(highlighted(&p.after, t.text, t.accent, &font))
                                                .selectable(true),
                                        );
                                    });
                                });
                        },
                    );
                }
            });
            if let Some(p) = &self.preview {
                ui.add_space(4.0);
                if p.rows.is_empty() {
                    caption(ui, "Nothing in this text needed to be replaced.");
                } else {
                    ui.horizontal_wrapped(|ui| {
                        // lines of text, not rows of controls
                        ui.spacing_mut().interact_size.y = 0.0;
                        ui.label(RichText::new(format!("{} replacements:", p.total)).color(t.text_dim));
                        for (label, n, u) in &p.rows {
                            // one piece: a line breaks between two categories, not inside one
                            ui.add(egui::Label::new(format!("{label} {n} ({u} distinct)")).extend());
                        }
                    });
                }
                caption(
                    ui,
                    "Inside one export the same value always becomes the same placeholder, so a story can still be followed.",
                );
            }
            if !self.sample.is_empty() && ui.button("Reset sample text").clicked() {
                self.sample_touched = false;
                self.sample = default_sample(&identity);
            }
        });
    }

    fn privacy_can_write(ctx: &ViewCtx<'_>) -> bool {
        ctx.state.synthetic || (ctx.state.persist_settings && !ctx.state.settings.file_protected)
    }
}

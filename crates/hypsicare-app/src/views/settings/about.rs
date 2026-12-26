//! The About section: version, licence, credits and third-party notices.

use super::{SettingsView, card};
use crate::app::LOGO_PNG;
use crate::theme::Tokens;
use crate::views::ViewCtx;
use crate::widgets::reading::describe_state;
use crate::widgets::{DataState, StateHints, caption, section_heading, state_label};
use egui::{RichText, Ui};

/// The version of this program.
pub(super) const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The licence notice (GPL section "How to Apply These Terms").
pub(super) const LICENCE_NOTICE: &str = "This program is free software: you can redistribute it and/or modify it under the terms of the GNU General Public License as published by the Free Software Foundation, either version 3 of the License, or (at your option) any later version.\n\nThis program is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU General Public License for more details.";

/// Where the licence can be read.
const LICENCE_URL: &str = "https://www.gnu.org/licenses/gpl-3.0.html";

/// Shown when no notices file is bundled.
pub(super) const NO_NOTICES: &str = "No third-party notices file is bundled with this build. Packaged builds ship THIRD-PARTY-NOTICES.md next to the program or in /usr/share/doc/hypsicare/, and its text appears here.";

fn decode_logo(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let img = image::load_from_memory_with_format(LOGO_PNG, image::ImageFormat::Png).ok()?.to_rgba8();
    let size = [usize::try_from(img.width()).ok()?, usize::try_from(img.height()).ok()?];
    let color = egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw());
    Some(ctx.load_texture("settings-about-logo", color, egui::TextureOptions::LINEAR))
}

impl SettingsView {
    pub(super) fn about_ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens) {
        if self.logo.is_none() {
            self.logo = decode_logo(ui.ctx());
        }
        let recorder_version = ctx.services.recorder.detail().map(|d| d.version);
        card(ui, t, |ui| {
            // the logo beside the text, or above it where the text would get too narrow
            let row = if ui.available_width() < 420.0 {
                egui::Layout::top_down(egui::Align::Min)
            } else {
                egui::Layout::left_to_right(egui::Align::Min)
            };
            ui.with_layout(row, |ui| {
                if let Some(logo) = &self.logo {
                    ui.add(egui::Image::new(logo).fit_to_exact_size(egui::vec2(72.0, 72.0)));
                }
                ui.vertical(|ui| {
                    ui.label(RichText::new("Hypsicare").heading());
                    ui.label(RichText::new(format!("Version {VERSION}")).monospace());
                    ui.label("Monitoring, recording, stress tests and a GPU benchmark (Hypsi Bench) for Linux.");
                    ui.label("Licence: GPL-3.0-or-later");
                });
            });
            ui.add_space(6.0);
            egui::Grid::new("about-components").num_columns(2).spacing([16.0, 3.0]).show(ui, |ui| {
                ui.label(RichText::new("Application").color(t.text_dim));
                ui.label(RichText::new(VERSION).monospace());
                ui.end_row();
                ui.label(RichText::new("Recorder").color(t.text_dim));
                match &recorder_version {
                    Some(v) => {
                        ui.label(RichText::new(v).monospace());
                    }
                    None => {
                        state_label(
                            ui,
                            &describe_state(
                                DataState::Waiting,
                                Some("the recorder process is not running"),
                                &StateHints::thing("the recorder version"),
                            ),
                        );
                    }
                }
                ui.end_row();
            });
        });
        ui.add_space(8.0);
        card(ui, t, |ui| {
            section_heading(ui, "Licence");
            ui.add(egui::Label::new(LICENCE_NOTICE).wrap());
            ui.add_space(4.0);
            caption(ui, format!("The full text is in the LICENSE file of the source and at {LICENCE_URL}."));
            if ui.button("Copy address").clicked() {
                ui.ctx().copy_text(LICENCE_URL.to_string());
                ctx.toast_ok("Address copied");
            }
        });
        ui.add_space(8.0);
        card(ui, t, |ui| {
            section_heading(ui, "Credits");
            ui.label("Logo artwork by the project owner.");
            ui.label(
                "The interface palette follows the logo: deep navy, feather green, cream and the amber of the bandage.",
            );
        });
        ui.add_space(8.0);
        card(ui, t, |ui| {
            section_heading(ui, "Third-party notices");
            match self.notices.value() {
                Some(Some(text)) => {
                    let bar = egui::scroll_area::ScrollBarVisibility::AlwaysVisible;
                    let notices = egui::ScrollArea::vertical().id_salt("notices").scroll_bar_visibility(bar);
                    notices.max_height(220.0).auto_shrink([false, true]).show(ui, |ui| {
                        ui.add(
                            egui::Label::new(RichText::new(text).monospace().size(crate::theme::SIZE_CAPTION + 0.5))
                                .wrap(),
                        );
                    });
                }
                Some(None) => {
                    ui.add(egui::Label::new(RichText::new(NO_NOTICES).color(t.text_dim)).wrap());
                }
                None => {
                    state_label(ui, &describe_state(DataState::Waiting, None, &StateHints::thing("the notices")));
                }
            }
        });
    }
}

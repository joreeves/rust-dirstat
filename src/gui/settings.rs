//! The Settings dialog, and keeping what the window remembers up to date.

use eframe::egui::{self, DragValue, RichText};

use super::{App, columns, tree_view};
use crate::scan::{self, MAX_THREADS, Method, mft};
use crate::settings::{Layout, Settings, THEMES};
use crate::update;

/// The size of the window the first time, and the smallest it gets.
const DEFAULT_WINDOW: [f32; 2] = [1280.0, 840.0];
const MIN_WINDOW: [f32; 2] = [720.0, 480.0];

/// A window of the size it had last time. (Where it was isn't remembered: that could be on a
/// monitor that is gone.)
pub(super) fn sized_window(layout: &Layout) -> egui::ViewportBuilder {
    let [width, height] = layout.window.unwrap_or(DEFAULT_WINDOW);
    egui::ViewportBuilder::default()
        .with_inner_size([width.max(MIN_WINDOW[0]), height.max(MIN_WINDOW[1])])
        .with_min_inner_size(MIN_WINDOW)
        .with_maximized(layout.maximized)
}

/// The Settings dialog, while it is open.
#[derive(Default)]
pub(super) struct SettingsDialog {
    /// Something in it has been changed and not saved yet.
    changed: bool,
}

impl App {
    /// Applies the settings that the window starts with.
    pub(super) fn apply_settings(&self, ctx: &egui::Context) {
        let Settings { theme, layout, .. } = &self.store.settings;
        ctx.set_theme(*theme);
        for table in columns::TABLES {
            if let Some(widths) = layout.columns.get(table) {
                let mut widths = widths.clone();
                if table == "tree" && widths.len() + 1 == tree_view::COLUMNS.len() {
                    // From before there was this column. The others keep their widths.
                    widths.insert(tree_view::ON_DISK_COLUMN, tree_view::COLUMNS[tree_view::ON_DISK_COLUMN].0);
                }
                columns::set_widths(ctx, table, widths);
            }
        }
    }

    /// Whether to look for a newer release when the window opens.
    pub(super) fn checks_for_updates(&self) -> bool {
        self.store.settings.check_for_updates && !update::disabled()
    }

    /// Takes note of how the window is laid out. It is saved when the window closes.
    pub(super) fn note_layout(&mut self, ctx: &egui::Context) {
        let layout = &mut self.store.settings.layout;
        let (maximized, fullscreen) = ctx.input(|i| (i.viewport().maximized == Some(true), i.viewport().fullscreen == Some(true)));
        layout.maximized = maximized;
        if !maximized && !fullscreen {
            // The size that the window would have at a zoom of 100%, which it starts with.
            let size = ctx.viewport_rect().size() * ctx.zoom_factor();
            layout.window = Some(size.into());
        }
        for table in columns::TABLES {
            if let Some(widths) = columns::widths(ctx, table) {
                layout.columns.insert(table.into(), widths);
            }
        }
    }

    pub(super) fn save_settings(&mut self) {
        if let Err(e) = self.store.save() {
            self.error(format!("Could not save the settings: {e}"));
        }
    }

    pub(super) fn settings_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &mut self.settings_dialog else { return };
        let settings = &mut self.store.settings;
        let before = settings.clone();
        let mut close = false;
        let modal = egui::Modal::new(egui::Id::unique("settings-dialog")).show(ctx, |ui| {
            ui.set_width(520.0);
            ui.heading("Settings");
            ui.add_space(10.0);
            egui::Grid::new("settings").num_columns(2).spacing([16.0, 12.0]).show(ui, |ui| {
                ui.label("Scan threads:");
                ui.horizontal(|ui| threads(ui, &mut settings.threads));
                ui.end_row();
                ui.label("");
                let [local, network] = [false, true].map(scan::automatic_threads);
                let automatic = format!("Automatic is {local} for a local disk and {network} for a network drive.");
                ui.label(RichText::new(format!("{automatic}\nA change counts from the next scan.")).weak());
                ui.end_row();

                ui.label("Theme:");
                ui.horizontal(|ui| {
                    for theme in THEMES {
                        let name = match theme {
                            egui::ThemePreference::System => "Same as the system",
                            egui::ThemePreference::Light => "Light",
                            egui::ThemePreference::Dark => "Dark",
                        };
                        ui.radio_value(&mut settings.theme, theme, name);
                    }
                });
                ui.end_row();

                ui.label("Updates:");
                ui.vertical(|ui| {
                    let mut check = settings.check_for_updates && !update::disabled();
                    let text = "Check for updates when the window opens";
                    if ui.add_enabled(!update::disabled(), egui::Checkbox::new(&mut check, text)).changed() {
                        settings.check_for_updates = check;
                    }
                    if update::disabled() {
                        ui.label(RichText::new(format!("Turned off by the environment variable {}.", update::OPT_OUT_ENV)).weak());
                    }
                });
                ui.end_row();
            });
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if ui.button("Close").clicked() {
                    close = true;
                }
                if ui.button("Restore defaults").on_hover_text("Put these settings back as they were at first").clicked() {
                    let Settings { threads, check_for_updates, theme, method: _, measure: _, layout: _ } = Settings::default();
                    (settings.threads, settings.check_for_updates, settings.theme) = (threads, check_for_updates, theme);
                }
            });
        });
        close |= modal.should_close();
        if settings.theme != before.theme {
            ctx.set_theme(settings.theme);
        }
        dialog.changed |= *settings != before;
        // A number that is being dragged changes with every frame: only the last one counts.
        let save = dialog.changed && (close || !ctx.input(|i| i.pointer.any_down()));
        if save {
            dialog.changed = false;
        }
        if close {
            self.settings_dialog = None;
        }
        if save {
            self.save_settings();
        }
    }
}

/// The choice between a number of threads that suits the disk (`None`) and one of the user's own.
fn threads(ui: &mut egui::Ui, threads: &mut Option<usize>) {
    if ui.radio(threads.is_none(), "Automatic").clicked() {
        *threads = None;
    }
    let mut number = threads.unwrap_or(scan::automatic_threads(false));
    if ui.radio(threads.is_some(), "Always").clicked() {
        *threads = Some(number);
    }
    if ui.add_enabled(threads.is_some(), DragValue::new(&mut number).range(1..=MAX_THREADS)).changed() {
        *threads = Some(number);
    }
}

/// The scan method to start with when `chosen` is the one from last time. The MFT alone would
/// make every scan fail where it can't be read.
pub(super) fn usable_method(chosen: Method, elevated: bool) -> Method {
    if chosen == Method::Mft && !(elevated && mft::SUPPORTED) { Method::Auto } else { chosen }
}

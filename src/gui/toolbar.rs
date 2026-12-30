//! The toolbar at the top of the window and the status bar at the bottom.

use std::time::Duration;

use eframe::egui::{self, Align, Button, Layout, RichText, TextStyle, TextWrapMode, WidgetText};

use super::actions::{Action, ExportFormat};
use super::{App, ERROR_COLOR, WARNING_COLOR};
use crate::diff::Side;
use crate::model::Measure;
use crate::scan::{Method, mft};
use crate::util::{format_count, format_size, format_sizes};

/// The least width of the lists in the toolbar. They take more if what is chosen needs it. Everything
/// has to fit in one row in a window of the size it has at first.
const COMBO_WIDTH: f32 = 50.0;

impl App {
    pub(super) fn toolbar(&self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        ui.horizontal_wrapped(|ui| {
            let idle = !self.busy();
            let current = self.current();
            let ready = idle && current.is_some();
            if ui.add_enabled(idle, Button::new("📂 Open folder…")).clicked() {
                actions.push(Action::ChooseFolder);
            }
            ui.add_enabled_ui(idle, |ui| {
                // Stays open while drives are ticked; closes when a scan starts.
                let config = egui::containers::menu::MenuConfig::new()
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
                egui::containers::menu::MenuButton::new("💽 Drives").config(config).ui(ui, |ui| {
                    ui.label(RichText::new("Tick the drives to scan, then click Scan selected drives.").weak());
                    ui.add_space(4.0);
                    for d in &self.drives {
                        // Clicking the row only (un)ticks it; scans start from the buttons below.
                        let mut ticked = self.selected_drives.contains(&d.root);
                        let label = format!(
                            "{}   {} free of {}   {}",
                            d.root.display(),
                            format_size(d.free),
                            format_size(d.total),
                            d.filesystem
                        );
                        if ui.checkbox(&mut ticked, label).changed() {
                            actions.push(Action::ToggleDrive(d.root.clone()));
                        }
                    }
                    ui.separator();
                    if self.multi_drive_buttons(ui, actions) {
                        ui.close();
                    }
                });
            });
            if ui.add_enabled(idle, Button::new("↔ Compare…")).on_hover_text("Compare two drives or folders").clicked() {
                actions.push(Action::OpenCompare);
            }
            ui.separator();
            if ui.add_enabled(ready, Button::new("⟳ Rescan")).on_hover_text("Scan the same location again").clicked() {
                actions.push(Action::RescanAll);
            }
            let can_go_up = current.is_some_and(|(t, v)| v.selected.is_some_and(|s| t.node(s).parent.is_some()));
            if ui.add_enabled(can_go_up, Button::new("⬆ Up")).on_hover_text("Select the parent folder").clicked() {
                actions.push(Action::SelectParent);
            }
            let zoomed = current.is_some_and(|(t, v)| v.zoom != t.root());
            if ui.add_enabled(zoomed, Button::new("🔍 Zoom out")).on_hover_text("Show the parent folder in the treemap").clicked() {
                actions.push(Action::ZoomOut);
            }
            ui.add_enabled_ui(idle, |ui| {
                ui.menu_button("💾 Save", |ui| {
                    let mut item = |ui: &mut egui::Ui, enabled: bool, label: &str, action: Action| {
                        if ui.add_enabled(enabled, Button::new(label)).clicked() {
                            actions.push(action);
                            ui.close();
                        }
                    };
                    item(ui, self.loaded.is_some(), "Save scan…", Action::SaveScan);
                    item(ui, true, "Open saved scan…", Action::OpenSaved);
                    ui.separator();
                    if self.compared.is_some() {
                        item(ui, true, "Export as CSV (one row per difference)…", Action::Export(ExportFormat::Csv));
                        return;
                    }
                    item(ui, ready, "Export as CSV (one row per file and folder)…", Action::Export(ExportFormat::Csv));
                    item(ui, ready, "Export as JSON (nested tree)…", Action::Export(ExportFormat::Json));
                });
            });
            ui.separator();
            if ui.button("⚙ Settings").clicked() {
                actions.push(Action::OpenSettings);
            }
            ui.separator();
            ui.label("Measure by:");
            // (A comparison always goes by the size: that's how it tells whether files differ.)
            ui.add_enabled_ui(self.compared.is_none(), |ui| {
                let measure = self.store.settings.measure;
                egui::ComboBox::from_id_salt("measure").width(COMBO_WIDTH).selected_text(measure.label()).show_ui(ui, |ui| {
                    for (m, hint) in [
                        (Measure::Size, "How much is in the files"),
                        (Measure::Disk, "How much of the disk the files take up"),
                    ] {
                        if ui.selectable_label(measure == m, m.label()).on_hover_text(hint).clicked() {
                            actions.push(Action::MeasureBy(m));
                        }
                    }
                });
            });
            if !mft::SUPPORTED {
                return; // Only one way to scan.
            }
            ui.label("Scan with:");
            ui.add_enabled_ui(idle, |ui| {
                egui::ComboBox::from_id_salt("method").width(COMBO_WIDTH).selected_text(self.method.to_string()).show_ui(ui, |ui| {
                    for (m, hint) in [
                        (Method::Auto, "MFT when possible, otherwise folder walk"),
                        (Method::Mft, "Read the NTFS Master File Table (administrator)"),
                        (Method::Walk, "Walk folders (works everywhere)"),
                    ] {
                        if ui.selectable_label(self.method == m, m.to_string()).on_hover_text(hint).clicked() {
                            actions.push(Action::SetMethod(m));
                        }
                    }
                });
            });
            if !self.elevated
                && ui.button("🛡 Restart as administrator").on_hover_text("Enables the fast NTFS MFT scan").clicked()
            {
                actions.push(Action::Elevate);
            }
        });
    }

    /// The status bar. The right end comes first, so that whatever a scan is called there is
    /// always room for messages and the update button. The rest gets what is left.
    pub(super) fn status_bar(&self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let user = match (self.elevated, cfg!(windows)) {
                    (true, true) => "Administrator",
                    (true, false) => "root",
                    (false, _) => "Standard user",
                };
                ui.label(RichText::new(user).weak());
                if let Some(release) = &self.update {
                    ui.separator();
                    self.update_notice(ui, release, actions);
                }
                if let Some(m) = &self.message
                    && m.at.elapsed() < Duration::from_secs(15)
                {
                    ui.separator();
                    let color = if m.error { ERROR_COLOR } else { ui.visuals().text_color() };
                    short_label(ui, RichText::new(&m.text).color(color), ui.available_width() * 0.5);
                    ui.add_space(8.0);
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| self.totals(ui));
            });
        });
    }

    /// What is on screen: its totals, and the selected item.
    fn totals(&self, ui: &mut egui::Ui) {
        if let Some(l) = &self.loaded {
            let t = &l.tree;
            let root = t.node(t.root());
            let totals = format!("{}  •  {} files  •  {} folders", format_sizes(root.sizes()), format_count(root.files), format_count(root.dirs));
            if l.view.scanning {
                ui.label(format!("{totals}  •  so far"));
            } else {
                let how = format!("{} in {:.1} s", t.info.method, t.info.elapsed.as_secs_f64());
                match &t.info.file {
                    Some(file) => ui
                        .label(format!("{totals}  •  saved scan, made {}", t.info.ago()))
                        .on_hover_text(format!("{}\nScanned with {how}", file.display())),
                    None => ui.label(format!("{totals}  •  {how}")),
                };
            }
            unreadable_label(ui, t.info.unreadable);
            if let Some(sel) = l.view.selected.filter(|&s| t.is_reachable(s)) {
                ui.separator();
                let n = t.node(sel);
                let which = if t.measure() == Measure::Disk { " on disk" } else { "" };
                path_label(ui, t.path_or_name(sel), format!("({}{which})", format_size(n.weight)));
            }
        } else if let Some(c) = &self.compared {
            let d = &c.diff;
            let (lm, rm) = (d.left.source(), d.right.source());
            let method = if lm == rm { lm.to_string() } else { format!("{lm} + {rm}") };
            ui.label(format!(
                "Left {}  •  Right {}  •  {} differences  •  {} in {:.1} s",
                format_size(d.left.size),
                format_size(d.right.size),
                format_count(u64::from(d.changes())),
                method,
                d.elapsed.as_secs_f64()
            ));
            unreadable_label(ui, d.left.info.unreadable + d.right.info.unreadable);
            if let Some(sel) = c.view.selected {
                ui.separator();
                let e = d.entry(sel);
                let side = |s: Side| if e.on(s) { format_size(e.size(s)) } else { "—".to_owned() };
                path_label(ui, d.display_path(sel), format!("(left {}, right {})", side(Side::Left), side(Side::Right)));
            }
        }
    }
}

/// Warns that `folders` folders couldn't be read, if there are any.
fn unreadable_label(ui: &mut egui::Ui, folders: u64) {
    if folders > 0 {
        ui.label(RichText::new(format!("⚠ {} unreadable folders", format_count(folders))).color(WARNING_COLOR));
    }
}

/// A path and then `details`, which stay in view: a path that is too long for both is shortened.
fn path_label(ui: &mut egui::Ui, path: String, details: String) {
    let details = WidgetText::from(details).into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Body);
    short_label(ui, path, ui.available_width() - details.size().x - ui.spacing().item_spacing.x);
    ui.label(details);
}

/// A label on one line, at most `width` wide. Text that is longer ends in "…" and is shown in full
/// when the pointer is over it.
pub(super) fn short_label(ui: &mut egui::Ui, text: impl Into<WidgetText>, width: f32) {
    ui.scope(|ui| {
        ui.set_max_width(width.max(0.0));
        ui.add(egui::Label::new(text).truncate());
    });
}

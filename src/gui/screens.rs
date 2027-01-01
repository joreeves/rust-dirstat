//! What fills the window while there is no tree to show: the welcome screen and the progress of
//! a scan or comparison. Also the progress strip above a tree that is still growing.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use eframe::egui::{self, Button, ProgressBar, RichText};

use super::App;
use super::actions::Action;
use super::compare::CompareJob;
use super::open_job::OpenJob;
use super::scan_job::ScanJob;
use crate::scan::{Progress, mft};
use crate::util::{format_count, format_size, paths_label};

impl App {
    /// "Scan N selected drives" and "Scan all local drives" buttons. Returns true if a scan was
    /// requested.
    pub(super) fn multi_drive_buttons(&self, ui: &mut egui::Ui, actions: &mut Vec<Action>) -> bool {
        let mut started = false;
        ui.horizontal(|ui| {
            let selected: Vec<PathBuf> = self.selected_drives.iter().cloned().collect();
            let label = match selected.len() {
                0 => "Scan selected drives".to_string(),
                1 => "Scan 1 selected drive".to_string(),
                n => format!("Scan {n} selected drives"),
            };
            let hint = if selected.is_empty() { "Tick drives first".to_string() } else { paths_label(&selected) };
            if ui.add_enabled(!selected.is_empty(), Button::new(label)).on_hover_text(hint).clicked() {
                actions.push(Action::Scan(selected));
                started = true;
            }
            if ui.add_enabled(!self.drives.is_empty(), Button::new("Scan all local drives")).clicked() {
                actions.push(Action::Scan(self.drives.iter().map(|d| d.root.clone()).collect()));
                started = true;
            }
        });
        started
    }

    pub(super) fn welcome(&self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        // (A saved scan is being opened.)
        if self.busy() {
            ui.disable();
        }
        ui.vertical_centered(|ui| {
            ui.add_space(32.0);
            ui.label(RichText::new(crate::APP_NAME).size(34.0).strong());
            ui.label("See where your disk space goes. Select one or more drives and click Scan, or open a folder or a saved scan.");
            ui.add_space(24.0);
            ui.allocate_ui(egui::vec2(600.0, 0.0), |ui| {
                // Drive letters fit a small button; folders like /home need more room.
                let letters = self.drives.iter().all(|d| d.root.as_os_str().len() <= 3);
                let (button_width, bar_width) = if letters { (84.0, 440.0) } else { (180.0, 344.0) };
                for d in &self.drives {
                    let used = d.total.saturating_sub(d.free);
                    let frac = if d.total == 0 { 0.0 } else { used as f32 / d.total as f32 };
                    ui.horizontal(|ui| {
                        // The checkbox and the drive button both just (un)select the drive.
                        let mut ticked = self.selected_drives.contains(&d.root);
                        let tick = ui.checkbox(&mut ticked, "");
                        let label = RichText::new(drive_label(&d.root)).size(18.0).strong();
                        let button = ui
                            .add_sized([button_width, 40.0], Button::new(label).selected(ticked).truncate())
                            .on_hover_text(d.root.display().to_string());
                        if tick.changed() || button.clicked() {
                            actions.push(Action::ToggleDrive(d.root.clone()));
                        }
                        ui.vertical(|ui| {
                            ui.label(format!(
                                "{}  •  {} used of {}  •  {} free",
                                if d.filesystem.is_empty() { "?" } else { &d.filesystem },
                                format_size(used),
                                format_size(d.total),
                                format_size(d.free)
                            ));
                            ui.add(ProgressBar::new(frac).desired_width(bar_width).desired_height(10.0));
                        });
                    });
                    ui.add_space(8.0);
                }
                if self.drives.is_empty() && self.drives_task.is_some() {
                    ui.weak("Looking for drives…");
                }
                ui.add_space(4.0);
                self.multi_drive_buttons(ui, actions);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add_sized([150.0, 32.0], Button::new("📂 Open folder…")).clicked() {
                        actions.push(Action::ChooseFolder);
                    }
                    if ui.add_sized([170.0, 32.0], Button::new("💾 Open saved scan…")).clicked() {
                        actions.push(Action::OpenSaved);
                    }
                    let compare = ui.add_sized([250.0, 32.0], Button::new("↔ Compare two drives or folders…"));
                    if compare.on_hover_text("See what differs between two locations, e.g. a disk and its backup").clicked() {
                        actions.push(Action::OpenCompare);
                    }
                });
                if !self.elevated && mft::SUPPORTED {
                    ui.add_space(20.0);
                    egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.label("Running without administrator rights: scans use the slower folder walk.");
                        if ui.button("🛡 Restart as administrator for the fast MFT scan").clicked() {
                            actions.push(Action::Elevate);
                        }
                    });
                }
            });
        });
    }
}

/// What a drive's button says: where it is or, if that is long, only the name at the end, which
/// tells one USB stick from another.
pub(super) fn drive_label(root: &Path) -> String {
    let path = root.display().to_string();
    match root.file_name() {
        Some(name) if path.chars().count() > 16 => format!("…/{}", name.to_string_lossy()),
        _ => path,
    }
}

pub(super) fn scanning_ui(ui: &mut egui::Ui, job: &ScanJob, actions: &mut Vec<Action>) {
    let p = &job.progress;
    ui.vertical_centered(|ui| {
        ui.add_space(48.0);
        spinner(ui);
        ui.add_space(8.0);
        ui.heading(format!("Scanning {}", paths_label(&job.paths)));
        ui.add_space(12.0);
        ui.label(RichText::new(counters(p)).size(16.0));
        mft_progress(ui, p);
        ui.add_space(8.0);
        ui.label(RichText::new(p.current()).weak());
        ui.label(format!("{:.1} s", job.started.elapsed().as_secs_f64()));
        ui.add_space(12.0);
        cancel_button(ui, p, actions);
    });
}

/// Progress of a scan whose tree is already on screen below, with one line saying where the
/// scan is. The totals so far are in the status bar.
pub(super) fn scan_strip(ui: &mut egui::Ui, job: &ScanJob, actions: &mut Vec<Action>) {
    let p = &job.progress;
    ui.add_space(2.0);
    ui.horizontal(|ui| {
        spinner(ui);
        ui.strong(format!("Scanning {}", paths_label(&job.paths)));
        ui.label(format!("{:.1} s", job.started.elapsed().as_secs_f64()));
        cancel_button(ui, p, actions);
        let (done, total) = (p.records_done.load(Ordering::Relaxed), p.records_total.load(Ordering::Relaxed));
        if done < total {
            let text = format!("MFT records {} / {}", format_count(done), format_count(total));
            ui.add(ProgressBar::new(done as f32 / total as f32).desired_width(300.0).text(text));
        }
    });
    // Always one line, so the views below don't move as the text changes.
    ui.add(egui::Label::new(RichText::new(p.current()).weak()).truncate());
    ui.add_space(2.0);
}

/// Progress of opening a saved scan, above whatever is on screen meanwhile.
pub(super) fn opening_strip(ui: &mut egui::Ui, job: &OpenJob, actions: &mut Vec<Action>) {
    ui.add_space(2.0);
    ui.horizontal(|ui| {
        spinner(ui);
        ui.strong(format!("Opening {}", job.path.display()));
        ui.label(format!("{:.1} s", job.started.elapsed().as_secs_f64()));
        cancel_button(ui, &job.progress, actions);
        ui.label(RichText::new(counters(&job.progress)).weak());
    });
    ui.add_space(2.0);
}

pub(super) fn comparing_ui(ui: &mut egui::Ui, job: &CompareJob, actions: &mut Vec<Action>) {
    ui.vertical_centered(|ui| {
        ui.add_space(48.0);
        spinner(ui);
        ui.add_space(8.0);
        ui.heading(format!("Comparing {} with {}", job.paths[0].display(), job.paths[1].display()));
        ui.add_space(12.0);
        if job.matching.load(Ordering::Relaxed) {
            ui.label(RichText::new("Matching the two scans…").size(16.0));
        } else {
            for (label, p) in [("Left", &job.progress[0]), ("Right", &job.progress[1])] {
                ui.label(RichText::new(format!("{label}:   {}", counters(p))).size(16.0));
                mft_progress(ui, p);
                ui.label(RichText::new(p.current()).weak());
                ui.add_space(10.0);
            }
        }
        ui.label(format!("{:.1} s", job.started.elapsed().as_secs_f64()));
        ui.add_space(12.0);
        cancel_button(ui, &job.progress[0], actions);
    });
}

/// egui's spinner, except that it leaves repainting to the caller. egui's asks for the next
/// frame right away, which without vsync means redrawing as fast as the GPU allows.
fn spinner(ui: &mut egui::Ui) {
    let size = ui.style().spacing.interact_size.y;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    response.widget_info(|| egui::WidgetInfo::new(egui::Role::ProgressIndicator));
    let radius = size * 0.5 - 2.0;
    let n = (radius.round() as usize).clamp(8, 128);
    let time = ui.input(|i| i.time);
    let start = time * std::f64::consts::TAU;
    let end = start + 240f64.to_radians() * time.sin();
    let points = (0..n)
        .map(|i| {
            let (sin, cos) = (start + (end - start) * i as f64 / n as f64).sin_cos();
            rect.center() + radius * egui::vec2(cos as f32, sin as f32)
        })
        .collect();
    ui.painter().add(egui::Shape::line(points, egui::Stroke::new(3.0, ui.visuals().strong_text_color())));
}

/// MFT progress of a scan, once the record count is known.
fn mft_progress(ui: &mut egui::Ui, p: &Progress) {
    let total = p.records_total.load(Ordering::Relaxed);
    if total > 0 {
        let done = p.records_done.load(Ordering::Relaxed).min(total);
        ui.add_space(8.0);
        ui.add(
            ProgressBar::new(done as f32 / total as f32)
                .desired_width(420.0)
                .text(format!("MFT records {} / {}", format_count(done), format_count(total))),
        );
    }
}

fn counters(p: &Progress) -> String {
    format!(
        "{} files   •   {} folders   •   {}",
        format_count(p.files.load(Ordering::Relaxed)),
        format_count(p.dirs.load(Ordering::Relaxed)),
        format_size(p.bytes.load(Ordering::Relaxed))
    )
}

fn cancel_button(ui: &mut egui::Ui, progress: &Progress, actions: &mut Vec<Action>) {
    let cancelling = progress.is_cancelled();
    if ui.add_enabled(!cancelling, Button::new(if cancelling { "Cancelling…" } else { "Cancel" })).clicked() {
        actions.push(Action::CancelScan);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_drive_paths_are_shown_by_their_end() {
        for (path, label) in [
            ("C:\\", "C:\\"),
            ("/", "/"),
            ("/boot/efi", "/boot/efi"),
            ("/run/media/me/Backup Disk", "…/Backup Disk"),
        ] {
            assert_eq!(drive_label(Path::new(path)), label);
        }
    }
}

//! The file dialogs, and what is done with the path they return.

use std::path::PathBuf;

use eframe::egui;

use super::App;
use super::actions::ExportFormat;
use super::task::Task;
use crate::diff::Side;

/// What a path is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Purpose {
    /// A folder to scan.
    Scan,
    /// The folder for one side in the Compare dialog.
    Compare(Side),
    /// A file for the scan or comparison on screen.
    Export(ExportFormat),
}

/// A file dialog that is open while the window goes on.
pub(super) struct OpenDialog {
    pub(super) purpose: Purpose,
    /// Gets the chosen path, or `None` if the dialog was canceled.
    pub(super) task: Task<Option<PathBuf>>,
}

impl App {
    /// Asks for a path and does with it what it is for.
    pub(super) fn ask_path(&mut self, purpose: Purpose, ctx: &egui::Context) {
        if self.dialog.is_some() {
            return;
        }
        let dialog = rfd::FileDialog::new();
        let dialog = match purpose {
            Purpose::Scan => dialog.set_title("Choose a folder to analyze"),
            Purpose::Compare(side) => dialog.set_title(format!("Choose the {} folder to compare", side.label())),
            Purpose::Export(_) if self.compared.is_some() => dialog
                .set_title("Export the differences as CSV")
                .add_filter("CSV", &["csv"])
                .set_file_name(format!("{}-differences.csv", crate::APP_NAME)),
            Purpose::Export(format) => {
                let (ext, label) = match format {
                    ExportFormat::Csv => ("csv", "CSV"),
                    ExportFormat::Json => ("json", "JSON"),
                };
                dialog
                    .set_title(format!("Export {label}"))
                    .add_filter(label, &[ext])
                    .set_file_name(format!("{}.{ext}", crate::APP_NAME))
            }
        };
        let ask = move || match purpose {
            Purpose::Export(_) => dialog.save_file(),
            Purpose::Scan | Purpose::Compare(_) => dialog.pick_folder(),
        };
        if cfg!(windows) {
            // Windows keeps the window alive while its dialog is open.
            if let Some(path) = ask() {
                self.use_path(purpose, path, ctx);
            }
            return;
        }
        // Elsewhere the window would stand still, and the desktop would soon say that it isn't
        // responding. So wait on a thread; the window can't be used meanwhile (see `App::ui`).
        match Task::spawn("file-dialog", ctx, ask) {
            Ok(task) => self.dialog = Some(OpenDialog { purpose, task }),
            Err(e) => self.error(format!("Could not open the file dialog: {e}")),
        }
    }

    /// Takes in the path from an open dialog once there is one.
    pub(super) fn poll_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &self.dialog else { return };
        let purpose = dialog.purpose;
        let Some(result) = dialog.task.poll() else { return };
        self.dialog = None;
        if let Ok(Some(path)) = result {
            self.use_path(purpose, path, ctx);
        }
    }

    fn use_path(&mut self, purpose: Purpose, path: PathBuf, ctx: &egui::Context) {
        match purpose {
            Purpose::Scan => self.start_scan(vec![path], ctx),
            Purpose::Compare(side) => {
                if let Some(dialog) = &mut self.compare_dialog {
                    let field = match side {
                        Side::Left => &mut dialog.left,
                        Side::Right => &mut dialog.right,
                    };
                    *field = path.display().to_string();
                }
            }
            Purpose::Export(_) if self.compared.is_some() => self.export_diff(path, ctx),
            Purpose::Export(format) => self.export(format, path, ctx),
        }
    }
}

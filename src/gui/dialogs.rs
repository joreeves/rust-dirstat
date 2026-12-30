//! The file dialogs, and what is done with the path they return.

use std::path::PathBuf;

use eframe::egui;

use super::App;
use super::actions::ExportFormat;
use super::task::Task;
use crate::diff::Side;
use crate::saved;

/// What a path is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Purpose {
    /// A folder to scan.
    Scan,
    /// The folder for one side in the Compare dialog.
    Compare(Side),
    /// A saved scan for one side in the Compare dialog.
    CompareSaved(Side),
    /// A saved scan to open.
    Open,
    /// A file to save the scan on screen to.
    Save,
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
        let saved_scans = |dialog: rfd::FileDialog| dialog.add_filter("Saved scans", &[saved::EXTENSION]);
        let dialog = match purpose {
            Purpose::Scan => dialog.set_title("Choose a folder to analyze"),
            Purpose::Compare(side) => dialog.set_title(format!("Choose the {} folder to compare", side.label())),
            Purpose::CompareSaved(side) => saved_scans(dialog).set_title(format!("Choose the {} saved scan to compare", side.label())),
            Purpose::Open => saved_scans(dialog).set_title("Open a saved scan"),
            Purpose::Save => {
                let name = self.loaded.as_ref().map(|l| file_name_for(&l.targets)).unwrap_or_default();
                saved_scans(dialog).set_title("Save the scan").set_file_name(name)
            }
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
            Purpose::Export(_) | Purpose::Save => dialog.save_file(),
            Purpose::Open | Purpose::CompareSaved(_) => dialog.pick_file(),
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

    pub(super) fn use_path(&mut self, purpose: Purpose, path: PathBuf, ctx: &egui::Context) {
        match purpose {
            Purpose::Scan => self.start_scan(vec![path], ctx),
            Purpose::Open => self.start_open(path, ctx),
            Purpose::Save => {
                let file = saved::with_extension(path.clone());
                // The dialog has only asked about the name without its ending.
                if file != path && file.exists() {
                    return self.error(format!("{} is there already: choose another name, or that one", file.display()));
                }
                self.save_scan(file, ctx);
            }
            Purpose::Compare(side) | Purpose::CompareSaved(side) => {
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

/// What to call the file with a scan of `locations`, to begin with: `C.dirstat` for `C:\\`, or
/// `C D.dirstat` for two drives.
fn file_name_for(locations: &[PathBuf]) -> String {
    let name = |path: &PathBuf| match path.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => path.display().to_string().replace([':', '\\', '/'], ""),
    };
    let names: Vec<String> = locations.iter().map(name).filter(|name| !name.is_empty()).collect();
    let name = if names.is_empty() { crate::APP_NAME.to_owned() } else { names.join(" ") };
    format!("{name}.{}", saved::EXTENSION)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_scans_are_called_after_what_was_scanned() {
        let name = |paths: &[&str]| file_name_for(&paths.iter().map(PathBuf::from).collect::<Vec<_>>());
        assert_eq!(name(&["/"]), "rust-dirstat.dirstat");
        assert_eq!(name(&["/home/me/Photos"]), "Photos.dirstat");
        assert_eq!(name(&["/home", "/mnt/disk"]), "home disk.dirstat");
        if cfg!(windows) {
            assert_eq!(name(&["C:\\"]), "C.dirstat");
            assert_eq!(name(&["C:\\", "D:\\", "E:\\Backup"]), "C D Backup.dirstat");
        }
    }
}

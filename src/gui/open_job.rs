//! Opening a saved scan in the window.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use eframe::egui;

use super::App;
use super::task::{Crashed, Task};
use crate::saved::{self, Saved};
use crate::scan::{Cancelled, Progress};

/// Reading a saved scan. Whatever is on screen stays there until it has been read, so a file that
/// turns out to be damaged takes nothing away.
pub(super) struct OpenJob {
    pub(super) path: PathBuf,
    pub(super) progress: Arc<Progress>,
    pub(super) task: Task<anyhow::Result<Saved>>,
    pub(super) started: Instant,
}

impl App {
    /// Opens the saved scan that is in `paths`, or scans what is.
    pub(super) fn open_or_scan(&mut self, paths: Vec<PathBuf>, ctx: &egui::Context) {
        match &paths[..] {
            [file] if saved::is_file(file) => self.start_open(file.clone(), ctx),
            _ => self.start_scan(paths, ctx),
        }
    }

    /// Opens the saved scan in the file `path`.
    pub(super) fn start_open(&mut self, path: PathBuf, ctx: &egui::Context) {
        if self.busy() {
            return;
        }
        let progress = Arc::new(Progress::new());
        let (file, thread_progress, measure) = (path.clone(), progress.clone(), self.store.settings.measure);
        let task = Task::spawn("open", ctx, move || {
            let mut saved = saved::open(&file, &thread_progress)?;
            // Here it doesn't hold up the window.
            saved.tree.set_measure(measure);
            Ok(saved)
        });
        match task {
            Ok(task) => self.opening = Some(OpenJob { path, progress, task, started: Instant::now() }),
            Err(e) => self.error(format!("Could not open {}: {e}", path.display())),
        }
    }

    /// Shows the saved scan once it has been read.
    pub(super) fn poll_open(&mut self) {
        let Some(result) = self.opening.as_ref().and_then(|job| job.task.poll()) else { return };
        let Some(job) = self.opening.take() else { return };
        match result {
            // (Cancelled when it was as good as done.)
            Ok(_) if job.progress.is_cancelled() => self.info("Opening cancelled"),
            Ok(Ok(saved)) => self.set_tree(saved.tree, saved.locations),
            Ok(Err(e)) if e.is::<Cancelled>() => self.info("Opening cancelled"),
            Ok(Err(e)) => self.error(format!("Could not open the saved scan: {e:#}")),
            Err(Crashed) => self.error(format!("Opening {} stopped unexpectedly", job.path.display())),
        }
    }
}

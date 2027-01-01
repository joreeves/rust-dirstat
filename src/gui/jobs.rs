//! Deleting, saving and exporting, which run in the background, and applying what they did.

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use eframe::egui::{self, Button, Color32, RichText};

use super::App;
use super::actions::{Action, ExportFormat};
use super::task::Task;
use crate::export;
use crate::model::NodeId;
use crate::platform::{self, TRASH};
use crate::{saved, scan};
use crate::util::{format_count, format_sizes};

/// A delete, a save or an export that runs in the background.
pub(super) struct Job {
    pub(super) kind: JobKind,
    /// What is deleted, or the file that is written.
    pub(super) path: PathBuf,
    pub(super) task: Task<Outcome>,
    /// How it ended, when that can't be shown yet (see [`App::finish_job`]).
    pub(super) outcome: Option<Outcome>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum JobKind {
    /// `epoch` is [`App::epoch`] when the job started: the tree `node` belongs to.
    Delete { epoch: u64, node: NodeId },
    /// Saving the scan, to open it again later.
    Save,
    Export,
}

/// How a job ended, or why it failed.
type Outcome = Result<(), String>;

impl App {
    /// Whether something is mounted on `id` or anywhere inside it, at this moment. Such a thing
    /// must not be deleted: it can't just be moved to the trash, so everything on the mounted
    /// disk would be copied there and then erased.
    pub(super) fn has_mounts(&self, id: NodeId) -> bool {
        self.node_path(id).is_some_and(|path| platform::mount_points().iter().any(|m| m.starts_with(&path)))
    }

    /// Moves `id` to the Recycle Bin (or trash) in the background.
    pub(super) fn start_delete(&mut self, id: NodeId, ctx: &egui::Context) {
        let Some(path) = self.node_path(id) else { return };
        let kind = JobKind::Delete { epoch: self.epoch, node: id };
        let doing = format!("Moving {} to the {TRASH}…", path.display());
        let trash = self.trash;
        self.start_job(kind, path, doing, ctx, move |path| trash(&[path.to_path_buf()]));
    }

    /// Takes `gone`, which has been deleted from the disk, out of the tree on screen if that is still
    /// the one from back then (see [`App::epoch`]). Returns `false` if that has to wait: the treemap, a
    /// save or an export can be reading the tree, which can't change meanwhile. (Changing a copy
    /// instead would take the window far longer than they need.)
    pub(super) fn take_out(&mut self, epoch: u64, gone: &[NodeId]) -> bool {
        let Some(l) = self.loaded.as_mut().filter(|_| epoch == self.epoch) else { return true };
        let Some(tree) = Arc::get_mut(&mut l.tree) else { return false };
        let parent = gone.first().and_then(|&id| tree.node(id).parent);
        if tree.remove_all(gone) {
            if let Some(duplicates) = &mut l.duplicates {
                duplicates.forget(|node| tree.is_removed(node));
            }
            let selected = l.view.selected.is_some();
            l.view.validate(tree);
            if selected && l.view.selected.is_none() {
                l.view.selected = parent.filter(|&p| !tree.is_removed(p));
            }
            self.treemap.invalidate();
        }
        true
    }

    /// Does `work` with `path` in the background. The status bar says `doing` until it is done.
    fn start_job(
        &mut self,
        kind: JobKind,
        path: PathBuf,
        doing: String,
        ctx: &egui::Context,
        work: impl FnOnce(&Path) -> Outcome + Send + 'static,
    ) {
        let name = match kind {
            JobKind::Delete { .. } => "delete",
            JobKind::Save => "save",
            JobKind::Export => "export",
        };
        let target = path.clone();
        match Task::spawn(name, ctx, move || work(&target)) {
            Ok(task) => {
                self.info(doing);
                self.jobs.push(Job { kind, path, task, outcome: None });
            }
            Err(e) => {
                self.finish_job(kind, &path, &Err(e.to_string()));
            }
        }
    }

    /// Shows what the jobs that have ended did, except those that have to wait.
    pub(super) fn poll_jobs(&mut self) {
        for mut job in std::mem::take(&mut self.jobs) {
            let ended = || job.task.poll().map(|result| result.unwrap_or_else(|_| Err("it stopped unexpectedly".into())));
            job.outcome = job.outcome.take().or_else(ended);
            let finished = job.outcome.as_ref().is_some_and(|outcome| self.finish_job(job.kind, &job.path, outcome));
            if !finished {
                self.jobs.push(job);
            }
        }
    }

    /// Shows what a background job did. Returns `false` if that has to wait (see [`Self::take_out`]).
    pub(super) fn finish_job(&mut self, kind: JobKind, path: &Path, outcome: &Outcome) -> bool {
        match (kind, outcome) {
            (JobKind::Save, Ok(())) => self.info(format!("Saved the scan to {}", path.display())),
            (JobKind::Save, Err(e)) => self.error(format!("Could not save the scan to {}: {e}", path.display())),
            (JobKind::Export, Ok(())) => self.info(format!("Exported to {}", path.display())),
            (JobKind::Export, Err(e)) => self.error(format!("Export to {} failed: {e}", path.display())),
            (JobKind::Delete { .. }, Err(e)) => self.error(format!("Could not delete {}: {e}", path.display())),
            (JobKind::Delete { epoch, node }, Ok(())) => {
                if !self.take_out(epoch, &[node]) {
                    return false;
                }
                self.info(format!("Moved {} to the {TRASH}", path.display()));
            }
        }
        true
    }

    /// Saves the scan on screen to `path`.
    pub(super) fn save_scan(&mut self, path: PathBuf, ctx: &egui::Context) {
        let Some(l) = &self.loaded else { return };
        let (tree, mut locations) = (l.tree.clone(), l.targets.clone());
        let doing = format!("Saving the scan to {}…", path.display());
        self.start_job(JobKind::Save, path, doing, ctx, move |path| {
            // A relative path would mean something else the next time. (Those of a saved scan can be
            // from another computer.)
            if !tree.is_saved() {
                locations = locations.iter().map(|path| scan::normalize_root(path)).collect();
            }
            saved::save(&tree, &locations, path).map_err(|e| format!("{e:#}"))
        });
    }

    /// Writes the tree on screen to `path`.
    pub(super) fn export(&mut self, format: ExportFormat, path: PathBuf, ctx: &egui::Context) {
        let Some(l) = &self.loaded else { return };
        let tree = l.tree.clone();
        self.start_export(path, ctx, move |out| match format {
            ExportFormat::Csv => export::write_csv(&tree, tree.root(), None, out),
            ExportFormat::Json => export::write_json(&tree, tree.root(), None, out),
        });
    }

    /// Writes the differences of the comparison on screen to `path`, as CSV.
    pub(super) fn export_diff(&mut self, path: PathBuf, ctx: &egui::Context) {
        let Some(c) = &self.compared else { return };
        let diff = c.diff.clone();
        self.start_export(path, ctx, move |out| export::write_diff_csv(&diff, out));
    }

    fn start_export(
        &mut self,
        path: PathBuf,
        ctx: &egui::Context,
        write: impl FnOnce(BufWriter<File>) -> anyhow::Result<()> + Send + 'static,
    ) {
        let doing = format!("Exporting to {}…", path.display());
        self.start_job(JobKind::Export, path, doing, ctx, |path| {
            let written = File::create(path).map_err(anyhow::Error::from).and_then(|file| write(BufWriter::new(file)));
            written.map_err(|e| format!("{e:#}"))
        });
    }

    pub(super) fn delete_dialog(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let Some(id) = self.confirm_delete else { return };
        let Some(l) = &self.loaded else {
            self.confirm_delete = None;
            return;
        };
        let tree = &l.tree;
        let node = tree.node(id);
        let path = tree.path_of(id).map(|p| p.display().to_string()).unwrap_or_default();
        let response = egui::Modal::new(egui::Id::unique("confirm-delete")).show(ctx, |ui| {
            ui.set_width(480.0);
            ui.heading(format!("Move to {TRASH}?"));
            ui.add_space(6.0);
            ui.label(RichText::new(&path).monospace());
            ui.add_space(4.0);
            if node.is_dir() {
                ui.label(format!(
                    "Folder with {} files and {} folders, {} in total.",
                    format_count(node.files),
                    format_count(node.dirs),
                    format_sizes(node.sizes())
                ));
            } else {
                ui.label(format!("File, {}.", format_sizes(node.sizes())));
            }
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                let delete = Button::new(RichText::new(format!("Move to {TRASH}")).color(Color32::WHITE)).fill(Color32::from_rgb(190, 60, 45));
                if ui.add(delete).clicked() {
                    actions.push(Action::Delete(id));
                    ui.close();
                }
                if ui.button("Cancel").clicked() {
                    ui.close();
                }
            });
        });
        if response.should_close() {
            self.confirm_delete = None;
        }
    }
}

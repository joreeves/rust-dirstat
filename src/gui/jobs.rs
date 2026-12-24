//! Deleting and exporting, which run in the background, and applying what they did.

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui::{self, Button, Color32, RichText};

use super::App;
use super::actions::{Action, ExportFormat};
use crate::model::NodeId;
use crate::platform::{self, TRASH};
use crate::util::{format_count, format_size};

pub(super) enum JobResult {
    /// `epoch` is [`App::epoch`] when the job started: the tree `node` belongs to.
    Deleted { epoch: u64, node: NodeId, path: PathBuf, result: Result<(), String> },
    Exported { path: PathBuf, result: Result<(), String> },
}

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
        let (tx, ctx2, epoch) = (self.jobs_tx.clone(), ctx.clone(), self.epoch);
        self.jobs_running += 1;
        self.info(format!("Moving {} to the {TRASH}…", path.display()));
        std::thread::spawn(move || {
            let result = trash::delete(&path).map_err(|e| e.to_string());
            let _ = tx.send(JobResult::Deleted { epoch, node: id, path, result });
            ctx2.request_repaint();
        });
    }

    /// Shows the results that have come in, except those that have to wait.
    pub(super) fn poll_jobs(&mut self) {
        self.finished.extend(self.jobs_rx.try_iter());
        for result in std::mem::take(&mut self.finished) {
            match self.finish_job(result) {
                Some(waiting) => self.finished.push(waiting),
                None => self.jobs_running = self.jobs_running.saturating_sub(1),
            }
        }
    }

    /// Shows what a background job did. Gives the result back if it has to wait: the treemap or
    /// an export can be reading the tree, which can't change meanwhile. (Changing a copy instead
    /// would take the window far longer than they need.)
    pub(super) fn finish_job(&mut self, result: JobResult) -> Option<JobResult> {
        match result {
            JobResult::Exported { path, result: Ok(()) } => self.info(format!("Exported to {}", path.display())),
            JobResult::Exported { path, result: Err(e) } => self.error(format!("Export to {} failed: {e}", path.display())),
            JobResult::Deleted { path, result: Err(e), .. } => self.error(format!("Could not delete {}: {e}", path.display())),
            JobResult::Deleted { epoch, node, path, result: Ok(()) } => {
                if let Some(l) = self.loaded.as_mut().filter(|_| epoch == self.epoch) {
                    let Some(tree) = Arc::get_mut(&mut l.tree) else {
                        return Some(JobResult::Deleted { epoch, node, path, result: Ok(()) });
                    };
                    if tree.is_reachable(node) {
                        let parent = tree.node(node).parent;
                        tree.remove(node);
                        l.view.validate(tree);
                        if l.view.selected.is_none() {
                            l.view.selected = parent;
                        }
                        self.treemap.invalidate();
                    }
                }
                self.info(format!("Moved {} to the {TRASH}", path.display()));
            }
        }
        None
    }

    /// Writes the tree on screen to `path`.
    pub(super) fn export(&mut self, format: ExportFormat, path: PathBuf, ctx: &egui::Context) {
        let Some(l) = &self.loaded else { return };
        let tree = l.tree.clone();
        let tx = self.jobs_tx.clone();
        let ctx2 = ctx.clone();
        self.jobs_running += 1;
        self.info(format!("Exporting to {}…", path.display()));
        std::thread::spawn(move || {
            let result = (|| -> anyhow::Result<()> {
                let out = std::io::BufWriter::new(std::fs::File::create(&path)?);
                match format {
                    ExportFormat::Csv => crate::export::write_csv(&tree, tree.root(), None, out),
                    ExportFormat::Json => crate::export::write_json(&tree, tree.root(), None, out),
                }
            })()
            .map_err(|e| format!("{e:#}"));
            // A delete may be waiting for the tree: let go of it before saying so.
            drop(tree);
            let _ = tx.send(JobResult::Exported { path, result });
            ctx2.request_repaint();
        });
    }

    /// Writes the differences of the comparison on screen to `path`, as CSV.
    pub(super) fn export_diff(&mut self, path: PathBuf, ctx: &egui::Context) {
        let Some(c) = &self.compared else { return };
        let diff = c.diff.clone();
        let tx = self.jobs_tx.clone();
        let ctx2 = ctx.clone();
        self.jobs_running += 1;
        self.info(format!("Exporting to {}…", path.display()));
        std::thread::spawn(move || {
            let result = std::fs::File::create(&path)
                .map_err(anyhow::Error::from)
                .and_then(|file| crate::export::write_diff_csv(&diff, std::io::BufWriter::new(file)))
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(JobResult::Exported { path, result });
            ctx2.request_repaint();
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
                    format_size(node.size)
                ));
            } else {
                ui.label(format!("File, {}.", format_size(node.size)));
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

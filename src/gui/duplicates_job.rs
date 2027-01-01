//! Searching for duplicate files in the background, and moving the ticked ones to the trash.

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui::{self, Button, Color32, RichText};

use super::App;
use super::actions::Action;
use super::duplicates_view::Duplicates;
use super::jobs::JobKind;
use super::task::{Crashed, Task};
use crate::duplicates::{self, Deleted, Found, Progress, Total};
use crate::model::Tree;
use crate::platform::TRASH;
use crate::scan::{self, Cancelled};
use crate::util::{format_count, format_size, format_sizes};

/// A search for duplicates, or moving some of them to the trash. Only one of these goes on at a time,
/// and nothing else may delete anything meanwhile: it could be the copy that is to stay.
pub(super) struct DuplicatesJob {
    /// [`App::epoch`] when it started.
    pub(super) epoch: u64,
    pub(super) progress: Arc<Progress>,
    pub(super) work: Work,
}

pub(super) enum Work {
    Find(Task<anyhow::Result<Found>>),
    Delete {
        /// How many files are to go.
        files: u64,
        task: Task<Deleted>,
        /// What it has done, when that can't be shown yet (see [`App::take_out`]).
        done: Option<Deleted>,
    },
}

/// How many of the files that are to go the question lists.
const LISTED: usize = 6;

impl App {
    /// Searches the scan on screen for files with the same contents.
    pub(super) fn find_duplicates(&mut self, ctx: &egui::Context) {
        if self.busy() || self.duplicates_job.is_some() {
            return;
        }
        if self.is_deleting() {
            return self.info("The search has to wait until the delete that is running has finished");
        }
        let Some(l) = self.loaded.as_mut().filter(|l| !l.tree.is_saved()) else { return };
        l.duplicates = None;
        let (tree, smallest, threads) = (l.tree.clone(), self.smallest_duplicate, self.store.settings.threads);
        let progress = Arc::new(Progress::default());
        let thread_progress = progress.clone();
        let search = move || {
            let candidates = duplicates::candidates(&tree, smallest);
            // The rest can take minutes, and the tree can't change while somebody holds it.
            drop(tree);
            scan::with_threads(threads, || Ok(duplicates::find(candidates, &thread_progress)?))
        };
        match Task::spawn("duplicates", ctx, search) {
            Ok(task) => self.duplicates_job = Some(DuplicatesJob { epoch: self.epoch, progress, work: Work::Find(task) }),
            Err(e) => self.error(format!("Could not start the search: {e}")),
        }
    }

    /// Whether something else than duplicates is being deleted.
    fn is_deleting(&self) -> bool {
        self.jobs.iter().any(|job| matches!(job.kind, JobKind::Delete { .. }))
    }

    /// Asks whether to move the ticked files to the trash.
    pub(super) fn ask_delete_ticked(&mut self) {
        if self.is_deleting() {
            return self.info("This has to wait until the delete that is running has finished");
        }
        let any = self.loaded.as_ref().and_then(|l| l.duplicates.as_ref()).is_some_and(|d| d.ticked().files > 0);
        self.confirm_ticked = any && self.duplicates_job.is_none();
    }

    /// Moves the ticked files to the trash in the background.
    pub(super) fn delete_ticked(&mut self, ctx: &egui::Context) {
        if self.busy() || self.duplicates_job.is_some() || self.is_deleting() {
            return;
        }
        let Some(l) = self.loaded.as_mut().filter(|l| !l.tree.is_saved()) else { return };
        let Some(found) = l.duplicates.as_mut() else { return };
        let (doomed, files) = (found.doomed(&l.tree), found.ticked().files);
        found.left.clear();
        let progress = Arc::new(Progress::default());
        let (thread_progress, trash) = (progress.clone(), self.trash);
        match Task::spawn("delete", ctx, move || duplicates::delete(doomed, &thread_progress, trash)) {
            Ok(task) => {
                let work = Work::Delete { files, task, done: None };
                self.duplicates_job = Some(DuplicatesJob { epoch: self.epoch, progress, work });
            }
            Err(e) => self.error(format!("Could not start deleting: {e}")),
        }
    }

    /// Shows what the search or the delete has done once it is over.
    pub(super) fn poll_duplicates(&mut self) {
        let Some(mut job) = self.duplicates_job.take() else { return };
        match &mut job.work {
            Work::Find(task) => match task.poll() {
                None => self.duplicates_job = Some(job),
                Some(Ok(Ok(found))) => self.show_duplicates(found),
                Some(Ok(Err(e))) if e.is::<Cancelled>() => self.info("Search cancelled"),
                Some(Ok(Err(e))) => self.error(format!("The search for duplicates failed: {e:#}")),
                Some(Err(Crashed)) => self.error("The search for duplicates stopped unexpectedly"),
            },
            Work::Delete { files, task, done } => {
                let ended = || {
                    // If it crashed, there is no telling how far it got.
                    task.poll().map(|result| result.map_err(|Crashed| ()))
                };
                let deleted = match done.take().map(Ok).or_else(ended) {
                    None => return self.duplicates_job = Some(job),
                    Some(Err(())) => {
                        return self.error("Deleting stopped unexpectedly. Click Rescan to see what is still there.");
                    }
                    Some(Ok(deleted)) => deleted,
                };
                if !self.take_out(job.epoch, &deleted.gone) {
                    *done = Some(deleted);
                    return self.duplicates_job = Some(job);
                }
                self.report_deleted(*files, deleted, job.epoch);
            }
        }
    }

    pub(super) fn show_duplicates(&mut self, found: Found) {
        let Some(l) = &mut self.loaded else { return };
        let duplicates = Duplicates::new(found, l.tree.measure());
        let text = match duplicates.files() {
            0 => "No duplicate files found".to_owned(),
            n => format!("Found {} duplicate files: {} could be freed", format_count(n), format_size(duplicates.wasted())),
        };
        let text = format!("{text} ({:.1} s)", duplicates.found().elapsed.as_secs_f64());
        l.duplicates = Some(duplicates);
        self.info(text);
    }

    fn report_deleted(&mut self, files: u64, deleted: Deleted, epoch: u64) {
        let moved = match deleted.gone.len() as u64 {
            1 => format!("Moved 1 file to the {TRASH}"),
            n => format!("Moved {} files to the {TRASH}", format_count(n)),
        };
        match (&deleted.left[..], deleted.cancelled) {
            ([], false) => self.info(moved),
            ([], true) => self.info(format!("Cancelled. {moved}, of {}", format_count(files))),
            ([(path, why), ..], _) => {
                let left = format_count(deleted.left.len() as u64);
                self.error(format!("{moved}, but {left} could not be: {}: {why}", path.display()));
            }
        }
        if let Some(d) = self.loaded.as_mut().filter(|_| epoch == self.epoch).and_then(|l| l.duplicates.as_mut()) {
            d.left = deleted.left;
        }
    }

    /// Asks before the ticked files are moved to the trash.
    pub(super) fn delete_ticked_dialog(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        if !self.confirm_ticked {
            return;
        }
        let Some((tree, duplicates)) = self.loaded.as_ref().and_then(|l| Some((&l.tree, l.duplicates.as_ref()?))) else {
            self.confirm_ticked = false;
            return;
        };
        let response = egui::Modal::new(egui::Id::unique("confirm-delete-ticked")).show(ctx, |ui| {
            ui.set_width(560.0);
            question(ui, tree, duplicates);
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                let delete = Button::new(RichText::new(format!("Move to {TRASH}")).color(Color32::WHITE)).fill(Color32::from_rgb(190, 60, 45));
                if ui.add(delete).clicked() {
                    actions.push(Action::DeleteTicked);
                    ui.close();
                }
                if ui.button("Cancel").clicked() {
                    ui.close();
                }
            });
        });
        if response.should_close() {
            self.confirm_ticked = false;
        }
    }
}

/// What the dialog says: how many files are to go, which ones, and what to keep in mind.
fn question(ui: &mut egui::Ui, tree: &Tree, duplicates: &Duplicates) {
    let Total { files, sizes } = duplicates.ticked();
    let heading = if files == 1 { "Move 1 file".to_owned() } else { format!("Move {} files", format_count(files)) };
    ui.heading(format!("{heading} to {TRASH}?"));
    ui.add_space(6.0);
    for id in duplicates.ticked_nodes().take(LISTED) {
        ui.add(egui::Label::new(RichText::new(tree.path_or_name(id)).monospace()).truncate());
    }
    if files > LISTED as u64 {
        ui.label(format!("… and {} more", format_count(files - LISTED as u64)));
    }
    ui.add_space(8.0);
    ui.label(format!("{} in all. Of each file, at least one copy stays where it is.", format_sizes(sizes)));
    ui.add_space(4.0);
    let keep_in_mind = format!(
        "A program can need its own copy of a file, so leave the folders of programs alone. The space is free \
         once you empty the {TRASH}."
    );
    ui.label(RichText::new(keep_in_mind).weak());
}

/// Moves files to the trash, and returns what went wrong if anything did.
pub(super) type Trash = fn(&[PathBuf]) -> Result<(), String>;

pub(super) fn move_to_trash(paths: &[PathBuf]) -> Result<(), String> {
    trash::delete_all(paths).map_err(|e| e.to_string())
}

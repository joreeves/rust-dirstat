//! Comparisons in the window: the dialog that asks for the two locations, scanning and
//! matching them, and showing the result.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use eframe::egui::{self, Button, RichText};

use super::actions::Action;
use super::task::Task;
use super::view::View;
use super::{App, diff_view};
use crate::diff::{self, Diff, Side};
use crate::platform::IGNORES_CASE;
use crate::scan::{self, Cancelled, Progress};

/// A comparison on screen.
pub(super) struct Compared {
    pub(super) diff: Arc<Diff>,
    pub(super) view: View,
    /// The two locations as chosen (used by Rescan).
    pub(super) paths: [PathBuf; 2],
    pub(super) show_identical: bool,
}

/// Scanning two locations at once, then matching them.
pub(super) struct CompareJob {
    pub(super) paths: [PathBuf; 2],
    pub(super) progress: [Arc<Progress>; 2],
    /// Set once both scans are done and the trees are being matched.
    pub(super) matching: Arc<AtomicBool>,
    rx: Receiver<anyhow::Result<Diff>>,
    pub(super) started: Instant,
}

/// The Compare dialog.
pub(super) struct CompareDialog {
    pub(super) left: String,
    pub(super) right: String,
    pub(super) check: Check,
}

/// Whether two locations can be compared, or why not.
type Verdict = Result<(), &'static str>;

/// Finding out whether the locations in the dialog can be compared. That asks the disk, or a
/// server that can take seconds to say that it doesn't know a name typed halfway. So it is done
/// on a thread, once for each text.
pub(super) struct Check {
    /// The two texts that the rest is about, and since when they are in the dialog.
    of: [String; 2],
    since: Instant,
    pub(super) task: Option<Task<Verdict>>,
    /// The latest answer. It counts until there is a newer one.
    verdict: Option<Verdict>,
    /// Whether to ask (again).
    ask: bool,
}

/// How long the text has to stay the same before it is checked, so that not every letter is.
const TYPING_PAUSE: Duration = Duration::from_millis(250);

impl Check {
    fn new(of: [String; 2]) -> Self {
        Self { of, since: Instant::now(), task: None, verdict: None, ask: true }
    }
}

impl CompareDialog {
    fn new(left: String, right: String) -> Self {
        let check = Check::new([left.clone(), right.clone()]);
        Self { left, right, check }
    }

    /// The two locations, or why they can't be compared (yet). Never waits for the answer.
    fn paths(&mut self, ctx: &egui::Context) -> Result<[PathBuf; 2], &'static str> {
        if self.check.of != [&*self.left, &*self.right] {
            self.check = Check::new([self.left.clone(), self.right.clone()]);
        }
        // Back from another program, where a missing folder may have been made.
        self.check.ask |= ctx.input(|i| i.events.contains(&egui::Event::WindowFocused(true)));
        let paths = [&self.left, &self.right].map(|text| PathBuf::from(text.trim()));
        if paths.iter().any(|path| path.as_os_str().is_empty()) {
            return Err("Choose a drive or folder for both sides.");
        }
        let check = &mut self.check;
        if let Some(result) = check.task.as_ref().and_then(Task::poll) {
            check.task = None;
            check.verdict = Some(result.unwrap_or(Err("Could not check the locations.")));
        }
        if check.ask && check.task.is_none() {
            let typed = check.since.elapsed();
            if typed < TYPING_PAUSE {
                ctx.request_repaint_after(TYPING_PAUSE - typed);
            } else {
                check.ask = false;
                let paths = paths.clone();
                match Task::spawn("check-locations", ctx, move || comparable(&paths)) {
                    Ok(task) => check.task = Some(task),
                    Err(_) => check.verdict = Some(Err("Could not check the locations.")),
                }
            }
        }
        check.verdict.unwrap_or(Err("Checking the locations…")).map(|()| paths)
    }
}

/// Whether `left` and `right` can be compared.
fn comparable([left, right]: &[PathBuf; 2]) -> Verdict {
    if !left.is_dir() {
        return Err("The left location isn't a drive or folder.");
    }
    if !right.is_dir() {
        return Err("The right location isn't a drive or folder.");
    }
    let (l, r) = (scan::normalize_root(left), scan::normalize_root(right));
    if l == r || (IGNORES_CASE && l.to_string_lossy().to_lowercase() == r.to_string_lossy().to_lowercase()) {
        return Err("Choose two different locations.");
    }
    Ok(())
}

impl App {
    /// Scans both locations in the background and compares them.
    pub(super) fn start_compare(&mut self, paths: [PathBuf; 2], ctx: &egui::Context) {
        if self.busy() {
            return;
        }
        self.discard();
        self.confirm_delete = None;
        self.compare_dialog = None;
        self.epoch += 1;
        let progress = [Arc::new(Progress::new()), Arc::new(Progress::new())];
        let matching = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let (thread_progress, thread_paths, thread_matching) = (progress.clone(), paths.clone(), matching.clone());
        let (method, ctx2) = (self.method, ctx.clone());
        std::thread::Builder::new()
            .name("compare".into())
            .spawn(move || {
                let [p0, p1] = &thread_progress;
                let result = diff::compare([&thread_paths[0], &thread_paths[1]], method, [p0, p1], || {
                    thread_matching.store(true, Ordering::Relaxed);
                    ctx2.request_repaint();
                });
                let _ = tx.send(result);
                ctx2.request_repaint();
            })
            .expect("failed to spawn compare thread");
        self.compare_job = Some(CompareJob { paths, progress, matching, rx, started: Instant::now() });
    }

    /// Shows the comparison once it is done.
    pub(super) fn poll_compare(&mut self) {
        let Some(job) = &self.compare_job else { return };
        match job.rx.try_recv() {
            Ok(result) => {
                let job = self.compare_job.take().expect("compare job present");
                match result {
                    Ok(diff) => self.set_diff(diff, job.paths),
                    Err(e) if e.is::<Cancelled>() => self.info("Comparison cancelled"),
                    Err(e) => self.error(format!("Comparison failed: {e:#}")),
                }
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.compare_job = None;
                self.error("The comparison stopped unexpectedly");
            }
        }
    }

    pub(super) fn set_diff(&mut self, diff: Diff, paths: [PathBuf; 2]) {
        let secs = diff.elapsed.as_secs_f64();
        let mut text = match diff.changes() {
            0 => format!("No differences: the same items with the same sizes on both sides ({secs:.1} s)"),
            n => format!("Found {} in {secs:.1} s", diff::count_text(n)),
        };
        for (side, loc) in [("left", &diff.left), ("right", &diff.right)] {
            if let Some(note) = &loc.info.note {
                text.push_str(&format!(" — {side}: {note}"));
            }
        }
        let mut view = View::new(&diff.tree);
        view.tree_min_width = diff_view::MIN_WIDTH;
        self.compared = Some(Compared { view, diff: Arc::new(diff), paths, show_identical: false });
        self.treemap.reset();
        self.info(text);
    }

    /// Opens the Compare dialog, filled in with the comparison or scan on screen (or the first
    /// two drives).
    pub(super) fn open_compare_dialog(&mut self) {
        let text = |p: &Path| p.display().to_string();
        let (left, right) = if let Some(c) = &self.compared {
            (text(&c.paths[0]), text(&c.paths[1]))
        } else {
            let drives: Vec<&PathBuf> = self.drives.iter().map(|d| &d.root).collect();
            let left = match &self.loaded {
                Some(l) if l.targets.len() == 1 => Some(&l.targets[0]),
                _ => drives.first().copied(),
            };
            // A drive pairs up with the next drive; for a folder, the user picks the other side.
            let right = left.filter(|l| drives.contains(l)).and_then(|l| drives.iter().find(|&&d| d != l));
            (left.map(|p| text(p)).unwrap_or_default(), right.map(|p| text(p)).unwrap_or_default())
        };
        self.compare_dialog = Some(CompareDialog::new(left, right));
    }

    pub(super) fn compare_dialog(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let (drives, choosing) = (&self.drives, self.dialog.is_some());
        let Some(dialog) = &mut self.compare_dialog else { return };
        // Only Compare, Cancel and Escape close it: a stray click outside keeps what was typed.
        let mut close = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        egui::Modal::new(egui::Id::unique("compare-dialog")).show(ctx, |ui| {
            if choosing {
                ui.disable();
            }
            ui.set_width(600.0);
            ui.heading("Compare two drives or folders");
            ui.add_space(4.0);
            ui.label("Both are scanned, then matched item by item: the result shows what is on one side only and what differs in size.");
            ui.add_space(10.0);
            egui::Grid::new("compare-fields").num_columns(4).spacing([8.0, 8.0]).show(ui, |ui| {
                for (side, field) in [(Side::Left, &mut dialog.left), (Side::Right, &mut dialog.right)] {
                    ui.label(if side == Side::Left { "Left:" } else { "Right:" });
                    // A fixed size: in a grid, a text field would otherwise shrink to nothing.
                    let size = [330.0, ui.spacing().interact_size.y];
                    let example = if cfg!(windows) { "D:\\Photos" } else { "/home/me/Photos" };
                    ui.add_sized(size, egui::TextEdit::singleline(field).hint_text(format!("A drive or folder, e.g. {example}")));
                    ui.menu_button("💽 Drive", |ui| {
                        for d in drives {
                            if ui.button(d.root.display().to_string()).clicked() {
                                *field = d.root.display().to_string();
                                ui.close();
                            }
                        }
                    });
                    if ui.button("Browse…").clicked() {
                        actions.push(Action::BrowseCompare(side));
                    }
                    ui.end_row();
                }
            });
            ui.add_space(10.0);
            let paths = dialog.paths(ctx);
            // The line stays (empty) once both locations are fine, so the buttons don't move.
            ui.label(RichText::new(paths.as_ref().err().copied().unwrap_or_default()).weak());
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.add_enabled(paths.is_ok(), Button::new(RichText::new("Compare").strong())).clicked()
                    && let Ok([left, right]) = paths
                {
                    actions.push(Action::Compare(left, right));
                    close = true;
                }
                if ui.button("⇄ Swap sides").clicked() {
                    std::mem::swap(&mut dialog.left, &mut dialog.right);
                }
                if ui.button("Cancel").clicked() {
                    close = true;
                }
            });
        });
        if close {
            self.compare_dialog = None;
        }
    }
}

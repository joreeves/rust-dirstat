//! Scans in the window: starting one, growing its tree on screen from what it reports, and
//! finishing or undoing it.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use eframe::egui;

use super::App;
use super::duplicates_view::{Duplicates, Tab};
use super::view::View;
use crate::model::{Emptied, NodeId, Tree};
use crate::scan::{self, Assembly, Cancelled, Progress};
use crate::util::{format_count, format_size, paths_label};

/// Longest the window spends per frame adding what a running scan has found to the tree.
pub(super) const GROW_BUDGET: Duration = Duration::from_millis(8);
/// The same once that hasn't been enough for a while. An MFT scan finds files faster than they can
/// be added in the time above, and then it is worth some smoothness to have them all sooner.
const CATCH_UP_BUDGET: Duration = Duration::from_millis(24);
/// How many frames in a row have to fall short before that.
const BEHIND_FRAMES: u32 = 5;
/// The same while the window is minimized. It then only gets a turn about every 100 ms.
pub(super) const HIDDEN_GROW_BUDGET: Duration = Duration::from_millis(80);
/// While a scan runs, the treemap is redrawn at most this often. The thread that draws it
/// reads the tree, which can't grow meanwhile, so slow drawing makes it rarer still.
const LIVE_TREEMAP_INTERVAL: Duration = Duration::from_millis(400);
/// While a scan runs, the file types are put back in order of size at most this often, so that
/// the list can be read.
const LIVE_TYPES_INTERVAL: Duration = Duration::from_secs(1);

/// A scan on screen.
pub(super) struct Loaded {
    pub(super) tree: Arc<Tree>,
    pub(super) view: View,
    /// What was scanned (used by Rescan).
    pub(super) targets: Vec<PathBuf>,
    pub(super) tab: Tab,
    /// What the last search for duplicates has found in it.
    pub(super) duplicates: Option<Duplicates>,
}

impl Loaded {
    fn new(tree: Tree, targets: Vec<PathBuf>) -> Self {
        Self { view: View::new(&tree), tree: Arc::new(tree), targets, tab: Tab::default(), duplicates: None }
    }
}

/// What the scan thread sends the window.
pub(super) enum ScanMessage {
    Found(scan::Event),
    Finished(anyhow::Result<()>),
}

/// A running scan. Its tree is already on screen, in [`App::loaded`], and grows as the scan
/// reports what it finds.
pub(super) struct ScanJob {
    pub(super) paths: Vec<PathBuf>,
    pub(super) progress: Arc<Progress>,
    rx: Receiver<ScanMessage>,
    assembly: Assembly,
    /// For a scan that reads one folder of the tree again instead of filling a tree of its
    /// own: that folder, and what it held before.
    refill: Option<(NodeId, Emptied)>,
    pub(super) started: Instant,
    /// How many frames in a row didn't have the time to add everything the scan had found.
    behind: u32,
    /// The tree has grown since the treemap was last redrawn.
    pub(super) treemap_stale: bool,
    redraw_treemap_at: Instant,
    /// Since when the tree couldn't grow because the treemap was being drawn from it.
    blocked_since: Option<Instant>,
    sort_types_at: Instant,
}

impl ScanJob {
    fn new(
        paths: Vec<PathBuf>,
        progress: Arc<Progress>,
        rx: Receiver<ScanMessage>,
        assembly: Assembly,
        refill: Option<(NodeId, Emptied)>,
    ) -> Self {
        let now = Instant::now();
        Self {
            paths,
            progress,
            rx,
            assembly,
            refill,
            started: now,
            behind: 0,
            treemap_stale: false,
            redraw_treemap_at: now,
            blocked_since: None,
            sort_types_at: now,
        }
    }
}

impl App {
    pub(super) fn start_scan(&mut self, paths: Vec<PathBuf>, ctx: &egui::Context) {
        if self.busy() || paths.is_empty() {
            return;
        }
        let (scanned, method) = (paths.clone(), self.method);
        let (progress, rx) =
            self.spawn_scan(ctx, move |progress, found| scan::scan_events(&scanned, method, progress, found));
        self.show_scan(paths, progress, rx);
    }

    /// Puts a scan on screen: a tree that starts out empty and grows from what `rx` delivers.
    pub(super) fn show_scan(&mut self, paths: Vec<PathBuf>, progress: Arc<Progress>, rx: Receiver<ScanMessage>) {
        self.discard();
        self.confirm_delete = None;
        self.epoch += 1;
        let (mut tree, assembly) = Assembly::new(&paths);
        tree.set_measure(self.store.settings.measure);
        let mut loaded = Loaded::new(tree, paths.clone());
        loaded.view.scanning = true;
        self.loaded = Some(loaded);
        self.scan = Some(ScanJob::new(paths, progress, rx, assembly, None));
    }

    /// Reads folder `id` of the tree on screen again ("Rescan this folder").
    pub(super) fn start_rescan(&mut self, id: NodeId, ctx: &egui::Context) {
        if self.busy() {
            return;
        }
        // A delete that is still running may be inside the folder, and an export reads the tree.
        if !self.jobs.is_empty() || self.duplicates_job.is_some() {
            self.info("Rescanning has to wait until the delete, save or export that is running has finished");
            return;
        }
        let Some(loaded) = &mut self.loaded else { return };
        let tree = &loaded.tree;
        if id == tree.root() {
            // Everything on screen: scan it like any location, into a tree of its own. (A root
            // that only groups several locations has no path, and stands for all of them.)
            let paths = tree.path_of(id).map_or_else(|| loaded.targets.clone(), |path| vec![path]);
            return self.start_scan(paths, ctx);
        }
        let Some(path) = tree.path_of(id).filter(|_| tree.is_reachable(id) && tree.node(id).is_dir()) else { return };
        if Arc::get_mut(&mut loaded.tree).is_none() {
            // The treemap is being drawn from the tree, which takes a moment. [`Self::poll`]
            // comes back here.
            self.rescan_waiting = Some((self.epoch, id));
            return;
        }
        let scanned = path.clone();
        let (progress, rx) =
            self.spawn_scan(ctx, move |progress, found| Ok(scan::walk_folder_events(&scanned, progress, found)?));
        self.show_rescan(id, path, progress, rx);
    }

    /// Puts the scan of one folder of the tree on screen. The folder (`id`, at `path`) is
    /// emptied and grows back from what `rx` delivers, the way a whole tree grows during its
    /// first scan. Everything around it stays.
    pub(super) fn show_rescan(&mut self, id: NodeId, path: PathBuf, progress: Arc<Progress>, rx: Receiver<ScanMessage>) {
        let Some(loaded) = &mut self.loaded else { return };
        // Nothing else reads the tree: [`Self::start_rescan`] waited for that.
        let tree = Arc::make_mut(&mut loaded.tree);
        if let Some(duplicates) = &mut loaded.duplicates {
            // What is in there may be something else when it has been read again.
            duplicates.forget(|node| tree.is_descendant_of(node, id));
        }
        let held = tree.empty(id);
        loaded.view.validate(tree);
        loaded.view.scanning = true;
        self.treemap.invalidate();
        self.confirm_delete = None;
        self.scan = Some(ScanJob::new(vec![path], progress, rx, Assembly::within(id), Some((id, held))));
    }

    /// Adds what the running scan has found since the last frame to the tree on screen. Once
    /// the scan has ended, completes the tree, or takes it away again if the scan failed.
    /// Spends about `budget` on it, or more if it has fallen behind.
    pub(super) fn poll_scan(&mut self, budget: Duration) {
        let Some(job) = &mut self.scan else { return };
        let Some(loaded) = &mut self.loaded else {
            self.scan = None;
            return;
        };
        let mut outcome = None;
        if job.progress.is_cancelled() {
            // Putting a rescanned folder back changes the tree: wait until the treemap has been
            // drawn from it.
            if job.refill.is_some() && Arc::get_mut(&mut loaded.tree).is_none() {
                return;
            }
            // The tree is about to be thrown away, so what was found for it is dropped unread.
            loop {
                match job.rx.try_recv() {
                    Ok(ScanMessage::Found(_)) => {}
                    Ok(ScanMessage::Finished(_)) | Err(TryRecvError::Disconnected) => {
                        outcome = Some(Err(Cancelled.into()));
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                }
            }
        } else {
            let now = Instant::now();
            // The thread that draws the treemap reads the tree: wait until it has finished.
            let Some(tree) = Arc::get_mut(&mut loaded.tree) else {
                job.blocked_since.get_or_insert(now);
                return;
            };
            if let Some(since) = job.blocked_since.take() {
                // Then leave the tree free to grow for three times as long as that took.
                job.redraw_treemap_at = now + (now.duration_since(since) * 3).max(LIVE_TREEMAP_INTERVAL);
            }
            let deadline = now + if job.behind >= BEHIND_FRAMES { budget.max(CATCH_UP_BUDGET) } else { budget };
            let mut all_added = true;
            let (mut grew, mut started) = (false, false);
            while outcome.is_none() {
                match job.rx.try_recv() {
                    Ok(ScanMessage::Found(event)) => {
                        started |= matches!(event, scan::Event::Root { .. });
                        job.assembly.apply(tree, event);
                        grew = true;
                        if Instant::now() >= deadline {
                            all_added = false;
                            break;
                        }
                    }
                    Ok(ScanMessage::Finished(result)) => outcome = Some(result),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => outcome = Some(Err(anyhow::anyhow!("the scan stopped unexpectedly"))),
                }
            }
            job.behind = if all_added { 0 } else { job.behind + 1 };
            if grew {
                job.assembly.settle(tree);
                loaded.view.rows_dirty = true;
                if started {
                    // If the scan has started over (as a folder walk, because the MFT couldn't be
                    // read to the end), what was selected may be gone.
                    loaded.view.validate(tree);
                }
                job.treemap_stale = true;
            }
            if outcome.is_none() {
                if grew && now >= job.sort_types_at {
                    tree.sort_exts();
                    job.sort_types_at = now + LIVE_TYPES_INTERVAL;
                }
                if job.treemap_stale && now >= job.redraw_treemap_at {
                    self.treemap.invalidate();
                    job.treemap_stale = false;
                    job.redraw_treemap_at = now + LIVE_TREEMAP_INTERVAL;
                }
            }
        }
        let Some(outcome) = outcome else { return };
        let Some(job) = self.scan.take() else { return };
        match (outcome, job.refill) {
            (Ok(()), refill) => {
                // Nothing else holds the tree: it was free to grow a moment ago.
                let tree = Arc::make_mut(&mut loaded.tree);
                job.assembly.finish(tree);
                // If only one of several locations could be scanned, it is the root now.
                loaded.view.expanded.insert(tree.root());
                loaded.view.validate(tree);
                loaded.view.scanning = false;
                self.treemap.invalidate();
                let text = match refill {
                    Some(_) => format!("Rescanned {}", paths_label(&job.paths)),
                    None => scanned_message(tree),
                };
                self.info(text);
            }
            (Err(e), Some((folder, held))) => {
                // Half of a folder's new contents are no use: it gets back what it held.
                let tree = Arc::make_mut(&mut loaded.tree);
                tree.put_back(folder, held);
                loaded.view.validate(tree);
                loaded.view.scanning = false;
                self.treemap.invalidate();
                if e.is::<Cancelled>() {
                    self.info("Rescan cancelled");
                } else {
                    self.error(format!("Rescan of {} failed: {e:#}", paths_label(&job.paths)));
                }
            }
            (Err(e), None) => {
                self.discard();
                if e.is::<Cancelled>() {
                    self.info("Scan cancelled");
                } else {
                    self.error(format!("Scan of {} failed: {e:#}", paths_label(&job.paths)));
                }
            }
        }
    }

    /// Runs `work`, which scans something, in the background with as many threads as the settings
    /// say. It gets the progress to keep up to date and a function to report what it finds to;
    /// both, and its result, come out of what this returns.
    pub(super) fn spawn_scan(
        &self,
        ctx: &egui::Context,
        work: impl FnOnce(&Progress, &(dyn Fn(scan::Event) + Sync)) -> anyhow::Result<()> + Send + 'static,
    ) -> (Arc<Progress>, Receiver<ScanMessage>) {
        let progress = Arc::new(Progress::new());
        let (tx, rx) = mpsc::channel();
        let (thread_progress, ctx, threads) = (progress.clone(), ctx.clone(), self.store.settings.threads);
        std::thread::Builder::new()
            .name("scan".into())
            .spawn(move || {
                let found = |event| {
                    let _ = tx.send(ScanMessage::Found(event));
                };
                let result = scan::with_threads(threads, || work(&thread_progress, &found));
                let _ = tx.send(ScanMessage::Finished(result));
                ctx.request_repaint();
            })
            .expect("failed to spawn scan thread");
        (progress, rx)
    }

    /// Shows a finished tree: a scan of `targets`.
    pub(super) fn set_tree(&mut self, tree: Tree, targets: Vec<PathBuf>) {
        self.discard();
        self.confirm_delete = None;
        self.epoch += 1;
        self.info(scanned_message(&tree));
        self.loaded = Some(Loaded::new(tree, targets));
    }
}

/// The status message for a scan that has just finished, or a saved one that has just been opened.
fn scanned_message(tree: &Tree) -> String {
    let root = tree.node(tree.root());
    let what = format!("{} files ({})", format_count(root.files), format_size(root.size));
    let mut text = match &tree.info.file {
        Some(file) => {
            let name = file.file_name().unwrap_or(file.as_os_str()).to_string_lossy();
            format!("Opened {name}: {what}, scanned {}", tree.info.ago())
        }
        None => format!("Scanned {what} in {:.1} s using {}", tree.info.elapsed.as_secs_f64(), tree.info.method),
    };
    if let Some(note) = &tree.info.note {
        text.push_str(&format!(" — {note}"));
    }
    text
}

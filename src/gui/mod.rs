//! egui front end: drive picker, scan progress, directory tree, file types and treemap.

mod actions;
mod columns;
mod diff_view;
mod ext_view;
#[cfg(test)]
mod tests;
mod tree_view;
mod treemap_view;

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use eframe::egui::{self, Button, Color32, ProgressBar, RichText};

use self::actions::{Action, ExportFormat};
use self::treemap_view::Source;
use crate::diff::{self, Diff, Side};
use crate::model::{Emptied, NodeId, Tree};
use crate::platform::{self, DriveInfo};
use crate::scan::{self, Assembly, Cancelled, Method, Progress};
use crate::update;
use crate::util::{format_count, format_size};

/// Opens the main window. If `initial` is not empty, scanning starts right away (several
/// locations are combined into one view). With `compare`, the two `initial` locations are
/// compared instead.
pub fn run(initial: Vec<PathBuf>, compare: bool, method: Method) -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(format!("{} {}", crate::APP_NAME, env!("CARGO_PKG_VERSION")))
            .with_icon(window_icon())
            .with_inner_size([1280.0, 840.0])
            .with_min_inner_size([720.0, 480.0]),
        // Show each frame as soon as it is drawn, so hover highlights and scrolling keep up with
        // the mouse pointer. With vsync, every frame waits for the display's next refresh (and
        // eframe's default lets two wait in line): up to 31 ms per frame over Remote Desktop,
        // whose display runs at about 32 Hz. The app only draws when something changes, so this
        // doesn't keep the GPU busy, and in a normal window Windows' compositor still shows
        // whole frames. wgpu falls back to vsync where it has to.
        wgpu_options: eframe::WgpuConfiguration {
            surface: eframe::SurfaceConfig {
                present_mode: eframe::wgpu::PresentMode::AutoNoVsync,
                desired_maximum_frame_latency: Some(1),
            },
            ..Default::default()
        },
        ..Default::default()
    };
    eframe::run_native(
        crate::APP_NAME,
        options,
        Box::new(move |cc| {
            let mut app = if compare {
                let mut app = App::new(cc, Vec::new(), method);
                if let Ok(pair) = <[PathBuf; 2]>::try_from(initial) {
                    app.start_compare(pair, &cc.egui_ctx);
                }
                app
            } else {
                App::new(cc, initial, method)
            };
            if !update::disabled() {
                app.check_for_updates(&cc.egui_ctx);
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("could not open the window: {e}"))
}

/// Largest wheel step egui applies at once; bigger ones it spreads over about 0.1 s.
const IMMEDIATE_SCROLL_STEP: f32 = 7.0;

/// Makes mouse-wheel scrolling move with the wheel. egui eases each wheel notch over several
/// frames, so lists keep gliding after the wheel stops and the hover highlight trails the
/// pointer meanwhile. It applies small point steps (as from a touchpad) immediately, so each
/// notch is passed on as a run of those, all within the same frame.
fn scroll_wheel_immediately(events: &mut Vec<egui::Event>, line_scroll_speed: f32) {
    if !events.iter().any(|e| matches!(e, egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Line, .. })) {
        return;
    }
    let mut out = Vec::with_capacity(events.len());
    for event in events.drain(..) {
        match event {
            egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Line, delta, phase, source, modifiers } => {
                let points = delta * line_scroll_speed;
                let pieces = (points.length() / IMMEDIATE_SCROLL_STEP).ceil().clamp(1.0, 1000.0) as usize;
                let piece = points / pieces as f32;
                out.extend((0..pieces).map(|_| egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: piece,
                    phase,
                    source,
                    modifiers,
                }));
            }
            other => out.push(other),
        }
    }
    *events = out;
}

/// The app icon for the title bar and taskbar (the .ico embedded by build.rs covers the exe).
fn window_icon() -> egui::IconData {
    eframe::icon_data::from_png_bytes(include_bytes!("../../assets/icon-256.png")).expect("the bundled icon is a valid PNG")
}

/// Narrowest the File types panel can be dragged.
const TYPES_MIN_WIDTH: f32 = 240.0;

/// "C:\ + D:\" style label for a list of scan targets.
fn paths_label(paths: &[PathBuf]) -> String {
    paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(" + ")
}

/// Longest the window spends per frame adding what a running scan has found to the tree.
const GROW_BUDGET: Duration = Duration::from_millis(8);
/// While a scan runs, the treemap is redrawn at most this often. The thread that draws it
/// reads the tree, which can't grow meanwhile, so slow drawing makes it rarer still.
const LIVE_TREEMAP_INTERVAL: Duration = Duration::from_millis(400);
/// While a scan runs, the file types are put back in order of size at most this often, so that
/// the list can be read.
const LIVE_TYPES_INTERVAL: Duration = Duration::from_secs(1);

/// What the scan thread sends the window.
enum ScanMessage {
    Found(scan::Event),
    Finished(anyhow::Result<()>),
}

/// A running scan. Its tree is already on screen, in [`App::loaded`], and grows as the scan
/// reports what it finds.
struct ScanJob {
    paths: Vec<PathBuf>,
    progress: Arc<Progress>,
    rx: Receiver<ScanMessage>,
    assembly: Assembly,
    /// For a scan that reads one folder of the tree again instead of filling a tree of its
    /// own: that folder, and what it held before.
    refill: Option<(NodeId, Emptied)>,
    started: Instant,
    /// The tree has grown since the treemap was last redrawn.
    treemap_stale: bool,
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
            treemap_stale: false,
            redraw_treemap_at: now,
            blocked_since: None,
            sort_types_at: now,
        }
    }
}

enum JobResult {
    /// `epoch` is [`App::epoch`] when the job started: the tree `node` belongs to.
    Deleted { epoch: u64, node: NodeId, path: PathBuf, result: Result<(), String> },
    Exported { path: PathBuf, result: Result<(), String> },
}

/// UI state that refers into the current tree.
pub(crate) struct View {
    pub expanded: HashSet<NodeId>,
    /// Visible rows of the tree table: (node, indent level).
    pub rows: Vec<(NodeId, u16)>,
    pub rows_dirty: bool,
    pub selected: Option<NodeId>,
    pub scroll_to_selected: bool,
    /// Root of the treemap.
    pub zoom: NodeId,
    pub highlight_ext: Option<u32>,
    /// Width the tree table currently needs (depends on its column widths).
    pub tree_min_width: f32,
    /// The tree is still being scanned, so nothing in it can be deleted or rescanned yet.
    pub scanning: bool,
}

impl View {
    fn new(tree: &Tree) -> Self {
        Self {
            expanded: HashSet::from([tree.root()]),
            rows: Vec::new(),
            rows_dirty: true,
            selected: None,
            scroll_to_selected: false,
            zoom: tree.root(),
            highlight_ext: None,
            tree_min_width: tree_view::MIN_WIDTH,
            scanning: false,
        }
    }

    pub fn rebuild_rows(&mut self, tree: &Tree) {
        self.rebuild_rows_where(tree, |_| true);
    }

    /// Like [`Self::rebuild_rows`], listing only the children `keep` accepts (the root is
    /// always listed).
    pub fn rebuild_rows_where(&mut self, tree: &Tree, keep: impl Fn(NodeId) -> bool) {
        self.rows.clear();
        let mut stack = vec![(tree.root(), 0u16)];
        while let Some((id, depth)) = stack.pop() {
            self.rows.push((id, depth));
            if self.expanded.contains(&id) {
                stack.extend(tree.node(id).children.iter().rev().filter(|&&c| keep(c)).map(|&c| (c, depth + 1)));
            }
        }
        self.rows_dirty = false;
    }

    fn reveal(&mut self, tree: &Tree, id: NodeId) {
        let chain = tree.ancestry(id);
        self.expanded.extend(chain[..chain.len() - 1].iter().copied());
        self.selected = Some(id);
        self.scroll_to_selected = true;
        self.rows_dirty = true;
    }

    /// Drops references to nodes that are no longer part of the tree.
    fn validate(&mut self, tree: &Tree) {
        if self.selected.is_some_and(|s| !tree.is_reachable(s)) {
            self.selected = None;
        }
        if !tree.is_reachable(self.zoom) {
            self.zoom = tree.root();
        }
        self.rows_dirty = true;
    }
}

struct Loaded {
    tree: Arc<Tree>,
    view: View,
    /// What was scanned (used by Rescan).
    targets: Vec<PathBuf>,
}

/// A comparison on screen.
struct Compared {
    diff: Arc<Diff>,
    view: View,
    /// The two locations as chosen (used by Rescan).
    paths: [PathBuf; 2],
    show_identical: bool,
}

/// Scanning two locations at once, then matching them.
struct CompareJob {
    paths: [PathBuf; 2],
    progress: [Arc<Progress>; 2],
    /// Set once both scans are done and the trees are being matched.
    matching: Arc<AtomicBool>,
    rx: Receiver<anyhow::Result<Diff>>,
    started: Instant,
}

/// The fields of the Compare dialog.
struct CompareDialog {
    left: String,
    right: String,
}

impl CompareDialog {
    /// The two locations, or why they can't be compared yet.
    fn paths(&self) -> Result<[PathBuf; 2], &'static str> {
        let (left, right) = (self.left.trim(), self.right.trim());
        if left.is_empty() || right.is_empty() {
            return Err("Choose a drive or folder for both sides.");
        }
        if !Path::new(left).is_dir() {
            return Err("The left location isn't a drive or folder.");
        }
        if !Path::new(right).is_dir() {
            return Err("The right location isn't a drive or folder.");
        }
        let (l, r) = (scan::normalize_root(Path::new(left)), scan::normalize_root(Path::new(right)));
        if l.to_string_lossy().to_lowercase() == r.to_string_lossy().to_lowercase() {
            return Err("Choose two different locations.");
        }
        Ok([PathBuf::from(left), PathBuf::from(right)])
    }
}

struct Message {
    text: String,
    error: bool,
    at: Instant,
}

pub struct App {
    method: Method,
    elevated: bool,
    drives: Vec<DriveInfo>,
    /// Drives ticked for a multi-drive scan.
    selected_drives: BTreeSet<PathBuf>,
    scan: Option<ScanJob>,
    loaded: Option<Loaded>,
    compare_job: Option<CompareJob>,
    /// Shown instead of `loaded` after comparing two locations.
    compared: Option<Compared>,
    compare_dialog: Option<CompareDialog>,
    treemap: treemap_view::TreemapView,
    /// Counts the trees shown so far, so a job's result is never applied to a later tree.
    epoch: u64,
    jobs_tx: Sender<JobResult>,
    jobs_rx: Receiver<JobResult>,
    jobs_running: usize,
    /// Results of jobs that change the tree, waiting until nothing else reads it.
    finished: Vec<JobResult>,
    /// A folder to rescan as soon as nothing else reads the tree, and the [`Self::epoch`] it
    /// belongs to.
    rescan_waiting: Option<(u64, NodeId)>,
    confirm_delete: Option<NodeId>,
    message: Option<Message>,
    /// A newer release, once the background update check has found one.
    update: Option<update::Release>,
    update_rx: Option<Receiver<update::Release>>,
    /// Whether this copy came from the installer, so an update can upgrade it in place.
    installed: bool,
    /// Downloading the update's installer.
    updating: Option<UpdateJob>,
    /// Why the last update attempt failed.
    update_error: Option<String>,
}

struct UpdateJob {
    received: Arc<AtomicU64>,
    total: u64,
    /// `Ok` once the installer has started (the app then closes).
    rx: Receiver<Result<(), String>>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, initial: Vec<PathBuf>, method: Method) -> Self {
        cc.egui_ctx.global_style_mut(|style| style.interaction.selectable_labels = false);
        let (jobs_tx, jobs_rx) = mpsc::channel();
        let mut app = Self {
            method,
            elevated: platform::is_elevated(),
            drives: platform::drives(),
            selected_drives: BTreeSet::new(),
            scan: None,
            loaded: None,
            compare_job: None,
            compared: None,
            compare_dialog: None,
            treemap: treemap_view::TreemapView::default(),
            epoch: 0,
            jobs_tx,
            jobs_rx,
            jobs_running: 0,
            finished: Vec::new(),
            rescan_waiting: None,
            confirm_delete: None,
            message: None,
            update: None,
            update_rx: None,
            installed: update::installed_copy(),
            updating: None,
            update_error: None,
        };
        if !initial.is_empty() {
            app.start_scan(initial, &cc.egui_ctx);
        }
        app
    }

    /// Asks GitHub for the latest release in the background. Only a newer release is reported;
    /// failures (offline, proxy, rate limit) are silent.
    fn check_for_updates(&mut self, ctx: &egui::Context) {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new().name("update-check".into()).spawn(move || {
            if let Ok(update::Outcome::Available(release)) = update::check() {
                let _ = tx.send(release);
                ctx.request_repaint();
            }
        });
        if spawned.is_ok() {
            self.update_rx = Some(rx);
        }
    }

    /// Downloads the new release's installer in the background, then starts it. The installer
    /// upgrades this copy and opens it again; [`Self::poll`] closes the window once it has started.
    fn start_update(&mut self, ctx: &egui::Context) {
        let Some(asset) = self.update.as_ref().and_then(|r| r.installer.clone()) else { return };
        if self.updating.is_some() {
            return;
        }
        let received = Arc::new(AtomicU64::new(0));
        let (tx, rx) = mpsc::channel();
        let (thread_received, ctx2) = (received.clone(), ctx.clone());
        let total = asset.size;
        let spawned = std::thread::Builder::new().name("update".into()).spawn(move || {
            let result = update::download(&asset, &thread_received).and_then(|path| update::run_installer(&path, true));
            let _ = tx.send(result.map_err(|e| format!("{e:#}")));
            ctx2.request_repaint();
        });
        match spawned {
            Ok(_) => {
                self.update_error = None;
                self.updating = Some(UpdateJob { received, total, rx });
            }
            Err(e) => self.update_error = Some(e.to_string()),
        }
    }

    fn info(&mut self, text: impl Into<String>) {
        self.message = Some(Message { text: text.into(), error: false, at: Instant::now() });
    }

    fn error(&mut self, text: impl Into<String>) {
        self.message = Some(Message { text: text.into(), error: true, at: Instant::now() });
    }

    /// A scan or comparison is running.
    fn busy(&self) -> bool {
        self.scan.is_some() || self.compare_job.is_some()
    }

    /// The tree on screen and its view state (a scan or a comparison).
    fn current(&self) -> Option<(&Tree, &View)> {
        if let Some(l) = &self.loaded {
            return Some((&l.tree, &l.view));
        }
        self.compared.as_ref().map(|c| (&c.diff.tree, &c.view))
    }

    fn start_scan(&mut self, paths: Vec<PathBuf>, ctx: &egui::Context) {
        if self.busy() || paths.is_empty() {
            return;
        }
        let progress = Arc::new(Progress::new());
        let (tx, rx) = mpsc::channel();
        let (thread_progress, thread_paths, method, ctx2) = (progress.clone(), paths.clone(), self.method, ctx.clone());
        std::thread::Builder::new()
            .name("scan".into())
            .spawn(move || {
                let found = |event| {
                    let _ = tx.send(ScanMessage::Found(event));
                };
                let result = scan::scan_events(&thread_paths, method, &thread_progress, &found);
                let _ = tx.send(ScanMessage::Finished(result));
                ctx2.request_repaint();
            })
            .expect("failed to spawn scan thread");
        self.show_scan(paths, progress, rx);
    }

    /// Takes the scan or comparison off the screen. Freeing a tree of millions of items takes
    /// long enough to notice, so that happens on a thread of its own.
    fn discard(&mut self) {
        self.treemap.reset();
        let old = (self.loaded.take(), self.compared.take());
        if old.0.is_some() || old.1.is_some() {
            // (If the thread can't be started, it is freed right here.)
            let _ = std::thread::Builder::new().name("discard".into()).spawn(move || drop(old));
        }
    }

    /// Puts a scan on screen: a tree that starts out empty and grows from what `rx` delivers.
    fn show_scan(&mut self, paths: Vec<PathBuf>, progress: Arc<Progress>, rx: Receiver<ScanMessage>) {
        self.discard();
        self.confirm_delete = None;
        self.epoch += 1;
        let (tree, assembly) = Assembly::new(&paths);
        let mut view = View::new(&tree);
        view.scanning = true;
        self.loaded = Some(Loaded { tree: Arc::new(tree), view, targets: paths.clone() });
        self.scan = Some(ScanJob::new(paths, progress, rx, assembly, None));
    }

    /// Reads folder `id` of the tree on screen again ("Rescan this folder").
    fn start_rescan(&mut self, id: NodeId, ctx: &egui::Context) {
        if self.busy() {
            return;
        }
        // A delete that is still running may be inside the folder, and an export reads the tree.
        if self.jobs_running > 0 {
            self.info("Rescanning has to wait until the delete or export that is running has finished");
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
        let progress = Arc::new(Progress::new());
        let (tx, rx) = mpsc::channel();
        let (thread_progress, thread_path, ctx2) = (progress.clone(), path.clone(), ctx.clone());
        std::thread::Builder::new()
            .name("rescan".into())
            .spawn(move || {
                let found = |event| {
                    let _ = tx.send(ScanMessage::Found(event));
                };
                let result = scan::walk_folder_events(&thread_path, &thread_progress, &found);
                let _ = tx.send(ScanMessage::Finished(result.map_err(Into::into)));
                ctx2.request_repaint();
            })
            .expect("failed to spawn rescan thread");
        self.show_rescan(id, path, progress, rx);
    }

    /// Puts the scan of one folder of the tree on screen. The folder (`id`, at `path`) is
    /// emptied and grows back from what `rx` delivers, the way a whole tree grows during its
    /// first scan. Everything around it stays.
    fn show_rescan(&mut self, id: NodeId, path: PathBuf, progress: Arc<Progress>, rx: Receiver<ScanMessage>) {
        let Some(loaded) = &mut self.loaded else { return };
        // Nothing else reads the tree: [`Self::start_rescan`] waited for that.
        let tree = Arc::make_mut(&mut loaded.tree);
        let held = tree.empty(id);
        loaded.view.validate(tree);
        loaded.view.scanning = true;
        self.treemap.invalidate();
        self.confirm_delete = None;
        self.scan = Some(ScanJob::new(vec![path], progress, rx, Assembly::within(id), Some((id, held))));
    }

    /// Adds what the running scan has found since the last frame to the tree on screen. Once
    /// the scan has ended, completes the tree, or takes it away again if the scan failed.
    fn poll_scan(&mut self) {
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
            let deadline = now + GROW_BUDGET;
            let mut grew = false;
            while outcome.is_none() {
                match job.rx.try_recv() {
                    Ok(ScanMessage::Found(event)) => {
                        job.assembly.apply(tree, event);
                        grew = true;
                        if Instant::now() >= deadline {
                            break;
                        }
                    }
                    Ok(ScanMessage::Finished(result)) => outcome = Some(result),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => outcome = Some(Err(anyhow::anyhow!("the scan stopped unexpectedly"))),
                }
            }
            if grew {
                job.assembly.settle(tree);
                loaded.view.rows_dirty = true;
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

    /// Scans both locations in the background and compares them.
    fn start_compare(&mut self, paths: [PathBuf; 2], ctx: &egui::Context) {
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
                let start = Instant::now();
                let [p0, p1] = &thread_progress;
                let result = diff::scan_both([&thread_paths[0], &thread_paths[1]], method, [p0, p1]).map(|[left, right]| {
                    thread_matching.store(true, Ordering::Relaxed);
                    ctx2.request_repaint();
                    let mut diff = Diff::new(&left, &right);
                    diff.elapsed = start.elapsed();
                    diff
                });
                let _ = tx.send(result);
                ctx2.request_repaint();
            })
            .expect("failed to spawn compare thread");
        self.compare_job = Some(CompareJob { paths, progress, matching, rx, started: Instant::now() });
    }

    fn set_diff(&mut self, diff: Diff, paths: [PathBuf; 2]) {
        let secs = diff.elapsed.as_secs_f64();
        let mut text = match diff.changes() {
            0 => format!("No differences: the same items with the same sizes on both sides ({secs:.1} s)"),
            1 => format!("Found 1 difference in {secs:.1} s"),
            n => format!("Found {} differences in {secs:.1} s", format_count(u64::from(n))),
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
    fn open_compare_dialog(&mut self) {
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
        self.compare_dialog = Some(CompareDialog { left, right });
    }

    /// Shows a finished tree.
    #[cfg(test)]
    fn set_tree(&mut self, tree: Tree, targets: Vec<PathBuf>) {
        let text = scanned_message(&tree);
        self.epoch += 1;
        self.loaded = Some(Loaded { view: View::new(&tree), tree: Arc::new(tree), targets });
        self.treemap.reset();
        self.info(text);
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(job) = &self.updating {
            match job.rx.try_recv() {
                Ok(Ok(())) => {
                    // The installer is running: get out of its way.
                    self.updating = None;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Ok(Err(e)) => {
                    self.updating = None;
                    self.update_error = Some(e);
                }
                Err(TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(100)),
                Err(TryRecvError::Disconnected) => {
                    self.updating = None;
                    self.update_error = Some("the update stopped unexpectedly".into());
                }
            }
        }
        self.poll_scan();
        if let Some(job) = &self.compare_job {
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
        self.finished.extend(self.jobs_rx.try_iter());
        for result in std::mem::take(&mut self.finished) {
            match self.finish_job(result) {
                Some(waiting) => self.finished.push(waiting),
                None => self.jobs_running = self.jobs_running.saturating_sub(1),
            }
        }
        if let Some((_, id)) = self.rescan_waiting.take().filter(|&(epoch, _)| epoch == self.epoch) {
            self.start_rescan(id, ctx);
        }
        if let Some(rx) = &self.update_rx {
            match rx.try_recv() {
                Ok(release) => {
                    self.update = Some(release);
                    self.update_rx = None;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => self.update_rx = None,
            }
        }
    }

    /// Shows what a background job did. Gives the result back if it has to wait: the treemap or
    /// an export can be reading the tree, which can't change meanwhile. (Changing a copy instead
    /// would take the window far longer than they need.)
    fn finish_job(&mut self, result: JobResult) -> Option<JobResult> {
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
                self.info(format!("Moved {} to the Recycle Bin", path.display()));
            }
        }
        None
    }

    fn node_path(&self, id: NodeId) -> Option<PathBuf> {
        self.loaded.as_ref().and_then(|l| l.tree.path_of(id))
    }

    fn apply(&mut self, action: Action, ctx: &egui::Context) {
        match action {
            Action::Scan(paths) => self.start_scan(paths, ctx),
            Action::ToggleDrive(root) => {
                if !self.selected_drives.remove(&root) {
                    self.selected_drives.insert(root);
                }
            }
            Action::RescanAll => {
                if let Some(targets) = self.loaded.as_ref().map(|l| l.targets.clone()) {
                    self.start_scan(targets, ctx);
                } else if let Some(paths) = self.compared.as_ref().map(|c| c.paths.clone()) {
                    self.start_compare(paths, ctx);
                }
            }
            Action::ChooseFolder => {
                if let Some(path) = rfd::FileDialog::new().set_title("Choose a folder to analyze").pick_folder() {
                    self.start_scan(vec![path], ctx);
                }
            }
            Action::CancelScan => {
                if let Some(job) = &self.scan {
                    job.progress.cancel.store(true, Ordering::Relaxed);
                }
                if let Some(job) = &self.compare_job {
                    for p in &job.progress {
                        p.cancel.store(true, Ordering::Relaxed);
                    }
                }
            }
            Action::SetMethod(m) => self.method = m,
            Action::InstallUpdate => self.start_update(ctx),
            Action::Elevate => {
                let mut args = vec!["gui".to_string()];
                if let Some(l) = &self.loaded {
                    args.extend(l.targets.iter().map(|p| p.display().to_string()));
                } else if let Some(c) = &self.compared {
                    args.push("--compare".into());
                    args.extend(c.paths.iter().map(|p| p.display().to_string()));
                }
                args.push("--method".into());
                args.push(self.method.to_string().to_lowercase());
                if platform::relaunch_elevated(&args) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                } else {
                    self.error("Could not restart as administrator");
                }
            }
            Action::Open(id) => {
                if let Some(p) = self.node_path(id)
                    && !platform::open_path(&p)
                {
                    self.error(format!("Could not open {}", p.display()));
                }
            }
            Action::Reveal(id) => {
                if let Some(p) = self.node_path(id)
                    && let Err(e) = platform::reveal_in_explorer(&p)
                {
                    self.error(format!("Could not open Explorer: {e}"));
                }
            }
            Action::CopyPath(id) => {
                if let Some(p) = self.node_path(id) {
                    ctx.copy_text(p.display().to_string());
                    self.info(format!("Copied {}", p.display()));
                }
            }
            Action::AskDelete(_) | Action::Delete(_) | Action::Rescan(_) if self.scan.is_some() => {
                self.info("Deleting and rescanning have to wait until the scan has finished");
            }
            Action::AskDelete(id) => self.confirm_delete = Some(id),
            Action::Delete(id) => {
                if let Some(path) = self.node_path(id) {
                    let tx = self.jobs_tx.clone();
                    let ctx2 = ctx.clone();
                    let epoch = self.epoch;
                    self.jobs_running += 1;
                    self.info(format!("Moving {} to the Recycle Bin…", path.display()));
                    std::thread::spawn(move || {
                        let result = trash::delete(&path).map_err(|e| e.to_string());
                        let _ = tx.send(JobResult::Deleted { epoch, node: id, path, result });
                        ctx2.request_repaint();
                    });
                }
            }
            Action::Rescan(id) => self.start_rescan(id, ctx),
            Action::Export(_) if self.compared.is_some() => self.export_diff(ctx),
            Action::Export(format) => self.export(format, ctx),
            Action::OpenCompare => self.open_compare_dialog(),
            Action::BrowseCompare(side) => {
                let title = format!("Choose the {} folder to compare", side.label());
                if let Some(path) = rfd::FileDialog::new().set_title(title).pick_folder()
                    && let Some(dialog) = &mut self.compare_dialog
                {
                    let field = match side {
                        Side::Left => &mut dialog.left,
                        Side::Right => &mut dialog.right,
                    };
                    *field = path.display().to_string();
                }
            }
            Action::Compare(left, right) => self.start_compare([left, right], ctx),
            Action::ShowIdentical(show) => {
                if let Some(c) = &mut self.compared {
                    c.show_identical = show;
                    c.view.rows_dirty = true;
                }
            }
            Action::RevealIn(id, side) => {
                if let Some(p) = self.compared.as_ref().and_then(|c| c.diff.path(id, side))
                    && let Err(e) = platform::reveal_in_explorer(&p)
                {
                    self.error(format!("Could not open Explorer: {e}"));
                }
            }
            Action::CopyPathIn(id, side) => {
                if let Some(p) = self.compared.as_ref().and_then(|c| c.diff.path(id, side)) {
                    ctx.copy_text(p.display().to_string());
                    self.info(format!("Copied {}", p.display()));
                }
            }
            other => {
                if let Some(l) = &mut self.loaded {
                    apply_view_action(&l.tree, &mut l.view, other);
                } else if let Some(c) = &mut self.compared {
                    apply_view_action(&c.diff.tree, &mut c.view, other);
                }
            }
        }
    }

    fn export(&mut self, format: ExportFormat, ctx: &egui::Context) {
        let Some(l) = &self.loaded else { return };
        let (ext, label) = match format {
            ExportFormat::Csv => ("csv", "CSV"),
            ExportFormat::Json => ("json", "JSON"),
        };
        let Some(path) = rfd::FileDialog::new()
            .set_title(format!("Export {label}"))
            .add_filter(label, &[ext])
            .set_file_name(format!("{}.{ext}", crate::APP_NAME))
            .save_file()
        else {
            return;
        };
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

    /// Writes the differences of the comparison on screen to a CSV file.
    fn export_diff(&mut self, ctx: &egui::Context) {
        let Some(c) = &self.compared else { return };
        let Some(path) = rfd::FileDialog::new()
            .set_title("Export the differences as CSV")
            .add_filter("CSV", &["csv"])
            .set_file_name(format!("{}-differences.csv", crate::APP_NAME))
            .save_file()
        else {
            return;
        };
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

    fn toolbar(&self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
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
            ui.add_enabled_ui(ready, |ui| {
                ui.menu_button("💾 Export", |ui| {
                    if self.compared.is_some() {
                        if ui.button("CSV (one row per difference)…").clicked() {
                            actions.push(Action::Export(ExportFormat::Csv));
                            ui.close();
                        }
                        return;
                    }
                    if ui.button("CSV (one row per file and folder)…").clicked() {
                        actions.push(Action::Export(ExportFormat::Csv));
                        ui.close();
                    }
                    if ui.button("JSON (nested tree)…").clicked() {
                        actions.push(Action::Export(ExportFormat::Json));
                        ui.close();
                    }
                });
            });
            ui.separator();
            ui.label("Scan method:");
            ui.add_enabled_ui(idle, |ui| {
                egui::ComboBox::from_id_salt("method").selected_text(self.method.to_string()).show_ui(ui, |ui| {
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
                && cfg!(windows)
                && ui.button("🛡 Restart as administrator").on_hover_text("Enables the fast NTFS MFT scan").clicked()
            {
                actions.push(Action::Elevate);
            }
        });
    }

    /// The newer release in the status bar (laid out right to left). An installed copy can
    /// update itself; a portable one links to the release page.
    fn update_notice(&self, ui: &mut egui::Ui, release: &update::Release, actions: &mut Vec<Action>) {
        let current = env!("CARGO_PKG_VERSION");
        if let Some(job) = &self.updating {
            let done = job.received.load(Ordering::Relaxed);
            let percent = (done * 100).checked_div(job.total).unwrap_or(0);
            ui.label(format!("⬇ Downloading {}… {percent}%", release.tag));
            return;
        }
        match &release.installer {
            Some(installer) if self.installed => {
                ui.hyperlink_to("What's new", &release.url);
                let label = if self.update_error.is_some() { "Try again" } else { "⬆ Update" };
                let button = ui.button(RichText::new(format!("{label} to {}", release.tag)).strong()).on_hover_text(format!(
                    "You have {current}. Downloads the installer ({}), closes {}, installs {} and opens it again.",
                    format_size(installer.size),
                    crate::APP_NAME,
                    release.tag
                ));
                if button.clicked() {
                    actions.push(Action::InstallUpdate);
                }
                if let Some(e) = &self.update_error {
                    ui.label(RichText::new(format!("Update failed: {e}")).color(Color32::from_rgb(235, 90, 70)));
                }
            }
            _ => {
                let why = if self.installed { "This release has no installer" } else { "This copy wasn't installed with the installer" };
                ui.hyperlink_to(RichText::new(format!("⬆ Update available: {}", release.tag)).strong(), &release.url)
                    .on_hover_text(format!("You have {current}. {why}, so download the new version from the release page."));
            }
        }
    }

    fn status_bar(&self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        ui.horizontal(|ui| {
            if let Some(l) = &self.loaded {
                let t = &l.tree;
                let root = t.node(t.root());
                let totals = format!("{}  •  {} files  •  {} folders", format_size(root.size), format_count(root.files), format_count(root.dirs));
                if l.view.scanning {
                    ui.label(format!("{totals}  •  so far"));
                } else {
                    ui.label(format!("{totals}  •  {} in {:.1} s", t.info.method, t.info.elapsed.as_secs_f64()));
                }
                if t.info.unreadable > 0 {
                    ui.label(RichText::new(format!("⚠ {} unreadable folders", format_count(t.info.unreadable))).color(Color32::from_rgb(230, 160, 40)));
                }
                if let Some(sel) = l.view.selected.filter(|&s| t.is_reachable(s)) {
                    ui.separator();
                    let n = t.node(sel);
                    let path = t.path_of(sel).map(|p| p.display().to_string()).unwrap_or_else(|| n.name.to_string());
                    ui.label(format!("{}  ({})", path, format_size(n.size)));
                }
            } else if let Some(c) = &self.compared {
                let d = &c.diff;
                let (lm, rm) = (d.left.info.method, d.right.info.method);
                let method = if lm == rm { lm.to_string() } else { format!("{lm} + {rm}") };
                ui.label(format!(
                    "Left {}  •  Right {}  •  {} differences  •  {} in {:.1} s",
                    format_size(d.left.size),
                    format_size(d.right.size),
                    format_count(u64::from(d.changes())),
                    method,
                    d.elapsed.as_secs_f64()
                ));
                let unreadable = d.left.info.unreadable + d.right.info.unreadable;
                if unreadable > 0 {
                    ui.label(RichText::new(format!("⚠ {} unreadable folders", format_count(unreadable))).color(Color32::from_rgb(230, 160, 40)));
                }
                if let Some(sel) = c.view.selected {
                    ui.separator();
                    let e = d.entry(sel);
                    let side = |s: Side| if e.on(s) { format_size(e.size(s)) } else { "—".to_owned() };
                    ui.label(format!("{}  (left {}, right {})", d.display_path(sel), side(Side::Left), side(Side::Right)));
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new(if self.elevated { "Administrator" } else { "Standard user" }).weak());
                if let Some(release) = &self.update {
                    ui.separator();
                    self.update_notice(ui, release, actions);
                }
                if let Some(m) = &self.message
                    && m.at.elapsed() < Duration::from_secs(15)
                {
                    ui.separator();
                    let color = if m.error { Color32::from_rgb(235, 90, 70) } else { ui.visuals().text_color() };
                    ui.label(RichText::new(&m.text).color(color));
                }
            });
        });
    }

    /// "Scan N selected drives" and "Scan all local drives" buttons. Returns true if a scan was
    /// requested.
    fn multi_drive_buttons(&self, ui: &mut egui::Ui, actions: &mut Vec<Action>) -> bool {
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

    fn welcome(&self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        ui.vertical_centered(|ui| {
            ui.add_space(32.0);
            ui.label(RichText::new(crate::APP_NAME).size(34.0).strong());
            ui.label("See where your disk space goes. Select one or more drives and click Scan, or open a folder.");
            ui.add_space(24.0);
            ui.allocate_ui(egui::vec2(600.0, 0.0), |ui| {
                for d in &self.drives {
                    let used = d.total.saturating_sub(d.free);
                    let frac = if d.total == 0 { 0.0 } else { used as f32 / d.total as f32 };
                    ui.horizontal(|ui| {
                        // The checkbox and the drive button both just (un)select the drive.
                        let mut ticked = self.selected_drives.contains(&d.root);
                        let tick = ui.checkbox(&mut ticked, "");
                        let label = RichText::new(d.root.display().to_string()).size(18.0).strong();
                        let button = ui.add_sized([84.0, 40.0], Button::new(label).selected(ticked));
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
                            ui.add(ProgressBar::new(frac).desired_width(440.0).desired_height(10.0));
                        });
                    });
                    ui.add_space(8.0);
                }
                ui.add_space(4.0);
                self.multi_drive_buttons(ui, actions);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add_sized([180.0, 32.0], Button::new("📂 Open folder…")).clicked() {
                        actions.push(Action::ChooseFolder);
                    }
                    let compare = ui.add_sized([260.0, 32.0], Button::new("↔ Compare two drives or folders…"));
                    if compare.on_hover_text("See what differs between two locations, e.g. a disk and its backup").clicked() {
                        actions.push(Action::OpenCompare);
                    }
                });
                if !self.elevated && cfg!(windows) {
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

    fn compare_dialog(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let drives = &self.drives;
        let Some(dialog) = &mut self.compare_dialog else { return };
        // Only Compare, Cancel and Escape close it: a stray click outside keeps what was typed.
        let mut close = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        egui::Modal::new(egui::Id::unique("compare-dialog")).show(ctx, |ui| {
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
                    ui.add_sized(size, egui::TextEdit::singleline(field).hint_text("A drive or folder, e.g. D:\\Photos"));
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
            let paths = dialog.paths();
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

    fn delete_dialog(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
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
            ui.heading("Move to Recycle Bin?");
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
                let delete = Button::new(RichText::new("Move to Recycle Bin").color(Color32::WHITE)).fill(Color32::from_rgb(190, 60, 45));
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

/// The status message for a scan that has just finished.
fn scanned_message(tree: &Tree) -> String {
    let root = tree.node(tree.root());
    let mut text = format!(
        "Scanned {} files ({}) in {:.1} s using {}",
        format_count(root.files),
        format_size(root.size),
        tree.info.elapsed.as_secs_f64(),
        tree.info.method
    );
    if let Some(note) = &tree.info.note {
        text.push_str(&format!(" — {note}"));
    }
    text
}

fn apply_view_action(tree: &Tree, view: &mut View, action: Action) {
    match action {
        Action::Select { id, reveal } => {
            if !tree.is_reachable(id) {
                return;
            }
            if reveal {
                view.reveal(tree, id);
            } else {
                view.selected = Some(id);
            }
        }
        Action::Toggle(id) => {
            if !view.expanded.remove(&id) {
                view.expanded.insert(id);
            }
            view.rows_dirty = true;
        }
        Action::SelectParent => {
            if let Some(p) = view.selected.and_then(|s| tree.node(s).parent) {
                view.reveal(tree, p);
            }
        }
        Action::Zoom(id) => {
            let target = if tree.node(id).is_dir() { Some(id) } else { tree.node(id).parent };
            if let Some(t) = target.filter(|&t| tree.node(t).size > 0) {
                view.zoom = t;
            }
        }
        Action::ZoomOut => {
            if let Some(p) = tree.node(view.zoom).parent {
                view.zoom = p;
            }
        }
        Action::ZoomReset => view.zoom = tree.root(),
        Action::HighlightExt(ext) => view.highlight_ext = ext,
        _ => {}
    }
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        let speed = ctx.options(|o| o.input_options.line_scroll_speed);
        scroll_wheel_immediately(&mut raw_input.events, speed);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        let mut actions = Vec::new();

        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(2.0);
            self.toolbar(ui, &mut actions);
        });
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui, &mut actions));

        if self.busy() {
            // About 60 fps for the spinner, the counters and the growing tree (frames aren't
            // paced by vsync).
            ctx.request_repaint_after(Duration::from_millis(16));
        }
        // A scan's tree is shown as soon as there is something in it. Until then (and all
        // through an MFT scan, which has nothing to show before it is done) there's only progress.
        let nothing_yet = self.loaded.as_ref().is_none_or(|l| l.tree.node(l.tree.root()).children.is_empty());
        if let Some(job) = self.scan.as_ref().filter(|_| nothing_yet) {
            egui::CentralPanel::default().show(ui, |ui| scanning_ui(ui, job, &mut actions));
        } else if let Some(job) = &self.compare_job {
            egui::CentralPanel::default().show(ui, |ui| comparing_ui(ui, job, &mut actions));
        } else if let Some(loaded) = &mut self.loaded {
            if let Some(job) = &self.scan {
                egui::Panel::top("scan-progress").show(ui, |ui| scan_strip(ui, job, &mut actions));
            }
            let tree = loaded.tree.clone();
            let source = Source::Scan(tree.clone());
            let height = ui.available_height();
            egui::Panel::bottom("treemap")
                .resizable(true)
                .default_size(height * 0.5)
                .min_size(120.0)
                .show(ui, |ui| treemap_view::show(ui, &source, &mut loaded.view, &mut self.treemap, &mut actions));
            // Keep enough room for the tree table so the panel never covers its columns.
            let max_types = (ui.available_width() - loaded.view.tree_min_width).max(TYPES_MIN_WIDTH);
            egui::Panel::right("types")
                .resizable(true)
                .default_size(330.0)
                .size_range(TYPES_MIN_WIDTH..=max_types)
                .show(ui, |ui| ext_view::show(ui, &tree, &loaded.view, &mut actions));
            egui::CentralPanel::default().show(ui, |ui| tree_view::show(ui, &tree, &mut loaded.view, &mut actions));
        } else if let Some(c) = &mut self.compared {
            let diff = c.diff.clone();
            let source = Source::Diff(diff.clone());
            let height = ui.available_height();
            egui::Panel::bottom("treemap")
                .resizable(true)
                .default_size(height * 0.5)
                .min_size(120.0)
                .show(ui, |ui| treemap_view::show(ui, &source, &mut c.view, &mut self.treemap, &mut actions));
            let max_summary = (ui.available_width() - c.view.tree_min_width).max(TYPES_MIN_WIDTH);
            egui::Panel::right("diff-summary")
                .resizable(true)
                .default_size(330.0)
                .size_range(TYPES_MIN_WIDTH..=max_summary)
                .show(ui, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| diff_view::summary(ui, &diff, &c.view, c.show_identical, &mut actions));
                });
            egui::CentralPanel::default().show(ui, |ui| diff_view::table(ui, &diff, &mut c.view, c.show_identical, &mut actions));
        } else {
            egui::CentralPanel::default().show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| self.welcome(ui, &mut actions));
            });
        }

        self.delete_dialog(&ctx, &mut actions);
        self.compare_dialog(&ctx, &mut actions);
        for action in actions {
            self.apply(action, &ctx);
        }
        if self.jobs_running > 0 || self.rescan_waiting.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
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

fn comparing_ui(ui: &mut egui::Ui, job: &CompareJob, actions: &mut Vec<Action>) {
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

fn cancel_button(ui: &mut egui::Ui, progress: &Progress, actions: &mut Vec<Action>) {
    let cancelling = progress.is_cancelled();
    if ui.add_enabled(!cancelling, Button::new(if cancelling { "Cancelling…" } else { "Cancel" })).clicked() {
        actions.push(Action::CancelScan);
    }
}

/// Progress of a scan whose tree is already on screen below, with one line saying where the
/// scan is. The totals so far are in the status bar.
fn scan_strip(ui: &mut egui::Ui, job: &ScanJob, actions: &mut Vec<Action>) {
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

fn scanning_ui(ui: &mut egui::Ui, job: &ScanJob, actions: &mut Vec<Action>) {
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

//! egui front end: drive picker, scan progress, directory tree, file types and treemap.

mod actions;
mod columns;
mod compare;
mod dialogs;
mod diff_view;
mod duplicates_job;
mod duplicates_view;
mod ext_view;
mod jobs;
mod open_job;
mod scan_job;
mod screens;
mod settings;
mod task;
#[cfg(test)]
mod tests;
mod toolbar;
mod tree_view;
mod treemap_view;
mod updates;
mod view;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32};

use self::actions::Action;
use self::compare::{CompareDialog, CompareJob, Compared};
use self::dialogs::{OpenDialog, Purpose};
use self::duplicates_job::{DuplicatesJob, Trash, Work, move_to_trash};
use self::duplicates_view::Tab;
use self::jobs::Job;
use self::open_job::OpenJob;
use self::scan_job::{GROW_BUDGET, HIDDEN_GROW_BUDGET, Loaded, ScanJob};
use self::settings::SettingsDialog;
use self::task::Task;
use self::treemap_view::{Source, TreemapView};
use self::updates::UpdateJob;
use self::view::{View, apply_view_action};
use crate::model::{NodeId, Tree};
use crate::platform::{self, DriveInfo};
use crate::scan::Method;
use crate::settings::Store;
use crate::update::{self, Installed};

/// Opens the main window. If `initial` is not empty, scanning starts right away (several
/// locations are combined into one view), or if it is a saved scan, that is opened. With `compare`,
/// the two `initial` locations are compared instead. Without a `method`, it is the one that was
/// chosen last.
pub fn run(initial: Vec<PathBuf>, compare: bool, method: Option<Method>) -> anyhow::Result<()> {
    let store = Store::open(crate::settings::default_file());
    let options = eframe::NativeOptions {
        viewport: settings::sized_window(&store.settings.layout)
            .with_title(format!("{} {}", crate::APP_NAME, env!("CARGO_PKG_VERSION")))
            .with_icon(window_icon()),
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
            let mut app = App::new(cc, method, store);
            if !compare {
                app.open_or_scan(initial, &cc.egui_ctx);
            } else if let Ok(pair) = <[PathBuf; 2]>::try_from(initial) {
                app.start_compare(pair, &cc.egui_ctx);
            }
            if app.checks_for_updates() {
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

/// The color of what went wrong only in part, like folders that couldn't be read.
const WARNING_COLOR: Color32 = Color32::from_rgb(230, 160, 40);
/// The color of what failed.
const ERROR_COLOR: Color32 = Color32::from_rgb(235, 90, 70);

/// Narrowest the side panel (the file types, or the summary of a comparison) can be dragged.
const SIDE_MIN_WIDTH: f32 = 240.0;

/// The three panels that show a scan or a comparison. Show them in the order of the methods:
/// each takes its part of the room that is left.
struct Panels<'a> {
    /// The height of the window without its toolbar and status bar. While a scan runs, there is
    /// less for the panels, because its progress is above them.
    height: f32,
    view: &'a mut View,
    actions: &'a mut Vec<Action>,
}

impl Panels<'_> {
    /// The treemap, along the bottom. `share` is how much of the height it gets: at first from
    /// the last time the window was open, and then as the user drags it.
    fn treemap(&mut self, ui: &mut egui::Ui, source: &Source, treemap: &mut TreemapView, share: &mut Option<f32>) {
        let panel = egui::Panel::bottom("treemap")
            .resizable(true)
            .default_size(self.height * share.unwrap_or(0.5).clamp(0.1, 0.9))
            .min_size(120.0)
            .show(ui, |ui| treemap_view::show(ui, source, self.view, treemap, self.actions));
        *share = Some((panel.response.rect.height() / self.height.max(1.0)).min(1.0));
    }

    /// The panel on the right, called `id`. `width` is how wide it is, in the same way.
    fn side(
        &mut self,
        ui: &mut egui::Ui,
        id: &'static str,
        width: &mut Option<f32>,
        show: impl FnOnce(&mut egui::Ui, &View, &mut Vec<Action>),
    ) {
        // Keep enough room for the table so the panel never covers its columns.
        let max = (ui.available_width() - self.view.tree_min_width).max(SIDE_MIN_WIDTH);
        let panel = egui::Panel::right(id)
            .resizable(true)
            .default_size(width.unwrap_or(330.0))
            .size_range(SIDE_MIN_WIDTH..=max)
            .show(ui, |ui| show(ui, self.view, self.actions));
        *width = Some(panel.response.rect.width());
    }

    /// The table, in the middle.
    fn table(&mut self, ui: &mut egui::Ui, show: impl FnOnce(&mut egui::Ui, &mut View, &mut Vec<Action>)) {
        egui::CentralPanel::default().show(ui, |ui| show(ui, self.view, self.actions));
    }
}

struct Message {
    text: String,
    error: bool,
    at: Instant,
}

pub struct App {
    /// What is remembered from one start to the next.
    store: Store,
    settings_dialog: Option<SettingsDialog>,
    /// How this window scans. (The settings have what was chosen in it, not what the command line
    /// says for once.)
    method: Method,
    elevated: bool,
    drives: Vec<DriveInfo>,
    /// Finding out which drives there are, and how full.
    drives_task: Option<Task<Vec<DriveInfo>>>,
    /// Drives ticked for a multi-drive scan.
    selected_drives: BTreeSet<PathBuf>,
    scan: Option<ScanJob>,
    /// Opening a saved scan.
    opening: Option<OpenJob>,
    loaded: Option<Loaded>,
    compare_job: Option<CompareJob>,
    /// Shown instead of `loaded` after comparing two locations.
    compared: Option<Compared>,
    compare_dialog: Option<CompareDialog>,
    /// A file dialog that is open.
    dialog: Option<OpenDialog>,
    treemap: TreemapView,
    /// Counts the trees shown so far, so a job's result is never applied to a later tree.
    epoch: u64,
    /// The deletes, saves and exports that are running, or wait for the tree to show what they did.
    jobs: Vec<Job>,
    /// A folder to rescan as soon as nothing else reads the tree, and the [`Self::epoch`] it
    /// belongs to.
    rescan_waiting: Option<(u64, NodeId)>,
    confirm_delete: Option<NodeId>,
    /// Searching for duplicates, or moving some to the trash.
    duplicates_job: Option<DuplicatesJob>,
    /// The size of the smallest files to search.
    smallest_duplicate: u64,
    /// Asking whether to delete the ticked duplicates.
    confirm_ticked: bool,
    /// How to delete something. (Tests have a way that leaves nothing in the real trash.)
    trash: Trash,
    message: Option<Message>,
    /// A newer release, once the background update check has found one.
    update: Option<update::Release>,
    update_check: Option<Task<Option<update::Release>>>,
    /// Whether an update can upgrade this copy in place.
    installed: Installed,
    /// Downloading the update's installer.
    updating: Option<UpdateJob>,
    /// Why the last update attempt failed.
    update_error: Option<String>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, method: Option<Method>, store: Store) -> Self {
        // (In the light and the dark style: the theme can change.)
        cc.egui_ctx.all_styles_mut(|style| style.interaction.selectable_labels = false);
        let elevated = platform::is_elevated();
        let mut app = Self {
            method: method.unwrap_or_else(|| settings::usable_method(store.settings.method, elevated)),
            store,
            settings_dialog: None,
            elevated,
            drives: Vec::new(),
            drives_task: None,
            selected_drives: BTreeSet::new(),
            scan: None,
            opening: None,
            loaded: None,
            compare_job: None,
            compared: None,
            compare_dialog: None,
            dialog: None,
            treemap: TreemapView::default(),
            epoch: 0,
            jobs: Vec::new(),
            rescan_waiting: None,
            confirm_delete: None,
            duplicates_job: None,
            smallest_duplicate: crate::duplicates::SMALLEST,
            confirm_ticked: false,
            trash: move_to_trash,
            message: None,
            update: None,
            update_check: None,
            installed: update::installed(),
            updating: None,
            update_error: None,
        };
        app.apply_settings(&cc.egui_ctx);
        app.refresh_drives(&cc.egui_ctx);
        app
    }

    fn info(&mut self, text: impl Into<String>) {
        self.message = Some(Message { text: text.into(), error: false, at: Instant::now() });
    }

    fn error(&mut self, text: impl Into<String>) {
        self.message = Some(Message { text: text.into(), error: true, at: Instant::now() });
    }

    /// A scan or comparison is running, or a saved scan is being opened.
    fn busy(&self) -> bool {
        self.scan.is_some() || self.compare_job.is_some() || self.opening.is_some()
    }

    /// The tree on screen and its view state (a scan or a comparison).
    fn current(&self) -> Option<(&Tree, &View)> {
        if let Some(l) = &self.loaded {
            return Some((&l.tree, &l.view));
        }
        self.compared.as_ref().map(|c| (&c.diff.tree, &c.view))
    }

    /// Takes the scan or comparison off the screen. Freeing a tree of millions of items takes
    /// long enough to notice, so that happens on a thread of its own.
    fn discard(&mut self) {
        self.treemap.reset();
        self.confirm_ticked = false;
        // (A delete goes on. It doesn't need the scan.)
        if let Some(job) = self.duplicates_job.take_if(|job| matches!(job.work, Work::Find(_))) {
            job.progress.cancel();
        }
        let old = (self.loaded.take(), self.compared.take());
        if old.0.is_some() || old.1.is_some() {
            // (If the thread can't be started, it is freed right here.)
            let _ = std::thread::Builder::new().name("discard".into()).spawn(move || drop(old));
        }
    }

    /// Reads the list of drives again, in the background: a disk that has to spin up first can
    /// take seconds.
    fn refresh_drives(&mut self, ctx: &egui::Context) {
        if self.drives_task.is_none() {
            self.drives_task = Task::spawn("drives", ctx, platform::drives).ok();
        }
    }

    /// Takes in the list of drives once it is there.
    fn poll_drives(&mut self) {
        let Some(result) = self.drives_task.as_ref().and_then(Task::poll) else { return };
        self.drives_task = None;
        if let Ok(drives) = result {
            self.selected_drives.retain(|root| drives.iter().any(|d| d.root == *root));
            self.drives = drives;
        }
    }

    /// Takes in what the background threads have to say. Called before each frame, and also
    /// while the window is minimized and there are no frames.
    fn poll(&mut self, ctx: &egui::Context) {
        self.poll_updates(ctx);
        self.poll_drives();
        // There is far more time for the scan when nothing has to be drawn, but also far less
        // often a chance to use it.
        let hidden = ctx.input(|i| i.viewport().visible() == Some(false));
        self.poll_scan(if hidden { HIDDEN_GROW_BUDGET } else { GROW_BUDGET });
        self.poll_open();
        self.poll_compare();
        self.poll_jobs();
        self.poll_duplicates();
        self.poll_dialog(ctx);
        self.apply_measure();
        if let Some((_, id)) = self.rescan_waiting.take().filter(|&(epoch, _)| epoch == self.epoch) {
            self.start_rescan(id, ctx);
        }
    }

    /// The tree on screen doesn't go by the size that was chosen yet.
    fn measure_changed(&self) -> bool {
        self.loaded.as_ref().is_some_and(|l| l.tree.measure() != self.store.settings.measure)
    }

    /// Makes the tree on screen go by the size that was chosen, as soon as nothing else reads it.
    fn apply_measure(&mut self) {
        if self.measure_changed()
            && let Some(l) = &mut self.loaded
            && let Some(tree) = Arc::get_mut(&mut l.tree)
        {
            tree.set_measure(self.store.settings.measure);
            if tree.node(l.view.zoom).weight == 0 {
                l.view.zoom = tree.root();
            }
            l.view.rows_dirty = true;
            if let Some(duplicates) = &mut l.duplicates {
                duplicates.set_measure(self.store.settings.measure);
            }
            self.treemap.invalidate();
        }
    }

    /// Asks for the next call of [`Self::poll`] when something is going on that needs one.
    fn keep_going(&self, ctx: &egui::Context) {
        if self.busy() {
            // About 60 fps for the spinner, the counters and the growing tree (frames aren't
            // paced by vsync).
            ctx.request_repaint_after(Duration::from_millis(16));
        } else if !self.jobs.is_empty() || self.duplicates_job.is_some() || self.rescan_waiting.is_some() || self.measure_changed() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    /// A dialog is open, which has the keyboard to itself.
    fn dialog_open(&self) -> bool {
        self.confirm_delete.is_some() || self.confirm_ticked || self.compare_dialog.is_some() || self.settings_dialog.is_some() || self.dialog.is_some()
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
            Action::ChooseFolder => self.ask_path(Purpose::Scan, ctx),
            Action::CancelScan => {
                if let Some(job) = &self.scan {
                    job.progress.cancel.store(true, Ordering::Relaxed);
                }
                if let Some(job) = &self.opening {
                    job.progress.cancel.store(true, Ordering::Relaxed);
                }
                if let Some(job) = &self.compare_job {
                    for p in &job.progress {
                        p.cancel.store(true, Ordering::Relaxed);
                    }
                }
            }
            Action::SetMethod(m) => {
                self.method = m;
                self.store.settings.method = m;
                self.save_settings();
            }
            Action::MeasureBy(measure) => {
                // [`Self::apply_measure`] tells the tree.
                self.store.settings.measure = measure;
                self.save_settings();
            }
            Action::OpenSettings => self.settings_dialog = Some(SettingsDialog::default()),
            Action::InstallUpdate => self.start_update(ctx),
            Action::Elevate => {
                let mut args = vec!["gui".to_string()];
                if let Some(file) = self.loaded.as_ref().and_then(|l| l.tree.info.file.as_ref()) {
                    args.push(file.display().to_string());
                } else if let Some(l) = &self.loaded {
                    args.extend(l.targets.iter().map(|p| p.display().to_string()));
                } else if let Some(c) = &self.compared {
                    args.push("--compare".into());
                    args.extend(c.paths.iter().map(|p| p.display().to_string()));
                }
                args.push("--method".into());
                args.push(self.method.to_string().to_lowercase());
                // The new window reads them before this one closes.
                self.save_settings();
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
                    && let Err(e) = platform::reveal(&p)
                {
                    self.error(format!("Could not open {}: {e}", platform::FILE_MANAGER));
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
            Action::AskDelete(_) | Action::Delete(_) | Action::Rescan(_) if self.loaded.as_ref().is_some_and(|l| l.tree.is_saved()) => {
                self.info("This is a saved scan, and the disk may have changed since. Click Rescan first.");
            }
            Action::AskDelete(_) | Action::Delete(_) | Action::Rescan(_) if self.duplicates_job.is_some() => {
                let what = match self.duplicates_job.as_ref().map(|job| &job.work) {
                    Some(Work::Delete { .. }) => format!("the duplicates are in the {}", platform::TRASH),
                    _ => "the search for duplicates has finished".to_owned(),
                };
                self.info(format!("Deleting and rescanning have to wait until {what}"));
            }
            Action::AskDelete(id) | Action::Delete(id) if self.has_mounts(id) => {
                let path = self.node_path(id).unwrap_or_default();
                self.error(format!("{} can't be moved to the {}: a disk or share is mounted there", path.display(), platform::TRASH));
            }
            Action::AskDelete(id) => self.confirm_delete = Some(id),
            Action::Delete(id) => self.start_delete(id, ctx),
            Action::Rescan(id) => self.start_rescan(id, ctx),
            Action::ShowTab(tab) => {
                if let Some(l) = &mut self.loaded {
                    l.tab = tab;
                    if let Some(id) = l.view.selected.filter(|_| tab == Tab::Folders) {
                        l.view.reveal(&l.tree, id);
                    }
                }
            }
            Action::SelectInTree(id) => {
                if let Some(l) = &mut self.loaded {
                    l.tab = Tab::Folders;
                    apply_view_action(&l.tree, &mut l.view, Action::Select { id, reveal: true });
                }
            }
            Action::SetSmallestDuplicate(size) => self.smallest_duplicate = size,
            Action::FindDuplicates => self.find_duplicates(ctx),
            Action::CancelDuplicates => {
                if let Some(job) = &self.duplicates_job {
                    job.progress.cancel();
                }
            }
            Action::ToggleGroup(_) | Action::Tick { .. } | Action::TickAllBut(_) | Action::UntickAll => {
                if let Some(duplicates) = self.loaded.as_mut().and_then(|l| l.duplicates.as_mut()) {
                    duplicates.apply(&action);
                }
            }
            Action::AskDeleteTicked => self.ask_delete_ticked(),
            Action::DeleteTicked => self.delete_ticked(ctx),
            Action::SaveScan => self.ask_path(Purpose::Save, ctx),
            Action::OpenSaved => self.ask_path(Purpose::Open, ctx),
            Action::Export(format) => self.ask_path(Purpose::Export(format), ctx),
            Action::OpenCompare => self.open_compare_dialog(),
            Action::BrowseCompare(side) => self.ask_path(Purpose::Compare(side), ctx),
            Action::BrowseCompareSaved(side) => self.ask_path(Purpose::CompareSaved(side), ctx),
            Action::Compare(left, right) => self.start_compare([left, right], ctx),
            Action::ShowIdentical(show) => {
                if let Some(c) = &mut self.compared {
                    c.show_identical = show;
                    c.view.rows_dirty = true;
                }
            }
            Action::RevealIn(id, side) => {
                if let Some(p) = self.compared.as_ref().and_then(|c| c.diff.path(id, side))
                    && let Err(e) = platform::reveal(&p)
                {
                    self.error(format!("Could not open {}: {e}", platform::FILE_MANAGER));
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
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        let speed = ctx.options(|o| o.input_options.line_scroll_speed);
        scroll_wheel_immediately(&mut raw_input.events, speed);
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll(ctx);
        self.keep_going(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // Back from another program: a drive may have been plugged in, or have less room.
        if ctx.input(|i| i.events.contains(&egui::Event::WindowFocused(true))) {
            self.refresh_drives(&ctx);
        }
        if self.dialog.is_some() {
            ui.disable();
        }
        let mut actions = Vec::new();

        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(2.0);
            self.toolbar(ui, &mut actions);
        });
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui, &mut actions));

        let keys = !self.dialog_open();
        let layout = &mut self.store.settings.layout;
        let height = ui.available_height();
        // Whatever is on screen stays there until the saved scan has been read.
        if let Some(job) = &self.opening {
            egui::Panel::top("open-progress").show(ui, |ui| screens::opening_strip(ui, job, &mut actions));
        }
        // A scan's tree is shown as soon as there is something in it. Until then there's only
        // progress.
        let nothing_yet = self.loaded.as_ref().is_none_or(|l| l.tree.node(l.tree.root()).children.is_empty());
        if let Some(job) = self.scan.as_ref().filter(|_| nothing_yet) {
            egui::CentralPanel::default().show(ui, |ui| screens::scanning_ui(ui, job, &mut actions));
        } else if let Some(job) = &self.compare_job {
            egui::CentralPanel::default().show(ui, |ui| screens::comparing_ui(ui, job, &mut actions));
        } else if let Some(loaded) = &mut self.loaded {
            if let Some(job) = &self.scan {
                egui::Panel::top("scan-progress").show(ui, |ui| screens::scan_strip(ui, job, &mut actions));
            }
            let tree = loaded.tree.clone();
            loaded.view.keys = keys;
            let mut panels = Panels { height, view: &mut loaded.view, actions: &mut actions };
            panels.treemap(ui, &Source::Scan(tree.clone()), &mut self.treemap, &mut layout.treemap);
            panels.side(ui, "types", &mut layout.types, |ui, view, actions| ext_view::show(ui, &tree, view, actions));
            let (tab, duplicates) = (loaded.tab, loaded.duplicates.as_ref());
            panels.table(ui, |ui, view, actions| {
                duplicates_view::tabs(ui, tab, actions);
                match tab {
                    Tab::Folders => tree_view::show(ui, &tree, view, actions),
                    Tab::Duplicates => {
                        let (job, smallest) = (self.duplicates_job.as_ref(), self.smallest_duplicate);
                        duplicates_view::show(ui, &tree, view, duplicates, job, smallest, actions);
                    }
                }
            });
        } else if let Some(c) = &mut self.compared {
            let (diff, show_identical) = (c.diff.clone(), c.show_identical);
            c.view.keys = keys;
            let mut panels = Panels { height, view: &mut c.view, actions: &mut actions };
            panels.treemap(ui, &Source::Diff(diff.clone()), &mut self.treemap, &mut layout.treemap);
            panels.side(ui, "diff-summary", &mut layout.differences, |ui, view, actions| {
                egui::ScrollArea::vertical().show(ui, |ui| diff_view::summary(ui, &diff, view, show_identical, actions));
            });
            panels.table(ui, |ui, view, actions| diff_view::table(ui, &diff, view, show_identical, actions));
        } else {
            egui::CentralPanel::default().show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| self.welcome(ui, &mut actions));
            });
        }

        self.delete_dialog(&ctx, &mut actions);
        self.delete_ticked_dialog(&ctx, &mut actions);
        self.compare_dialog(&ctx, &mut actions);
        self.settings_dialog(&ctx);
        self.note_layout(&ctx);
        for action in actions {
            self.apply(action, &ctx);
        }
        self.keep_going(&ctx);
    }

    /// The window is closing.
    fn on_exit(&mut self) {
        // If this fails there is no window left to say so in, and little is lost.
        let _ = self.store.save();
    }
}

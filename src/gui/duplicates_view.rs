//! The Duplicates tab: starting a search, and the table of files with the same contents.

use std::collections::HashSet;
use std::path::PathBuf;

use eframe::egui::{self, Button, Checkbox, Key, ProgressBar, RichText, Stroke};

use super::actions::{Action, context_menu};
use super::columns::Columns;
use super::duplicates_job::{DuplicatesJob, Work};
use super::tree_view::{CHROME_WIDTH, NAME_MIN_WIDTH, expander, icon, right, row_height, table};
use super::{View, WARNING_COLOR};
use crate::duplicates::{Doomed, Found, Keep, Total};
use crate::model::{Measure, NodeId, Tree};
use crate::platform::TRASH;
use crate::util::{format_count, format_size, format_time};

/// What is above the treemap, next to the file types.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    /// The tree.
    #[default]
    Folders,
    Duplicates,
}

/// The sizes to choose from for the smallest files to look at.
const SMALLEST: [(u64, &str); 6] =
    [(1, "any size"), (100 << 10, "100 KiB"), (1 << 20, "1 MiB"), (10 << 20, "10 MiB"), (100 << 20, "100 MiB"), (1 << 30, "1 GiB")];

/// The default and the narrowest width of the columns after the files: the size, what could be freed,
/// and the time of the last change.
const COLUMNS: [(f32, f32); 3] = [(85.0, 60.0), (95.0, 60.0), (125.0, 70.0)];

/// A row of the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Row {
    /// Group number so and so.
    Group(usize),
    /// File number so and so of a group.
    File(usize, usize),
}

/// What a search has found, and how it is shown.
pub(super) struct Duplicates {
    found: Found,
    measure: Measure,
    pub(super) rows: Vec<Row>,
    /// The groups whose files aren't listed, by the first of them.
    closed: HashSet<NodeId>,
    /// These are kept because there can be very many files to go through.
    files: u64,
    wasted: u64,
    ticked: Total,
    /// The files that couldn't be deleted the last time, and why.
    pub(super) left: Vec<(PathBuf, String)>,
}

impl Duplicates {
    pub(super) fn new(mut found: Found, measure: Measure) -> Self {
        found.sort(measure);
        let mut new = Self {
            found,
            measure,
            rows: Vec::new(),
            closed: HashSet::new(),
            files: 0,
            wasted: 0,
            ticked: Total::default(),
            left: Vec::new(),
        };
        new.update();
        new
    }

    /// Brings everything up to date that depends on what was found or ticked.
    fn update(&mut self) {
        let groups = self.found.groups();
        self.files = groups.iter().map(|g| g.files().len() as u64).sum();
        self.wasted = self.found.wasted(self.measure);
        self.ticked = self.found.ticked();
        self.rows.clear();
        for (i, group) in groups.iter().enumerate() {
            self.rows.push(Row::Group(i));
            if !self.closed.contains(&group.files()[0].node) {
                self.rows.extend((0..group.files().len()).map(|file| Row::File(i, file)));
            }
        }
    }

    pub(super) fn found(&self) -> &Found {
        &self.found
    }

    /// How many files there are in all groups together.
    pub(super) fn files(&self) -> u64 {
        self.files
    }

    /// How much could be freed.
    pub(super) fn wasted(&self) -> u64 {
        self.wasted
    }

    pub(super) fn ticked(&self) -> Total {
        self.ticked
    }

    pub(super) fn ticked_nodes(&self) -> impl Iterator<Item = NodeId> {
        self.found.groups().iter().flat_map(|g| g.files()).filter(|f| f.is_ticked()).map(|f| f.node)
    }

    pub(super) fn doomed(&self, tree: &Tree) -> Vec<Doomed> {
        self.found.doomed(tree)
    }

    /// Goes by another size of the files.
    pub(super) fn set_measure(&mut self, measure: Measure) {
        self.measure = measure;
        self.found.sort(measure);
        self.update();
    }

    /// Forgets the files that are no longer in the tree.
    pub(super) fn forget(&mut self, is_gone: impl Fn(NodeId) -> bool) {
        self.found.forget(is_gone);
        self.update();
    }

    pub(super) fn apply(&mut self, action: &Action) {
        match *action {
            Action::Tick { group, file, ticked } => self.found.group_mut(group).tick(file, ticked),
            Action::TickAllBut(keep) => self.found.tick_all_but(keep),
            Action::UntickAll => self.found.untick_all(),
            Action::ToggleGroup(group) => {
                let first = self.found.groups()[group].files()[0].node;
                if !self.closed.remove(&first) {
                    self.closed.insert(first);
                }
            }
            _ => return,
        }
        self.update();
    }

    fn node(&self, row: Row) -> Option<NodeId> {
        match row {
            Row::Group(_) => None,
            Row::File(group, file) => Some(self.found.groups()[group].files()[file].node),
        }
    }
}

/// The two tabs above the table.
pub(super) fn tabs(ui: &mut egui::Ui, tab: Tab, actions: &mut Vec<Action>) {
    ui.horizontal(|ui| {
        for (to, label, hint) in [
            (Tab::Folders, "📁 Folders", "The folders and files of the scan"),
            (Tab::Duplicates, "📑 Duplicates", "Find files with the same contents"),
        ] {
            if ui.selectable_label(tab == to, label).on_hover_text(hint).clicked() && tab != to {
                actions.push(Action::ShowTab(to));
            }
        }
    });
    ui.add_space(2.0);
}

/// The Duplicates tab. `smallest` is the size of the smallest files to look at.
pub(super) fn show(
    ui: &mut egui::Ui,
    tree: &Tree,
    view: &mut View,
    duplicates: Option<&Duplicates>,
    job: Option<&DuplicatesJob>,
    smallest: u64,
    actions: &mut Vec<Action>,
) {
    search_bar(ui, tree, view, job, smallest, actions);
    let Some(d) = duplicates else {
        if job.is_none() {
            introduction(ui);
        }
        return;
    };
    let idle = job.is_none() && !view.scanning;
    if d.found.groups().is_empty() {
        ui.add_space(8.0);
        ui.label("No duplicate files.");
        notes(ui, d);
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.label(format!(
            "{} files in {} groups, {} could be freed",
            format_count(d.files),
            format_count(d.found.groups().len() as u64),
            format_size(d.wasted)
        ));
        ui.add_enabled_ui(idle, |ui| {
            ui.menu_button("☑ Tick", |ui| {
                for (label, action) in [
                    ("All but the oldest of each group", Action::TickAllBut(Keep::Oldest)),
                    ("All but the newest of each group", Action::TickAllBut(Keep::Newest)),
                    ("None", Action::UntickAll),
                ] {
                    if ui.button(label).clicked() {
                        actions.push(action);
                        ui.close();
                    }
                }
            });
        });
        let Total { files, sizes } = d.ticked;
        let what = if files == 1 { "1 file".to_owned() } else { format!("{} files", format_count(files)) };
        let button = Button::new(format!("🗑 Move {what} to {TRASH}… ({})", format_size(sizes.by(d.measure))));
        if ui.add_enabled(idle && files > 0, button).on_disabled_hover_text("Tick the copies you don't need first").clicked() {
            actions.push(Action::AskDeleteTicked);
        }
    });
    notes(ui, d);
    ui.add_space(2.0);
    list(ui, tree, view, d, idle, actions);
}

/// Where a search is started, and how far it is.
fn search_bar(ui: &mut egui::Ui, tree: &Tree, view: &View, job: Option<&DuplicatesJob>, smallest: u64, actions: &mut Vec<Action>) {
    ui.horizontal_wrapped(|ui| {
        let why_not = if tree.is_saved() {
            "This is a saved scan: click Rescan first, because the files have to be read"
        } else if view.scanning {
            "The scan has to finish first"
        } else {
            ""
        };
        ui.add_enabled_ui(job.is_none(), |ui| {
            ui.label("Smallest files to look at:");
            let chosen = SMALLEST.iter().find(|(size, _)| *size == smallest).map_or("", |(_, label)| label);
            egui::ComboBox::from_id_salt("smallest").width(80.0).selected_text(chosen).show_ui(ui, |ui| {
                for (size, label) in SMALLEST {
                    if ui.selectable_label(size == smallest, label).clicked() {
                        actions.push(Action::SetSmallestDuplicate(size));
                    }
                }
            });
            let find = ui.add_enabled(why_not.is_empty(), Button::new("🔍 Find duplicates"));
            if find.on_disabled_hover_text(why_not).clicked() {
                actions.push(Action::FindDuplicates);
            }
        });
        if let Some(job) = job {
            let (text, part) = job.progress.describe();
            ui.add(ProgressBar::new(part).desired_width(330.0).text(text));
            let cancelling = job.progress.is_cancelled();
            if ui.add_enabled(!cancelling, Button::new(if cancelling { "Cancelling…" } else { "Cancel" })).clicked() {
                actions.push(Action::CancelDuplicates);
            }
            if matches!(job.work, Work::Delete { .. }) {
                ui.label(format!("Moving files to the {TRASH}"));
            }
        }
    });
}

/// What there is to read before the first search.
fn introduction(ui: &mut egui::Ui) {
    ui.add_space(10.0);
    ui.label("This finds files that have the same contents, whatever they are called and wherever they are in this scan.");
    ui.add_space(4.0);
    let (system, hint) = if cfg!(windows) { ("the Windows folder", "OneDrive") } else { ("the folders of the system", "a cloud drive") };
    let left_out = format!(
        "It reads the files that are as big as another one, which can take a while. It leaves out {system}, the {TRASH}, \
         and files that are only kept online (as {hint} does), so that nothing is downloaded."
    );
    ui.label(RichText::new(left_out).weak());
}

/// What the search has left out, and what the last delete has.
fn notes(ui: &mut egui::Ui, d: &Duplicates) {
    if !d.left.is_empty() {
        let text = match d.left.len() {
            1 => format!("⚠ 1 file was not moved to the {TRASH}"),
            n => format!("⚠ {} files were not moved to the {TRASH}", format_count(n as u64)),
        };
        ui.label(RichText::new(text).color(WARNING_COLOR)).on_hover_ui(|ui| {
            const SHOWN: usize = 15;
            for (path, why) in d.left.iter().take(SHOWN) {
                ui.label(format!("{}: {why}", path.display()));
            }
            if d.left.len() > SHOWN {
                ui.label(format!("… and {} more", format_count((d.left.len() - SHOWN) as u64)));
            }
        });
    }
    let notes = d.found.notes();
    if !notes.is_empty() {
        ui.add(egui::Label::new(RichText::new(notes.join("  •  ")).weak()).truncate());
    }
}

/// The table: every group, with its files below it.
fn list(ui: &mut egui::Ui, tree: &Tree, view: &mut View, d: &Duplicates, idle: bool, actions: &mut Vec<Action>) {
    let scroll_to = keys(ui, view, d, idle, actions);
    let row_height = row_height(ui);
    let columns = Columns::new(ui, "duplicates", NAME_MIN_WIDTH, &COLUMNS);
    table(ui, "duplicates", &columns, scroll_to)
        .header(22.0, |mut header| {
            header.col(|ui| {
                ui.strong("File");
            });
            header.col(|ui| right(ui, RichText::new(d.measure.label()).strong()));
            header.col(|ui| right(ui, RichText::new("Can be freed").strong()));
            header.col(|ui| {
                ui.strong("Changed");
            });
        })
        .body(|body| {
            body.rows(row_height, d.rows.len(), |mut row| {
                let at = d.rows[row.index()];
                let node = d.node(at);
                row.set_selected(node.is_some() && view.selected == node);
                columns.highlight(&mut row);
                match at {
                    Row::Group(group) => {
                        let g = &d.found.groups()[group];
                        let first = tree.node(g.files()[0].node);
                        row.col(|ui| {
                            if expander(ui, !d.closed.contains(&g.files()[0].node)).clicked() {
                                actions.push(Action::ToggleGroup(group));
                            }
                            ui.strong(format!("{} {}", icon(first), first.name()));
                            ui.weak(format!("{} files", format_count(g.files().len() as u64)));
                        });
                        row.col(|ui| right(ui, RichText::new(format_size(g.files()[0].sizes.by(d.measure))).strong()));
                        row.col(|ui| right(ui, RichText::new(format_size(g.wasted(d.measure))).strong()));
                        row.col(|_| ());
                    }
                    Row::File(group, file) => {
                        let g = &d.found.groups()[group];
                        let f = &g.files()[file];
                        row.col(|ui| {
                            ui.add_space(20.0);
                            let mut ticked = f.is_ticked();
                            let tick = ui
                                .scope(|ui| {
                                    // An empty box has nearly the color of the row.
                                    let outline = ui.visuals().weak_text_color();
                                    ui.visuals_mut().widgets.inactive.bg_stroke = Stroke::new(1.0, outline);
                                    ui.add_enabled(idle && g.can_tick(file), Checkbox::without_text(&mut ticked))
                                })
                                .inner;
                            let tick = tick.on_hover_text(format!("Move this copy to the {TRASH}"));
                            let why_not = if f.is_linked() {
                                format!("This file has {} names (hard links), so deleting one of them frees nothing", f.facts.links)
                            } else {
                                "One copy always stays".to_owned()
                            };
                            if tick.on_disabled_hover_text(why_not).changed() {
                                actions.push(Action::Tick { group, file, ticked });
                            }
                            let path = RichText::new(tree.path_or_name(f.node));
                            ui.add(egui::Label::new(if f.is_ticked() { path.strikethrough() } else { path }).truncate());
                        });
                        row.col(|ui| right(ui, RichText::new(format_size(f.sizes.by(d.measure))).weak()));
                        row.col(|_| ());
                        row.col(|ui| {
                            ui.label(format_time(f.facts.modified));
                        });
                    }
                }
                columns.note_pointer(&row);
                let response = row.response();
                match (at, node) {
                    (Row::Group(group), _) => {
                        if response.double_clicked() {
                            actions.push(Action::ToggleGroup(group));
                        }
                    }
                    (_, Some(id)) => {
                        if response.double_clicked() {
                            actions.push(Action::Open(id));
                        } else if response.clicked() || response.secondary_clicked() {
                            actions.push(Action::Select { id, reveal: false });
                        }
                        response.context_menu(|ui| context_menu(ui, tree, id, !idle, actions));
                    }
                    (Row::File(..), None) => {}
                }
            });
        });
    view.tree_min_width = columns.chosen_width() + CHROME_WIDTH;
    columns.lines(ui);
}

/// The arrow keys, Home and End go from file to file, Space ticks one and Enter opens it. Returns the row
/// to scroll to.
fn keys(ui: &egui::Ui, view: &View, d: &Duplicates, idle: bool, actions: &mut Vec<Action>) -> Option<usize> {
    if !view.keys || ui.ctx().egui_wants_keyboard_input() || egui::Popup::is_any_open(ui.ctx()) {
        return None;
    }
    let pressed = |key| ui.input(|i| i.key_pressed(key));
    let (down, up, home, end) = (pressed(Key::ArrowDown), pressed(Key::ArrowUp), pressed(Key::Home), pressed(Key::End));
    let (space, enter) = (pressed(Key::Space), pressed(Key::Enter));
    if !(down || up || home || end || space || enter) {
        return None;
    }
    let is_file = |&i: &usize| matches!(d.rows[i], Row::File(..));
    let now = view.selected.and_then(|id| d.rows.iter().position(|&row| d.node(row) == Some(id)));
    if let Some(Row::File(group, file)) = now.map(|i| d.rows[i]) {
        let f = &d.found.groups()[group].files()[file];
        if space && idle {
            actions.push(Action::Tick { group, file, ticked: !f.is_ticked() });
        }
        if enter {
            actions.push(Action::Open(f.node));
        }
    }
    let to = match now {
        Some(i) if down => (i + 1..d.rows.len()).find(is_file),
        Some(i) if up => (0..i).rev().find(is_file),
        _ if end => (0..d.rows.len()).rev().find(is_file),
        _ if home || down => (0..d.rows.len()).find(is_file),
        _ => None,
    }?;
    actions.push(Action::Select { id: d.node(d.rows[to])?, reveal: false });
    Some(to)
}

//! User intents collected while drawing a frame and applied afterwards (keeps borrows simple).

use std::path::PathBuf;

use eframe::egui::{self, Button};

use super::duplicates_view::Tab;
use crate::diff::Side;
use crate::duplicates::Keep;
use crate::model::{Measure, NodeId, Tree};
use crate::platform::{FILE_MANAGER, TRASH};
use crate::scan::Method;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    Csv,
    Json,
}

#[derive(Clone, Debug)]
pub enum Action {
    /// Scan one or more locations (several are combined under a virtual root).
    Scan(Vec<PathBuf>),
    /// Add or remove a drive from the multi-drive selection.
    ToggleDrive(PathBuf),
    RescanAll,
    ChooseFolder,
    CancelScan,
    SetMethod(Method),
    /// Go by the other size of the files.
    MeasureBy(Measure),
    OpenSettings,
    Elevate,
    /// Download and install the newer release, then reopen.
    InstallUpdate,
    /// Select a node; `reveal` expands its ancestors and scrolls the tree to it.
    Select { id: NodeId, reveal: bool },
    /// The same with `reveal`, and go to the tree if it isn't on screen.
    SelectInTree(NodeId),
    Toggle(NodeId),
    SelectParent,
    Zoom(NodeId),
    ZoomOut,
    ZoomReset,
    HighlightExt(Option<u32>),
    Open(NodeId),
    Reveal(NodeId),
    CopyPath(NodeId),
    AskDelete(NodeId),
    Delete(NodeId),
    Rescan(NodeId),
    /// Go to the tree or the duplicates.
    ShowTab(Tab),
    /// Leave out files smaller than this in the next search for duplicates.
    SetSmallestDuplicate(u64),
    FindDuplicates,
    /// Stop the search, or the delete.
    CancelDuplicates,
    /// Show or hide the files of a group of duplicates.
    ToggleGroup(usize),
    /// Tick one of the files of a group for deleting, or take the tick away.
    Tick { group: usize, file: usize, ticked: bool },
    TickAllBut(Keep),
    UntickAll,
    AskDeleteTicked,
    DeleteTicked,
    /// Save the scan on screen to a file.
    SaveScan,
    /// Open a saved scan.
    OpenSaved,
    Export(ExportFormat),
    /// Open the dialog for choosing two locations to compare.
    OpenCompare,
    /// Pick the folder for one side in the compare dialog.
    BrowseCompare(Side),
    /// Pick a saved scan for one side in the compare dialog.
    BrowseCompareSaved(Side),
    /// Scan two locations and show how they differ.
    Compare(PathBuf, PathBuf),
    /// List items that are the same on both sides in the comparison table too.
    ShowIdentical(bool),
    /// Reveal an item of a comparison in the file manager, on one side.
    RevealIn(NodeId, Side),
    /// Copy the path of an item of a comparison, on one side.
    CopyPathIn(NodeId, Side),
}

/// Whether `id` can be moved to the trash: it is a file or folder with a path, and neither what
/// was scanned nor a whole drive (which is what the children of a multi-drive view are).
pub fn can_delete(tree: &Tree, id: NodeId) -> bool {
    id != tree.root() && !tree.node(id).is_synthetic() && tree.path_of(id).is_some_and(|p| p.parent().is_some())
}

/// Items of the right-click menu for a node (used by the tree table and the treemap). While
/// the tree is still `scanning`, nothing in it can be rescanned or deleted. Nor in a saved scan.
pub fn context_menu(ui: &mut egui::Ui, tree: &Tree, id: NodeId, scanning: bool, actions: &mut Vec<Action>) {
    let node = tree.node(id);
    let has_path = !node.is_synthetic() && tree.path_of(id).is_some();
    let changeable = !scanning && !tree.is_saved();
    let mut item = |ui: &mut egui::Ui, enabled: bool, label: &str, action: Action| {
        if ui.add_enabled(enabled, Button::new(label)).clicked() {
            actions.push(action);
            ui.close();
        }
    };
    item(ui, has_path, "Open", Action::Open(id));
    item(ui, has_path, &format!("Reveal in {FILE_MANAGER}"), Action::Reveal(id));
    item(ui, has_path, "Copy path", Action::CopyPath(id));
    ui.separator();
    item(ui, true, "Select in tree", Action::SelectInTree(id));
    if node.is_dir() {
        item(ui, node.weight > 0, "Zoom treemap here", Action::Zoom(id));
        item(ui, has_path && changeable, "Rescan this folder", Action::Rescan(id));
    }
    ui.separator();
    item(ui, changeable && can_delete(tree, id), &format!("Move to {TRASH}…"), Action::AskDelete(id));
    if tree.is_saved() {
        ui.weak("Saved scan: click Rescan to make changes");
    }
}

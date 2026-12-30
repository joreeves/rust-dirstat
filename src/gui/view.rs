//! What is selected, expanded, zoomed into and highlighted in the tree on screen.

use std::collections::HashSet;

use super::actions::Action;
use super::tree_view;
use crate::model::{NodeId, Tree};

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
    /// Whether the keyboard works in the tree. (Not while a dialog is open.)
    pub keys: bool,
}

impl View {
    pub fn new(tree: &Tree) -> Self {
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
            keys: true,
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

    pub fn reveal(&mut self, tree: &Tree, id: NodeId) {
        let chain = tree.ancestry(id);
        self.expanded.extend(chain[..chain.len() - 1].iter().copied());
        self.selected = Some(id);
        self.scroll_to_selected = true;
        self.rows_dirty = true;
    }

    /// Drops references to nodes that are no longer part of the tree.
    pub fn validate(&mut self, tree: &Tree) {
        if self.selected.is_some_and(|s| !tree.is_reachable(s)) {
            self.selected = None;
        }
        if !tree.is_reachable(self.zoom) {
            self.zoom = tree.root();
        }
        self.rows_dirty = true;
    }
}

pub(super) fn apply_view_action(tree: &Tree, view: &mut View, action: Action) {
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
            if let Some(t) = target.filter(|&t| tree.node(t).weight > 0) {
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

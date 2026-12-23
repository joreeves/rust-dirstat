//! The scanned directory tree, stored as an arena of nodes indexed by [`NodeId`].
//!
//! A tree is built in one of two ways:
//! - All at once: add nodes with [`Tree::add_child`] (as the MFT scanner does) or from a
//!   [`ScanNode`], then call [`Tree::finalize`], which sums sizes bottom-up, sorts children
//!   largest-first and builds the per-extension statistics.
//! - A folder at a time, while it is on screen: [`Tree::add_listing`] keeps every total up to
//!   date as it goes, and [`Tree::settle`] puts the folders it touched back in order. This is
//!   how a directory walk arrives.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Index of a node in a [`Tree`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(pub u32);

impl NodeId {
    #[inline]
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// `Node::ext` value for directories and other nodes that have no extension slot.
pub const NO_EXT: u32 = u32::MAX;

/// Bit flags stored in [`Node::flags`].
pub mod flags {
    /// A directory (has children, or could have).
    pub const DIR: u8 = 1;
    /// A directory whose contents could not be listed.
    pub const UNREADABLE: u8 = 2;
    /// A symlink, junction or mount point. Never followed; shown as a zero-size leaf.
    pub const LINK: u8 = 4;
    /// A synthetic grouping node (e.g. `<NTFS metadata>`) that is skipped when building paths.
    pub const GROUP: u8 = 8;
    /// A synthetic node whose descendants have no reliable path (e.g. `<Orphaned>`).
    pub const NO_PATH: u8 = 16;
    /// A directory that a running scan has found but not read yet: its contents are still to
    /// come (see [`Tree::add_listing`](super::Tree::add_listing)). No finished scan has any.
    pub const PENDING: u8 = 32;
}

#[derive(Clone, Debug)]
pub struct Node {
    pub name: Box<str>,
    pub parent: Option<NodeId>,
    /// Children, sorted largest first after [`Tree::finalize`].
    pub children: Vec<NodeId>,
    /// Logical size in bytes (for directories: the sum over the subtree).
    pub size: u64,
    /// Number of files in the subtree (1 for a file, 0 for a link).
    pub files: u64,
    /// Number of directories in the subtree, excluding this node.
    pub dirs: u64,
    /// Index into [`Tree::exts`], or [`NO_EXT`].
    pub ext: u32,
    pub flags: u8,
    /// Set when the node was deleted from the tree (it stays in the arena but is unreachable).
    pub removed: bool,
}

impl Node {
    #[inline]
    pub fn is_dir(&self) -> bool {
        self.flags & flags::DIR != 0
    }
    #[inline]
    pub fn is_link(&self) -> bool {
        self.flags & flags::LINK != 0
    }
    #[inline]
    pub fn is_unreadable(&self) -> bool {
        self.flags & flags::UNREADABLE != 0
    }
    /// Found by a running scan, but not read yet.
    #[inline]
    pub fn is_pending(&self) -> bool {
        self.flags & flags::PENDING != 0
    }
    #[inline]
    pub fn is_synthetic(&self) -> bool {
        self.flags & (flags::GROUP | flags::NO_PATH) != 0
    }
    /// A regular file (not a directory and not a link).
    #[inline]
    pub fn is_file(&self) -> bool {
        self.flags & (flags::DIR | flags::LINK) == 0
    }
}

/// Totals for one file extension.
#[derive(Clone, Debug, Default)]
pub struct ExtStat {
    /// Lowercase extension without the dot; empty for files without an extension.
    pub name: Box<str>,
    pub bytes: u64,
    pub files: u64,
}

impl ExtStat {
    pub fn display_name(&self) -> String {
        if self.name.is_empty() { "(no extension)".to_owned() } else { format!(".{}", self.name) }
    }
}

/// How a tree was produced.
#[derive(Clone, Debug, Default)]
pub struct ScanInfo {
    /// "MFT" or "walk".
    pub method: &'static str,
    /// Why the preferred method was not used, if a fallback happened.
    pub note: Option<String>,
    pub elapsed: Duration,
    /// Directories that could not be listed.
    pub unreadable: u64,
    /// MFT records skipped because they were malformed or torn.
    pub bad_records: u64,
}

/// One item of a folder, as a scanner lists it (see [`Tree::add_listing`]).
#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    /// Logical size in bytes. Not used for folders, whose size is the sum of what they hold.
    pub size: u64,
    pub flags: u8,
}

/// What a folder held before [`Tree::empty`] took it out.
#[derive(Debug)]
pub struct Emptied {
    children: Vec<NodeId>,
    size: u64,
    files: u64,
    dirs: u64,
    flags: u8,
}

/// Folders whose children are waiting for [`Tree::settle`] to put them in order.
#[derive(Clone, Debug, Default)]
struct Pending {
    /// Folders that got their first children: these are sorted from scratch.
    listed: Vec<NodeId>,
    /// Nodes that may be in the wrong place among their siblings: their totals changed, or
    /// they were added to a folder that already had children.
    changed: Vec<NodeId>,
    /// Per node, which of the marks below are set. It can be shorter than the arena.
    marks: Vec<u8>,
}

/// [`Pending::marks`]: the node is in `listed`.
const MARK_LISTED: u8 = 1;
/// [`Pending::marks`]: the node is in `changed`.
const MARK_CHANGED: u8 = 2;
/// [`Pending::marks`]: this settle has already reordered the node's children.
const MARK_ORDERED: u8 = 4;

impl Pending {
    /// Sets `mark` on `id`. Returns false if it was already set.
    fn mark(&mut self, id: NodeId, mark: u8, arena_len: usize) -> bool {
        if self.marks.len() <= id.index() {
            self.marks.resize(arena_len, 0);
        }
        let m = &mut self.marks[id.index()];
        let new = *m & mark == 0;
        *m |= mark;
        new
    }
}

/// An owned tree, a convenient way to write one out by hand (see [`Tree::from_scan`]).
#[derive(Debug, Default, Clone)]
pub struct ScanNode {
    pub name: String,
    pub size: u64,
    pub flags: u8,
    pub children: Vec<ScanNode>,
}

#[derive(Clone, Debug)]
pub struct Tree {
    nodes: Vec<Node>,
    root: NodeId,
    root_path: PathBuf,
    exts: Vec<ExtStat>,
    ext_map: HashMap<Box<str>, u32>,
    pending: Pending,
    pub info: ScanInfo,
}

impl Tree {
    /// Creates a tree containing only a root directory for `root_path`.
    pub fn new(root_path: impl Into<PathBuf>) -> Self {
        let root_path = root_path.into();
        let root = Node {
            name: root_path.display().to_string().into_boxed_str(),
            parent: None,
            children: Vec::new(),
            size: 0,
            files: 0,
            dirs: 0,
            ext: NO_EXT,
            flags: flags::DIR,
            removed: false,
        };
        Self {
            nodes: vec![root],
            root: NodeId(0),
            root_path,
            exts: Vec::new(),
            ext_map: HashMap::new(),
            pending: Pending::default(),
            info: ScanInfo::default(),
        }
    }

    /// A tree whose root only groups its children, such as several drives side by side. The
    /// root has no path of its own, so each child's name is a full path.
    pub fn virtual_root(name: &str) -> Self {
        let mut tree = Self::new(PathBuf::new());
        let root = &mut tree.nodes[0];
        root.name = name.into();
        root.flags |= flags::GROUP;
        tree
    }

    /// Builds and finalizes a tree written out as a [`ScanNode`] whose root is `root_path`.
    pub fn from_scan(root_path: impl Into<PathBuf>, scan: ScanNode) -> Self {
        let mut tree = Self::new(root_path);
        let root = tree.root;
        tree.nodes[root.index()].flags |= scan.flags & flags::UNREADABLE;
        for child in scan.children {
            tree.add_scan_tree(root, child);
        }
        tree.finalize();
        tree
    }

    #[inline]
    pub fn root(&self) -> NodeId {
        self.root
    }

    pub fn root_path(&self) -> &Path {
        &self.root_path
    }

    #[inline]
    pub fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id.index()]
    }

    /// Number of nodes in the arena (including removed and unreachable ones).
    pub fn arena_len(&self) -> usize {
        self.nodes.len()
    }

    /// Extension statistics, sorted by total bytes (largest first) after [`Tree::finalize`].
    pub fn exts(&self) -> &[ExtStat] {
        &self.exts
    }

    /// Appends a child under `parent`. Sizes of ancestors are not updated until
    /// [`Tree::finalize`] runs.
    pub fn add_child(&mut self, parent: NodeId, name: &str, size: u64, node_flags: u8) -> NodeId {
        self.push_node(parent, name.into(), size, node_flags)
    }

    fn push_node(&mut self, parent: NodeId, name: Box<str>, size: u64, node_flags: u8) -> NodeId {
        let id = NodeId(u32::try_from(self.nodes.len()).expect("more than 4 billion nodes"));
        let ext = if node_flags & flags::DIR != 0 { NO_EXT } else { self.intern_ext(&name) };
        self.nodes.push(Node {
            name,
            parent: Some(parent),
            children: Vec::new(),
            size: if node_flags & flags::DIR != 0 { 0 } else { size },
            files: 0,
            dirs: 0,
            ext,
            flags: node_flags,
            removed: false,
        });
        self.nodes[parent.index()].children.push(id);
        id
    }

    /// Adds the entries of folder `dir`, bringing the totals of `dir`, of every folder above
    /// it and of the file types up to date. Use it to grow a tree that is already on screen:
    /// unlike [`Tree::add_child`], it needs no [`Tree::finalize`] afterwards. Only the order of
    /// children is left for [`Tree::settle`], which must run before the tree is read again.
    ///
    /// Folders among the entries are marked [`flags::PENDING`] until their own listing is added.
    /// A big folder can be added in several parts.
    ///
    /// Returns the id of the first new node; the others follow it in the order given.
    pub fn add_listing(&mut self, dir: NodeId, unreadable: bool, entries: impl IntoIterator<Item = Entry>) -> NodeId {
        let first = NodeId(u32::try_from(self.nodes.len()).expect("more than 4 billion nodes"));
        let (mut size, mut files, mut dirs) = (0u64, 0u64, 0u64);
        for entry in entries {
            let pending = if entry.flags & flags::DIR != 0 { flags::PENDING } else { 0 };
            let id = self.push_node(dir, entry.name.into_boxed_str(), entry.size, entry.flags | pending);
            let n = &mut self.nodes[id.index()];
            size += n.size;
            if n.is_dir() {
                dirs += 1;
            } else if n.is_file() {
                n.files = 1;
                files += 1;
                let stat = &mut self.exts[n.ext as usize];
                stat.bytes += n.size;
                stat.files += 1;
            }
        }
        let listed = &mut self.nodes[dir.index()];
        listed.flags &= !flags::PENDING;
        if unreadable {
            listed.flags |= flags::UNREADABLE;
        }
        let arena_len = self.nodes.len();
        let new = (first.0..arena_len as u32).map(NodeId);
        let had_children = self.nodes[dir.index()].children.len() > new.len();
        if had_children && self.pending.marks.get(dir.index()).is_none_or(|m| m & MARK_LISTED == 0) {
            // The children it had are in order: only the new ones need placing.
            for id in new {
                self.pending.mark(id, MARK_CHANGED, arena_len);
                self.pending.changed.push(id);
            }
        } else if self.pending.mark(dir, MARK_LISTED, arena_len) {
            self.pending.listed.push(dir);
        }
        if (size, files, dirs) != (0, 0, 0) {
            let mut cur = Some(dir);
            while let Some(id) = cur {
                let n = &mut self.nodes[id.index()];
                n.size += size;
                n.files += files;
                n.dirs += dirs;
                cur = n.parent;
                if self.pending.mark(id, MARK_CHANGED, arena_len) {
                    self.pending.changed.push(id);
                }
            }
        }
        first
    }

    /// Puts the children of every folder touched by [`Tree::add_listing`] since the last call
    /// back in order, largest first. The work is in proportion to what was added, not to the
    /// size of the tree, so this can run many times a second while a scan is on screen.
    pub fn settle(&mut self) {
        let mut pending = std::mem::take(&mut self.pending);
        pending.marks.resize(self.nodes.len(), 0);
        for &dir in &pending.listed {
            self.resort_children_of(dir);
        }
        // In every other folder with a changed child, the children that didn't change are
        // still in order. Take the changed ones out, sort them, and merge them back in. A
        // folder can have many thousands of children, so each place is found by binary search.
        let (mut ordered, mut kept, mut moved) = (Vec::new(), Vec::new(), Vec::new());
        for &id in &pending.changed {
            let Some(parent) = self.nodes[id.index()].parent else { continue };
            if pending.marks[parent.index()] & (MARK_LISTED | MARK_ORDERED) != 0 {
                continue;
            }
            pending.marks[parent.index()] |= MARK_ORDERED;
            ordered.push(parent);
            let mut children = std::mem::take(&mut self.nodes[parent.index()].children);
            kept.clear();
            moved.clear();
            for &child in &children {
                if pending.marks[child.index()] & MARK_CHANGED != 0 { moved.push(child) } else { kept.push(child) }
            }
            self.sort_children(&mut moved);
            children.clear();
            let mut from = 0;
            for &child in &moved {
                let at = from + kept[from..].partition_point(|&k| self.child_order(k, child).is_lt());
                children.extend_from_slice(&kept[from..at]);
                children.push(child);
                from = at;
            }
            children.extend_from_slice(&kept[from..]);
            self.nodes[parent.index()].children = children;
        }
        for id in pending.listed.drain(..).chain(pending.changed.drain(..)).chain(ordered) {
            pending.marks[id.index()] = 0;
        }
        self.pending = pending;
    }

    /// Adds an owned subtree under `parent` and returns the id of its top node.
    pub fn add_scan_tree(&mut self, parent: NodeId, node: ScanNode) -> NodeId {
        let ScanNode { name, size, flags: f, children } = node;
        let top = self.add_child(parent, &name, size, f);
        let mut stack = vec![(top, children)];
        while let Some((pid, children)) = stack.pop() {
            for child in children {
                let ScanNode { name, size, flags: f, children } = child;
                let cid = self.add_child(pid, &name, size, f);
                if !children.is_empty() {
                    stack.push((cid, children));
                }
            }
        }
        top
    }

    fn intern_ext(&mut self, name: &str) -> u32 {
        let ext = extension_of(name);
        if let Some(&idx) = self.ext_map.get(ext.as_str()) {
            return idx;
        }
        let idx = self.exts.len() as u32;
        self.exts.push(ExtStat { name: ext.clone().into_boxed_str(), bytes: 0, files: 0 });
        self.ext_map.insert(ext.into_boxed_str(), idx);
        idx
    }

    /// Sums sizes and counts bottom-up, sorts children and rebuilds extension statistics.
    pub fn finalize(&mut self) {
        self.recompute_subtree(self.root);
        self.rebuild_ext_stats();
    }

    /// Recomputes sizes/counts and child order for the subtree rooted at `id`.
    fn recompute_subtree(&mut self, id: NodeId) {
        let order = self.preorder_ids(id);
        for &nid in order.iter().rev() {
            let i = nid.index();
            if !self.nodes[i].is_dir() {
                let n = &mut self.nodes[i];
                n.files = u64::from(n.is_file());
                n.dirs = 0;
                continue;
            }
            let mut children = std::mem::take(&mut self.nodes[i].children);
            let (mut size, mut files, mut dirs) = (0u64, 0u64, 0u64);
            for &c in &children {
                let cn = &self.nodes[c.index()];
                size += cn.size;
                files += cn.files;
                dirs += cn.dirs + u64::from(cn.is_dir());
            }
            self.sort_children(&mut children);
            let n = &mut self.nodes[i];
            n.children = children;
            n.size = size;
            n.files = files;
            n.dirs = dirs;
        }
    }

    /// The order of two children of one folder: larger first, then by name.
    fn child_order(&self, a: NodeId, b: NodeId) -> std::cmp::Ordering {
        let (na, nb) = (&self.nodes[a.index()], &self.nodes[b.index()]);
        nb.size.cmp(&na.size).then_with(|| na.name.cmp(&nb.name))
    }

    fn sort_children(&self, children: &mut [NodeId]) {
        children.sort_unstable_by(|&a, &b| self.child_order(a, b));
    }

    fn resort_children_of(&mut self, id: NodeId) {
        let mut children = std::mem::take(&mut self.nodes[id.index()].children);
        self.sort_children(&mut children);
        self.nodes[id.index()].children = children;
    }

    /// All reachable node ids under `id` (inclusive), parents before children.
    fn preorder_ids(&self, id: NodeId) -> Vec<NodeId> {
        let mut order = Vec::new();
        let mut stack = vec![id];
        while let Some(n) = stack.pop() {
            order.push(n);
            stack.extend(self.nodes[n.index()].children.iter().copied());
        }
        order
    }

    /// Recounts bytes/files per extension over the reachable tree and re-sorts the table so
    /// index 0 is the extension with the most bytes. Node `ext` indices are remapped.
    pub fn rebuild_ext_stats(&mut self) {
        self.recount_exts();
        self.sort_exts();
    }

    /// Recounts bytes/files per extension over the reachable tree, leaving the table in the
    /// order it has.
    fn recount_exts(&mut self) {
        for e in &mut self.exts {
            e.bytes = 0;
            e.files = 0;
        }
        let mut stack = vec![self.root];
        while let Some(id) = stack.pop() {
            let n = &self.nodes[id.index()];
            if n.is_file() && n.ext != NO_EXT {
                let e = &mut self.exts[n.ext as usize];
                e.bytes += n.size;
                e.files += 1;
            }
            stack.extend(n.children.iter().copied());
        }
    }

    /// Re-sorts the extension table by total bytes, as [`Tree::rebuild_ext_stats`] does but
    /// trusting the totals it has (which [`Tree::add_listing`] keeps up to date). If the order
    /// changed, returns the new index of each old index, for remapping indices held elsewhere.
    pub fn sort_exts(&mut self) -> Option<Vec<u32>> {
        let mut order: Vec<u32> = (0..self.exts.len() as u32).collect();
        order.sort_by(|&a, &b| {
            let (ea, eb) = (&self.exts[a as usize], &self.exts[b as usize]);
            eb.bytes.cmp(&ea.bytes).then_with(|| eb.files.cmp(&ea.files)).then_with(|| ea.name.cmp(&eb.name))
        });
        if order.iter().enumerate().all(|(i, &o)| i as u32 == o) {
            return None;
        }
        let mut remap = vec![0u32; order.len()];
        for (new, &old) in order.iter().enumerate() {
            remap[old as usize] = new as u32;
        }
        let old_exts = std::mem::take(&mut self.exts);
        let mut slots: Vec<Option<ExtStat>> = old_exts.into_iter().map(Some).collect();
        self.exts = order.iter().map(|&old| slots[old as usize].take().unwrap_or_default()).collect();
        for n in &mut self.nodes {
            if n.ext != NO_EXT {
                n.ext = remap[n.ext as usize];
            }
        }
        for v in self.ext_map.values_mut() {
            *v = remap[*v as usize];
        }
        Some(remap)
    }

    /// Ancestors of `id` from the root down to and including `id`.
    pub fn ancestry(&self, id: NodeId) -> Vec<NodeId> {
        let mut chain = vec![id];
        let mut cur = id;
        while let Some(p) = self.nodes[cur.index()].parent {
            chain.push(p);
            cur = p;
        }
        chain.reverse();
        chain
    }

    /// Depth below the root (root = 0).
    pub fn depth_of(&self, id: NodeId) -> usize {
        self.ancestry(id).len() - 1
    }

    /// `true` if `id` is `ancestor` or lies below it.
    pub fn is_descendant_of(&self, id: NodeId, ancestor: NodeId) -> bool {
        let mut cur = Some(id);
        while let Some(c) = cur {
            if c == ancestor {
                return true;
            }
            cur = self.nodes[c.index()].parent;
        }
        false
    }

    /// `true` if `id` is still attached to the tree (not removed and not replaced by a rescan).
    pub fn is_reachable(&self, id: NodeId) -> bool {
        if id.index() >= self.nodes.len() {
            return false;
        }
        let mut cur = id;
        loop {
            let n = &self.nodes[cur.index()];
            if n.removed {
                return false;
            }
            match n.parent {
                None => return cur == self.root,
                Some(p) => {
                    if !self.nodes[p.index()].children.contains(&cur) {
                        return false;
                    }
                    cur = p;
                }
            }
        }
    }

    /// The filesystem path of a node, or `None` for nodes inside a synthetic `NO_PATH` group.
    pub fn path_of(&self, id: NodeId) -> Option<PathBuf> {
        // The virtual root of a multi-drive tree has no path of its own.
        self.path_under(&self.root_path, id).filter(|p| !p.as_os_str().is_empty())
    }

    /// The path of a node below `base` instead of the tree's own root path (an empty `base`
    /// gives the path relative to the root), or `None` inside a synthetic `NO_PATH` group.
    pub fn path_under(&self, base: &Path, id: NodeId) -> Option<PathBuf> {
        let chain = self.ancestry(id);
        let mut path = base.to_path_buf();
        for &n in chain.iter().skip(1) {
            let node = &self.nodes[n.index()];
            if node.flags & flags::NO_PATH != 0 {
                return None;
            }
            if node.flags & flags::GROUP != 0 {
                continue;
            }
            path.push(&*node.name);
        }
        Some(path)
    }

    /// Renames a node (e.g. the root of a tree built in memory).
    pub fn set_name(&mut self, id: NodeId, name: &str) {
        self.nodes[id.index()].name = name.into();
    }

    /// Makes folder `id` the root of the tree, with `root_path` as its path. Everything that
    /// was above or beside it stays in the arena but becomes unreachable.
    pub fn promote(&mut self, id: NodeId, root_path: impl Into<PathBuf>) {
        self.root = id;
        self.root_path = root_path.into();
        self.nodes[id.index()].parent = None;
        self.rebuild_ext_stats();
    }

    /// Extension index of the largest file reached by following the largest child downwards;
    /// used to color directories that are too small to subdivide in the treemap.
    pub fn dominant_ext(&self, id: NodeId) -> u32 {
        let n = &self.nodes[self.dominant_leaf(id).index()];
        if n.is_dir() { NO_EXT } else { n.ext }
    }

    /// The node reached by following the largest child downwards from `id` (`id` itself if it
    /// has no children): the item whose color a directory too small to subdivide takes.
    pub fn dominant_leaf(&self, id: NodeId) -> NodeId {
        let mut cur = id;
        while let Some(&c) = self.nodes[cur.index()].children.first() {
            cur = c;
        }
        cur
    }

    /// Detaches `id` (and its subtree) from the tree. Returns `false` for the root or an already
    /// removed node.
    ///
    /// The totals of the folders above it and of the file types are brought up to date. The
    /// file types keep their places, though: call [`Tree::sort_exts`] to order them again.
    pub fn remove(&mut self, id: NodeId) -> bool {
        if id == self.root || self.nodes[id.index()].removed {
            return false;
        }
        let Some(parent) = self.nodes[id.index()].parent else { return false };
        let n = &self.nodes[id.index()];
        let (size, files, dirs) = (n.size, n.files, n.dirs + u64::from(n.is_dir()));
        self.nodes[id.index()].removed = true;
        self.nodes[parent.index()].children.retain(|&c| c != id);
        let mut cur = Some(parent);
        while let Some(a) = cur {
            let an = &mut self.nodes[a.index()];
            an.size -= size;
            an.files -= files;
            an.dirs -= dirs;
            cur = an.parent;
            self.resort_children_of(a);
        }
        self.recount_exts();
        true
    }

    /// Takes everything out of folder `id`, for a scan that is about to read it again: the
    /// folder counts as not read yet ([`flags::PENDING`]) and [`Tree::add_listing`] fills it
    /// again. What it held stays in the arena but becomes unreachable.
    ///
    /// The totals of the folders above it and of the file types are brought up to date. The
    /// file types keep their places, though: call [`Tree::sort_exts`] to order them again.
    ///
    /// Returns what the folder held, which [`Tree::put_back`] takes to undo this.
    pub fn empty(&mut self, id: NodeId) -> Emptied {
        let n = &mut self.nodes[id.index()];
        let held = Emptied { children: std::mem::take(&mut n.children), size: n.size, files: n.files, dirs: n.dirs, flags: n.flags };
        n.flags = (n.flags & !flags::UNREADABLE) | flags::PENDING;
        self.set_totals(id, 0, 0, 0);
        self.recount_exts();
        held
    }

    /// Gives folder `id` back what [`Tree::empty`] took out of it, in place of anything added
    /// to it since. Totals are brought up to date the way [`Tree::empty`] does it.
    pub fn put_back(&mut self, id: NodeId, held: Emptied) {
        // Nothing may be waiting to be put in order among children that are about to go.
        self.settle();
        let n = &mut self.nodes[id.index()];
        n.children = held.children;
        n.flags = held.flags;
        self.set_totals(id, held.size, held.files, held.dirs);
        self.recount_exts();
    }

    /// Sets the totals of folder `id` and carries the change up to the root, keeping every
    /// folder on the way in its place among its siblings.
    fn set_totals(&mut self, id: NodeId, size: u64, files: u64, dirs: u64) {
        let n = &mut self.nodes[id.index()];
        let (old_size, old_files, old_dirs) = (n.size, n.files, n.dirs);
        (n.size, n.files, n.dirs) = (size, files, dirs);
        let mut cur = n.parent;
        while let Some(a) = cur {
            let an = &mut self.nodes[a.index()];
            an.size = an.size - old_size + size;
            an.files = an.files - old_files + files;
            an.dirs = an.dirs - old_dirs + dirs;
            cur = an.parent;
            self.resort_children_of(a);
        }
    }

    /// Pre-order traversal from `from` (children visited largest first), yielding
    /// `(id, depth relative to from)`. Descends at most `max_depth` levels below `from`.
    pub fn preorder(&self, from: NodeId, max_depth: Option<usize>) -> PreOrder<'_> {
        PreOrder { tree: self, stack: vec![(from, 0)], max_depth }
    }
}

/// Iterator returned by [`Tree::preorder`].
pub struct PreOrder<'a> {
    tree: &'a Tree,
    stack: Vec<(NodeId, usize)>,
    max_depth: Option<usize>,
}

impl Iterator for PreOrder<'_> {
    type Item = (NodeId, usize);

    fn next(&mut self) -> Option<Self::Item> {
        let (id, depth) = self.stack.pop()?;
        if self.max_depth.is_none_or(|m| depth < m) {
            let children = &self.tree.node(id).children;
            self.stack.extend(children.iter().rev().map(|&c| (c, depth + 1)));
        }
        Some((id, depth))
    }
}

/// Lowercase extension of a file name: the text after the last dot, if the dot is not the
/// first character (so `.gitignore` has no extension, matching `Path::extension`).
pub fn extension_of(name: &str) -> String {
    match name.rfind('.') {
        Some(pos) if pos > 0 && pos + 1 < name.len() => name[pos + 1..].to_lowercase(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, size: u64) -> ScanNode {
        ScanNode { name: name.into(), size, flags: 0, children: vec![] }
    }
    fn dir(name: &str, children: Vec<ScanNode>) -> ScanNode {
        ScanNode { name: name.into(), size: 0, flags: flags::DIR, children }
    }

    fn sample() -> Tree {
        Tree::from_scan(
            "R:\\root",
            dir(
                "root",
                vec![
                    file("a.txt", 10),
                    dir("sub", vec![file("b.TXT", 100), file("c.bin", 5), dir("empty", vec![])]),
                    file("noext", 1),
                    ScanNode { name: "link".into(), size: 0, flags: flags::LINK, children: vec![] },
                ],
            ),
        )
    }

    fn find(tree: &Tree, name: &str) -> NodeId {
        tree.preorder(tree.root(), None).map(|(id, _)| id).find(|&id| &*tree.node(id).name == name).unwrap()
    }

    /// Like `find`, but also finds nodes that are no longer part of the tree.
    fn find_any(tree: &Tree, name: &str) -> NodeId {
        (0..tree.arena_len() as u32).map(NodeId).find(|&id| &*tree.node(id).name == name).unwrap()
    }

    #[test]
    fn finalize_sums_and_sorts() {
        let t = sample();
        let root = t.node(t.root());
        assert_eq!(root.size, 116);
        assert_eq!(root.files, 4);
        assert_eq!(root.dirs, 2);
        let names: Vec<_> = root.children.iter().map(|&c| &*t.node(c).name).collect();
        assert_eq!(names, ["sub", "a.txt", "noext", "link"]);
        let sub = t.node(find(&t, "sub"));
        assert_eq!((sub.size, sub.files, sub.dirs), (105, 2, 1));
    }

    #[test]
    fn ext_stats_sorted_and_case_insensitive() {
        let t = sample();
        let exts = t.exts();
        assert_eq!(&*exts[0].name, "txt");
        assert_eq!((exts[0].bytes, exts[0].files), (110, 2));
        assert_eq!(&*exts[1].name, "bin");
        assert_eq!(&*exts[2].name, "");
        let b = t.node(find(&t, "b.TXT"));
        assert_eq!(b.ext, 0);
    }

    #[test]
    fn remove_updates_ancestors_and_exts() {
        let mut t = sample();
        let b = find(&t, "b.TXT");
        assert!(t.remove(b));
        assert!(!t.remove(b));
        let root = t.node(t.root());
        assert_eq!((root.size, root.files), (16, 3));
        let sub = t.node(find(&t, "sub"));
        assert_eq!((sub.size, sub.files), (5, 1));
        // "a.txt" (10) is now larger than "sub" (5).
        assert_eq!(&*t.node(t.node(t.root()).children[0]).name, "a.txt");
        assert_eq!(&*t.exts()[0].name, "txt");
        assert_eq!(t.exts()[0].bytes, 10);
        assert!(!t.is_reachable(b));
        let sub_id = find(&t, "sub");
        let c = find(&t, "c.bin");
        assert!(t.is_reachable(c));
        assert!(t.remove(sub_id));
        assert!(!t.is_reachable(c), "descendants of a removed node are unreachable");
        assert_eq!(t.node(t.root()).dirs, 0);
        assert!(!t.remove(t.root()));
    }

    #[test]
    fn an_emptied_folder_is_filled_again_or_gets_its_contents_back() {
        let children = |t: &Tree, id: NodeId| -> Vec<String> { t.node(id).children.iter().map(|&c| t.node(c).name.to_string()).collect() };
        let mut t = sample();
        let before = outline(&t);
        let (sub, old_child) = (find(&t, "sub"), find(&t, "b.TXT"));

        // Emptied, the folder counts as not read yet. Everything above it follows, and so do
        // the file types.
        let held = t.empty(sub);
        assert!(t.node(sub).is_pending() && t.node(sub).children.is_empty());
        assert!(t.is_reachable(sub) && !t.is_reachable(old_child));
        let root = t.node(t.root());
        assert_eq!((root.size, root.files, root.dirs), (10 + 1, 2, 1));
        assert_eq!(children(&t, t.root()), ["a.txt", "noext", "link", "sub"]);
        let txt = t.exts().iter().find(|e| &*e.name == "txt").unwrap();
        assert_eq!((txt.bytes, txt.files), (10, 1));
        assert!(t.exts().iter().all(|e| &*e.name != "bin" || e.files == 0));

        // It is filled again the way a scan fills any folder.
        let first = t.add_listing(sub, false, [entry("new.dat", 1000, 0), entry("d", 0, flags::DIR)]);
        let d = NodeId(first.0 + 1);
        t.add_listing(d, false, [entry("x.txt", 1, 0)]);
        t.settle();
        t.sort_exts();
        assert!(!t.node(sub).is_pending());
        let root = t.node(t.root());
        assert_eq!((root.size, root.files, root.dirs), (10 + 1 + 1001, 2 + 2, 2));
        assert_eq!(children(&t, t.root()), ["sub", "a.txt", "noext", "link"]);
        assert_eq!(&*t.exts()[0].name, "dat");
        assert!(t.preorder(t.root(), None).all(|(id, _)| &*t.node(id).name != "b.TXT"));

        // Or it gets back what it held, and the tree is as it was.
        t.put_back(sub, held);
        t.sort_exts();
        assert_eq!(outline(&t), before);
        assert!(t.is_reachable(old_child) && !t.is_reachable(d));
    }

    #[test]
    fn paths_skip_groups_and_stop_at_no_path() {
        let mut t = Tree::new("C:\\");
        let root = t.root();
        let meta = t.add_child(root, "<NTFS metadata>", 0, flags::DIR | flags::GROUP);
        let mft = t.add_child(meta, "$MFT", 5, 0);
        let orphans = t.add_child(root, "<Orphaned>", 0, flags::DIR | flags::NO_PATH);
        let lost = t.add_child(orphans, "lost.txt", 1, 0);
        t.finalize();
        assert_eq!(t.path_of(mft).unwrap(), PathBuf::from("C:\\$MFT"));
        assert_eq!(t.path_of(lost), None);
        assert_eq!(t.path_of(root).unwrap(), PathBuf::from("C:\\"));
    }

    fn entry(name: &str, size: u64, flags: u8) -> Entry {
        Entry { name: name.into(), size, flags }
    }

    /// Everything a tree shows: each node with its totals and file type, children in order,
    /// then the file types that have files.
    fn outline(t: &Tree) -> Vec<String> {
        let nodes = t.preorder(t.root(), None).map(|(id, depth)| {
            let n = t.node(id);
            let ext = t.exts().get(n.ext as usize).map(|e| &*e.name);
            format!("{depth} {} {} {} {} {:#x} {ext:?}", n.name, n.size, n.files, n.dirs, n.flags)
        });
        let mut exts: Vec<String> = t.exts().iter().filter(|e| e.files > 0).map(|e| format!("ext {} {} {}", e.name, e.bytes, e.files)).collect();
        exts.sort();
        nodes.chain(exts).collect()
    }

    #[test]
    fn a_listing_updates_totals_all_the_way_up() {
        let mut t = Tree::new("root");
        let first = t.add_listing(t.root(), false, [entry("a.txt", 10, 0), entry("sub", 0, flags::DIR), entry("link", 0, flags::LINK)]);
        let sub = NodeId(first.0 + 1);
        assert_eq!(&*t.node(sub).name, "sub");
        let deep = t.add_listing(sub, false, [entry("deep", 0, flags::DIR)]);
        t.add_listing(deep, true, [entry("b.TXT", 100, 0), entry("c.bin", 5, 0)]);
        t.settle();

        let root = t.node(t.root());
        assert_eq!((root.size, root.files, root.dirs), (115, 3, 2));
        let names: Vec<_> = root.children.iter().map(|&c| &*t.node(c).name).collect();
        assert_eq!(names, ["sub", "a.txt", "link"]);
        assert_eq!((t.node(sub).size, t.node(sub).files, t.node(sub).dirs), (105, 2, 1));
        assert!(t.node(deep).is_unreadable());
        assert!(!t.node(sub).is_pending() && !t.node(deep).is_pending());
        assert_eq!(t.node(first).files, 1);
        assert_eq!(t.node(NodeId(first.0 + 2)).files, 0, "a link is not a file");
        // File types are counted as files arrive; putting them in order is a separate step.
        let txt = t.exts().iter().find(|e| &*e.name == "txt").unwrap();
        assert_eq!((txt.bytes, txt.files), (110, 2));
    }

    #[test]
    fn settling_moves_a_folder_that_grew_past_its_siblings() {
        let mut t = Tree::new("root");
        let first = t.add_listing(
            t.root(),
            false,
            [entry("a", 0, flags::DIR), entry("b", 0, flags::DIR), entry("c", 0, flags::DIR), entry("f.bin", 50, 0)],
        );
        let (a, b, c) = (first, NodeId(first.0 + 1), NodeId(first.0 + 2));
        t.settle();
        assert!(t.node(a).is_pending(), "found, but its contents haven't been added");
        assert!(!t.node(NodeId(first.0 + 3)).is_pending(), "only folders wait for contents");
        let order = |t: &Tree| t.node(t.root()).children.iter().map(|&c| t.node(c).name.to_string()).collect::<Vec<_>>().join(" ");
        assert_eq!(order(&t), "f.bin a b c");

        // Two folders grow in the same round, the one further down by more.
        t.add_listing(b, false, [entry("x", 60, 0)]);
        t.add_listing(c, false, [entry("y", 70, 0)]);
        t.settle();
        assert_eq!(order(&t), "c b f.bin a");

        // A folder deep inside "a" grows: every folder above it is put back in order.
        let inner = t.add_listing(a, false, [entry("inner", 0, flags::DIR), entry("small", 1, 0)]);
        t.settle();
        assert_eq!(order(&t), "c b f.bin a");
        t.add_listing(inner, false, [entry("z", 500, 0)]);
        t.settle();
        assert_eq!(order(&t), "a c b f.bin");
        let in_a: Vec<_> = t.node(a).children.iter().map(|&c| &*t.node(c).name).collect();
        assert_eq!(in_a, ["inner", "small"]);
    }

    /// Grows a random tree a folder at a time, settling at random moments, and checks after
    /// each settle that it is exactly the tree `finalize` builds from the same nodes.
    #[test]
    fn a_tree_grown_by_listings_matches_a_finalized_one() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut rand = move |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % below
        };
        for round in 0..12 {
            let mut t = Tree::new("root");
            // Folders not listed yet. Taking them in random order is what a parallel walk does.
            let mut open = vec![t.root()];
            let mut settles = 0;
            while !open.is_empty() && t.arena_len() < 1500 {
                let at = rand(open.len() as u64) as usize;
                let dir = open.swap_remove(at);
                let entries: Vec<Entry> = (0..rand(12))
                    .map(|i| match rand(10) {
                        0..=2 => entry(&format!("dir{i}"), 0, flags::DIR),
                        3 => entry(&format!("link{i}"), 0, flags::LINK),
                        // Few distinct sizes, so equal sizes (ordered by name) are common.
                        _ => entry(&format!("file{i}.{}", ["txt", "bin", "LOG", "jpg"][rand(4) as usize]), rand(4) * rand(1000), 0),
                    })
                    .collect();
                let count = entries.len() as u32;
                // Sometimes in two parts, as a big folder arrives, with a settle in between.
                let mut second = Vec::new();
                let mut entries = entries;
                if rand(3) == 0 {
                    second = entries.split_off(entries.len() / 2);
                }
                let first = t.add_listing(dir, rand(20) == 0, entries);
                if !second.is_empty() {
                    if rand(2) == 0 {
                        t.settle();
                    }
                    t.add_listing(dir, false, second);
                }
                open.extend((first.0..first.0 + count).map(NodeId).filter(|&id| t.node(id).is_dir()));
                if rand(4) == 0 {
                    t.settle();
                    settles += 1;
                    let mut expected = t.clone();
                    expected.finalize();
                    assert_eq!(outline(&t), outline(&expected), "round {round}, settle {settles}");
                }
            }
            t.settle();
            t.sort_exts();
            let mut expected = t.clone();
            expected.finalize();
            assert_eq!(outline(&t), outline(&expected), "round {round}, at the end");
            let exts = |t: &Tree| t.exts().iter().map(|e| e.name.to_string()).collect::<Vec<_>>();
            assert_eq!(exts(&t), exts(&expected), "round {round}: file types in the same order");
        }
    }

    #[test]
    fn sorting_file_types_says_where_each_one_went() {
        let mut t = Tree::new("root");
        t.add_listing(t.root(), false, [entry("a.txt", 10, 0), entry("b.bin", 5, 0)]);
        t.settle();
        assert_eq!(t.sort_exts(), None, "already in order");
        t.add_listing(t.root(), false, [entry("c.bin", 20, 0), entry("d.log", 30, 0)]);
        t.settle();
        // txt was 0, bin 1 and log 2; by size it is log (30), bin (25), txt (10).
        assert_eq!(t.sort_exts(), Some(vec![2, 1, 0]));
        let names: Vec<_> = t.exts().iter().map(|e| &*e.name).collect();
        assert_eq!(names, ["log", "bin", "txt"]);
        assert_eq!(t.node(find(&t, "a.txt")).ext, 2);
    }

    #[test]
    fn promoting_a_folder_makes_it_the_root() {
        let mut t = Tree::virtual_root("both");
        let first = t.add_listing(t.root(), false, [entry("one", 0, flags::DIR), entry("two", 0, flags::DIR)]);
        t.add_listing(first, false, [entry("a.txt", 5, 0)]);
        t.add_listing(NodeId(first.0 + 1), false, [entry("b.bin", 9, 0)]);
        t.settle();
        let old_root = t.root();
        t.promote(first, "one");
        assert_eq!(t.root(), first);
        assert_eq!(t.root_path(), Path::new("one"));
        assert!(!t.is_reachable(old_root));
        assert!(!t.is_reachable(find_any(&t, "b.bin")));
        assert_eq!(t.path_of(find(&t, "a.txt")).unwrap(), Path::new("one").join("a.txt"));
        let with_files: Vec<_> = t.exts().iter().filter(|e| e.files > 0).map(|e| &*e.name).collect();
        assert_eq!(with_files, ["txt"], "what is no longer in the tree is not counted");
    }

    #[test]
    fn preorder_depth_limit() {
        let t = sample();
        let shallow: Vec<_> = t.preorder(t.root(), Some(1)).collect();
        assert_eq!(shallow.len(), 5);
        assert_eq!(t.preorder(t.root(), None).count(), 8);
    }

    #[test]
    fn extensions() {
        assert_eq!(extension_of("a.TXT"), "txt");
        assert_eq!(extension_of("archive.tar.gz"), "gz");
        assert_eq!(extension_of(".gitignore"), "");
        assert_eq!(extension_of("noext"), "");
        assert_eq!(extension_of("trailing."), "");
    }
}

//! The scanned directory tree, stored as an arena of nodes indexed by [`NodeId`].
//!
//! A tree is built in one of two ways:
//! - All at once: add nodes with [`Tree::add_child`] (as a comparison does) or from a
//!   [`ScanNode`], then call [`Tree::finalize`], which sums sizes bottom-up, sorts children
//!   largest-first and builds the per-extension statistics.
//! - A folder at a time, while it is on screen: after some calls of [`Tree::add_listing`],
//!   [`Tree::settle`] brings the folders above up to date and in order. This is how a scan arrives.

use std::borrow::Cow;
use std::collections::{BinaryHeap, HashMap};
use std::ops::{Add, AddAssign, Sub};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rayon::prelude::*;

use crate::util::format_ago;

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

/// Bit flags stored in [`Node::flags`]. Saved scans have these numbers in them (see
/// [`crate::saved`]), so none may ever mean something else.
pub mod flags {
    /// A directory (has children, or could have).
    pub const DIR: u8 = 1;
    /// A directory whose contents could not be listed.
    pub const UNREADABLE: u8 = 2;
    /// A symlink, junction or mount point. Never followed; shown as a zero-size leaf.
    pub const LINK: u8 = 4;
    /// A synthetic grouping node (e.g. `<NTFS metadata>`) that is skipped when building paths.
    pub const GROUP: u8 = 8;
    /// A node that, like its descendants, has no reliable path: `<Orphaned>`, or an item whose
    /// name isn't valid Unicode.
    pub const NO_PATH: u8 = 16;
    /// A directory that a running scan has found but not read yet: its contents are still to
    /// come (see [`Tree::add_listing`](super::Tree::add_listing)). No finished scan has any.
    pub const PENDING: u8 = 32;
}

/// Which of its two sizes an item counts with: it decides the order of the tree, the shares of the
/// items and the areas in the treemap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, clap::ValueEnum)]
pub enum Measure {
    /// How much is in a file.
    #[default]
    Size,
    /// How much of the disk a file takes up.
    Disk,
}

impl Measure {
    pub const ALL: [Measure; 2] = [Measure::Size, Measure::Disk];

    /// What to call it, in the heading of a column.
    pub fn label(self) -> &'static str {
        match self {
            Measure::Size => "Size",
            Measure::Disk => "On disk",
        }
    }
}

/// The two sizes of an item, in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sizes {
    /// How much is in it.
    pub size: u64,
    /// How much of the disk it takes up: usually a little more, because a disk is handed out in
    /// clusters. But less for a file that is compressed, sparse, or kept online.
    pub on_disk: u64,
}

impl Sizes {
    #[inline]
    pub fn by(self, measure: Measure) -> u64 {
        match measure {
            Measure::Size => self.size,
            Measure::Disk => self.on_disk,
        }
    }
}

/// The sizes of something that takes up exactly as much as is in it.
impl From<u64> for Sizes {
    fn from(size: u64) -> Self {
        Self { size, on_disk: size }
    }
}

impl Add for Sizes {
    type Output = Self;
    fn add(self, other: Self) -> Self {
        Self { size: self.size + other.size, on_disk: self.on_disk + other.on_disk }
    }
}

impl AddAssign for Sizes {
    fn add_assign(&mut self, other: Self) {
        *self = *self + other;
    }
}

impl Sub for Sizes {
    type Output = Self;
    fn sub(self, other: Self) -> Self {
        Self { size: self.size - other.size, on_disk: self.on_disk - other.on_disk }
    }
}

/// One item of a [`Tree`], as [`Tree::node`] shows it.
#[derive(Clone, Copy)]
pub struct Node<'a> {
    /// The names of all items, and which part of that is the name of this one.
    names: &'a str,
    name_at: u32,
    name_len: u16,
    pub parent: Option<NodeId>,
    /// Children, sorted by [`Self::weight`] (largest first) after [`Tree::finalize`].
    pub children: &'a [NodeId],
    /// Logical size in bytes (for directories: the sum over the subtree).
    pub size: u64,
    /// Bytes taken up on the disk (for directories: the sum over the subtree).
    pub on_disk: u64,
    /// The one of these two sizes that counts, going by [`Tree::measure`].
    pub weight: u64,
    /// Number of files in the subtree (1 for a file, 0 for a link).
    pub files: u64,
    /// Number of directories in the subtree, excluding this node.
    pub dirs: u64,
    /// The file type, for [`Tree::ext`], or [`NO_EXT`].
    pub ext: u32,
    pub flags: u8,
    /// Set when the node was deleted from the tree (it stays in the arena but is unreachable).
    pub removed: bool,
}

impl<'a> Node<'a> {
    pub fn sizes(&self) -> Sizes {
        Sizes { size: self.size, on_disk: self.on_disk }
    }
    pub fn name(&self) -> &'a str {
        name_in(self.names, self.name_at, self.name_len)
    }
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

/// How a tree keeps an item. There can be millions, so this holds only what every item has: what
/// only folders have is in a [`Folder`], and the names are all in one string.
#[derive(Clone, Debug)]
struct Record {
    sizes: Sizes,
    /// [`NO_PARENT`] for the root.
    parent: NodeId,
    /// For a folder, the number of its [`Folder`]. For anything else, its file type.
    detail: u32,
    name_at: u32,
    name_len: u16,
    flags: u8,
    removed: bool,
}

const NO_PARENT: NodeId = NodeId(u32::MAX);

// A field that doesn't fit in here costs 8 bytes for each of possibly millions of items.
const _: () = assert!(size_of::<Record>() == 32);

impl Record {
    #[inline]
    fn parent(&self) -> Option<NodeId> {
        (self.parent != NO_PARENT).then_some(self.parent)
    }
    #[inline]
    fn is_dir(&self) -> bool {
        self.flags & flags::DIR != 0
    }
    #[inline]
    fn is_file(&self) -> bool {
        self.flags & (flags::DIR | flags::LINK) == 0
    }
}

/// What a tree keeps for each folder besides its [`Record`].
#[derive(Clone, Debug, Default)]
struct Folder {
    children: Vec<NodeId>,
    files: u32,
    dirs: u32,
}

fn name_in(names: &str, at: u32, len: u16) -> &str {
    &names[at as usize..at as usize + usize::from(len)]
}

/// Totals for one file extension.
#[derive(Clone, Debug, Default)]
pub struct ExtStat {
    /// Lowercase extension without the dot; empty for files without an extension.
    pub name: Box<str>,
    pub sizes: Sizes,
    pub files: u64,
}

impl ExtStat {
    /// The bytes of this type in `tree`, going by its [`Tree::measure`].
    pub fn weight_in(&self, tree: &Tree) -> u64 {
        self.sizes.by(tree.measure)
    }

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
    /// When the scan began, if that is known.
    pub began: Option<SystemTime>,
    pub elapsed: Duration,
    /// Directories that could not be listed.
    pub unreadable: u64,
    /// MFT records skipped because they were malformed or torn.
    pub bad_records: u64,
    /// For a saved scan, the file it was opened from.
    pub file: Option<PathBuf>,
}

impl ScanInfo {
    /// How long ago the scan was, e.g. `3 days ago`.
    pub fn ago(&self) -> String {
        // (A clock that was set back since makes it a scan from the future.)
        self.began.map_or_else(|| "at an unknown time".to_owned(), |at| format_ago(at.elapsed().unwrap_or_default()))
    }
}

/// One item of a folder, as a scanner lists it (see [`Tree::add_listing`]).
#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    /// Not used for folders, whose sizes are the sums of what they hold.
    pub sizes: Sizes,
    pub flags: u8,
}

/// What a folder held before [`Tree::empty`] took it out.
#[derive(Debug)]
pub struct Emptied {
    folder: Folder,
    sizes: Sizes,
    flags: u8,
}

impl Emptied {
    fn totals(&self) -> Totals {
        Totals { sizes: self.sizes, files: self.folder.files, dirs: self.folder.dirs }
    }
}

/// What something adds to the folders above it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Totals {
    sizes: Sizes,
    files: u32,
    dirs: u32,
}

/// How the children of a folder are ordered: larger first, then by name.
struct Order<'a> {
    nodes: &'a [Record],
    names: &'a str,
    measure: Measure,
}

impl Order<'_> {
    fn of(&self, a: NodeId, b: NodeId) -> std::cmp::Ordering {
        let (a, b) = (&self.nodes[a.index()], &self.nodes[b.index()]);
        let weight = |r: &Record| r.sizes.by(self.measure);
        let name = |r: &Record| name_in(self.names, r.name_at, r.name_len);
        weight(b).cmp(&weight(a)).then_with(|| name(a).cmp(name(b)))
    }

    fn sort(&self, children: &mut [NodeId]) {
        children.sort_unstable_by(|&a, &b| self.of(a, b));
    }
}

/// What is waiting for [`Tree::settle`].
#[derive(Clone, Debug, Default)]
struct Pending {
    /// Folders that something was added to, and what that adds to the folders above them.
    grown: BinaryHeap<Grown>,
    /// Folders that got their first children: these are sorted from scratch.
    listed: Vec<NodeId>,
    /// Nodes that may be in the wrong place among their siblings: their totals changed, or
    /// they were added to a folder that already had children.
    changed: Vec<NodeId>,
    /// Per node, which of the marks below are set. It can be shorter than the arena.
    marks: Vec<u8>,
}

/// A folder that grew, in an order that has the folder furthest down the arena first. That is
/// always one that no other folder in the list is above of: a folder comes before its contents.
#[derive(Clone, Copy, Debug)]
struct Grown {
    folder: NodeId,
    by: Totals,
}

impl PartialEq for Grown {
    fn eq(&self, other: &Self) -> bool {
        self.folder == other.folder
    }
}

impl Eq for Grown {}

impl PartialOrd for Grown {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Grown {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.folder.cmp(&other.folder)
    }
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

/// An owned tree, a convenient way to write one out by hand (see [`Tree::from_scan`]). Every file
/// in it takes up exactly its size.
#[derive(Debug, Default, Clone)]
pub struct ScanNode {
    pub name: String,
    pub size: u64,
    pub flags: u8,
    pub children: Vec<ScanNode>,
}

#[derive(Clone, Debug)]
pub struct Tree {
    nodes: Vec<Record>,
    folders: Vec<Folder>,
    /// The names of all items, one after the other.
    names: String,
    root: NodeId,
    root_path: PathBuf,
    /// The file types in the order they were found, which is what [`Node::ext`] counts in.
    exts: Vec<ExtStat>,
    ext_map: HashMap<Box<str>, u32>,
    /// The file types by size, largest first, as indices into `exts`. And for each one in
    /// `exts`, its place in that order. [`Tree::sort_exts`] brings both up to date.
    ext_order: Vec<u32>,
    ext_rank: Vec<u32>,
    measure: Measure,
    pending: Pending,
    pub info: ScanInfo,
}

impl Tree {
    /// Creates a tree containing only a root directory for `root_path`.
    pub fn new(root_path: impl Into<PathBuf>) -> Self {
        let root_path = root_path.into();
        let name = root_path.display().to_string();
        Self::with_root(root_path, &name, 0)
    }

    /// Like [`Self::new`], with a root that has this name and also these flags.
    pub fn with_root(root_path: impl Into<PathBuf>, name: &str, root_flags: u8) -> Self {
        let root_flags = root_flags | flags::DIR;
        let root = Record { sizes: Sizes::default(), parent: NO_PARENT, detail: 0, name_at: 0, name_len: 0, flags: root_flags, removed: false };
        let mut tree = Self {
            nodes: vec![root],
            folders: vec![Folder::default()],
            names: String::new(),
            root: NodeId(0),
            root_path: root_path.into(),
            exts: Vec::new(),
            ext_map: HashMap::new(),
            ext_order: Vec::new(),
            ext_rank: Vec::new(),
            measure: Measure::default(),
            pending: Pending::default(),
            info: ScanInfo::default(),
        };
        tree.set_name(tree.root, name);
        tree
    }

    /// A tree whose root only groups its children, such as several drives side by side. The
    /// root has no path of its own, so each child's name is a full path.
    pub fn virtual_root(name: &str) -> Self {
        Self::with_root(PathBuf::new(), name, flags::GROUP)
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

    /// Whether this is a saved scan that was opened. The disk may look different by now, so nothing
    /// may be deleted because of what it shows.
    pub fn is_saved(&self) -> bool {
        self.info.file.is_some()
    }

    /// Which size of its items the tree goes by.
    #[inline]
    pub fn measure(&self) -> Measure {
        self.measure
    }

    /// Makes the tree go by the other size of its items: puts the contents of every folder, and the
    /// file types, in the order of that one.
    pub fn set_measure(&mut self, measure: Measure) {
        if self.measure == measure {
            return;
        }
        self.settle();
        self.measure = measure;
        let order = Order { nodes: &self.nodes, names: &self.names, measure };
        self.folders.par_iter_mut().for_each(|folder| order.sort(&mut folder.children));
        self.sort_exts();
    }

    #[inline]
    pub fn node(&self, id: NodeId) -> Node<'_> {
        let r = &self.nodes[id.index()];
        let (children, files, dirs, ext) = if r.is_dir() {
            let f = &self.folders[r.detail as usize];
            (&f.children[..], f.files.into(), f.dirs.into(), NO_EXT)
        } else {
            (&[][..], u64::from(r.is_file()), 0, r.detail)
        };
        Node {
            names: &self.names,
            name_at: r.name_at,
            name_len: r.name_len,
            parent: r.parent(),
            children,
            size: r.sizes.size,
            on_disk: r.sizes.on_disk,
            weight: r.sizes.by(self.measure),
            files,
            dirs,
            ext,
            flags: r.flags,
            removed: r.removed,
        }
    }

    /// What is kept for folder `id`. Panics if `id` is something else, which has no children:
    /// its `detail` would lead to the data of an unrelated folder.
    fn folder_mut(&mut self, id: NodeId) -> &mut Folder {
        let r = &self.nodes[id.index()];
        assert!(r.is_dir(), "{:?} is not a folder", name_in(&self.names, r.name_at, r.name_len));
        &mut self.folders[r.detail as usize]
    }

    /// Number of nodes in the arena (including removed and unreachable ones).
    pub fn arena_len(&self) -> usize {
        self.nodes.len()
    }

    /// The file type that [`Node::ext`] says is number `ext` (`None` for [`NO_EXT`]). A type
    /// keeps its number for as long as the tree exists, whatever happens to its size.
    pub fn ext(&self, ext: u32) -> Option<&ExtStat> {
        self.exts.get(ext as usize)
    }

    /// All file types with their numbers, the one with the most bytes (going by
    /// [`Tree::measure`]) first.
    pub fn exts_by_size(&self) -> impl Iterator<Item = (u32, &ExtStat)> {
        self.ext_order.iter().map(|&ext| (ext, &self.exts[ext as usize]))
    }

    /// The place of file type `ext` among [`Tree::exts_by_size`] (0 = largest).
    pub fn ext_rank(&self, ext: u32) -> Option<usize> {
        self.ext_rank.get(ext as usize).map(|&rank| rank as usize)
    }

    /// Appends a child under `parent`, which must be a folder. Sizes of ancestors are not
    /// updated until [`Tree::finalize`] runs.
    pub fn add_child(&mut self, parent: NodeId, name: &str, sizes: impl Into<Sizes>, node_flags: u8) -> NodeId {
        let id = NodeId(u32::try_from(self.nodes.len()).expect("more than 4 billion nodes"));
        let (sizes, detail) = if node_flags & flags::DIR != 0 {
            self.folders.push(Folder::default());
            (Sizes::default(), self.folders.len() as u32 - 1)
        } else {
            (sizes.into(), self.intern_ext(name))
        };
        let (name_at, name_len) = self.store_name(name);
        self.nodes.push(Record { sizes, parent, detail, name_at, name_len, flags: node_flags, removed: false });
        self.folder_mut(parent).children.push(id);
        id
    }

    /// Adds `name` to the names and returns where it is. (File systems allow a few hundred
    /// bytes. Only the name of a root can be long, and then it is cut off at 64 KB.)
    fn store_name(&mut self, name: &str) -> (u32, u16) {
        let at = u32::try_from(self.names.len()).expect("more than 4 GB of names");
        let len = name.floor_char_boundary(usize::from(u16::MAX));
        self.names.push_str(&name[..len]);
        (at, len as u16)
    }

    /// Adds the entries of folder `dir`, and to the totals of the file types. Use it to grow a
    /// tree that is already on screen: unlike [`Tree::add_child`], it needs no
    /// [`Tree::finalize`] afterwards. The totals of `dir` and of every folder above it, and the
    /// order of children, are left for [`Tree::settle`], which must run before the tree is read
    /// again.
    ///
    /// Folders among the entries are marked [`flags::PENDING`] until their own listing is added.
    /// A big folder can be added in several parts.
    ///
    /// Returns the id of the first new node; the others follow it in the order given.
    pub fn add_listing(&mut self, dir: NodeId, unreadable: bool, entries: impl IntoIterator<Item = Entry>) -> NodeId {
        let first = NodeId(u32::try_from(self.nodes.len()).expect("more than 4 billion nodes"));
        let mut added = Totals::default();
        for entry in entries {
            let pending = if entry.flags & flags::DIR != 0 { flags::PENDING } else { 0 };
            let id = self.add_child(dir, &entry.name, entry.sizes, entry.flags | pending);
            let n = &self.nodes[id.index()];
            added.sizes += n.sizes;
            if n.is_dir() {
                added.dirs += 1;
            } else if n.is_file() {
                added.files += 1;
                let stat = &mut self.exts[n.detail as usize];
                stat.sizes += n.sizes;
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
        let had_children = self.folder_mut(dir).children.len() > new.len();
        if had_children && self.pending.marks.get(dir.index()).is_none_or(|m| m & MARK_LISTED == 0) {
            // The children it had are in order: only the new ones need placing.
            for id in new {
                self.pending.mark(id, MARK_CHANGED, arena_len);
                self.pending.changed.push(id);
            }
        } else if self.pending.mark(dir, MARK_LISTED, arena_len) {
            self.pending.listed.push(dir);
        }
        if added != Totals::default() {
            self.pending.grown.push(Grown { folder: dir, by: added });
        }
        first
    }

    /// Brings the totals of every folder up to date with what [`Tree::add_listing`] has added
    /// since the last call, and puts their children back in order, largest first. The work is in
    /// proportion to what was added, not to the size of the tree, so this can run many times a
    /// second while a scan is on screen.
    pub fn settle(&mut self) {
        let mut pending = std::mem::take(&mut self.pending);
        pending.marks.resize(self.nodes.len(), 0);
        // From the bottom up, so each folder passes on all that was added below it in one go.
        while let Some(Grown { folder: id, mut by }) = pending.grown.pop() {
            while let Some(more) = pending.grown.peek().filter(|g| g.folder == id).map(|g| g.by) {
                pending.grown.pop();
                by = Totals { sizes: by.sizes + more.sizes, files: by.files + more.files, dirs: by.dirs + more.dirs };
            }
            let n = &mut self.nodes[id.index()];
            n.sizes += by.sizes;
            let parent = n.parent();
            let folder = self.folder_mut(id);
            folder.files += by.files;
            folder.dirs += by.dirs;
            if pending.marks[id.index()] & MARK_CHANGED == 0 {
                pending.marks[id.index()] |= MARK_CHANGED;
                pending.changed.push(id);
            }
            if let Some(parent) = parent {
                pending.grown.push(Grown { folder: parent, by });
            }
        }
        for &dir in &pending.listed {
            self.resort_children_of(dir);
        }
        // In every other folder with a changed child, the children that didn't change are
        // still in order. Take the changed ones out, sort them, and merge them back in. A
        // folder can have many thousands of children, so each place is found by binary search.
        let (mut ordered, mut kept, mut moved) = (Vec::new(), Vec::new(), Vec::new());
        for &id in &pending.changed {
            let Some(parent) = self.nodes[id.index()].parent() else { continue };
            if pending.marks[parent.index()] & (MARK_LISTED | MARK_ORDERED) != 0 {
                continue;
            }
            pending.marks[parent.index()] |= MARK_ORDERED;
            ordered.push(parent);
            let mut children = std::mem::take(&mut self.folder_mut(parent).children);
            kept.clear();
            moved.clear();
            for &child in &children {
                if pending.marks[child.index()] & MARK_CHANGED != 0 { moved.push(child) } else { kept.push(child) }
            }
            self.order().sort(&mut moved);
            children.clear();
            let mut from = 0;
            let order = self.order();
            for &child in &moved {
                let at = from + kept[from..].partition_point(|&k| order.of(k, child).is_lt());
                children.extend_from_slice(&kept[from..at]);
                children.push(child);
                from = at;
            }
            children.extend_from_slice(&kept[from..]);
            self.folder_mut(parent).children = children;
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
        if let Some(&idx) = self.ext_map.get(&*ext) {
            return idx;
        }
        let idx = self.exts.len() as u32;
        self.exts.push(ExtStat { name: (&*ext).into(), ..Default::default() });
        self.ext_rank.push(self.ext_order.len() as u32);
        self.ext_order.push(idx);
        self.ext_map.insert(ext.into(), idx);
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
                continue;
            }
            let mut children = std::mem::take(&mut self.folder_mut(nid).children);
            let (mut sizes, mut files, mut dirs) = (Sizes::default(), 0u32, 0u32);
            for &c in &children {
                let r = &self.nodes[c.index()];
                sizes += r.sizes;
                if r.is_dir() {
                    let folder = &self.folders[r.detail as usize];
                    files += folder.files;
                    dirs += folder.dirs + 1;
                } else {
                    files += u32::from(r.is_file());
                }
            }
            self.order().sort(&mut children);
            self.nodes[i].sizes = sizes;
            *self.folder_mut(nid) = Folder { children, files, dirs };
        }
    }

    /// The order of the children of a folder.
    fn order(&self) -> Order<'_> {
        Order { nodes: &self.nodes, names: &self.names, measure: self.measure }
    }

    fn resort_children_of(&mut self, id: NodeId) {
        let mut children = std::mem::take(&mut self.folder_mut(id).children);
        self.order().sort(&mut children);
        self.folder_mut(id).children = children;
    }

    /// Puts `child`, whose size changed, in its place among the children of `parent`. The
    /// others are in order, so nothing else moves.
    fn reposition(&mut self, parent: NodeId, child: NodeId) {
        let mut children = std::mem::take(&mut self.folder_mut(parent).children);
        if let Some(at) = children.iter().position(|&c| c == child) {
            children.remove(at);
            let order = self.order();
            let to = children.partition_point(|&c| order.of(c, child).is_lt());
            children.insert(to, child);
        }
        self.folder_mut(parent).children = children;
    }

    /// All reachable node ids under `id` (inclusive), parents before children.
    fn preorder_ids(&self, id: NodeId) -> Vec<NodeId> {
        let mut order = Vec::new();
        let mut stack = vec![id];
        while let Some(n) = stack.pop() {
            order.push(n);
            stack.extend_from_slice(self.node(n).children);
        }
        order
    }

    /// Counts the bytes and files of each file type again, over the whole tree, and orders the
    /// types by size.
    pub fn rebuild_ext_stats(&mut self) {
        for e in &mut self.exts {
            e.sizes = Sizes::default();
            e.files = 0;
        }
        self.count_exts(vec![self.root], |e, sizes| {
            e.sizes += sizes;
            e.files += 1;
        });
        self.sort_exts();
    }

    /// Calls `count` with the file type and the sizes of every file in `nodes` and below them.
    fn count_exts(&mut self, nodes: Vec<NodeId>, count: impl Fn(&mut ExtStat, Sizes)) {
        let mut stack = nodes;
        while let Some(id) = stack.pop() {
            let r = &self.nodes[id.index()];
            if r.is_dir() {
                stack.extend_from_slice(&self.folders[r.detail as usize].children);
            } else if r.is_file() {
                count(&mut self.exts[r.detail as usize], r.sizes);
            }
        }
    }

    /// Takes the files in `nodes` and below them out of the totals of their file types.
    fn uncount_exts(&mut self, nodes: Vec<NodeId>) {
        self.count_exts(nodes, |e, sizes| {
            e.sizes = e.sizes - sizes;
            e.files -= 1;
        });
    }

    /// Orders the file types by size again. Only [`Tree::add_listing`] leaves that to be done;
    /// it keeps their totals up to date.
    pub fn sort_exts(&mut self) {
        let mut order = std::mem::take(&mut self.ext_order);
        order.sort_by(|&a, &b| {
            let (ea, eb) = (&self.exts[a as usize], &self.exts[b as usize]);
            let weight = |e: &ExtStat| e.sizes.by(self.measure);
            weight(eb).cmp(&weight(ea)).then_with(|| eb.files.cmp(&ea.files)).then_with(|| ea.name.cmp(&eb.name))
        });
        for (rank, &ext) in order.iter().enumerate() {
            self.ext_rank[ext as usize] = rank as u32;
        }
        self.ext_order = order;
    }

    /// Ancestors of `id` from the root down to and including `id`.
    pub fn ancestry(&self, id: NodeId) -> Vec<NodeId> {
        let mut chain = vec![id];
        let mut cur = id;
        while let Some(p) = self.nodes[cur.index()].parent() {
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
            cur = self.nodes[c.index()].parent();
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
            match n.parent() {
                None => return cur == self.root,
                Some(p) => {
                    if !self.node(p).children.contains(&cur) {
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

    /// The path of a node, or its name if it has none, to show it.
    pub fn path_or_name(&self, id: NodeId) -> String {
        self.path_of(id).map_or_else(|| self.node(id).name().to_string(), |path| path.display().to_string())
    }

    /// The path of a node below `base` instead of the tree's own root path (an empty `base`
    /// gives the path relative to the root), or `None` inside a synthetic `NO_PATH` group.
    pub fn path_under(&self, base: &Path, id: NodeId) -> Option<PathBuf> {
        let chain = self.ancestry(id);
        let mut path = base.to_path_buf();
        for &n in chain.iter().skip(1) {
            let node = self.node(n);
            if node.flags & flags::NO_PATH != 0 {
                return None;
            }
            if node.flags & flags::GROUP != 0 {
                continue;
            }
            path.push(node.name());
        }
        Some(path)
    }

    /// Renames a node (e.g. the root of a tree built in memory).
    pub fn set_name(&mut self, id: NodeId, name: &str) {
        let (at, len) = self.store_name(name);
        let n = &mut self.nodes[id.index()];
        (n.name_at, n.name_len) = (at, len);
    }

    /// Makes folder `id` the root of the tree, with `root_path` as its path. Everything that
    /// was above or beside it stays in the arena but becomes unreachable.
    pub fn promote(&mut self, id: NodeId, root_path: impl Into<PathBuf>) {
        self.root = id;
        self.root_path = root_path.into();
        self.nodes[id.index()].parent = NO_PARENT;
        self.rebuild_ext_stats();
    }

    /// The file type of the largest file reached by following the largest child downwards;
    /// used to color directories that are too small to subdivide in the treemap.
    pub fn dominant_ext(&self, id: NodeId) -> u32 {
        self.node(self.dominant_leaf(id)).ext
    }

    /// The node reached by following the largest child downwards from `id` (`id` itself if it
    /// has no children): the item whose color a directory too small to subdivide takes.
    pub fn dominant_leaf(&self, id: NodeId) -> NodeId {
        let mut cur = id;
        while let Some(&c) = self.node(cur).children.first() {
            cur = c;
        }
        cur
    }

    /// Detaches `id` (and its subtree) from the tree, bringing the totals of the folders above
    /// it and of the file types up to date. Returns `false` for the root or an already removed
    /// node.
    pub fn remove(&mut self, id: NodeId) -> bool {
        self.remove_all(&[id])
    }

    /// Does what [`Self::remove`] does for each of `ids`. Returns whether it has removed any.
    pub fn remove_all(&mut self, ids: &[NodeId]) -> bool {
        let removed = ids.iter().filter(|&&id| self.detach(id)).count();
        if removed > 0 {
            self.sort_exts();
        }
        removed > 0
    }

    /// Whether `id`, or a folder it is in, has been removed.
    pub fn is_removed(&self, id: NodeId) -> bool {
        let mut cur = Some(id);
        while let Some(r) = cur.map(|c| &self.nodes[c.index()]) {
            if r.removed {
                return true;
            }
            cur = r.parent();
        }
        false
    }

    /// [`Self::remove`] without putting the file types in order.
    fn detach(&mut self, id: NodeId) -> bool {
        if id == self.root || self.is_removed(id) {
            return false;
        }
        let n = self.node(id);
        let Some(parent) = n.parent else { return false };
        let totals = Totals { sizes: self.nodes[id.index()].sizes, files: n.files as u32, dirs: n.dirs as u32 + u32::from(n.is_dir()) };
        self.nodes[id.index()].removed = true;
        self.folder_mut(parent).children.retain(|&c| c != id);
        self.change_totals(parent, totals, Totals::default());
        self.uncount_exts(vec![id]);
        true
    }

    /// Takes everything out of folder `id`, for a scan that is about to read it again: the
    /// folder counts as not read yet ([`flags::PENDING`]) and [`Tree::add_listing`] fills it
    /// again. What it held stays in the arena but becomes unreachable. The totals of the folders
    /// above it and of the file types are brought up to date.
    ///
    /// Returns what the folder held, which [`Tree::put_back`] takes to undo this.
    pub fn empty(&mut self, id: NodeId) -> Emptied {
        let children = std::mem::take(&mut self.folder_mut(id).children);
        let Folder { files, dirs, .. } = *self.folder_mut(id);
        let n = &mut self.nodes[id.index()];
        let held = Emptied { folder: Folder { children, files, dirs }, sizes: n.sizes, flags: n.flags };
        n.flags = (n.flags & !flags::UNREADABLE) | flags::PENDING;
        self.change_totals(id, held.totals(), Totals::default());
        self.uncount_exts(held.folder.children.clone());
        self.sort_exts();
        held
    }

    /// Gives folder `id` back what [`Tree::empty`] took out of it, in place of anything added
    /// to it since.
    pub fn put_back(&mut self, id: NodeId, held: Emptied) {
        // Nothing may be waiting to be put in order among children that are about to go.
        self.settle();
        let totals = held.totals();
        self.nodes[id.index()].flags = held.flags;
        let sizes = self.nodes[id.index()].sizes;
        // Their order is an old one if the measure has changed since.
        let mut children = held.folder.children.clone();
        self.order().sort(&mut children);
        let folder = self.folder_mut(id);
        let now = Totals { sizes, files: folder.files, dirs: folder.dirs };
        let added = std::mem::replace(&mut folder.children, children);
        self.change_totals(id, now, totals);
        self.uncount_exts(added);
        self.count_exts(held.folder.children, |e, sizes| {
            e.sizes += sizes;
            e.files += 1;
        });
        self.sort_exts();
    }

    /// Something in folder `id` went from the totals `old` to `new`: brings the folder and those
    /// above it up to date, and puts each in its new place among its siblings.
    fn change_totals(&mut self, id: NodeId, old: Totals, new: Totals) {
        let mut cur = id;
        loop {
            let n = &mut self.nodes[cur.index()];
            n.sizes = n.sizes - old.sizes + new.sizes;
            let parent = n.parent();
            let folder = self.folder_mut(cur);
            folder.files = folder.files - old.files + new.files;
            folder.dirs = folder.dirs - old.dirs + new.dirs;
            let Some(parent) = parent else { break };
            self.reposition(parent, cur);
            cur = parent;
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
            let children = self.tree.node(id).children;
            self.stack.extend(children.iter().rev().map(|&c| (c, depth + 1)));
        }
        Some((id, depth))
    }
}

/// Lowercase extension of a file name: the text after the last dot, if the dot is not the
/// first character (so `.gitignore` has no extension, matching `Path::extension`).
///
/// This runs for every file of a scan, so it only makes a new string where the name has
/// something to lowercase.
pub fn extension_of(name: &str) -> Cow<'_, str> {
    let ext = match name.rfind('.') {
        Some(pos) if pos > 0 => &name[pos + 1..],
        _ => "",
    };
    let is_lowercase = ext.bytes().all(|b| b.is_ascii() && !b.is_ascii_uppercase());
    if is_lowercase { Cow::Borrowed(ext) } else { Cow::Owned(ext.to_lowercase()) }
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
        tree.preorder(tree.root(), None).map(|(id, _)| id).find(|&id| tree.node(id).name() == name).unwrap()
    }

    /// Like `find`, but also finds nodes that are no longer part of the tree.
    fn find_any(tree: &Tree, name: &str) -> NodeId {
        (0..tree.arena_len() as u32).map(NodeId).find(|&id| tree.node(id).name() == name).unwrap()
    }

    #[test]
    fn finalize_sums_and_sorts() {
        let t = sample();
        let root = t.node(t.root());
        assert_eq!(root.size, 116);
        assert_eq!(root.files, 4);
        assert_eq!(root.dirs, 2);
        let names: Vec<_> = root.children.iter().map(|&c| t.node(c).name()).collect();
        assert_eq!(names, ["sub", "a.txt", "noext", "link"]);
        let sub = t.node(find(&t, "sub"));
        assert_eq!((sub.size, sub.files, sub.dirs), (105, 2, 1));
    }

    #[test]
    fn ext_stats_sorted_and_case_insensitive() {
        let t = sample();
        let exts: Vec<_> = t.exts_by_size().map(|(_, e)| (&*e.name, e.sizes.size, e.files)).collect();
        assert_eq!(exts[0], ("txt", 110, 2));
        assert_eq!((exts[1].0, exts[2].0), ("bin", ""));
        let b = t.node(find(&t, "b.TXT"));
        assert_eq!(t.ext_rank(b.ext), Some(0));
        assert_eq!(t.ext(b.ext).map(|e| &*e.name), Some("txt"));
        assert_eq!((t.ext_rank(NO_EXT), t.ext(NO_EXT).is_none()), (None, true));
    }

    #[test]
    fn a_tree_goes_by_either_size() {
        let mut t = Tree::new("root");
        let sizes = |size, on_disk| Sizes { size, on_disk };
        let root = t.root();
        let online = t.add_child(root, "online", 0, flags::DIR);
        t.add_child(online, "film.mp4", sizes(9000, 0), 0);
        t.add_child(online, "thumb.jpg", sizes(10, 16), 0);
        t.add_child(root, "local.zip", sizes(5000, 8192), 0);
        t.finalize();
        let shown = |t: &Tree| -> Vec<(String, u64)> {
            t.preorder(t.root(), None).skip(1).map(|(id, _)| (t.node(id).name().to_string(), t.node(id).weight)).collect()
        };
        let by_size = [("online", 9010), ("film.mp4", 9000), ("thumb.jpg", 10), ("local.zip", 5000)].map(|(n, s)| (n.to_string(), s));
        assert_eq!((shown(&t), t.node(root).weight), (by_size.to_vec(), 14010));
        assert_eq!(ext_names(&t), ["mp4", "zip", "jpg"]);
        assert_eq!(t.node(t.dominant_leaf(root)).name(), "film.mp4");

        t.set_measure(Measure::Disk);
        let by_disk = [("local.zip", 8192), ("online", 16), ("thumb.jpg", 16), ("film.mp4", 0)].map(|(n, s)| (n.to_string(), s));
        assert_eq!((shown(&t), t.node(root).weight), (by_disk.to_vec(), 8208));
        assert_eq!(ext_names(&t), ["zip", "jpg", "mp4"]);
        assert_eq!(t.node(root).sizes(), sizes(14010, 8208), "both are still there");

        // What changes from here on goes by it too.
        let new = t.add_listing(root, false, [Entry { name: "new.iso".into(), sizes: sizes(1, 100), flags: 0 }]);
        t.settle();
        assert_eq!(t.node(root).children[1], new);
        t.set_measure(Measure::Size);
        assert_eq!(shown(&t)[..4], by_size);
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
        assert_eq!(t.node(t.node(t.root()).children[0]).name(), "a.txt");
        assert_eq!(largest_ext(&t), ("txt", 10));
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
        let children = |t: &Tree, id: NodeId| -> Vec<String> { t.node(id).children.iter().map(|&c| t.node(c).name().to_string()).collect() };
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
        assert_eq!(largest_ext(&t), ("txt", 10));
        assert!(t.exts_by_size().all(|(_, e)| &*e.name != "bin" || e.files == 0));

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
        assert_eq!(largest_ext(&t), ("dat", 1000));
        assert!(t.preorder(t.root(), None).all(|(id, _)| t.node(id).name() != "b.TXT"));

        // Or it gets back what it held, and the tree is as it was.
        t.put_back(sub, held);
        assert_eq!(outline(&t), before);
        assert!(t.is_reachable(old_child) && !t.is_reachable(d));
    }

    #[test]
    fn a_name_that_is_too_long_is_cut_off_between_characters() {
        let mut t = sample();
        // 65,534 bytes, and then a character of two bytes that would end at 65,536.
        let long = "x".repeat(65_534) + "é and more";
        t.set_name(t.root(), &long);
        assert_eq!(t.node(t.root()).name(), "x".repeat(65_534));
        assert_eq!(t.node(find(&t, "a.txt")).name(), "a.txt");
    }

    #[test]
    #[should_panic(expected = "is not a folder")]
    fn a_file_cannot_have_children() {
        let mut t = sample();
        let file = find(&t, "a.txt");
        t.add_child(file, "b", 1, 0);
    }

    /// Times the changes the window makes to a tree that is on screen, for a real folder:
    /// `DIRSTAT_TREE_DIR=C:\Windows cargo test --release --lib tree_edit_cost -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn tree_edit_cost() {
        use crate::scan::{self, Method, Progress};
        let Some(dir) = std::env::var_os("DIRSTAT_TREE_DIR") else { return };
        let mut t = scan::scan(Path::new(&dir), Method::Walk, &Progress::default()).unwrap();
        let root = t.node(t.root());
        println!("{}: {} files, {} folders", dir.display(), root.files, root.dirs);
        fn time<T>(what: &str, make: impl FnOnce() -> T) -> T {
            let start = std::time::Instant::now();
            let made = make();
            println!("{what}: {:.1} ms", start.elapsed().as_secs_f64() * 1e3);
            made
        }
        let copy = time("copy the tree", || t.clone());
        time("free the copy", || drop(copy));
        let folder = root_folder(&t);
        let largest = crate::cli::largest_files(&t, 1)[0];
        println!("(the largest folder has {} files)", t.node(folder).files);
        let held = time("empty the largest folder", || t.empty(folder));
        time("put its contents back", || t.put_back(folder, held));
        time("go by the size on disk", || t.set_measure(Measure::Disk));
        time("go by the size again", || t.set_measure(Measure::Size));
        time("remove the largest file", || t.remove(largest));
        time("remove the largest folder", || t.remove(folder));
    }

    /// The largest folder directly inside the root.
    fn root_folder(t: &Tree) -> NodeId {
        t.node(t.root()).children.iter().copied().find(|&c| t.node(c).is_dir()).unwrap()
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
        assert_eq!(t.path_of(mft).unwrap(), Path::new("C:\\").join("$MFT"));
        assert_eq!(t.path_of(lost), None);
        assert_eq!((t.path_or_name(root).as_str(), t.path_or_name(lost).as_str()), ("C:\\", t.node(lost).name()));
        assert_eq!(t.path_of(root).unwrap(), PathBuf::from("C:\\"));
    }

    fn entry(name: &str, size: u64, flags: u8) -> Entry {
        Entry { name: name.into(), sizes: size.into(), flags }
    }

    /// Everything a tree shows: each node with its totals and file type, children in order,
    /// then the file types that have files, in alphabetical order.
    fn outline(t: &Tree) -> Vec<String> {
        let nodes = t.preorder(t.root(), None).map(|(id, depth)| {
            let n = t.node(id);
            let ext = t.ext(n.ext).map(|e| &*e.name);
            format!("{depth} {} {:?} {} {} {} {:#x} {ext:?}", n.name(), n.sizes(), n.weight, n.files, n.dirs, n.flags)
        });
        let mut exts: Vec<String> = t.exts_by_size().filter(|(_, e)| e.files > 0).map(|(_, e)| format!("ext {} {:?} {}", e.name, e.sizes, e.files)).collect();
        exts.sort();
        nodes.chain(exts).collect()
    }

    #[test]
    fn a_listing_updates_totals_all_the_way_up() {
        let mut t = Tree::new("root");
        let first = t.add_listing(t.root(), false, [entry("a.txt", 10, 0), entry("sub", 0, flags::DIR), entry("link", 0, flags::LINK)]);
        let sub = NodeId(first.0 + 1);
        assert_eq!(t.node(sub).name(), "sub");
        let deep = t.add_listing(sub, false, [entry("deep", 0, flags::DIR)]);
        t.add_listing(deep, true, [entry("b.TXT", 100, 0), entry("c.bin", 5, 0)]);
        t.settle();

        let root = t.node(t.root());
        assert_eq!((root.size, root.files, root.dirs), (115, 3, 2));
        let names: Vec<_> = root.children.iter().map(|&c| t.node(c).name()).collect();
        assert_eq!(names, ["sub", "a.txt", "link"]);
        assert_eq!((t.node(sub).size, t.node(sub).files, t.node(sub).dirs), (105, 2, 1));
        assert!(t.node(deep).is_unreadable());
        assert!(!t.node(sub).is_pending() && !t.node(deep).is_pending());
        assert_eq!(t.node(first).files, 1);
        assert_eq!(t.node(NodeId(first.0 + 2)).files, 0, "a link is not a file");
        // File types are counted as files arrive; putting them in order is a separate step.
        let (_, txt) = t.exts_by_size().find(|(_, e)| &*e.name == "txt").unwrap();
        assert_eq!((txt.sizes, txt.files), (110.into(), 2));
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
        let order = |t: &Tree| t.node(t.root()).children.iter().map(|&c| t.node(c).name().to_string()).collect::<Vec<_>>().join(" ");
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
        let in_a: Vec<_> = t.node(a).children.iter().map(|&c| t.node(c).name()).collect();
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
                        _ => Entry {
                            sizes: Sizes { size: rand(4) * rand(1000), on_disk: rand(4) * rand(1000) },
                            ..entry(&format!("file{i}.{}", ["txt", "bin", "LOG", "jpg"][rand(4) as usize]), 0, 0)
                        },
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
                    if rand(3) == 0 {
                        t.set_measure(Measure::ALL[rand(2) as usize]);
                    }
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
            assert_eq!(ext_names(&t), ext_names(&expected), "round {round}: file types in the same order");

            // Then take things out of it and put them back. Each time, every total and every
            // order is the same as when it is all worked out from scratch.
            for step in 0..40 {
                let id = NodeId(rand(t.arena_len() as u64) as u32);
                if !t.is_reachable(id) {
                    continue;
                }
                if rand(3) == 0 {
                    t.remove(id);
                } else if t.node(id).is_dir() {
                    let held = t.empty(id);
                    if rand(2) == 0 {
                        t.add_listing(id, false, [entry("new.jpg", rand(3000), 0), entry("new.xyz", rand(3000), 0)]);
                    }
                    if rand(3) == 0 {
                        t.set_measure(Measure::ALL[rand(2) as usize]);
                    }
                    if rand(2) == 0 {
                        t.put_back(id, held);
                    }
                }
                t.settle();
                t.sort_exts();
                let mut expected = t.clone();
                expected.finalize();
                assert_eq!(outline(&t), outline(&expected), "round {round}, change {step}");
                assert_eq!(ext_names(&t), ext_names(&expected), "round {round}, change {step}");
            }
        }
    }

    fn ext_names(t: &Tree) -> Vec<String> {
        t.exts_by_size().map(|(_, e)| e.name.to_string()).collect()
    }

    /// The name and the bytes of the file type that takes up the most space.
    fn largest_ext(t: &Tree) -> (&str, u64) {
        t.exts_by_size().map(|(_, e)| (&*e.name, e.sizes.size)).next().unwrap()
    }

    #[test]
    fn a_file_type_keeps_its_number_when_the_order_changes() {
        let mut t = Tree::new("root");
        t.add_listing(t.root(), false, [entry("a.txt", 10, 0), entry("b.bin", 5, 0)]);
        t.settle();
        t.sort_exts();
        let txt = t.node(find(&t, "a.txt")).ext;
        assert_eq!((ext_names(&t), t.ext_rank(txt)), (vec!["txt".to_string(), "bin".to_string()], Some(0)));
        t.add_listing(t.root(), false, [entry("c.bin", 20, 0), entry("d.log", 30, 0)]);
        t.settle();
        // A type that has just been found is listed even before the order is brought up to date.
        assert_eq!(ext_names(&t), ["txt", "bin", "log"]);
        t.sort_exts();
        // log (30), bin (25), txt (10)
        assert_eq!(ext_names(&t), ["log", "bin", "txt"]);
        assert_eq!(t.node(find(&t, "a.txt")).ext, txt);
        assert_eq!((t.ext(txt).map(|e| &*e.name), t.ext_rank(txt)), (Some("txt"), Some(2)));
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
        let with_files: Vec<_> = t.exts_by_size().filter(|(_, e)| e.files > 0).map(|(_, e)| &*e.name).collect();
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
        assert_eq!(extension_of("song.Mp3"), "mp3");
        assert_eq!(extension_of("ünïcode.ÄÖ"), "äö");
        // Only a name that has something to lowercase needs a new string.
        assert!(matches!(extension_of("video.mp4"), Cow::Borrowed("mp4")));
    }
}

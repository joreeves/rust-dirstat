//! A scan reports what it finds as a stream of [`Event`]s, and an [`Assembly`] grows the tree
//! from them. That way the window can show the tree while the scan is still running, and
//! `scan_many` (which just waits for the result) builds exactly the same tree.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use crate::model::{Entry, NodeId, ScanInfo, Tree, flags};

/// What a running scan reports, in order.
#[derive(Debug)]
pub enum Event {
    /// Location number `part` is about to be reported folder by folder. `key` stands for its
    /// top folder in the [`Listing`]s that follow.
    Root { part: usize, path: PathBuf, key: u32 },
    /// The contents of one folder.
    Listing(Listing),
    /// The whole tree at once. Only an MFT scan of a single location sends this: its tree is
    /// complete before anything can be shown, so it is handed over as it is.
    Whole(Box<Tree>),
    /// Location number `part` has been scanned completely.
    Done { part: usize, info: ScanInfo },
    /// One of several locations could not be scanned, and why.
    Skipped(String),
}

/// Most entries sent in one [`Listing`]. A folder with more is reported in several parts, so
/// that whoever shows the tree as it grows never has to add a huge folder in one go.
pub const LISTING_CHUNK: usize = 4096;

/// The contents of one folder, or the next part of them.
#[derive(Debug)]
pub struct Listing {
    /// Key of the folder these entries are in.
    pub dir: u32,
    /// Key of the first folder among `entries`; the others follow, in the order they appear.
    pub first_subdir: u32,
    /// The folder could not be read.
    pub unreadable: bool,
    pub entries: Vec<Entry>,
}

/// Where a running scan sends its [`Event`]s.
pub struct Feed<'a> {
    sink: &'a (dyn Fn(Event) + Sync),
    /// The next unused folder key.
    keys: AtomicU32,
    /// There is only one location, so an MFT scan can hand over its tree whole.
    alone: bool,
}

impl<'a> Feed<'a> {
    /// A feed into `sink` for a scan of `locations` locations. The scan calls `sink` from
    /// several threads, but always for a folder before anything inside it.
    pub fn new(sink: &'a (dyn Fn(Event) + Sync), locations: usize) -> Self {
        Self { sink, keys: AtomicU32::new(0), alone: locations == 1 }
    }

    pub fn send(&self, event: Event) {
        (self.sink)(event);
    }

    /// Reserves `count` folder keys in a row and returns the first.
    pub fn reserve_keys(&self, count: usize) -> u32 {
        let count = u32::try_from(count).expect("more than 4 billion folders");
        self.keys.fetch_add(count, Ordering::Relaxed)
    }

    /// Announces the top folder of location `part` and returns its key.
    pub fn root(&self, part: usize, path: &Path) -> u32 {
        let key = self.reserve_keys(1);
        self.send(Event::Root { part, path: path.to_path_buf(), key });
        key
    }

    /// Reports a tree that was read all at once (from the MFT) for location `part`, and returns
    /// how it was scanned.
    pub fn whole(&self, part: usize, tree: Tree) -> ScanInfo {
        let info = tree.info.clone();
        if self.alone {
            self.send(Event::Whole(Box::new(tree)));
        } else {
            self.replay(part, &tree);
        }
        info
    }

    /// Reports a finished tree folder by folder, so it can be placed beside other locations.
    fn replay(&self, part: usize, tree: &Tree) {
        let mut stack = vec![(tree.root(), self.root(part, tree.root_path()))];
        while let Some((id, key)) = stack.pop() {
            let node = tree.node(id);
            // An empty folder is reported too: that says it has been read.
            let parts: Vec<&[NodeId]> = match node.children.is_empty() {
                true => vec![&[]],
                false => node.children.chunks(LISTING_CHUNK).collect(),
            };
            for part in parts {
                let subdirs = part.iter().filter(|&&c| tree.node(c).is_dir());
                let first_subdir = self.reserve_keys(subdirs.clone().count());
                stack.extend(subdirs.zip(first_subdir..).map(|(&c, key)| (c, key)));
                let entries = part.iter().map(|&c| {
                    let n = tree.node(c);
                    Entry { name: n.name().to_string(), size: n.size, flags: n.flags }
                });
                self.send(Event::Listing(Listing {
                    dir: key,
                    first_subdir,
                    unreadable: node.is_unreadable(),
                    entries: entries.collect(),
                }));
            }
        }
    }
}

/// "C:\ + D:\" style name for several locations.
fn joined(paths: impl IntoIterator<Item = impl AsRef<Path>>) -> String {
    paths.into_iter().map(|p| p.as_ref().display().to_string()).collect::<Vec<_>>().join(" + ")
}

/// Grows a [`Tree`] from the [`Event`]s of one scan.
///
/// The tree is passed to each call instead of being kept here, so the window can share it with
/// its drawing code between calls. Several locations are placed side by side under a virtual
/// root, each named after its path.
#[derive(Debug)]
pub struct Assembly {
    multi: bool,
    /// The folder of a tree that is already there, which a scan of that folder alone fills
    /// (see [`Self::within`]).
    within: Option<NodeId>,
    /// The node of each folder key, or [`UNKNOWN`].
    folders: Vec<NodeId>,
    /// Per location, its node and path once its scan has reported a top folder.
    roots: Vec<Option<(NodeId, PathBuf)>>,
    /// The locations scanned completely, in the order they finished.
    done: Vec<(usize, ScanInfo)>,
    skipped: Vec<String>,
    unreadable: u64,
}

/// No node yet for this folder key.
const UNKNOWN: NodeId = NodeId(u32::MAX);

impl Assembly {
    /// The tree to start from for a scan of `paths`, and what grows it.
    pub fn new(paths: &[PathBuf]) -> (Tree, Self) {
        let multi = paths.len() > 1;
        let tree = match paths {
            [one] => Tree::new(one),
            _ => Tree::virtual_root(&joined(paths)),
        };
        let assembly = Self {
            multi,
            within: None,
            folders: Vec::new(),
            roots: vec![None; paths.len()],
            done: Vec::new(),
            skipped: Vec::new(),
            unreadable: 0,
        };
        (tree, assembly)
    }

    /// What fills `folder` of a tree that is already there, from a scan of that folder alone
    /// (to read it again). Empty the folder first, with [`Tree::empty`]: its contents are added
    /// to whatever it holds, and everything around it stays as it is.
    pub fn within(folder: NodeId) -> Self {
        Self { multi: false, within: Some(folder), folders: Vec::new(), roots: vec![None], done: Vec::new(), skipped: Vec::new(), unreadable: 0 }
    }

    fn set_folder(&mut self, key: u32, node: NodeId) {
        let key = key as usize;
        if self.folders.len() <= key {
            self.folders.resize(key + 1, UNKNOWN);
        }
        self.folders[key] = node;
    }

    /// Adds what `event` reports to `tree`. Afterwards the totals in the tree are right, but
    /// [`Self::settle`] must run before the tree is read.
    pub fn apply(&mut self, tree: &mut Tree, event: Event) {
        match event {
            Event::Root { part, path, key } => {
                let node = if let Some(folder) = self.within {
                    folder
                } else if self.multi {
                    let name = path.display().to_string();
                    tree.add_listing(tree.root(), false, [Entry { name, size: 0, flags: flags::DIR }])
                } else {
                    *tree = Tree::new(&path);
                    tree.root()
                };
                self.set_folder(key, node);
                if let Some(root) = self.roots.get_mut(part) {
                    *root = Some((node, path));
                }
            }
            Event::Listing(listing) => {
                let Some(&dir) = self.folders.get(listing.dir as usize).filter(|&&n| n != UNKNOWN) else { return };
                self.unreadable += u64::from(listing.unreadable);
                let count = listing.entries.len() as u32;
                let first = tree.add_listing(dir, listing.unreadable, listing.entries);
                let mut key = listing.first_subdir;
                for id in (first.0..first.0 + count).map(NodeId) {
                    if tree.node(id).is_dir() {
                        self.set_folder(key, id);
                        key += 1;
                    }
                }
            }
            Event::Whole(whole) => *tree = *whole,
            Event::Done { part, info } => self.done.push((part, info)),
            Event::Skipped(reason) => self.skipped.push(reason),
        }
    }

    /// Puts `tree` in order after one or more [`Self::apply`] calls. Cheap enough to call
    /// after every batch of events.
    pub fn settle(&mut self, tree: &mut Tree) {
        tree.settle();
    }

    /// Completes `tree` once the scan has ended without an error: orders it one last time and
    /// records how it was scanned.
    ///
    /// Of several locations, only those scanned completely stay in the name of the root. If
    /// just one is left, it becomes the root itself, as if it had been scanned alone.
    ///
    /// A scan of one folder of the tree ([`Self::within`]) leaves all of that alone: how the
    /// tree as a whole was scanned hasn't changed.
    pub fn finish(mut self, tree: &mut Tree) {
        tree.settle();
        tree.sort_exts();
        if self.within.is_some() {
            return;
        }
        let mut info = if !self.multi {
            self.done.pop().map(|(_, info)| info).unwrap_or_default()
        } else if let [(part, _)] = self.done[..] {
            if let Some((node, path)) = self.roots.get_mut(part).and_then(Option::take) {
                tree.promote(node, path);
            }
            self.done.remove(0).1
        } else {
            let root_path = |part: &usize| self.roots.get(*part).and_then(|r| r.as_ref()).map(|(_, path)| path.as_path());
            let paths: Vec<&Path> = self.done.iter().filter_map(|(part, _)| root_path(part)).collect();
            tree.set_name(tree.root(), &joined(paths));
            let mut merged = ScanInfo::default();
            let mut notes = Vec::new();
            for (part, info) in &self.done {
                merged.elapsed += info.elapsed;
                merged.unreadable += info.unreadable;
                merged.bad_records += info.bad_records;
                if let (Some(note), Some(path)) = (&info.note, root_path(part)) {
                    notes.push(format!("{}: {note}", path.display()));
                }
            }
            merged.note = (!notes.is_empty()).then(|| notes.join("; "));
            merged.method = match self.done.first() {
                Some((_, first)) if self.done.iter().all(|(_, i)| i.method == first.method) => first.method,
                _ => "MFT + walk",
            };
            merged
        };
        info.unreadable += self.unreadable;
        if !self.skipped.is_empty() {
            let notes: Vec<String> = info.note.take().into_iter().chain(self.skipped).collect();
            info.note = Some(notes.join("; "));
        }
        tree.info = info;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use super::*;

    fn file(name: &str, size: u64) -> Entry {
        Entry { name: name.into(), size, flags: 0 }
    }

    fn dir(name: &str) -> Entry {
        Entry { name: name.into(), size: 0, flags: flags::DIR }
    }

    fn listing(dir: u32, first_subdir: u32, entries: Vec<Entry>) -> Event {
        Event::Listing(Listing { dir, first_subdir, unreadable: false, entries })
    }

    fn walked(note: Option<&str>) -> ScanInfo {
        ScanInfo { method: "walk", note: note.map(String::from), elapsed: Duration::from_secs(1), ..Default::default() }
    }

    fn find(tree: &Tree, name: &str) -> NodeId {
        tree.preorder(tree.root(), None).map(|(id, _)| id).find(|&id| tree.node(id).name() == name).unwrap()
    }

    fn names(tree: &Tree, id: NodeId) -> Vec<&str> {
        tree.node(id).children.iter().map(|&c| tree.node(c).name()).collect()
    }

    /// Everything a tree shows, for comparing two trees built in different ways.
    fn outline(tree: &Tree) -> Vec<String> {
        let nodes = tree.preorder(tree.root(), None).map(|(id, depth)| {
            let n = tree.node(id);
            let ext = tree.ext(n.ext).map(|e| &*e.name);
            format!("{depth} {} {} {} {} {:#x} {ext:?}", n.name(), n.size, n.files, n.dirs, n.flags)
        });
        let exts = tree.exts_by_size().filter(|(_, e)| e.files > 0).map(|(_, e)| format!("ext {} {} {}", e.name, e.bytes, e.files));
        nodes.chain(exts).collect()
    }

    #[test]
    fn a_single_location_grows_folder_by_folder() {
        let paths = [PathBuf::from("X:\\data")];
        let (mut tree, mut assembly) = Assembly::new(&paths);
        assembly.apply(&mut tree, Event::Root { part: 0, path: "X:\\data".into(), key: 0 });
        assembly.apply(&mut tree, listing(0, 1, vec![file("a.txt", 10), dir("big"), dir("small"), file("z.bin", 50)]));
        assembly.settle(&mut tree);
        let root = tree.node(tree.root());
        assert_eq!((root.size, root.files, root.dirs), (60, 2, 2));
        assert_eq!(names(&tree, tree.root()), ["z.bin", "a.txt", "big", "small"]);
        assert!(tree.node(find(&tree, "small")).is_pending(), "found, but not read yet");

        // The second folder of the listing ("small", key 2) is filled first.
        assembly.apply(&mut tree, listing(2, 3, vec![file("s.txt", 20)]));
        assembly.settle(&mut tree);
        assert_eq!(names(&tree, tree.root()), ["z.bin", "small", "a.txt", "big"]);
        assert!(!tree.node(find(&tree, "small")).is_pending() && tree.node(find(&tree, "big")).is_pending());

        assembly.apply(&mut tree, Event::Listing(Listing { dir: 1, first_subdir: 3, unreadable: true, entries: vec![] }));
        assembly.apply(&mut tree, Event::Done { part: 0, info: walked(Some("MFT unavailable: not elevated")) });
        assembly.finish(&mut tree);

        let root = tree.node(tree.root());
        assert_eq!((root.size, root.files, root.dirs), (80, 3, 2));
        assert!(tree.node(find(&tree, "big")).is_unreadable() && !tree.node(find(&tree, "big")).is_pending());
        assert_eq!(tree.path_of(find(&tree, "s.txt")).unwrap(), Path::new("X:\\data").join("small/s.txt"));
        assert_eq!(tree.info.method, "walk");
        assert_eq!(tree.info.unreadable, 1);
        assert_eq!(tree.info.note.as_deref(), Some("MFT unavailable: not elevated"));
        let exts: Vec<_> = tree.exts_by_size().map(|(_, e)| (&*e.name, e.bytes, e.files)).collect();
        assert_eq!(exts, [("bin", 50, 1), ("txt", 30, 2)]);
    }

    #[test]
    fn several_locations_share_a_virtual_root() {
        let paths = [PathBuf::from("C:\\"), PathBuf::from("D:\\")];
        let (mut tree, mut assembly) = Assembly::new(&paths);
        assert_eq!(tree.node(tree.root()).name(), "C:\\ + D:\\");
        assembly.apply(&mut tree, Event::Root { part: 0, path: "C:\\".into(), key: 0 });
        assembly.apply(&mut tree, listing(0, 1, vec![file("pagefile.sys", 100), dir("Users")]));
        assembly.apply(&mut tree, listing(1, 2, vec![file("a.txt", 5)]));
        let mut info = walked(None);
        info.method = "MFT";
        assembly.apply(&mut tree, Event::Done { part: 0, info });
        assembly.apply(&mut tree, Event::Root { part: 1, path: "D:\\".into(), key: 2 });
        assembly.apply(&mut tree, listing(2, 3, vec![file("movie.mkv", 1000)]));
        assembly.apply(&mut tree, Event::Done { part: 1, info: walked(Some("MFT unavailable")) });
        assembly.finish(&mut tree);

        let root = tree.node(tree.root());
        assert_eq!(root.name(), "C:\\ + D:\\");
        assert!(root.is_synthetic());
        assert_eq!((root.size, root.files, root.dirs), (1105, 3, 3));
        assert_eq!(tree.path_of(tree.root()), None);
        assert_eq!(names(&tree, tree.root()), ["D:\\", "C:\\"]);
        assert_eq!(tree.path_of(find(&tree, "a.txt")).unwrap(), Path::new("C:\\").join("Users/a.txt"));
        assert_eq!(tree.path_of(root.children[0]).unwrap(), PathBuf::from("D:\\"));
        assert_eq!(tree.info.method, "MFT + walk");
        assert_eq!(tree.info.elapsed, Duration::from_secs(2));
        assert_eq!(tree.info.note.as_deref(), Some("D:\\: MFT unavailable"));
        assert_eq!(tree.exts_by_size().next().map(|(_, e)| &*e.name), Some("mkv"));
    }

    #[test]
    fn a_folder_of_a_finished_tree_is_read_again_in_place() {
        // A tree that already holds what the folder is about to be found with.
        let scan = |small: Vec<Entry>, deep: Option<Vec<Entry>>| {
            let (mut tree, mut assembly) = Assembly::new(&[PathBuf::from("X:\\data")]);
            assembly.apply(&mut tree, Event::Root { part: 0, path: "X:\\data".into(), key: 0 });
            assembly.apply(&mut tree, listing(0, 1, vec![file("a.txt", 10), dir("big"), dir("small")]));
            assembly.apply(&mut tree, listing(1, 3, vec![file("b.bin", 500)]));
            assembly.apply(&mut tree, listing(2, 3, small));
            if let Some(deep) = deep {
                assembly.apply(&mut tree, listing(3, 4, deep));
            }
            assembly.apply(&mut tree, Event::Done { part: 0, info: walked(None) });
            assembly.finish(&mut tree);
            tree
        };
        let mut tree = scan(vec![file("s.txt", 20)], None);
        let (small, old) = (find(&tree, "small"), find(&tree, "s.txt"));

        let held = tree.empty(small);
        let mut assembly = Assembly::within(small);
        assembly.apply(&mut tree, Event::Root { part: 0, path: "X:\\data\\small".into(), key: 0 });
        assembly.apply(&mut tree, listing(0, 1, vec![file("s.txt", 25), dir("deep")]));
        assembly.settle(&mut tree);
        assert!(!tree.node(small).is_pending() && tree.node(find(&tree, "deep")).is_pending());
        assert_eq!(tree.node(tree.root()).size, 10 + 500 + 25);
        assembly.apply(&mut tree, listing(1, 2, vec![file("movie.mkv", 9000)]));
        assembly.finish(&mut tree);

        // The same tree as a scan of everything gives, and still scanned the way it was.
        assert_eq!(outline(&tree), outline(&scan(vec![file("s.txt", 25), dir("deep")], Some(vec![file("movie.mkv", 9000)]))));
        assert_eq!(names(&tree, tree.root()), ["small", "big", "a.txt"]);
        assert_eq!(tree.path_of(find(&tree, "movie.mkv")).unwrap(), Path::new("X:\\data").join("small/deep/movie.mkv"));
        assert_eq!((tree.info.method, tree.info.elapsed), ("walk", Duration::from_secs(1)));
        assert!(!tree.is_reachable(old));

        // Put back instead, the folder holds what it held before.
        tree.put_back(small, held);
        assert_eq!(outline(&tree), outline(&scan(vec![file("s.txt", 20)], None)));
        assert!(tree.is_reachable(old));
    }

    #[test]
    fn the_only_location_left_becomes_the_root() {
        let paths = [PathBuf::from("C:\\"), PathBuf::from("Q:\\")];
        let (mut tree, mut assembly) = Assembly::new(&paths);
        assembly.apply(&mut tree, Event::Root { part: 0, path: "C:\\".into(), key: 0 });
        assembly.apply(&mut tree, listing(0, 1, vec![file("a.txt", 5)]));
        assembly.apply(&mut tree, Event::Done { part: 0, info: walked(Some("slow")) });
        assembly.apply(&mut tree, Event::Skipped("Q:\\ skipped: not a directory".into()));
        let old_root = tree.root();
        assembly.finish(&mut tree);

        assert!(!tree.is_reachable(old_root));
        let root = tree.node(tree.root());
        assert_eq!(root.name(), "C:\\");
        assert!(!root.is_synthetic());
        assert_eq!(tree.root_path(), Path::new("C:\\"));
        assert_eq!(tree.path_of(find(&tree, "a.txt")).unwrap(), Path::new("C:\\").join("a.txt"));
        assert_eq!(tree.info.note.as_deref(), Some("slow; Q:\\ skipped: not a directory"));
    }

    /// A tree read from the MFT, as [`Feed::whole`] gets it.
    fn mft_tree() -> Tree {
        let mut tree = Tree::new("E:\\");
        let root = tree.root();
        let meta = tree.add_child(root, "<NTFS metadata>", 0, flags::DIR | flags::GROUP);
        tree.add_child(meta, "$MFT", 4096, 0);
        let docs = tree.add_child(root, "Docs", 0, flags::DIR);
        tree.add_child(docs, "a.txt", 100, 0);
        let sub = tree.add_child(docs, "Sub", 0, flags::DIR);
        tree.add_child(sub, "deep.dat", 5000, 0);
        tree.add_child(root, "Junction", 0, flags::LINK);
        tree.add_child(root, "big.iso", 1_000_000, 0);
        tree.finalize();
        tree.info.method = "MFT";
        tree.info.bad_records = 2;
        tree
    }

    /// Runs `report` against a feed for `paths` and assembles what it sends.
    fn assemble(paths: &[PathBuf], report: impl FnOnce(&Feed)) -> Tree {
        let state = Mutex::new(Assembly::new(paths));
        let sink = |event| {
            let (tree, assembly) = &mut *state.lock().unwrap();
            assembly.apply(tree, event);
        };
        report(&Feed::new(&sink, paths.len()));
        let (mut tree, assembly) = state.into_inner().unwrap();
        assembly.finish(&mut tree);
        tree
    }

    #[test]
    fn a_single_mft_tree_is_handed_over_whole() {
        let tree = assemble(&[PathBuf::from("E:\\")], |feed| {
            let info = feed.whole(0, mft_tree());
            feed.send(Event::Done { part: 0, info });
        });
        assert_eq!(outline(&tree), outline(&mft_tree()));
        assert_eq!((tree.info.method, tree.info.bad_records), ("MFT", 2));
    }

    #[test]
    fn an_mft_tree_beside_another_location_is_replayed_unchanged() {
        let paths = [PathBuf::from("E:\\"), PathBuf::from("F:\\")];
        let tree = assemble(&paths, |feed| {
            let info = feed.whole(0, mft_tree());
            feed.send(Event::Done { part: 0, info });
            let key = feed.root(1, Path::new("F:\\"));
            feed.send(listing(key, feed.reserve_keys(0), vec![file("f.bin", 7)]));
            feed.send(Event::Done { part: 1, info: walked(None) });
        });
        assert_eq!(names(&tree, tree.root()), ["E:\\", "F:\\"]);
        let e = tree.node(tree.root()).children[0];
        // Below its own node, the replayed tree is the original: same items, totals and order.
        let below = |tree: &Tree, id: NodeId| -> Vec<String> {
            tree.preorder(id, None)
                .skip(1)
                .map(|(id, depth)| {
                    let n = tree.node(id);
                    format!("{depth} {} {} {} {} {:#x}", n.name(), n.size, n.files, n.dirs, n.flags)
                })
                .collect()
        };
        let original = mft_tree();
        assert_eq!(below(&tree, e), below(&original, original.root()));
        assert_eq!(tree.path_of(find(&tree, "$MFT")).unwrap(), Path::new("E:\\").join("$MFT"));
        assert_eq!(tree.path_of(find(&tree, "deep.dat")).unwrap(), Path::new("E:\\").join("Docs/Sub/deep.dat"));
        assert_eq!((tree.info.method, tree.info.bad_records), ("MFT + walk", 2));
        assert_eq!(tree.node(tree.root()).size, 4096 + 100 + 5000 + 1_000_000 + 7);
    }
}

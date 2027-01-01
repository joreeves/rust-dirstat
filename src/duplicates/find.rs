//! The search: which files of a scan have the same contents.

use std::cell::Cell;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Instant;

use rayon::prelude::*;
use ring::digest;

use super::{Duplicate, Found, Group, Progress, Stage};
use crate::model::{Measure, NodeId, Sizes, Tree, flags};
use crate::platform::{self, FileFacts};
use crate::scan::{Cancelled, on_scan_threads};

/// How much of every file is read to tell most of them apart.
const BEGINNING: u64 = 64 << 10;
/// How much is read at a time after that.
const BUFFER: u64 = 1 << 20;

thread_local! {
    /// Room for what is read, kept from one file to the next.
    static ROOM: Cell<Vec<u8>> = const { Cell::new(Vec::new()) };
}

/// The files of a scan that are as big as another one of its files. They don't need the tree any
/// more, so that can change while they are read.
#[derive(Debug, Default)]
pub struct Candidates {
    /// Files of the same size are next to each other.
    files: Vec<Candidate>,
    on_network: bool,
    left_out: Vec<PathBuf>,
}

#[derive(Debug)]
struct Candidate {
    node: NodeId,
    path: PathBuf,
    sizes: Sizes,
    on_network: bool,
}

/// Picks the files of `tree` that could have a copy and are at least `smallest` bytes big.
///
/// The folders of the system itself are left out, because its files must stay where they are. So is the
/// trash: what is in there has been deleted already.
pub fn candidates(tree: &Tree, smallest: u64) -> Candidates {
    pick(tree, smallest, &platform::system_folders())
}

fn pick(tree: &Tree, smallest: u64, system: &[PathBuf]) -> Candidates {
    // An empty file takes up nothing, so a copy of it wastes nothing.
    let smallest = smallest.max(1);
    let mut picked = Candidates::default();
    let mut sized: Vec<(Sizes, NodeId, bool)> = Vec::new();
    for (top, path) in locations(tree) {
        if platform::is_from_a_program(&path) {
            picked.left_out.push(path);
            continue;
        }
        let on_network = platform::is_on_network(&path);
        picked.on_network |= on_network;
        let skip: HashSet<NodeId> = system.iter().filter_map(|folder| find_folder(tree, top, &path, folder)).collect();
        let mut stack = vec![top];
        while let Some(id) = stack.pop() {
            let n = tree.node(id);
            if n.flags & (flags::GROUP | flags::NO_PATH) != 0 || n.size < smallest || skip.contains(&id) {
                continue;
            }
            if n.is_file() {
                sized.push((n.sizes(), id, on_network));
            } else if !is_trash(tree, id) {
                stack.extend_from_slice(n.children);
            }
        }
    }
    // (The sort keeps files of the same size in the order of the tree, folder by folder.)
    sized.sort_by_key(|&(sizes, ..)| std::cmp::Reverse(sizes.size));
    let alike = sized.chunk_by(|a, b| a.0.size == b.0.size).filter(|files| files.len() > 1);
    picked.files = alike
        .flatten()
        .filter_map(|&(sizes, node, on_network)| Some(Candidate { node, path: tree.path_of(node)?, sizes, on_network }))
        .collect();
    picked
}

/// The locations that `tree` is a scan of: the nodes at their top, and their paths.
fn locations(tree: &Tree) -> Vec<(NodeId, PathBuf)> {
    match tree.path_of(tree.root()) {
        Some(path) => vec![(tree.root(), path)],
        None => tree.node(tree.root()).children.iter().filter_map(|&id| Some((id, tree.path_of(id)?))).collect(),
    }
}

/// The node for `folder` in the scan of `path`, which has `top` at its top. If all of that is inside
/// the folder, that is `top` itself.
fn find_folder(tree: &Tree, top: NodeId, path: &Path, folder: &Path) -> Option<NodeId> {
    let same = |a: &OsStr, b: &OsStr| if platform::IGNORES_CASE { a.eq_ignore_ascii_case(b) } else { a == b };
    let (mut above, mut below) = (path.components(), folder.components());
    loop {
        match (above.next(), below.next()) {
            (Some(a), Some(b)) if same(a.as_os_str(), b.as_os_str()) => {}
            (Some(_), Some(_)) => return None,
            (Some(_) | None, None) => return Some(top),
            (None, Some(first)) => {
                let child = |at: NodeId, name: &OsStr| {
                    tree.node(at).children.iter().copied().find(|&c| same(tree.node(c).name().as_ref(), name))
                };
                return std::iter::once(first).chain(below).try_fold(top, |at, part| child(at, part.as_os_str()));
            }
        }
    }
}

/// Whether folder `id` is where deleted files are. (Also on a disk from another system.)
fn is_trash(tree: &Tree, id: NodeId) -> bool {
    let folder = tree.node(id);
    let inside = |name: &str| folder.parent.is_some_and(|p| tree.node(p).name() == name);
    match folder.name() {
        ".Trash" => true,
        "Trash" => inside("share"),
        name => {
            let of_a_user = |id: &str| id.bytes().all(|b| b.is_ascii_digit());
            name.eq_ignore_ascii_case("$Recycle.Bin") || name.strip_prefix(".Trash-").is_some_and(of_a_user)
        }
    }
}

/// A file while it is compared with the others of its size.
struct Contents {
    file: Candidate,
    facts: FileFacts,
    beginning: Hash,
    rest: Hash,
}

/// A SHA-256. Two files that have the same one are the same: nobody has ever found two that aren't.
type Hash = [u8; digest::SHA256_OUTPUT_LEN];

/// Why a file is not compared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Left {
    Unreadable,
    Online,
    Changed,
    /// Everything stops.
    Cancelled,
}

impl From<io::Error> for Left {
    fn from(_: io::Error) -> Self {
        Left::Unreadable
    }
}

/// Reads `candidates` and returns the groups of those that have the same contents, the one that
/// wastes the most space (going by the size) first.
///
/// As little as possible is read: of files that are as big as another one only the beginning, and the
/// rest only of those that begin the same as another one.
pub fn find(candidates: Candidates, progress: &Progress) -> Result<Found, Cancelled> {
    let start = Instant::now();
    let Candidates { files, on_network, left_out } = candidates;
    let mut found = Found { left_out, ..Default::default() };
    found.groups = on_scan_threads(on_network, || compare(files, &mut found, progress))?;
    found.sort(Measure::Size);
    found.elapsed = start.elapsed();
    Ok(found)
}

fn compare(files: Vec<Candidate>, found: &mut Found, progress: &Progress) -> Result<Vec<Group>, Cancelled> {
    progress.begin(Stage::Asking, files.len() as u64);
    let mut files = sift(files, found, progress, |file| {
        let facts = platform::file_facts(&file.path)?;
        progress.advance(1);
        if facts.online {
            return Err(Left::Online);
        }
        if facts.size != file.sizes.size {
            return Err(Left::Changed);
        }
        Ok(Contents { file, facts, beginning: Hash::default(), rest: Hash::default() })
    })?;
    // Several names of one file count as one. Two shares of a server can have different numbers for
    // the disk that the same file is on, so there only the number of the file counts.
    let identity = |c: &Contents| (c.facts.size, if c.file.on_network { 0 } else { c.facts.id.0 }, c.facts.id.1);
    files.sort_by(|a, b| identity(a).cmp(&identity(b)).then_with(|| a.file.path.cmp(&b.file.path)));
    files.dedup_by_key(|c| identity(c));

    keep_alike(&mut files, |c| c.facts.size);
    progress.begin(Stage::Beginnings, files.len() as u64);
    let mut files = sift(files, found, progress, |mut c| {
        let mut reader = platform::open_to_read(&c.file.path)?;
        c.beginning = hash(&mut reader, c.facts.size.min(BEGINNING), progress, |_| ())?;
        if !platform::facts_of(&reader)?.is_still(&c.facts) {
            return Err(Left::Changed);
        }
        progress.advance(1);
        Ok(c)
    })?;

    keep_alike(&mut files, |c| (c.facts.size, c.beginning));
    let rest = |c: &Contents| c.facts.size.saturating_sub(BEGINNING);
    progress.begin(Stage::Contents, files.iter().map(rest).sum());
    let mut files = sift(files, found, progress, |mut c| {
        if rest(&c) > 0 {
            let mut reader = platform::open_to_read(&c.file.path)?;
            io::Seek::seek(&mut reader, io::SeekFrom::Start(BEGINNING))?;
            c.rest = hash(&mut reader, rest(&c), progress, |read| progress.advance(read))?;
            if !platform::facts_of(&reader)?.is_still(&c.facts) {
                return Err(Left::Changed);
            }
        }
        Ok(c)
    })?;

    let contents = |c: &Contents| (c.facts.size, c.beginning, c.rest);
    keep_alike(&mut files, contents);
    let mut groups = Vec::new();
    let mut files = files.into_iter().peekable();
    while let Some(first) = files.next() {
        let same = contents(&first);
        let mut group = vec![first];
        group.extend(std::iter::from_fn(|| files.next_if(|c| contents(c) == same)));
        group.sort_by(|a, b| a.file.path.cmp(&b.file.path));
        let duplicate = |c: Contents| Duplicate { node: c.file.node, sizes: c.file.sizes, facts: c.facts, ticked: false };
        groups.push(Group { files: group.into_iter().map(duplicate).collect() });
    }
    groups.retain(Group::is_worth_showing);
    Ok(groups)
}

/// Does `work` with every one of `files` on all threads. Returns what came out of it, and counts in
/// `found` why the others are left.
fn sift<T: Send, U: Send>(
    files: Vec<T>,
    found: &mut Found,
    progress: &Progress,
    work: impl Fn(T) -> Result<U, Left> + Sync,
) -> Result<Vec<U>, Cancelled> {
    let each = |file| if progress.is_cancelled() { Err(Left::Cancelled) } else { work(file) };
    // (One at a time, because one can take a thousand times as long as the next.)
    let results: Vec<Result<U, Left>> = files.into_par_iter().with_max_len(1).map(each).collect();
    let mut kept = Vec::with_capacity(results.len());
    for result in results {
        match result {
            Ok(file) => kept.push(file),
            Err(Left::Unreadable) => found.unreadable += 1,
            Err(Left::Online) => found.online += 1,
            Err(Left::Changed) => found.changed += 1,
            Err(Left::Cancelled) => return Err(Cancelled),
        }
    }
    Ok(kept)
}

/// Keeps the files that have the same `key` as another one, and puts those next to each other.
fn keep_alike<K: Ord>(files: &mut Vec<Contents>, key: impl Fn(&Contents) -> K) {
    files.sort_by_key(&key);
    let alike: Vec<bool> = files.chunk_by(|a, b| key(a) == key(b)).flat_map(|same| same.iter().map(|_| same.len() > 1)).collect();
    let mut alike = alike.into_iter();
    files.retain(|_| alike.next() == Some(true));
}

/// The hash of the next `len` bytes of `reader`. `was_read` is told each time how many it has read.
fn hash(reader: &mut impl Read, len: u64, progress: &Progress, was_read: impl Fn(u64)) -> Result<Hash, Left> {
    let mut buffer = ROOM.take();
    buffer.resize(buffer.len().max(len.min(BUFFER) as usize), 0);
    let mut context = digest::Context::new(&digest::SHA256);
    let mut left = len;
    while left > 0 {
        if progress.is_cancelled() {
            return Err(Left::Cancelled);
        }
        let room = &mut buffer[..left.min(BUFFER) as usize];
        match reader.read(room) {
            Ok(0) => return Err(Left::Changed),
            Ok(n) => {
                context.update(&room[..n]);
                left -= n as u64;
                was_read(n as u64);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    ROOM.set(buffer);
    let mut hash = Hash::default();
    hash.copy_from_slice(context.finish().as_ref());
    Ok(hash)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::scan::{self, Method};

    /// Searches `folder`, and lists the names of the files in each group.
    fn groups_in(folder: &Path, smallest: u64) -> (Vec<Vec<String>>, Found) {
        let tree = scan::scan(folder, Method::Walk, &scan::Progress::new()).unwrap();
        let found = find(candidates(&tree, smallest), &Progress::default()).unwrap();
        let names = |g: &Group| g.files.iter().map(|f| tree.node(f.node).name().to_owned()).collect();
        (found.groups.iter().map(names).collect(), found)
    }

    /// A file of `len` bytes that don't repeat, with its byte number `at` changed.
    fn contents(len: usize, at: Option<usize>) -> Vec<u8> {
        let mut bytes: Vec<u8> = (0..len).map(|i| ((i * i) >> 7) as u8).collect();
        if let Some(at) = at {
            bytes[at] ^= 1;
        }
        bytes
    }

    #[test]
    fn files_with_the_same_contents_are_found_wherever_they_are() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("sub/deeper")).unwrap();
        let big = 3 * BUFFER as usize + 12_345;
        for (name, bytes) in [
            ("a.bin", contents(big, None)),
            ("sub/b.bin", contents(big, None)),
            // One bit is different: in the very last byte, the first, and on both sides of where the
            // beginning ends.
            ("c.bin", contents(big, Some(big - 1))),
            ("d.bin", contents(big, Some(0))),
            ("e.bin", contents(big, Some(BEGINNING as usize - 1))),
            ("f.bin", contents(big, Some(BEGINNING as usize))),
            ("one byte more.bin", contents(big + 1, None)),
            ("small 1", b"just a few words".to_vec()),
            ("sub/small 2", b"just a few words".to_vec()),
            ("sub/deeper/small 3", b"just a few words".to_vec()),
            ("small but other", b"just a few wordz".to_vec()),
            ("exactly 1", contents(BEGINNING as usize, None)),
            ("exactly 2", contents(BEGINNING as usize, None)),
            ("empty 1", vec![]),
            ("empty 2", vec![]),
        ] {
            fs::write(dir.path().join(name), bytes).unwrap();
        }
        let (groups, found) = groups_in(dir.path(), 0);
        assert_eq!(groups, [vec!["a.bin", "b.bin"], vec!["exactly 1", "exactly 2"], vec!["small 1", "small 3", "small 2"]]);
        assert_eq!(found.wasted(Measure::Size), big as u64 + BEGINNING + 2 * 16);
        assert!(found.notes().is_empty(), "{:?}", found.notes());
        assert_eq!(groups_in(dir.path(), 17).0.len(), 2);
        assert_eq!(groups_in(dir.path(), BEGINNING + 1).0, [["a.bin", "b.bin"]]);
    }

    #[test]
    fn names_of_one_file_are_no_copies() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        fs::write(at("a"), "the same words").unwrap();
        fs::hard_link(at("a"), at("b")).unwrap();
        assert!(groups_in(dir.path(), 0).0.is_empty());
        // A real copy of it is one. It can go, and the file with two names stays.
        fs::write(at("c"), "the same words").unwrap();
        let (groups, found) = groups_in(dir.path(), 0);
        assert_eq!(groups, [["a", "c"]]);
        let linked: Vec<_> = found.groups[0].files.iter().map(|f| (f.is_linked(), f.facts.links)).collect();
        assert_eq!(linked, [(true, 2), (false, 1)]);
        // When that has two names as well, deleting any single one of these frees nothing.
        fs::hard_link(at("c"), at("d")).unwrap();
        assert!(groups_in(dir.path(), 0).0.is_empty());
    }

    /// Searching a folder and one inside it must not take a file for a copy of itself.
    #[test]
    fn a_file_that_is_scanned_twice_is_no_copy() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/a"), "the same words").unwrap();
        let paths = [dir.path().to_path_buf(), dir.path().join("sub")];
        let tree = scan::scan_many(&paths, Method::Walk, &scan::Progress::new()).unwrap();
        assert_eq!(tree.node(tree.root()).files, 2);
        let picked = candidates(&tree, 0);
        assert_eq!(picked.files.len(), 2);
        assert!(find(picked, &Progress::default()).unwrap().groups.is_empty());
    }

    #[test]
    fn files_that_changed_or_cannot_be_read_are_counted() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a", "b", "c", "d"] {
            fs::write(dir.path().join(name), "the same words").unwrap();
        }
        let tree = scan::scan(dir.path(), Method::Walk, &scan::Progress::new()).unwrap();
        fs::write(dir.path().join("a"), "other words").unwrap();
        fs::remove_file(dir.path().join("b")).unwrap();
        let found = find(candidates(&tree, 0), &Progress::default()).unwrap();
        assert_eq!((found.changed, found.unreadable, found.groups.len()), (1, 1, 1));
        assert_eq!(found.groups[0].files.len(), 2);
    }

    #[test]
    fn a_search_can_be_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a", "b"] {
            fs::write(dir.path().join(name), contents(5_000_000, None)).unwrap();
        }
        let tree = scan::scan(dir.path(), Method::Walk, &scan::Progress::new()).unwrap();
        let progress = Progress::default();
        progress.cancel();
        assert!(find(candidates(&tree, 0), &progress).is_err());
        // Also in the middle of a file.
        let progress = Progress::default();
        let result = hash(&mut io::repeat(1), u64::MAX, &progress, |_| progress.cancel());
        assert_eq!(result, Err(Left::Cancelled));
    }

    /// The paths of the files that `pick` picks from a tree of files that are all alike.
    fn picked(root: &str, files: &[&str], system: &[&str]) -> Vec<String> {
        let mut tree = Tree::new(root);
        for file in files {
            let mut at = tree.root();
            let (folders, name) = file.rsplit_once('/').unwrap_or(("", file));
            for folder in folders.split('/').filter(|f| !f.is_empty()) {
                let known = tree.node(at).children.iter().copied().find(|&c| tree.node(c).name() == folder);
                at = known.unwrap_or_else(|| tree.add_child(at, folder, 0, flags::DIR));
            }
            tree.add_child(at, name, 5, 0);
        }
        tree.finalize();
        let system: Vec<PathBuf> = system.iter().map(PathBuf::from).collect();
        let mut paths: Vec<String> = pick(&tree, 0, &system)
            .files
            .iter()
            .map(|c| c.path.strip_prefix(root).unwrap().display().to_string().replace('\\', "/"))
            .collect();
        paths.sort();
        paths
    }

    #[test]
    fn the_system_and_the_trash_are_left_out() {
        let (root, system) = if cfg!(windows) { ("Q:\\", "q:\\WINDOWS") } else { ("/", "/Windows") };
        let files = [
            "1.txt",
            "Windows/2.txt",
            "Windows/deep/3.txt",
            "Windows.old/4.txt",
            "data/Windows/5.txt",
            "$Recycle.Bin/S-1-5/6.txt",
            "data/.Trash-1000/files/7.txt",
            "home/.local/share/Trash/files/8.txt",
            "data/Trash/9.txt",
            "data/.Trash-can/10.txt",
        ];
        let expected = ["1.txt", "Windows.old/4.txt", "data/.Trash-can/10.txt", "data/Trash/9.txt", "data/Windows/5.txt"];
        assert_eq!(picked(root, &files, &[system]), expected);
        // All of the scan is inside the system's folder, or is that folder.
        let inside = if cfg!(windows) { "Q:\\Windows\\System32" } else { "/Windows/System32" };
        assert!(picked(inside, &["a", "b"], &[system]).is_empty());
        assert!(picked(if cfg!(windows) { "Q:\\Windows" } else { "/Windows" }, &["a", "b"], &[system]).is_empty());
        assert_eq!(picked(inside, &["a", "b"], &[]), ["a", "b"]);
    }

    /// Searches a real folder and says how long each part took:
    /// `DIRSTAT_TREE_DIR=D:\\Code cargo test --release --lib search_cost -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn search_cost() {
        let Some(dir) = std::env::var_os("DIRSTAT_TREE_DIR") else { return };
        let smallest = std::env::var("DIRSTAT_SMALLEST").ok().map_or(super::super::SMALLEST, |s| crate::util::parse_size(&s).unwrap());
        let tree = scan::scan(Path::new(&dir), Method::Walk, &scan::Progress::new()).unwrap();
        let start = Instant::now();
        let picked = candidates(&tree, smallest);
        println!("{} files, {} candidates in {:.0?}", tree.node(tree.root()).files, picked.files.len(), start.elapsed());
        let progress = Progress::default();
        let found = std::thread::scope(|s| {
            let search = s.spawn(|| find(picked, &progress).unwrap());
            let mut last = String::new();
            while !search.is_finished() {
                let text = progress.describe().0;
                let what = text.split(':').next().unwrap().to_owned();
                if what != last {
                    println!("{:>8.1?}  {text}", start.elapsed());
                    last = what;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            search.join().unwrap()
        });
        let files: usize = found.groups.iter().map(|g| g.files.len()).sum();
        println!("{:.1?}: {} groups, {files} files, {} bytes wasted", found.elapsed, found.groups.len(), found.wasted(Measure::Size));
        println!("{:?}", found.notes());
    }
}

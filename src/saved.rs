//! Saved scans: writing a scan to a file, and opening it again later.
//!
//! The file is gzipped text. Its first line describes the scan, as a JSON object. Then comes one
//! line per item, each folder before what is in it. That is a JSON array of:
//! - its depth: 0 for the root, 1 for what is in the root, and so on;
//! - its name;
//! - its [`flags`];
//! - its size and its size on disk in bytes. For a folder these are 0: when the file is opened, the
//!   totals are worked out again.
//!
//! A file can be damaged, or come from anyone. So whatever is in it, opening it gives a sound tree
//! or an error.

use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::Context;
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde_json::{Value, json};

use crate::model::{NodeId, ScanInfo, Sizes, Tree, flags};
use crate::scan::{self, Cancelled, METHODS, Method, Progress};
use crate::util::replace_file;

/// What the name of a saved scan ends in.
pub const EXTENSION: &str = "dirstat";

/// The first line of every saved scan says that it is one, and which version of the format it has.
/// A change that older versions of the program can't read needs a new number.
const FORMAT: &str = "rust-dirstat scan";
const VERSION: u64 = 1;

/// The flags that are saved. (A finished scan has no others.)
const SAVED_FLAGS: u8 = flags::DIR | flags::UNREADABLE | flags::LINK | flags::GROUP | flags::NO_PATH;

/// Longest line that is read. A name has at most 64 KB, which can take six times that in JSON.
const MAX_LINE: u64 = 1 << 20;

/// After this many items, the progress is brought up to date.
const PROGRESS_STEP: u64 = 4096;

/// A scan, and what was scanned: the drives or folders to scan to see how it is now.
#[derive(Debug)]
pub struct Saved {
    pub tree: Tree,
    pub locations: Vec<PathBuf>,
}

/// Whether `path` is a file, which can only be a saved scan where a drive or folder is expected.
///
/// It only asks the disk about a name that has an extension, as every saved scan has and few folders
/// do: a disk or server that doesn't answer right away would hold up the window.
pub fn is_file(path: &Path) -> bool {
    path.extension().is_some() && path.is_file()
}

/// `path`, ending in [`EXTENSION`] if it had no extension.
pub fn with_extension(path: PathBuf) -> PathBuf {
    if path.extension().is_some() { path } else { path.with_extension(EXTENSION) }
}

/// Opens `path` if it is a saved scan, and otherwise scans it, as [`scan::scan`] does.
pub fn open_or_scan(path: &Path, method: Method, threads: Option<usize>, progress: &Progress) -> anyhow::Result<Saved> {
    if is_file(path) {
        return open(path, progress);
    }
    let tree = scan::with_threads(threads, || scan::scan(path, method, progress))?;
    Ok(Saved { tree, locations: vec![scan::normalize_root(path)] })
}

/// Writes `tree`, a scan of `locations`, to `file`. If that fails, what was there before is left.
pub fn save(tree: &Tree, locations: &[PathBuf], file: &Path) -> anyhow::Result<()> {
    replace_file(file, |out| write(tree, locations, out))
}

fn write(tree: &Tree, locations: &[PathBuf], out: impl Write) -> anyhow::Result<()> {
    let info = &tree.info;
    let text = |path: &Path| path.display().to_string();
    let header = json!({
        "format": FORMAT,
        "version": VERSION,
        "saved_by": format!("{} {}", crate::APP_NAME, env!("CARGO_PKG_VERSION")),
        "locations": locations.iter().map(|path| text(path)).collect::<Vec<_>>(),
        "root_path": text(tree.root_path()),
        "began": info.began.and_then(|at| at.duration_since(UNIX_EPOCH).ok()).map(|since| since.as_secs()),
        "elapsed_ms": info.elapsed.as_millis() as u64,
        "method": info.method,
        "note": info.note,
        "unreadable": info.unreadable,
        "bad_records": info.bad_records,
    });
    let mut out = BufWriter::new(GzEncoder::new(out, Compression::fast()));
    writeln!(out, "{header}")?;
    for (id, depth) in tree.preorder(tree.root(), None) {
        let n = tree.node(id);
        let sizes = if n.is_dir() { Sizes::default() } else { n.sizes() };
        serde_json::to_writer(&mut out, &(depth, n.name(), n.flags & SAVED_FLAGS, sizes.size, sizes.on_disk))?;
        out.write_all(b"\n")?;
    }
    out.into_inner().map_err(io::IntoInnerError::into_error)?.finish()?.flush()?;
    Ok(())
}

/// Reads the scan that [`save`] wrote to `file`.
pub fn open(file: &Path, progress: &Progress) -> anyhow::Result<Saved> {
    let name = file.display();
    progress.set_current(format!("Reading {name}"));
    let input = File::open(file).with_context(|| name.to_string())?;
    let mut saved = read(input, progress).map_err(|problem| match problem {
        Problem::Cancelled => anyhow::Error::new(Cancelled),
        other => anyhow::anyhow!("{name} {other}"),
    })?;
    saved.tree.info.file = Some(std::path::absolute(file).unwrap_or_else(|_| file.to_path_buf()));
    Ok(saved)
}

/// Whether `file` is a saved scan that can be opened, going by how it begins.
pub fn is_saved_scan(file: &Path) -> bool {
    File::open(file).is_ok_and(|input| Lines::new(input).header().is_ok())
}

/// Why a file can't be opened. The text goes after the name of the file.
#[derive(Debug)]
enum Problem {
    NotASavedScan,
    NewerVersion,
    Damaged,
    Unreadable(io::Error),
    Cancelled,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::NotASavedScan => f.write_str("is not a saved scan"),
            Problem::NewerVersion => write!(f, "was saved by a newer version of {}", crate::APP_NAME),
            Problem::Damaged => f.write_str("is damaged"),
            Problem::Unreadable(e) => write!(f, "could not be read: {e}"),
            Problem::Cancelled => Cancelled.fmt(f),
        }
    }
}

impl From<io::Error> for Problem {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            // What the unpacking says about data that it can't make sense of, or that ends too soon.
            ErrorKind::InvalidData | ErrorKind::InvalidInput | ErrorKind::UnexpectedEof => Problem::Damaged,
            _ => Problem::Unreadable(e),
        }
    }
}

/// The lines of a saved scan.
struct Lines<R> {
    input: BufReader<GzDecoder<R>>,
    line: Vec<u8>,
}

impl<R: Read> Lines<R> {
    fn new(input: R) -> Self {
        Self { input: BufReader::with_capacity(1 << 16, GzDecoder::new(input)), line: Vec::new() }
    }

    /// Reads up to the end of the line. Returns `false` if it has none: it is too long, or the file
    /// ends there.
    fn read_line(&mut self) -> io::Result<bool> {
        self.line.clear();
        self.input.by_ref().take(MAX_LINE).read_until(b'\n', &mut self.line)?;
        Ok(self.line.pop_if(|&mut last| last == b'\n').is_some())
    }

    /// The next line, or `None` after the last one. By then the checksum at the end of the file has
    /// been compared too.
    fn next(&mut self) -> Result<Option<&[u8]>, Problem> {
        match self.read_line()? {
            true => Ok(Some(&self.line)),
            false if self.line.is_empty() => Ok(None),
            false => Err(Problem::Damaged),
        }
    }

    /// The first line, if it is that of a saved scan that this version can read.
    fn header(&mut self) -> Result<Value, Problem> {
        self.read_line().map_err(|e| match e.into() {
            // It doesn't even begin as a gzip file does.
            Problem::Damaged if self.input.get_ref().header().is_none() => Problem::NotASavedScan,
            problem => problem,
        })?;
        let header: Value = serde_json::from_slice(&self.line).map_err(|_| Problem::NotASavedScan)?;
        if header["format"] != FORMAT {
            return Err(Problem::NotASavedScan);
        }
        match header["version"].as_u64() {
            Some(VERSION) => Ok(header),
            Some(newer) if newer > VERSION => Err(Problem::NewerVersion),
            _ => Err(Problem::Damaged),
        }
    }
}

fn read(input: impl Read, progress: &Progress) -> Result<Saved, Problem> {
    let mut lines = Lines::new(input);
    let header = lines.header()?;
    let text = |value: &Value| value.as_str().map(str::to_owned);
    let root_path = text(&header["root_path"]).ok_or(Problem::Damaged)?;
    let locations: Option<Vec<PathBuf>> =
        header["locations"].as_array().and_then(|all| all.iter().map(|path| text(path).map(PathBuf::from)).collect());
    let locations = locations.filter(|all| !all.is_empty()).ok_or(Problem::Damaged)?;

    let mut tree = None;
    // The folder that is being filled at each depth, from the root down.
    let mut open: Vec<NodeId> = Vec::new();
    // What the tree has a limit for. The sums of both sizes have to fit in 64 bits, too.
    let (mut items, mut names, mut total) = (0u64, 0u64, Sizes::default());
    let (mut files, mut dirs) = (0u64, 0u64);
    while let Some(line) = lines.next()? {
        let item = serde_json::from_slice::<(usize, String, u8, u64, u64)>(line);
        let (depth, name, node_flags, size, on_disk) = item.map_err(|_| Problem::Damaged)?;
        let is_dir = node_flags & flags::DIR != 0;
        items += 1;
        names += name.len() as u64;
        if node_flags & !SAVED_FLAGS != 0 || items >= u64::from(u32::MAX) || names > u64::from(u32::MAX) {
            return Err(Problem::Damaged);
        }
        open.truncate(depth);
        let id = match (&mut tree, open.last()) {
            (None, _) if depth == 0 && is_dir => tree.insert(Tree::with_root(&root_path, &name, node_flags)).root(),
            (Some(tree), Some(&parent)) if open.len() == depth => {
                if !is_dir {
                    let sum = total.size.checked_add(size).zip(total.on_disk.checked_add(on_disk));
                    let (size, on_disk) = sum.ok_or(Problem::Damaged)?;
                    total = Sizes { size, on_disk };
                }
                tree.add_child(parent, &name, Sizes { size, on_disk }, node_flags)
            }
            _ => return Err(Problem::Damaged),
        };
        if is_dir {
            open.push(id);
            dirs += u64::from(depth > 0);
        } else {
            files += u64::from(node_flags & flags::LINK == 0);
        }
        if items.is_multiple_of(PROGRESS_STEP) {
            if progress.is_cancelled() {
                return Err(Problem::Cancelled);
            }
            progress.restore_counters([files, dirs, total.size]);
        }
    }
    let mut tree = tree.ok_or(Problem::Damaged)?;
    tree.finalize();
    let number = |name: &str| header[name].as_u64();
    let method = header["method"].as_str().unwrap_or_default();
    tree.info = ScanInfo {
        method: METHODS.into_iter().find(|&known| known == method).unwrap_or("another method"),
        note: text(&header["note"]),
        began: number("began").and_then(|secs| UNIX_EPOCH.checked_add(Duration::from_secs(secs))),
        elapsed: Duration::from_millis(number("elapsed_ms").unwrap_or(0)),
        unreadable: number("unreadable").unwrap_or(0),
        bad_records: number("bad_records").unwrap_or(0),
        file: None,
    };
    progress.restore_counters([files, dirs, total.size]);
    if progress.cancel.load(Ordering::Relaxed) { Err(Problem::Cancelled) } else { Ok(Saved { tree, locations }) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Everything a tree shows.
    fn outline(tree: &Tree) -> Vec<String> {
        let nodes = tree.preorder(tree.root(), None).map(|(id, depth)| {
            let n = tree.node(id);
            let ext = tree.ext(n.ext).map(|e| &*e.name);
            format!("{depth} {:?} {:?} {} {} {:#x} {ext:?} {:?}", n.name(), n.sizes(), n.files, n.dirs, n.flags, tree.path_of(id))
        });
        let exts = tree.exts_by_size().filter(|(_, e)| e.files > 0).map(|(_, e)| format!("ext {} {:?} {}", e.name, e.sizes, e.files));
        nodes.chain(exts).collect()
    }

    fn sizes(size: u64, on_disk: u64) -> Sizes {
        Sizes { size, on_disk }
    }

    /// Two drives with everything in them that an item can be.
    fn two_drives() -> Tree {
        let mut tree = Tree::virtual_root("C:\\ + D:\\");
        let [c, d] = ["C:\\", "D:\\"].map(|drive| tree.add_child(tree.root(), drive, 0, flags::DIR));
        let docs = tree.add_child(c, "Dokumente \u{1F600} 文件", 0, flags::DIR);
        tree.add_child(docs, "a \"quoted\" name, with\ttab\r\nand lines\\.TXT", sizes(1500, 4096), 0);
        tree.add_child(docs, "", sizes(1, 0), 0);
        tree.add_child(docs, "[0,\"x\",1,0,0]", sizes(3, 8), 0);
        tree.add_child(c, "locked", 0, flags::DIR | flags::UNREADABLE);
        tree.add_child(c, "link", 0, flags::LINK);
        let meta = tree.add_child(c, "<NTFS metadata>", 0, flags::DIR | flags::GROUP);
        tree.add_child(meta, "$MFT", sizes(1 << 40, 1 << 40), 0);
        let lost = tree.add_child(c, "<Orphaned>", 0, flags::DIR | flags::GROUP | flags::NO_PATH);
        tree.add_child(lost, "found.bin", sizes(77, 80), 0);
        tree.add_child(d, "sparse.vhdx", sizes(1 << 62, 0), 0);
        tree.add_child(d, "bad \u{FFFD} name", sizes(5, 5), flags::NO_PATH);
        tree.finalize();
        tree.info = ScanInfo {
            method: "MFT + walk",
            note: Some("E:\\ skipped: not a directory".into()),
            began: UNIX_EPOCH.checked_add(Duration::from_secs(1_766_000_000)),
            elapsed: Duration::from_millis(12_345),
            unreadable: 3,
            bad_records: 2,
            file: None,
        };
        tree
    }

    fn written(tree: &Tree, locations: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        write(tree, &locations.iter().map(PathBuf::from).collect::<Vec<_>>(), &mut out).unwrap();
        out
    }

    fn unpacked(file: &[u8]) -> String {
        let mut text = String::new();
        GzDecoder::new(file).read_to_string(&mut text).unwrap();
        text
    }

    fn packed(text: &[u8]) -> Vec<u8> {
        let mut out = GzEncoder::new(Vec::new(), Compression::fast());
        out.write_all(text).unwrap();
        out.finish().unwrap()
    }

    fn problem(file: &[u8]) -> String {
        match read(file, &Progress::new()) {
            Ok(saved) => panic!("it was opened: {:?}", outline(&saved.tree)),
            Err(problem) => problem.to_string(),
        }
    }

    #[test]
    fn a_scan_comes_back_as_it_was_saved() {
        let tree = two_drives();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("both.dirstat");
        let locations = ["C:\\", "D:\\", "E:\\"].map(PathBuf::from);
        save(&tree, &locations, &file).unwrap();
        assert!(is_file(&file) && is_saved_scan(&file));

        let progress = Progress::new();
        let opened = open(&file, &progress).unwrap();
        assert_eq!(outline(&opened.tree), outline(&tree));
        assert_eq!(opened.locations, locations, "also the one that couldn't be scanned");
        let root = tree.node(tree.root());
        assert_eq!(progress.counters(), [root.files, root.dirs, root.size]);
        assert!(opened.tree.is_saved() && !tree.is_saved());
        let info = opened.tree.info;
        assert_eq!(info.file.as_deref(), Some(&*file));
        assert_eq!(format!("{:?}", ScanInfo { file: None, ..info }), format!("{:?}", tree.info));

        // Saving the opened one makes the same file again, and it can go where it came from.
        let opened = open(&file, &progress).unwrap();
        save(&opened.tree, &opened.locations, &file).unwrap();
        assert_eq!(outline(&open(&file, &progress).unwrap().tree), outline(&tree));
        assert_eq!(fs_names(dir.path()), ["both.dirstat"]);
    }

    fn fs_names(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect()
    }

    /// The format can't change by accident: other versions have to be able to read it.
    #[test]
    fn the_file_looks_like_this() {
        let mut tree = Tree::new("/data");
        let sub = tree.add_child(tree.root(), "sub", 0, flags::DIR);
        tree.add_child(sub, "a.txt", sizes(10, 4096), 0);
        tree.add_child(tree.root(), "link", 0, flags::LINK);
        tree.finalize();
        tree.info.method = "walk";
        let file = written(&tree, &["/data"]);
        let text = unpacked(&file);
        let (header, items) = text.split_once('\n').unwrap();
        assert_eq!(items, "[0,\"/data\",1,0,0]\n[1,\"sub\",1,0,0]\n[2,\"a.txt\",0,10,4096]\n[1,\"link\",4,0,0]\n");
        let header: Value = serde_json::from_str(header).unwrap();
        let expected = json!({
            "format": "rust-dirstat scan", "version": 1, "saved_by": header["saved_by"], "locations": ["/data"],
            "root_path": "/data", "began": null, "elapsed_ms": 0, "method": "walk", "note": null,
            "unreadable": 0, "bad_records": 0,
        });
        assert_eq!(header, expected);
    }

    #[test]
    fn a_very_deep_tree_can_be_saved() {
        let mut tree = Tree::new("/data");
        let mut at = tree.root();
        for _ in 0..20_000 {
            at = tree.add_child(at, "d", 0, flags::DIR);
        }
        tree.add_child(at, "f", 5, 0);
        tree.finalize();
        let opened = read(&*written(&tree, &["/data"]), &Progress::new()).unwrap().tree;
        let root = opened.node(opened.root());
        assert_eq!((root.size, root.files, root.dirs), (5, 1, 20_000));
        assert_eq!(opened.preorder(opened.root(), None).map(|(_, depth)| depth).max(), Some(20_001));
    }

    #[test]
    fn what_is_not_a_saved_scan_is_turned_away() {
        for other in [&b""[..], b"hello", b"{\"format\":\"rust-dirstat scan\",\"version\":1}\n", &[0x1f, 0x8b], &[0; 5000]] {
            assert_eq!(problem(other), "is not a saved scan");
        }
        for text in ["", "\n", "hello\n", "null\n", "{}\n", "{\"format\":\"something else\",\"version\":1}\n"] {
            assert_eq!(problem(&packed(text.as_bytes())), "is not a saved scan", "{text:?}");
        }
        let text = unpacked(&written(&two_drives(), &["C:\\", "D:\\"]));
        let newer = text.replacen("\"version\":1", "\"version\":2", 1);
        assert_eq!(problem(&packed(newer.as_bytes())), "was saved by a newer version of rust-dirstat");
        // This one is, even if so little of it is left that it can't be read at all.
        let file = written(&two_drives(), &["C:\\"]);
        for len in [15, 40, file.len() / 2, file.len() - 1] {
            assert_eq!(problem(&file[..len]), "is damaged", "{len} bytes");
        }
    }

    #[test]
    fn items_that_make_no_tree_are_damage() {
        let header = r#"{"format":"rust-dirstat scan","version":1,"locations":["/a"],"root_path":"/a","method":"walk"}"#;
        let open = |header: &str, items: &str| read(&*packed(format!("{header}\n{items}").as_bytes()), &Progress::new());
        assert_eq!(open(header, "[0,\"/a\",1,0,0]\n[1,\"b\",0,7,8]\n").unwrap().tree.arena_len(), 2);
        for items in [
            "",
            "[0,\"/a\",0,0,0]\n",
            "[0,\"/a\",4,0,0]\n",
            "[1,\"a\",1,0,0]\n",
            "[0,\"/a\",1,0,0]\n[0,\"/b\",1,0,0]\n",
            "[0,\"/a\",1,0,0]\n[2,\"b\",0,0,0]\n",
            "[0,\"/a\",1,0,0]\n[1,\"b\",0,0,0]\n[2,\"c\",0,0,0]\n",
            "[0,\"/a\",1,0,0]\n[1,\"b\",32,0,0]\n",
            "[0,\"/a\",1,0,0]\n[1,\"b\",0,0]\n",
            "[0,\"/a\",1,0,0]\n[1,\"b\",0,0,0,0]\n",
            "[0,\"/a\",1,0,0]\n[1,\"b\",0,-1,0]\n",
            "[0,\"/a\",1,0,0]\n[18446744073709551615,\"b\",0,1,0]\n",
            "[0,\"/a\",1,0,0]\n[1,\"b\",0,1,0]",
            "[0,\"/a\",1,0,0]\n\n",
            // Together these are more than 64 bits can hold.
            "[0,\"/a\",1,0,0]\n[1,\"b\",0,18446744073709551615,0]\n[1,\"c\",0,1,0]\n",
            "[0,\"/a\",1,0,0]\n[1,\"b\",0,0,18446744073709551615]\n[1,\"c\",0,0,1]\n",
        ] {
            assert!(matches!(open(header, items), Err(Problem::Damaged)), "{items:?}");
        }
        let root = "[0,\"/a\",1,0,0]\n";
        for (was, is) in [("\"locations\":[\"/a\"],", ""), ("[\"/a\"]", "[]"), ("[\"/a\"]", "[1]"), ("\"root_path\":\"/a\"", "\"root_path\":3"), (":1,", ":0,")] {
            assert!(matches!(open(&header.replacen(was, is, 1), root), Err(Problem::Damaged)), "{was} -> {is}");
        }
        // A method that only a later version knows, or a date beyond all dates, is no reason to refuse it.
        let odd = header.replace("\"walk\"", "\"telepathy\",\"began\":18446744073709551615");
        let info = open(&odd, root).unwrap().tree.info;
        assert_eq!((info.method, info.began), ("another method", None));
        assert_eq!(info.ago(), "at an unknown time");
    }

    #[test]
    fn a_damaged_file_never_gives_a_different_tree() {
        let tree = two_drives();
        let file = written(&tree, &["C:\\", "D:\\"]);
        for len in 0..file.len() {
            assert!(read(&file[..len], &Progress::new()).is_err(), "cut off after {len} bytes");
        }
        let mut rng = 0x9E37_79B9_7F4A_7C15u64;
        let mut random = |below: usize| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            (rng % below as u64) as usize
        };
        for _ in 0..4000 {
            let mut damaged = file.clone();
            for _ in 0..=random(3) {
                damaged[random(file.len())] ^= 1 << random(8);
            }
            // (A few bytes at the start don't matter, such as the date.)
            if let Ok(saved) = read(&*damaged, &Progress::new()) {
                assert_eq!(outline(&saved.tree), outline(&tree));
            }
        }
        // Someone can also change the text and pack it again. That may give another tree, but a sound one.
        let text = unpacked(&file).into_bytes();
        let items = text.iter().position(|&b| b == b'\n').unwrap() + 1;
        let mut opened = 0;
        for _ in 0..4000 {
            let mut changed = text.clone();
            for _ in 0..=random(3) {
                let at = items + random(text.len() - items);
                changed[at] = b"0123456789,[]\"\n"[random(15)];
            }
            if let Ok(Saved { mut tree, .. }) = read(&*packed(&changed), &Progress::new()) {
                opened += 1;
                tree.set_measure(crate::model::Measure::Disk);
                let files = tree.preorder(tree.root(), None).filter(|&(id, _)| tree.node(id).is_file()).count() as u64;
                assert_eq!(tree.node(tree.root()).files, files);
                outline(&tree);
            }
        }
        assert!(opened > 100, "most of them were turned away: only {opened} opened");
    }

    #[test]
    fn a_line_without_an_end_is_not_read_forever() {
        let text = unpacked(&written(&two_drives(), &["C:\\"]));
        let endless = text.clone() + "[1,\"" + &"x".repeat(MAX_LINE as usize + 10) + "\",0,0,0]\n";
        assert_eq!(problem(&packed(endless.as_bytes())), "is damaged");
        // The longest name that a tree can have does fit, even if every character has to be escaped.
        let mut tree = Tree::new("/data");
        tree.add_child(tree.root(), &"\u{1}".repeat(70_000), 1, 0);
        tree.finalize();
        assert_eq!(outline(&read(&*written(&tree, &["/data"]), &Progress::new()).unwrap().tree), outline(&tree));
    }

    #[test]
    fn opening_can_be_cancelled() {
        let mut tree = Tree::new("/data");
        for i in 0..PROGRESS_STEP * 2 {
            tree.add_child(tree.root(), &format!("{i}"), 1, 0);
        }
        tree.finalize();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("many.dirstat");
        save(&tree, &["/data".into()], &file).unwrap();
        let progress = Progress::new();
        progress.cancel.store(true, Ordering::Relaxed);
        assert!(open(&file, &progress).unwrap_err().is::<Cancelled>());
        assert!(progress.counters()[0] < PROGRESS_STEP, "it stopped at the first chance");
    }

    #[test]
    fn errors_name_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.txt");
        std::fs::write(&file, "hello").unwrap();
        assert!(is_file(&file) && !is_saved_scan(&file) && !is_saved_scan(dir.path()));
        let error = |file: &Path| format!("{:#}", open(file, &Progress::new()).unwrap_err());
        assert_eq!(error(&file), format!("{} is not a saved scan", file.display()));
        let missing = dir.path().join("missing.dirstat");
        assert!(error(&missing).starts_with(&format!("{}: ", missing.display())));
        assert!(!is_file(&missing) && !is_file(dir.path()));
        assert!(save(&two_drives(), &["C:\\".into()], &dir.path().join("no folder").join("x.dirstat")).is_err());
        assert_eq!(with_extension("a/b".into()), Path::new("a/b.dirstat"));
        assert_eq!(with_extension("a/b.scan".into()), Path::new("a/b.scan"));
    }
}

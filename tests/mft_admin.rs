//! MFT scanner vs directory walker on real volumes. Needs an elevated terminal:
//!
//! ```text
//! cargo test --release --test mft_admin -- --ignored --nocapture
//! ```
//!
//! Set `DIRSTAT_TEST_DIR` to place the fixture on another NTFS volume (default: %TEMP%).
#![cfg(windows)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::time::Instant;

use dirstat::model::{Sizes, Tree};
use dirstat::platform;
use dirstat::scan::{self, Method, Progress};

/// relative path -> (is_dir, is_link, sizes)
fn listing(tree: &Tree) -> BTreeMap<String, (bool, bool, Sizes)> {
    let mut out = BTreeMap::new();
    let mut paths: Vec<String> = Vec::new();
    for (id, depth) in tree.preorder(tree.root(), None) {
        paths.truncate(depth);
        let n = tree.node(id);
        let path = match paths.last() {
            None => String::new(),
            Some(p) if p.is_empty() => n.name().to_string(),
            Some(p) => format!("{p}\\{}", n.name()),
        };
        if depth > 0 {
            out.insert(path.clone(), (n.is_dir(), n.is_link(), n.sizes()));
        }
        paths.push(path);
    }
    out
}

fn elevated_or_skip() -> bool {
    if platform::is_elevated() {
        true
    } else {
        // On GitHub it always is, and nobody would notice there if the tests did nothing.
        assert!(std::env::var_os("GITHUB_ACTIONS").is_none(), "not elevated");
        eprintln!("skipped: not elevated (run from an administrator terminal)");
        false
    }
}

/// Forces NTFS to write pending MFT changes so the raw reader sees them.
fn flush_volume(path: &Path) {
    use std::os::windows::fs::OpenOptionsExt;
    let canonical = fs::canonicalize(path).unwrap();
    let letter = canonical.to_string_lossy().chars().nth(4).unwrap();
    let volume = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0x3)
        .open(format!(r"\\.\{letter}:"))
        .expect("open volume for flush");
    volume.sync_all().expect("flush volume");
}

fn write(path: &Path, len: usize) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, vec![0x5Au8; len]).unwrap();
}

fn fixture() -> (PathBuf, tempfile::TempDir) {
    let base = std::env::var_os("DIRSTAT_TEST_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let dir = tempfile::Builder::new().prefix("rust-dirstat-mft-").tempdir_in(base).unwrap();
    let root = dir.path().to_path_buf();
    write(&root.join("empty.bin"), 0);
    write(&root.join("resident.txt"), 100);
    write(&root.join("nonresident.bin"), 4097);
    write(&root.join("ten-mib.bin"), 10 * 1024 * 1024);
    for i in 0..1000 {
        write(&root.join("many").join(format!("file{i:04}.dat")), i);
    }
    write(&root.join("ünïcödé").join("名前.txt").join("ファイル.bin"), 333);
    let mut deep = root.join("deep");
    for i in 0..30 {
        deep.push(format!("level{i}"));
    }
    write(&deep.join("bottom.txt"), 42);
    write(&root.join("links").join("original.bin"), 5555);
    for i in 0..100 {
        fs::hard_link(root.join("links").join("original.bin"), root.join("links").join(format!("link{i:03}.bin"))).unwrap();
    }
    write(&root.join("streams.txt"), 10);
    for i in 0..50 {
        fs::write(format!("{}:stream{i}", root.join("streams.txt").display()), vec![1u8; 8192]).unwrap();
    }
    write(&root.join("compressed").join("zeros.bin"), 1024 * 1024);
    let _ = std::process::Command::new("compact").args(["/c", "/q"]).arg(root.join("compressed").join("zeros.bin")).output();
    // Compressed the way programs are, once small enough to fit in the file's record.
    let (big, small) = (root.join("compressed").join("program.exe"), root.join("compressed").join("small.exe"));
    fs::write(&big, "the same few words over and over. ".repeat(100_000)).unwrap();
    fs::write(&small, "the same few words over and over. ".repeat(200)).unwrap();
    let done = std::process::Command::new("compact").args(["/c", "/q", "/exe:lzx"]).args([&big, &small]).output().unwrap();
    assert!(done.status.success());
    let sparse = root.join("sparse.bin");
    write(&sparse, 100_000);
    let done = std::process::Command::new("fsutil").args(["sparse", "setflag"]).arg(&sparse).output().unwrap();
    assert!(done.status.success());
    fs::OpenOptions::new().write(true).open(&sparse).unwrap().set_len(50_000_000).unwrap();
    let _ = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(root.join("junction"))
        .arg(root.join("many"))
        .output();
    flush_volume(&root);
    (root, dir)
}

#[test]
#[ignore]
fn mft_matches_walk_on_fixture() {
    if !elevated_or_skip() {
        return;
    }
    let (root, _guard) = fixture();
    let mft = scan::scan(&root, Method::Mft, &Progress::new()).expect("MFT scan");
    let walk = scan::scan(&root, Method::Walk, &Progress::new()).expect("walk scan");
    assert_eq!(mft.info.method, "MFT");
    assert_eq!(mft.info.bad_records, 0);
    let (a, b) = (listing(&mft), listing(&walk));
    let only_mft: Vec<_> = a.keys().filter(|k| !b.contains_key(*k)).collect();
    let only_walk: Vec<_> = b.keys().filter(|k| !a.contains_key(*k)).collect();
    let differ: Vec<_> = a.iter().filter(|(k, v)| b.get(*k).is_some_and(|w| w != *v)).map(|(k, v)| (k, v, b[k])).collect();
    assert!(only_mft.is_empty(), "only in MFT: {only_mft:?}");
    assert!(only_walk.is_empty(), "only in walk: {only_walk:?}");
    assert!(differ.is_empty(), "different: {differ:?}");
    assert_eq!(a.keys().filter(|k| k.starts_with("links\\")).count(), 101);
    // Both sizes of every file agree with what the file itself says, which is never out of date.
    for (rel, (is_dir, is_link, sizes)) in &a {
        if !is_dir && !is_link {
            let path = root.join(rel);
            let own = Sizes { size: fs::metadata(&path).unwrap().len(), on_disk: platform::size_on_disk(&path).unwrap() };
            assert_eq!(*sizes, own, "{rel}");
        }
    }
    for (name, less) in [("compressed\\zeros.bin", 2), ("compressed\\program.exe", 2), ("compressed\\small.exe", 1), ("sparse.bin", 10)] {
        let (_, _, sizes) = a[name];
        assert!(sizes.on_disk > 0 && sizes.on_disk < sizes.size / less, "{name}: {sizes:?}");
    }
    println!("fixture: {} entries match; MFT {:?} vs walk {:?}", a.len(), mft.info.elapsed, walk.info.elapsed);
}

#[test]
#[ignore]
fn mft_matches_walk_on_system32() {
    if !elevated_or_skip() {
        return;
    }
    let target = PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into())).join("System32");
    let mft = scan::scan(&target, Method::Mft, &Progress::new()).expect("MFT scan");
    let walk = scan::scan(&target, Method::Walk, &Progress::new()).expect("walk scan");
    let (a, b) = (listing(&mft), listing(&walk));
    let common: Vec<_> = b.keys().filter(|k| a.contains_key(*k)).collect();
    // Windows is writing to some of these files. The walk gets old sizes for those, so where
    // the two disagree the file itself is asked. (And not the folders, which only add up files.)
    let wrong = |k: &str| {
        let ((is_dir, is_link, sizes), walked) = (a[k], b[k]);
        let same_kind = (is_dir, is_link) == (walked.0, walked.1);
        let path = target.join(k);
        let right = |size: u64, walked: u64, own: Option<u64>| size == walked || own == Some(size);
        !(same_kind
            && (is_dir
                || right(sizes.size, walked.2.size, fs::metadata(&path).ok().map(|m| m.len()))
                    && right(sizes.on_disk, walked.2.on_disk, platform::size_on_disk(&path))))
    };
    let mut differ: Vec<_> = common.iter().filter(|k| wrong(k)).map(|k| (k.as_str(), a[*k], b[*k])).collect();
    differ.sort_by_key(|(_, x, y)| std::cmp::Reverse(x.2.size.abs_diff(y.2.size).max(x.2.on_disk.abs_diff(y.2.on_disk))));
    println!(
        "System32: MFT {} entries in {:?}, walk {} entries in {:?} ({} unreadable), {} common, {} differ",
        a.len(),
        mft.info.elapsed,
        b.len(),
        walk.info.elapsed,
        walk.info.unreadable,
        common.len(),
        differ.len()
    );
    for d in differ.iter().take(20) {
        println!("  {d:?}");
    }
    assert!(common.len() as f64 >= b.len() as f64 * 0.99, "most walked entries should be found by the MFT scan");
    assert!(differ.len() as f64 <= common.len() as f64 * 0.001, "more than 0.1% of entries differ");
}

#[test]
#[ignore]
fn a_whole_drive_is_reported_while_it_is_read() {
    if !elevated_or_skip() {
        return;
    }
    let drive = PathBuf::from(std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into()) + "\\");
    let progress = Progress::new();
    let start = Instant::now();
    // For every report with something in it: when it came, how much of the MFT had been read,
    // and how many items it was about.
    let reports = Mutex::new(Vec::new());
    let sink = |event| {
        if let scan::Event::Listing(listing) = event
            && !listing.entries.is_empty()
        {
            reports.lock().unwrap().push((start.elapsed(), progress.records_done.load(Ordering::Relaxed), listing.entries.len()));
        }
    };
    scan::scan_events(std::slice::from_ref(&drive), Method::Mft, &progress, &sink).expect("MFT scan");
    let (elapsed, reports) = (start.elapsed(), reports.into_inner().unwrap());
    let total = progress.records_total.load(Ordering::Relaxed);
    let items: usize = reports.iter().map(|r| r.2).sum();
    let while_reading: usize = reports.iter().filter(|r| r.1 < total).map(|r| r.2).sum();
    println!(
        "{}: {items} items in {total} records, in {elapsed:?}; the first after {:?}, {}% before the last record was read",
        drive.display(),
        reports[0].0,
        while_reading * 100 / items
    );
    let [files, dirs, bytes] = progress.counters();
    assert!(files > 10_000 && dirs > 1_000 && bytes > 1_000_000_000, "{files} files, {dirs} folders, {bytes} bytes");
    assert!(while_reading * 2 > items, "only {while_reading} of {items} items were reported while the MFT was being read");
}

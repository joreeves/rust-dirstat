//! Walker scans of a temporary directory tree with known sizes.

use std::fs;
use std::path::Path;
use std::sync::Mutex;

use dirstat::model::Tree;
use dirstat::platform;
use dirstat::scan::{self, Assembly, Method, Progress};

fn write(path: &Path, len: usize) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, vec![b'x'; len]).unwrap();
}

fn find(tree: &Tree, name: &str) -> Option<dirstat::model::NodeId> {
    tree.preorder(tree.root(), None).map(|(id, _)| id).find(|&id| tree.node(id).name() == name)
}

/// Creates a directory junction (no elevation needed). Returns false if `mklink` is unavailable.
#[cfg(windows)]
fn junction(link: &Path, target: &Path) -> bool {
    std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[cfg(not(windows))]
fn junction(link: &Path, target: &Path) -> bool {
    std::os::unix::fs::symlink(target, link).is_ok()
}

#[test]
fn walk_counts_sizes_and_skips_junctions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(&root.join("a.txt"), 100);
    write(&root.join("sub").join("b.bin"), 5000);
    write(&root.join("sub").join("deep").join("c.dat"), 12345);
    write(&root.join("sub").join("deep").join("Ünïcödé 文件.txt"), 7);
    fs::create_dir(root.join("empty")).unwrap();
    let has_junction = junction(&root.join("link-to-sub"), &root.join("sub"));

    let progress = Progress::new();
    let tree = scan::scan(root, Method::Walk, &progress).unwrap();
    let r = tree.node(tree.root());
    assert_eq!(r.size, 100 + 5000 + 12345 + 7, "junction target must not be counted twice");
    assert_eq!(r.files, 4);
    assert_eq!(r.dirs, 3);
    assert_eq!(tree.info.method, "walk");
    assert_eq!(tree.info.unreadable, 0);
    assert!(find(&tree, "Ünïcödé 文件.txt").is_some());

    if has_junction {
        let link = find(&tree, "link-to-sub").expect("junction listed");
        let n = tree.node(link);
        assert!(n.is_link() && n.size == 0 && n.children.is_empty());
    }

    // Exts are sorted by bytes: .dat (12345) > .bin (5000) > .txt (107).
    let names: Vec<_> = tree.exts_by_size().filter(|(_, e)| e.files > 0).map(|(_, e)| e.name.to_string()).collect();
    assert_eq!(names, ["dat", "bin", "txt"]);
    assert_eq!(progress.files.load(std::sync::atomic::Ordering::Relaxed), 4);
}

/// Linux has other disks, network shares and things like `/proc` mounted in folders.
#[cfg(target_os = "linux")]
#[test]
fn mount_points_are_listed_but_not_followed() {
    // `/dev` has some on every system, such as `/dev/pts`.
    let dev = Path::new("/dev");
    let tree = scan::scan(dev, Method::Walk, &Progress::new()).unwrap();
    let root = tree.node(tree.root());
    let mounted: Vec<_> = platform::mount_points().into_iter().filter(|p| p.parent() == Some(dev) && p.is_dir()).collect();
    assert!(!mounted.is_empty());
    for path in mounted {
        let id = root.children.iter().find(|&&id| tree.path_of(id).as_deref() == Some(&*path)).expect("listed");
        let n = tree.node(*id);
        assert!(n.is_link() && n.size == 0 && n.children.is_empty(), "{}", path.display());
    }

    // Unless it is what the scan was asked for.
    let tree = scan::scan(Path::new("/dev/pts"), Method::Walk, &Progress::new()).unwrap();
    assert!(tree.node(tree.root()).is_dir() && find(&tree, "ptmx").is_some());
}

/// Linux allows any bytes in names. Those that aren't text are shown as well as possible, but
/// the name shown isn't the file's: nothing may be opened or deleted by it.
#[cfg(target_os = "linux")]
#[test]
fn names_that_are_not_unicode_have_no_path() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join(OsStr::from_bytes(b"caf\xe9.txt")), 3);
    write(&dir.path().join(OsStr::from_bytes(b"d\xe9r")).join("inside.bin"), 40);
    write(&dir.path().join("plain.txt"), 500);

    let tree = scan::scan(dir.path(), Method::Walk, &Progress::new()).unwrap();
    let r = tree.node(tree.root());
    assert_eq!((r.size, r.files, r.dirs), (543, 3, 1), "they are counted like any other");
    for name in ["caf\u{fffd}.txt", "d\u{fffd}r", "inside.bin"] {
        assert_eq!(tree.path_of(find(&tree, name).unwrap()), None, "{name}");
    }
    assert!(tree.path_of(find(&tree, "plain.txt").unwrap()).is_some());
}

#[test]
fn auto_method_falls_back_when_not_elevated() {
    if cfg!(windows) && platform::is_elevated() {
        // Elevated runs (e.g. CI) take the MFT path, which may not see a just-created folder
        // until NTFS flushes it; tests/mft_admin.rs covers that path.
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("f.bin"), 4096);
    let tree = scan::scan(dir.path(), Method::Auto, &Progress::new()).unwrap();
    assert_eq!(tree.node(tree.root()).size, 4096);
    assert_eq!(tree.info.method, "walk");
    if cfg!(windows) {
        let note = tree.info.note.as_deref().unwrap_or_default();
        assert!(note.contains("MFT unavailable"), "note: {note}");
    } else {
        assert_eq!(tree.info.note, None, "there's no MFT scan to miss");
    }
}

#[test]
fn forced_mft_reports_an_error_instead_of_falling_back() {
    if !cfg!(windows) || platform::is_elevated() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let err = scan::scan(dir.path(), Method::Mft, &Progress::new()).unwrap_err();
    assert!(format!("{err:#}").contains("MFT scan failed"), "{err:#}");
}

#[test]
fn rescanning_a_folder_in_place_reflects_changes() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("keep").join("x.bin"), 10);
    write(&dir.path().join("work").join("old.bin"), 1000);
    let mut tree = scan::scan(dir.path(), Method::Walk, &Progress::new()).unwrap();
    assert_eq!(tree.node(tree.root()).size, 1010);

    fs::remove_file(dir.path().join("work").join("old.bin")).unwrap();
    write(&dir.path().join("work").join("new.bin"), 300);
    write(&dir.path().join("work").join("deeper").join("more.bin"), 4000);
    let work = find(&tree, "work").unwrap();
    let path = tree.path_of(work).unwrap();
    let held = tree.empty(work);
    assert_eq!(tree.node(tree.root()).size, 10);
    // The walk reports from several threads, a folder always before what is inside it.
    let state = Mutex::new((tree, Assembly::within(work)));
    let sink = |event| {
        let (tree, assembly) = &mut *state.lock().unwrap();
        assembly.apply(tree, event);
    };
    scan::walk_folder_events(&path, &Progress::new(), &sink).unwrap();
    let (mut tree, assembly) = state.into_inner().unwrap();
    assembly.finish(&mut tree);

    // The same as a scan of everything gives.
    let fresh = scan::scan(dir.path(), Method::Walk, &Progress::new()).unwrap();
    let outline = |t: &Tree| -> Vec<String> {
        t.preorder(t.root(), None)
            .map(|(id, depth)| {
                let n = t.node(id);
                format!("{depth} {} {} {} {} {:#x}", n.name(), n.size, n.files, n.dirs, n.flags)
            })
            .collect()
    };
    assert_eq!(outline(&tree), outline(&fresh));
    assert_eq!(tree.node(tree.root()).size, 4310);
    assert!(find(&tree, "new.bin").is_some() && find(&tree, "old.bin").is_none());
    assert_eq!(tree.path_of(find(&tree, "more.bin").unwrap()).unwrap(), path.join("deeper").join("more.bin"));

    // A folder that has gone meanwhile ends up empty and unreadable; putting back what it
    // held undoes a rescan.
    fs::remove_dir_all(dir.path().join("work")).unwrap();
    let held_again = tree.empty(work);
    let state = Mutex::new((tree, Assembly::within(work)));
    let sink = |event| {
        let (tree, assembly) = &mut *state.lock().unwrap();
        assembly.apply(tree, event);
    };
    scan::walk_folder_events(&path, &Progress::new(), &sink).unwrap();
    let (mut tree, assembly) = state.into_inner().unwrap();
    assembly.finish(&mut tree);
    let n = tree.node(work);
    assert!(n.is_unreadable() && !n.is_pending() && n.children.is_empty());
    assert_eq!(tree.node(tree.root()).size, 10);
    tree.put_back(work, held_again);
    assert_eq!(outline(&tree), outline(&fresh));
    tree.put_back(work, held);
    assert_eq!(tree.node(tree.root()).size, 1010);
    assert!(find(&tree, "old.bin").is_some() && find(&tree, "new.bin").is_none());
}

#[test]
fn scan_many_combines_locations_and_skips_failures() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    write(&a.path().join("one.bin"), 100);
    write(&b.path().join("sub").join("two.bin"), 50);
    let missing = a.path().join("does-not-exist");
    let paths = vec![a.path().to_path_buf(), missing.clone(), b.path().to_path_buf()];
    let progress = Progress::new();
    let tree = scan::scan_many(&paths, Method::Walk, &progress).unwrap();
    let root = tree.node(tree.root());
    assert_eq!((root.size, root.files, root.children.len()), (150, 2, 2));
    assert_eq!(tree.path_of(tree.root()), None);
    let two = find(&tree, "two.bin").unwrap();
    assert_eq!(tree.path_of(two).unwrap(), scan::normalize_root(b.path()).join("sub").join("two.bin"));
    let note = tree.info.note.unwrap_or_default();
    assert!(note.contains("skipped"), "{note}");
    assert_eq!(progress.files.load(std::sync::atomic::Ordering::Relaxed), 2, "counters accumulate across locations");

    // A single location is a plain tree; all-failing is an error.
    let single = scan::scan_many(&paths[..1], Method::Walk, &Progress::new()).unwrap();
    assert!(single.path_of(single.root()).is_some());
    assert!(scan::scan_many(&[missing], Method::Walk, &Progress::new()).is_err());
}

#[test]
fn missing_path_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    assert!(scan::scan(&dir.path().join("does-not-exist"), Method::Walk, &Progress::new()).is_err());
}

/// What a tree shows, as one line per item in display order.
fn outline(tree: &Tree) -> Vec<String> {
    tree.preorder(tree.root(), None)
        .map(|(id, depth)| {
            let n = tree.node(id);
            format!("{depth} {} {} {} {}", n.name(), n.size, n.files, n.dirs)
        })
        .collect()
}

#[test]
fn events_assemble_into_the_same_tree_as_a_plain_scan() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..40 {
        let folder = dir.path().join(format!("d{}", i % 7)).join(format!("e{}", i % 3)).join(format!("f{}", i % 2));
        write(&folder.join(format!("file{i}.bin")), 100 * (i + 1));
        write(&dir.path().join(format!("d{}", i % 7)).join(format!("top{i}.txt")), 10 + i);
    }
    fs::create_dir(dir.path().join("empty")).unwrap();
    let total: u64 = (0..40u64).map(|i| 100 * (i + 1) + 10 + i).sum();
    let paths = [dir.path().to_path_buf()];

    let events = std::sync::Mutex::new(Vec::new());
    scan::scan_events(&paths, Method::Walk, &Progress::new(), &|event| events.lock().unwrap().push(event)).unwrap();
    let events = events.into_inner().unwrap();
    assert!(events.len() > 40, "one event per folder, not one for the whole scan");

    // The tree is complete and in order after every single event: this is what the window
    // shows while the scan runs. A folder is never reported before the folder it is in, or its
    // files would be missing from the totals at the end.
    let (mut tree, mut assembly) = scan::Assembly::new(&paths);
    let mut sizes = Vec::new();
    for event in events {
        assembly.apply(&mut tree, event);
        assembly.settle(&mut tree);
        let mut expected = tree.clone();
        expected.finalize();
        assert_eq!(outline(&tree), outline(&expected));
        sizes.push(tree.node(tree.root()).size);
    }
    assembly.finish(&mut tree);
    assert!(sizes.windows(2).all(|pair| pair[0] <= pair[1]), "the total only grows");
    assert!(tree.preorder(tree.root(), None).all(|(id, _)| !tree.node(id).is_pending()), "every folder was read");
    assert_eq!(sizes.last(), Some(&total));

    let plain = scan::scan_many(&paths, Method::Walk, &Progress::new()).unwrap();
    assert_eq!(outline(&tree), outline(&plain));
    assert_eq!(tree.info.method, "walk");
    let ext_names = |t: &Tree| t.exts_by_size().map(|(_, e)| e.name.to_string()).collect::<Vec<_>>();
    assert_eq!(ext_names(&tree), ext_names(&plain));
}

#[test]
fn a_big_folder_arrives_in_parts() {
    let dir = tempfile::tempdir().unwrap();
    let files = scan::LISTING_CHUNK + 150;
    for i in 0..files {
        fs::write(dir.path().join(format!("f{i:05}.txt")), b"x").unwrap();
    }
    // Folders are listed in name order on NTFS, so these fall into different parts. Each holds
    // one file of its own size, which shows whether a folder got the right contents.
    for (name, len) in [("a_first", 1000), ("m_middle", 2000), ("z_last", 3000)] {
        write(&dir.path().join(name).join("inside.bin"), len);
    }
    let paths = [dir.path().to_path_buf()];

    let events = std::sync::Mutex::new(Vec::new());
    scan::scan_events(&paths, Method::Walk, &Progress::new(), &|event| events.lock().unwrap().push(event)).unwrap();
    let events = events.into_inner().unwrap();
    let biggest = events.iter().filter_map(|e| if let scan::Event::Listing(l) = e { Some(l.entries.len()) } else { None }).max();
    assert_eq!(biggest, Some(scan::LISTING_CHUNK), "no part is bigger than a chunk");

    let (mut tree, mut assembly) = scan::Assembly::new(&paths);
    for event in events {
        assembly.apply(&mut tree, event);
        // Settling between the parts must leave the folder in order all the same.
        assembly.settle(&mut tree);
    }
    assembly.finish(&mut tree);
    let root = tree.node(tree.root());
    assert_eq!((root.files, root.dirs), (files as u64 + 3, 3));
    assert_eq!(root.size, files as u64 + 6000);
    for (name, len) in [("a_first", 1000), ("m_middle", 2000), ("z_last", 3000)] {
        let folder = tree.node(find(&tree, name).unwrap());
        assert_eq!((folder.size, folder.files), (len, 1), "{name}");
    }
    let plain = scan::scan_many(&paths, Method::Walk, &Progress::new()).unwrap();
    assert_eq!(outline(&tree), outline(&plain));
}

/// Backup programs that follow their own links leave chains of folders like this one behind.
#[test]
fn a_deep_chain_of_folders_does_not_use_up_the_stack() {
    const PIECES: u32 = 12;
    const LEVELS: u32 = 25;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    let chain: std::path::PathBuf = (0..LEVELS).map(|_| "d").collect();
    // Windows takes long to make a folder at a long path. So make short chains, and hang each
    // below the end of the next one.
    for piece in 0..PIECES {
        let new = dir.path().join("new");
        fs::create_dir_all(new.join(&chain)).unwrap();
        if piece == 0 {
            write(&new.join(&chain).join("bottom.bin"), 5);
        } else {
            fs::rename(root.join("d"), new.join(&chain).join("d")).unwrap();
            fs::remove_dir(&root).unwrap();
        }
        fs::rename(&new, &root).unwrap();
    }
    // Threads with a small stack: with the usual 2 MB it would take far more levels to see
    // whether each of them takes up a part of it.
    let pool = rayon::ThreadPoolBuilder::new().num_threads(2).stack_size(256 * 1024).build().unwrap();
    let tree = pool.install(|| scan::scan(&root, Method::Walk, &Progress::new())).unwrap();
    let top = tree.node(tree.root());
    assert_eq!((top.size, top.files, top.dirs, tree.info.unreadable), (5, 1, u64::from(PIECES * LEVELS), 0));
}

/// A folder that lists its files but doesn't let anyone ask for their sizes.
#[cfg(target_os = "linux")]
#[test]
fn a_folder_that_can_only_be_read_in_part_is_marked() {
    use std::os::unix::fs::PermissionsExt;
    if platform::is_elevated() {
        return; // root can read everything
    }
    let dir = tempfile::tempdir().unwrap();
    let locked = dir.path().join("locked");
    write(&locked.join("a.bin"), 100);
    write(&dir.path().join("open").join("b.bin"), 50);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o400)).unwrap();
    let tree = scan::scan(dir.path(), Method::Walk, &Progress::new()).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(tree.node(find(&tree, "locked").unwrap()).is_unreadable());
    assert!(!tree.node(find(&tree, "open").unwrap()).is_unreadable());
    assert!(find(&tree, "a.bin").is_some());
    assert_eq!((tree.info.unreadable, tree.node(tree.root()).size), (1, 50));
}

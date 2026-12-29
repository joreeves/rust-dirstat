//! Fast scanner that reads the NTFS Master File Table directly from the raw volume.
//!
//! The MFT is read from front to back in large chunks, which are parsed in parallel. Each record
//! yields its sizes and `$FILE_NAME` links (parent + name), and [`index`] puts those together
//! into folders while the reading goes on, without ever reading directory indexes. This needs an
//! elevated process (the raw volume `\\.\X:` is only readable by administrators); callers fall
//! back to the walker otherwise.

pub mod boot;
pub mod chunk;
pub mod error;
pub mod fixup;
pub mod index;
pub mod io;
pub mod le;
pub mod record;
pub mod runs;
#[cfg(test)]
pub(crate) mod testutil;

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::thread;

pub use error::MftError;

use self::chunk::{ChunkOut, parse_chunk};
use self::index::MftIndex;
use self::io::{AlignedBuf, MftLayout, ReadAt, bootstrap, read_mft_range};
use self::record::FileRef;
use super::walk::on_scan_threads;
use super::{Feed, Progress};
use crate::model::ScanInfo;

/// Bytes read and parsed per work item. A multiple of every valid cluster and record size.
const CHUNK_BYTES: u64 = 4 * 1024 * 1024;

/// Most parsed chunks that wait to be joined into folders.
const CHUNKS_AHEAD: usize = 16;

/// Whether this system can scan an MFT at all. (Whether it can for a given drive, and with the
/// rights this process has, only shows when [`scan`] tries.)
pub const SUPPORTED: bool = cfg!(windows);

/// Scans `path` (a drive root or any folder on a local NTFS volume) via the MFT, as location
/// number `part`, and sends `feed` what it finds while it reads.
///
/// If this fails, part of the location may have been reported already.
#[cfg(windows)]
pub fn scan(path: &Path, part: usize, progress: &Progress, feed: &Feed) -> Result<ScanInfo, MftError> {
    use std::path::{Component, Prefix};

    let canonical = std::fs::canonicalize(path)?;
    let mut letter = None;
    let mut whole_volume = true;
    for comp in canonical.components() {
        match comp {
            Component::Prefix(p) => match p.kind() {
                Prefix::VerbatimDisk(d) | Prefix::Disk(d) => letter = Some(char::from(d).to_ascii_uppercase()),
                _ => return Err(MftError::NotLocalNtfs("not on a drive letter".into())),
            },
            Component::Normal(_) => whole_volume = false,
            _ => {}
        }
    }
    let letter = letter.ok_or_else(|| MftError::NotLocalNtfs("not on a drive letter".into()))?;
    let drive_root = format!("{letter}:\\");
    match crate::platform::filesystem_name(Path::new(&drive_root)) {
        Some(fs) if fs.eq_ignore_ascii_case("NTFS") => {}
        Some(fs) => return Err(MftError::NotLocalNtfs(format!("{drive_root} is {fs}"))),
        None => return Err(MftError::NotLocalNtfs(format!("cannot query {drive_root}"))),
    }

    let volume = io::open_volume(letter)?;
    let target = if whole_volume {
        None
    } else {
        Some(crate::platform::file_id(&canonical).ok_or_else(|| MftError::NotFound("cannot identify the folder".into()))?)
    };
    let root_path = crate::scan::display_path(&canonical);
    scan_volume(&volume, || io::open_volume(letter), target, &root_path, part, progress, feed)
}

#[cfg(not(windows))]
pub fn scan(_path: &Path, _part: usize, _progress: &Progress, _feed: &Feed) -> Result<ScanInfo, MftError> {
    Err(MftError::Unsupported("MFT scanning is only available on Windows"))
}

/// Volume-independent core of the scan, also used by tests with an in-memory volume image.
///
/// `target` is the folder to scan, as [`crate::platform::file_id`] identifies it (the serial
/// number of its volume, and its file reference), or `None` for the whole volume.
pub fn scan_volume<R: ReadAt>(
    first: &R,
    open: impl Fn() -> Result<R, MftError> + Sync,
    target: Option<(u32, u64)>,
    root_path: &Path,
    part: usize,
    progress: &Progress,
    feed: &Feed,
) -> Result<ScanInfo, MftError> {
    progress.set_current("Reading $MFT layout");
    let layout = bootstrap(first)?;
    if target.is_some_and(|(serial, _)| serial != layout.boot.serial as u32) {
        return Err(MftError::NotFound("the folder is on another volume, which is mounted there".into()));
    }
    // Per-volume progress: a multi-drive scan restarts the bar for each drive.
    progress.records_done.store(0, Ordering::Relaxed);
    progress.records_total.store(layout.record_count, Ordering::Relaxed);
    progress.set_current(format!("Reading {} MFT records", crate::util::format_count(layout.record_count)));

    let root = feed.root(part, root_path);
    let mut index = MftIndex::new(layout.record_count, target.map(|(_, id)| FileRef(id)), root, progress, feed);
    // One thread joins the records into folders, so the ones that read don't wait for each other.
    let (tx, rx) = mpsc::sync_channel::<ChunkOut>(CHUNKS_AHEAD);
    let index = thread::scope(|scope| {
        let joining = scope.spawn(move || {
            for chunk in rx {
                index.add(&chunk);
            }
            index
        });
        let read = on_scan_threads(false, || read_chunks(first, &open, &layout, progress, &tx));
        drop(tx);
        let index = joining.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        read.map(|()| index)
    })?;
    Ok(ScanInfo { method: "MFT", bad_records: index.finish()?, ..Default::default() })
}

/// Reads and parses the MFT on all threads of the current pool, and sends the chunks to `parsed`
/// more or less in order.
fn read_chunks<R: ReadAt>(
    first: &R,
    open: &(impl Fn() -> Result<R, MftError> + Sync),
    layout: &MftLayout,
    progress: &Progress,
    parsed: &SyncSender<ChunkOut>,
) -> Result<(), MftError> {
    let rs = u64::from(layout.boot.record_size);
    let cs = layout.boot.cluster_size;
    let per_chunk = CHUNK_BYTES / rs;
    let total = layout.record_count;

    let parse_one = |reader: &R, buf: &mut AlignedBuf, first_record: u64| -> Result<ChunkOut, MftError> {
        let count = per_chunk.min(total - first_record);
        let bytes = (count * rs).div_ceil(cs) * cs;
        let slice = &mut buf.as_mut_slice()[..bytes as usize];
        read_mft_range(reader, layout, first_record, slice)?;
        let out = parse_chunk(&mut slice[..(count * rs) as usize], first_record, rs as usize);
        progress.records_done.fetch_add(count, Ordering::Relaxed);
        Ok(out)
    };

    let (next, failed) = (AtomicU64::new(0), AtomicBool::new(false));
    // Each thread gets its own volume handle (I/O on one synchronous handle is serialized) and
    // its own aligned buffer. If a handle cannot be reopened, fall back to the first one.
    let read = || -> Result<(), MftError> {
        let mut own = None;
        while !failed.load(Ordering::Relaxed) {
            let first_record = next.fetch_add(1, Ordering::Relaxed) * per_chunk;
            if first_record >= total {
                break;
            }
            if progress.is_cancelled() {
                return Err(MftError::Cancelled);
            }
            let (reader, buf) = own.get_or_insert_with(|| (open().ok(), AlignedBuf::new(CHUNK_BYTES as usize)));
            let chunk = parse_one(reader.as_ref().unwrap_or(first), buf, first_record)?;
            // Only fails if the thread that joins them has panicked, which is passed on there.
            parsed.send(chunk).map_err(|_| MftError::Cancelled)?;
        }
        Ok(())
    };
    let results = rayon::broadcast(|_| {
        let result = read();
        failed.fetch_or(result.is_err(), Ordering::Relaxed);
        result
    });
    results.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use rayon::prelude::*;

    use super::testutil::{AlignedMemVolume, SERIAL, big_volume, sample_volume};
    use super::*;
    use crate::model::Tree;
    use crate::scan::{Event, collect};

    /// Scans `target` on `vol`, whose path is `path`, into a tree.
    fn scan_tree(vol: &AlignedMemVolume, target: Option<(u32, u64)>, path: &str, progress: &Progress) -> Result<Tree, MftError> {
        collect(&[PathBuf::from(path)], |feed| {
            let info = scan_volume(vol, || Ok(vol.clone()), target, Path::new(path), 0, progress, feed)?;
            feed.send(Event::Done { part: 0, info });
            Ok(())
        })
    }

    fn listing(tree: &Tree) -> Vec<(String, u64, bool)> {
        let mut v: Vec<_> = tree
            .preorder(tree.root(), None)
            .skip(1)
            .map(|(id, _)| {
                let names: Vec<_> = tree.ancestry(id).iter().skip(1).map(|&a| tree.node(a).name().to_string()).collect();
                (names.join("/"), tree.node(id).size, tree.node(id).is_dir())
            })
            .collect();
        v.sort();
        v
    }

    #[test]
    fn end_to_end_whole_volume() {
        let vol = sample_volume();
        let progress = Progress::new();
        let tree = scan_tree(&vol, None, "T:\\", &progress).unwrap();
        let l = listing(&tree);
        let has = |p: &str, size: u64| assert!(l.iter().any(|(n, s, _)| n == p && *s == size), "missing {p} ({size}) in {l:#?}");
        has("<NTFS metadata>/$MFT", 32 * 1024);
        has("Docs/a.txt", 100);
        has("Docs/Sub/deep.dat", 5000);
        has("big.iso", 1_000_000);
        has("Junction", 0);
        assert!(!l.iter().any(|(n, _, _)| n.contains("ghost")), "record past the initialized size was parsed");
        // The extension record of $MFT (record 16) must not show up as a file.
        assert_eq!(tree.node(tree.root()).size, 32 * 1024 + 100 + 5000 + 1_000_000);
        assert_eq!(tree.info.method, "MFT");
        assert_eq!(tree.info.bad_records, 0);
        assert_eq!(progress.records_total.load(Ordering::Relaxed), 28);
        assert_eq!(progress.records_done.load(Ordering::Relaxed), 28);
    }

    #[test]
    fn any_number_of_threads_gives_the_same_tree() {
        let vol = big_volume(5 * 4096 + 100); // five chunks and a bit
        let expected = listing(&scan_tree(&vol, None, "T:\\", &Progress::new()).unwrap());
        assert!(expected.len() > 15_000, "{} items", expected.len());
        for threads in [1, 2, 9] {
            let scan = || Ok(scan_tree(&vol, None, "T:\\", &Progress::new())?);
            let tree = crate::scan::with_threads(Some(threads), scan).unwrap();
            assert!(listing(&tree) == expected, "{threads} threads");
        }
    }

    #[test]
    fn end_to_end_subdirectory() {
        let vol = sample_volume();
        let scan = |serial: u64, record, seq| {
            let target = (serial as u32, FileRef::new(record, seq).0);
            scan_tree(&vol, Some(target), "T:\\Docs", &Progress::new())
        };
        let tree = scan(SERIAL, 20, 1).unwrap();
        assert_eq!(tree.node(tree.root()).size, 5100);
        assert_eq!(tree.root_path(), PathBuf::from("T:\\Docs"));
        // On another volume, deleted since, and never there.
        for (serial, record, seq) in [(SERIAL + 1, 20, 1), (SERIAL, 20, 2), (SERIAL, 27, 1)] {
            assert!(matches!(scan(serial, record, seq), Err(MftError::NotFound(_))), "{serial:x} {record} {seq}");
        }
    }

    #[test]
    fn cancel_is_reported() {
        let vol = sample_volume();
        let progress = Progress::new();
        progress.cancel.store(true, Ordering::Relaxed);
        let r = scan_tree(&vol, None, "T:\\", &progress);
        assert!(matches!(r, Err(MftError::Cancelled)));
    }

    #[test]
    fn non_ntfs_image_is_rejected() {
        let mut bytes = sample_volume().bytes().to_vec();
        bytes[3..11].copy_from_slice(b"EXFAT   ");
        let vol = AlignedMemVolume::new(bytes, 512);
        let r = scan_tree(&vol, None, "T:\\", &Progress::new());
        assert!(matches!(r, Err(MftError::Corrupt(_))));
    }

    /// How long it takes to scan a made-up MFT with a million records, which is in memory:
    /// `cargo test --release --lib mft_scan_cost -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn mft_scan_cost() {
        let vol = big_volume(1_000_000);
        for _ in 0..5 {
            let (start, reading) = (std::time::Instant::now(), std::sync::Mutex::new(None));
            let sink = |_| {
                reading.lock().unwrap().get_or_insert_with(|| start.elapsed());
            };
            scan_volume(&vol, || Ok(vol.clone()), None, Path::new("T:\\"), 0, &Progress::new(), &Feed::new(&sink)).unwrap();
            let scanned = start.elapsed();
            let start = std::time::Instant::now();
            let tree = scan_tree(&vol, None, "T:\\", &Progress::new()).unwrap();
            let with_tree = start.elapsed();
            let root = tree.node(tree.root());
            println!(
                "{:.0} ms to report, {:.0} ms with the tree: {} files, {} folders, {} bytes",
                scanned.as_secs_f64() * 1000.0,
                with_tree.as_secs_f64() * 1000.0,
                root.files,
                root.dirs,
                root.size
            );
        }
    }

    /// Parse throughput on 64 MiB of synthetic records: `cargo test --release -- --ignored throughput --nocapture`.
    #[test]
    #[ignore]
    fn throughput() {
        use super::record::RECORD_IN_USE;
        let n = 64 * 1024;
        let mut buf = vec![0u8; n * 1024];
        for i in 0..n {
            let mut rb = testutil::RecordBuilder::new(1024, i as u32, 1);
            rb.flags(RECORD_IN_USE).file_name(5, 5, 1, &format!("file number {i}.txt"), 0, 0).resident_data("", &[0; 64]);
            buf[i * 1024..(i + 1) * 1024].copy_from_slice(&rb.build());
        }
        let start = std::time::Instant::now();
        let out: Vec<_> = buf.par_chunks_mut(CHUNK_BYTES as usize).enumerate().map(|(ci, c)| parse_chunk(c, (ci * 4096) as u64, 1024)).collect();
        let el = start.elapsed();
        let links: usize = out.iter().map(|o| o.links.len()).sum();
        assert_eq!(links, n);
        println!("parsed {n} records in {el:?} ({:.0} records/s)", n as f64 / el.as_secs_f64());
    }
}

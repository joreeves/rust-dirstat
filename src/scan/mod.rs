//! Scanning entry point: chooses between the raw NTFS MFT reader and the directory walker.
//!
//! [`scan`] and [`scan_many`] return the finished tree. [`scan_events`] reports what it finds
//! while it runs, for a caller that shows the tree as it grows (see [`Assembly`]).

mod assemble;
pub mod folder;
pub mod mft;
pub mod walk;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::{Instant, SystemTime};

pub use self::assemble::{Assembly, Event, Feed, LISTING_CHUNK, Listing};
pub use self::walk::automatic_threads;
pub(crate) use self::walk::on_scan_threads;
use crate::model::{ScanInfo, Tree};

/// Which scanner to use.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Method {
    /// MFT when possible (Windows, local NTFS volume, elevated), otherwise the directory walk.
    #[default]
    Auto,
    /// Raw NTFS MFT read only; fails instead of falling back.
    Mft,
    /// Directory walk only (works everywhere, no elevation needed).
    Walk,
}

impl fmt::Display for Method {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Method::Auto => "Auto",
            Method::Mft => "MFT",
            Method::Walk => "Walk",
        })
    }
}

/// Everything that [`ScanInfo::method`] can say.
pub const METHODS: [&str; 3] = ["MFT", "walk", "MFT + walk"];

/// Live counters shared between a running scan and the UI.
#[derive(Debug, Default)]
pub struct Progress {
    pub files: AtomicU64,
    pub dirs: AtomicU64,
    pub bytes: AtomicU64,
    /// MFT records parsed so far / in total (0 total while walking).
    pub records_done: AtomicU64,
    pub records_total: AtomicU64,
    /// A human-readable description of what is happening right now.
    pub current: Mutex<String>,
    pub cancel: AtomicBool,
}

impl Progress {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn set_current(&self, text: impl Into<String>) {
        if let Ok(mut cur) = self.current.try_lock() {
            *cur = text.into();
        }
    }

    pub fn current(&self) -> String {
        self.current.lock().map(|c| c.clone()).unwrap_or_default()
    }

    /// The file, folder and byte counters.
    pub fn counters(&self) -> [u64; 3] {
        [&self.files, &self.dirs, &self.bytes].map(|c| c.load(Ordering::Relaxed))
    }

    /// Restores counters saved with [`Progress::counters`] (used when falling back from MFT to
    /// the walker, so a partial MFT pass is not counted twice) and clears the MFT counters.
    pub fn restore_counters(&self, saved: [u64; 3]) {
        for (c, v) in [&self.files, &self.dirs, &self.bytes].into_iter().zip(saved) {
            c.store(v, Ordering::Relaxed);
        }
        self.records_done.store(0, Ordering::Relaxed);
        self.records_total.store(0, Ordering::Relaxed);
    }
}

/// Returned when the user cancels a scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("scan cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// The most threads that a scan can be told to use.
pub const MAX_THREADS: usize = 256;

/// Runs `scan`, which calls one of the functions below, so that it reads with this many threads.
/// (`None`: as many as suit the disk, see [`automatic_threads`].)
pub fn with_threads<T: Send>(threads: Option<usize>, scan: impl FnOnce() -> anyhow::Result<T> + Send) -> anyhow::Result<T> {
    match threads {
        Some(threads) => walk::start_threads(threads)?.install(scan),
        None => scan(),
    }
}

/// Scans `path` with the requested method. With [`Method::Auto`], MFT failures (other than
/// cancellation) fall back to the walker and the reason is recorded in `tree.info.note`.
pub fn scan(path: &Path, method: Method, progress: &Progress) -> anyhow::Result<Tree> {
    scan_many(&[path.to_path_buf()], method, progress)
}

/// Scans several locations (e.g. drives) one after another and combines them under a virtual
/// root. A single path is scanned on its own. Locations that fail are skipped and noted, unless
/// all of them fail; cancelling stops everything.
pub fn scan_many(paths: &[PathBuf], method: Method, progress: &Progress) -> anyhow::Result<Tree> {
    collect(paths, |feed| scan_into(paths, method, progress, feed))
}

/// Like [`scan_many`], but instead of returning the tree it sends `sink` what it finds while it
/// runs. An [`Assembly`] for the same `paths` turns those events into the tree: feed it every
/// event, then call [`Assembly::finish`] if this returns `Ok`.
pub fn scan_events(
    paths: &[PathBuf],
    method: Method,
    progress: &Progress,
    sink: &(dyn Fn(Event) + Sync),
) -> anyhow::Result<()> {
    scan_into(paths, method, progress, &Feed::new(sink))
}

/// Walks the single folder `path`, sending `sink` what it finds while it runs. Used to read a
/// folder of a tree again: an [`Assembly::within`] for that folder turns the events into its
/// new contents.
///
/// It doesn't check first that the folder exists: one that can't be read ends up empty and
/// marked unreadable.
pub fn walk_folder_events(path: &Path, progress: &Progress, sink: &(dyn Fn(Event) + Sync)) -> Result<(), Cancelled> {
    walk::walk(path, 0, progress, &Feed::new(sink))
}

/// Most events that wait to be added to the tree. A scan that is further ahead than that
/// waits, so what it has found doesn't pile up in memory.
const EVENTS_AHEAD: usize = 1024;

/// Runs `report` and assembles the events it sends into the finished tree. That happens on a
/// thread of its own, so the threads that read folders don't wait for each other to add theirs.
fn collect<E>(paths: &[PathBuf], report: impl FnOnce(&Feed) -> Result<(), E>) -> Result<Tree, E> {
    let (mut tree, mut assembly) = Assembly::new(paths);
    let (tx, rx) = mpsc::sync_channel(EVENTS_AHEAD);
    thread::scope(|scope| {
        let assembling = scope.spawn(move || {
            for event in rx {
                assembly.apply(&mut tree, event);
            }
            (tree, assembly)
        });
        let sink = |event| {
            // Only fails if the other thread has panicked, which `join` passes on.
            let _ = tx.send(event);
        };
        let reported = report(&Feed::new(&sink));
        drop(tx);
        let (mut tree, assembly) = assembling.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        reported?;
        assembly.finish(&mut tree);
        Ok(tree)
    })
}

fn scan_into(paths: &[PathBuf], method: Method, progress: &Progress, feed: &Feed) -> anyhow::Result<()> {
    if paths.is_empty() {
        anyhow::bail!("nothing to scan");
    }
    let mut skipped = Vec::new();
    for (part, path) in paths.iter().enumerate() {
        match scan_part(part, path, method, progress, feed) {
            Ok(()) => {}
            Err(e) if paths.len() == 1 || e.is::<Cancelled>() => return Err(e),
            Err(e) => {
                let reason = format!("{} skipped: {e:#}", path.display());
                feed.send(Event::Skipped(reason.clone()));
                skipped.push(reason);
            }
        }
    }
    if skipped.len() == paths.len() {
        anyhow::bail!("{}", skipped.join("; "));
    }
    Ok(())
}

/// Scans one location and reports it to `feed` as location number `part`.
fn scan_part(part: usize, path: &Path, method: Method, progress: &Progress, feed: &Feed) -> anyhow::Result<()> {
    let (start, began) = (Instant::now(), SystemTime::now());
    let path = &normalize_root(path);
    if !path.is_dir() {
        anyhow::bail!("{} is not a directory", path.display());
    }
    let walk = |note: Option<String>| -> Result<ScanInfo, Cancelled> {
        walk::walk(path, part, progress, feed)?;
        Ok(ScanInfo { method: "walk", note, ..Default::default() })
    };
    let mut info = match method {
        Method::Walk => walk(None)?,
        // There's no MFT scan that could have been: nothing to try, or to explain.
        Method::Auto if !mft::SUPPORTED => walk(None)?,
        Method::Mft => mft::scan(path, part, progress, feed).map_err(|e| match e {
            mft::MftError::Cancelled => anyhow::Error::new(Cancelled),
            other => anyhow::anyhow!("MFT scan failed: {other}"),
        })?,
        Method::Auto => {
            let saved = progress.counters();
            match mft::scan(path, part, progress, feed) {
                Ok(info) => info,
                Err(err) if !err.should_fallback() => return Err(Cancelled.into()),
                Err(err) => {
                    progress.restore_counters(saved);
                    walk(Some(format!("MFT unavailable: {err}")))?
                }
            }
        }
    };
    info.elapsed = start.elapsed();
    info.began = Some(began);
    feed.send(Event::Done { part, info });
    Ok(())
}

/// Absolute, canonical form of a scan root as users expect to see it (no `\\?\` prefix).
pub fn normalize_root(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).map(|c| display_path(&c)).unwrap_or_else(|_| path.to_path_buf())
}

/// Strips the Windows verbatim prefix: `\\?\C:\x` -> `C:\x`, `\\?\UNC\srv\share` -> `\\srv\share`.
pub fn display_path(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Entry;

    #[test]
    fn a_scan_far_ahead_of_its_tree_loses_nothing() {
        const LISTINGS: u64 = 5 * EVENTS_AHEAD as u64;
        let paths = [PathBuf::from("some folder")];
        let report = |feed: &Feed| {
            let dir = feed.root(0, &paths[0]);
            for i in 0..LISTINGS {
                let entries = vec![Entry { name: format!("{i}.bin"), sizes: 1.into(), flags: 0 }];
                feed.send(Event::Listing(Listing { dir, first_subdir: 0, unreadable: false, entries }));
            }
            Ok::<(), Cancelled>(())
        };
        let tree = collect(&paths, report).unwrap();
        let root = tree.node(tree.root());
        assert_eq!((root.files, root.size, root.children.len() as u64), (LISTINGS, LISTINGS, LISTINGS));

        let cancelled = collect(&paths, |feed| report(feed).and(Err(Cancelled)));
        assert_eq!(cancelled.err(), Some(Cancelled));
    }

    #[test]
    fn a_scan_reads_with_as_many_threads_as_it_is_told() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..200 {
            std::fs::create_dir(dir.path().join(format!("{i}"))).unwrap();
        }
        let paths = [dir.path().to_path_buf()];
        for threads in [1, 3] {
            let used = Mutex::new(std::collections::HashSet::new());
            let sink = |event| {
                if let Event::Listing(_) = event {
                    used.lock().unwrap().insert(thread::current().id());
                    // Long enough for the other threads to get their share.
                    thread::sleep(std::time::Duration::from_millis(1));
                }
            };
            with_threads(Some(threads), || scan_events(&paths, Method::Walk, &Progress::new(), &sink)).unwrap();
            assert_eq!(used.lock().unwrap().len(), threads);
        }
        // The finished tree is put together on a thread besides these, so one is enough.
        let tree = with_threads(Some(1), || scan_many(&paths, Method::Walk, &Progress::new())).unwrap();
        assert_eq!(tree.node(tree.root()).dirs, 200);
    }
}

//! Portable parallel directory walker built on `std::fs` and rayon.
//!
//! On Windows `DirEntry::metadata` reuses the data returned by `FindNextFileW`, so listing a
//! directory costs one enumeration and no per-file system calls.

use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use rayon::{Scope, ThreadPool, ThreadPoolBuildError, ThreadPoolBuilder};

use super::{Cancelled, Event, Feed, LISTING_CHUNK, Listing, Progress};
use crate::model::{Entry, flags};
use crate::platform;

/// Most threads that read a local disk at the same time. With more of them a scan gets slower,
/// not faster: they get in each other's way inside the system.
const LOCAL_THREADS: usize = 8;

/// How many threads a walk starts to read a local disk, or a folder on a server.
pub fn automatic_threads(on_network: bool) -> usize {
    let all = std::thread::available_parallelism().map_or(1, |n| n.get());
    // A server takes long to answer but can answer many at once, so there more threads help.
    if on_network { all } else { all.min(LOCAL_THREADS) }
}

/// Starts `threads` threads to scan with.
pub(super) fn start_threads(threads: usize) -> Result<ThreadPool, ThreadPoolBuildError> {
    ThreadPoolBuilder::new().num_threads(threads).thread_name(|i| format!("scan-{i}")).build()
}

/// Runs `read`, which reads a disk, on threads started for that: as many as suit the disk. If
/// it is called on a thread of a rayon pool, `read` uses that pool instead. (That's what
/// [`super::with_threads`] does.)
pub(super) fn on_scan_threads<T: Send>(on_network: bool, read: impl FnOnce() -> T + Send) -> T {
    let own_threads = if rayon::current_thread_index().is_none() {
        start_threads(automatic_threads(on_network)).ok()
    } else {
        None
    };
    match own_threads {
        Some(threads) => threads.install(read),
        // (Also if they couldn't be started. Then the ones rayon shares have to do.)
        None => read(),
    }
}

/// Walks `root` as location number `part`, sending each folder's contents to `feed` as soon
/// as it has been read.
pub fn walk(root: &Path, part: usize, progress: &Progress, feed: &Feed) -> Result<(), Cancelled> {
    let key = feed.root(part, root);
    let walk = Walk { mounts: platform::mount_points(), progress, feed };
    on_scan_threads(platform::is_on_network(root), || rayon::scope(|scope| walk.folder(scope, root, key)));
    if progress.is_cancelled() { Err(Cancelled) } else { Ok(()) }
}

struct Walk<'a> {
    mounts: HashSet<PathBuf>,
    progress: &'a Progress,
    feed: &'a Feed<'a>,
}

impl Walk<'_> {
    /// Reads the folder at `path` and leaves its subfolders for `scope` to read, on whichever
    /// thread is free. It doesn't wait for them: every level of folders would then take up
    /// room on the stack, and a chain of a thousand is enough to run out of it.
    fn folder<'s>(&'s self, scope: &Scope<'s>, path: &Path, key: u32) {
        let Walk { mounts, progress, feed } = self;
        if progress.is_cancelled() {
            return;
        }
        // Sends the entries read so far. `new_subdirs` are the paths of the folders among them:
        // each gets its key and joins `subdirs`.
        let send = |entries: Vec<Entry>, unreadable: bool, new_subdirs: &mut Vec<PathBuf>, subdirs: &mut Vec<(PathBuf, u32)>| {
            let first_subdir = feed.reserve_keys(new_subdirs.len());
            subdirs.extend(new_subdirs.drain(..).zip(first_subdir..));
            feed.send(Event::Listing(Listing { dir: key, first_subdir, unreadable, entries }));
        };
        let (mut entries_read, mut unreadable) = (Vec::new(), false);
        let (mut new_subdirs, mut subdirs) = (Vec::new(), Vec::new());
        let (mut files, mut bytes) = (0u64, 0u64);
        match fs::read_dir(path) {
            Ok(dir) => {
                for entry in dir {
                    // Something in here can't be read: then not all of the folder has been.
                    let Ok(entry) = entry else {
                        unreadable = true;
                        continue;
                    };
                    let file_type = match entry.file_type() {
                        Ok(file_type) => file_type,
                        Err(e) => {
                            unreadable |= !is_gone(&e);
                            continue;
                        }
                    };
                    // A name that isn't valid Unicode is shown with the bad parts replaced. That
                    // doesn't lead back to the file, and could even be the name of another one.
                    let (name, no_path) = match entry.file_name().into_string() {
                        Ok(name) => (name, 0),
                        Err(name) => (name.to_string_lossy().into_owned(), flags::NO_PATH),
                    };
                    if file_type.is_symlink() {
                        // On Windows this is true for every name-surrogate reparse point (symlinks,
                        // junctions, mount points). Never follow them: they would double count or loop.
                        entries_read.push(Entry { name, size: 0, flags: flags::LINK | no_path });
                    } else if file_type.is_dir() {
                        let subdir = entry.path();
                        if mounts.contains(&subdir) {
                            // The same for what Linux has mounted in this place.
                            entries_read.push(Entry { name, size: 0, flags: flags::LINK | no_path });
                        } else {
                            new_subdirs.push(subdir);
                            entries_read.push(Entry { name, size: 0, flags: flags::DIR | no_path });
                        }
                    } else {
                        let size = match entry.metadata() {
                            Ok(metadata) => metadata.len(),
                            Err(e) if is_gone(&e) => continue,
                            Err(_) => {
                                unreadable = true;
                                0
                            }
                        };
                        files += 1;
                        bytes += size;
                        entries_read.push(Entry { name, size, flags: no_path });
                    }
                    if entries_read.len() == LISTING_CHUNK {
                        send(std::mem::take(&mut entries_read), false, &mut new_subdirs, &mut subdirs);
                    }
                }
            }
            Err(_) => unreadable = true,
        }
        progress.files.fetch_add(files, Ordering::Relaxed);
        progress.bytes.fetch_add(bytes, Ordering::Relaxed);
        let dirs_seen = progress.dirs.fetch_add(1, Ordering::Relaxed);
        if dirs_seen.is_multiple_of(64) {
            progress.set_current(path.display().to_string());
        }

        // The last part goes out even if it is empty: it says the folder has been read. And all
        // of the folder goes out before anything inside its subfolders does.
        send(entries_read, unreadable, &mut new_subdirs, &mut subdirs);
        for (path, key) in subdirs {
            scope.spawn(move |scope| self.folder(scope, &path, key));
        }
    }
}

/// The file was deleted after its folder was listed, so nothing is missing.
fn is_gone(e: &std::io::Error) -> bool {
    e.kind() == ErrorKind::NotFound
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_local_disk_is_read_with_a_few_threads_and_a_server_with_all() {
        let all = std::thread::available_parallelism().unwrap().get();
        let threads = |path: &str| automatic_threads(platform::is_on_network(Path::new(path)));
        assert_eq!(threads(if cfg!(windows) { "C:\\" } else { "/" }), all.min(LOCAL_THREADS));
        if cfg!(windows) {
            assert_eq!(threads(r"\\server\share\folder"), all);
        }
    }

    #[test]
    fn a_scan_called_on_a_pools_thread_uses_that_pool() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a").join("b")).unwrap();
        let used = std::sync::Mutex::new(HashSet::new());
        let sink = |_: Event| {
            used.lock().unwrap().insert(std::thread::current().name().map(String::from));
        };
        let pool = ThreadPoolBuilder::new().num_threads(2).thread_name(|_| "chosen".into()).build().unwrap();
        pool.install(|| walk(dir.path(), 0, &Progress::new(), &Feed::new(&sink))).unwrap();
        assert_eq!(*used.lock().unwrap(), HashSet::from([Some("chosen".to_string())]));
    }
}

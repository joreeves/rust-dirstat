//! Portable parallel directory walker built on `std::fs` and rayon.
//!
//! On Windows `DirEntry::metadata` reuses the data returned by `FindNextFileW`, so listing a
//! directory costs one enumeration and no per-file system calls.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use rayon::prelude::*;

use super::{Cancelled, Event, Feed, LISTING_CHUNK, Listing, Progress};
use crate::model::{Entry, flags};
use crate::platform;

/// Walks `root` as location number `part`, sending each folder's contents to `feed` as soon
/// as it has been read.
pub fn walk(root: &Path, part: usize, progress: &Progress, feed: &Feed) -> Result<(), Cancelled> {
    let key = feed.root(part, root);
    walk_dir(root, key, &platform::mount_points(), progress, feed);
    if progress.is_cancelled() { Err(Cancelled) } else { Ok(()) }
}

fn walk_dir(path: &Path, key: u32, mounts: &HashSet<PathBuf>, progress: &Progress, feed: &Feed) {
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
                let Ok(entry) = entry else { continue };
                let Ok(file_type) = entry.file_type() else { continue };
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
                    let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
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
    subdirs.into_par_iter().for_each(|(p, key)| walk_dir(&p, key, mounts, progress, feed));
}

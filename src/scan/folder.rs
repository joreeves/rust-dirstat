//! What is in one folder, as the system lists it.

use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use crate::model::Sizes;
use crate::platform;

/// Something in a folder.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub name: OsString,
    pub kind: Kind,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    File(Sizes),
    Folder,
    /// On Windows every name-surrogate reparse point: symlinks, junctions and mount points.
    Link,
}

/// Calls `each` with everything in the folder at `path`, which is `on_network` or not. Returns
/// whether that is all there is: false if the folder, or something in it, couldn't be read.
pub fn read(path: &Path, on_network: bool, mut each: impl FnMut(Item)) -> bool {
    platform::read_folder(path, on_network, &mut each).unwrap_or_else(|| read_portable(path, each))
}

/// The same with only the standard library. On Windows, that doesn't say how much of the disk a
/// file takes up, so there every file counts with its size.
fn read_portable(path: &Path, mut each: impl FnMut(Item)) -> bool {
    let Ok(folder) = fs::read_dir(path) else { return false };
    let mut all = true;
    for entry in folder {
        let Ok(entry) = entry else {
            all = false;
            continue;
        };
        let kind = entry.file_type().and_then(|file_type| {
            Ok(if file_type.is_symlink() {
                Kind::Link
            } else if file_type.is_dir() {
                Kind::Folder
            } else {
                Kind::File(sizes_of(&entry.metadata()?))
            })
        });
        let kind = match kind {
            Ok(kind) => kind,
            // The file was deleted after the folder was listed, so nothing is missing.
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(_) => {
                all = false;
                Kind::File(Sizes::default())
            }
        };
        each(Item { name: entry.file_name(), kind });
    }
    all
}

#[cfg(unix)]
fn sizes_of(file: &fs::Metadata) -> Sizes {
    use std::os::unix::fs::MetadataExt;
    // (These blocks are 512 bytes, whatever the file system uses itself.)
    Sizes { size: file.len(), on_disk: file.blocks() * 512 }
}

#[cfg(not(unix))]
fn sizes_of(file: &fs::Metadata) -> Sizes {
    file.len().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(read: impl FnOnce(&mut dyn FnMut(Item)) -> bool) -> (bool, Vec<Item>) {
        let mut items = Vec::new();
        let all = read(&mut |item| items.push(item));
        items.sort_by(|a, b| a.name.cmp(&b.name));
        (all, items)
    }

    /// How much of the disk the file `name` takes up.
    fn on_disk(items: &[Item], name: &str) -> u64 {
        match items.iter().find(|item| item.name == name).map(|item| item.kind) {
            Some(Kind::File(sizes)) => sizes.on_disk,
            other => panic!("{name}: {other:?}"),
        }
    }

    #[test]
    fn a_folder_is_listed_with_everything_in_it() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("empty"), "").unwrap();
        fs::write(dir.path().join("ünï 文件.txt"), "abc").unwrap();
        fs::write(dir.path().join("big.bin"), vec![1; 100_001]).unwrap();
        // More than fits in one answer of the system.
        for i in 0..2000 {
            fs::write(dir.path().join(format!("{i:04} {}", "long name ".repeat(12))), [1; 5]).unwrap();
        }
        let (all, items) = sorted(|each| read(dir.path(), false, each));
        assert!(all);
        assert_eq!(items.len(), 2004);
        let find = |name: &str| items.iter().find(|item| item.name == name).unwrap().kind;
        assert_eq!((find("sub"), find("empty")), (Kind::Folder, Kind::File(Sizes::default())));
        assert!(matches!(find("ünï 文件.txt"), Kind::File(Sizes { size: 3, .. })));
        assert!(matches!(find("big.bin"), Kind::File(Sizes { size: 100_001, .. })));
        assert!((100_001..200_000).contains(&on_disk(&items, "big.bin")));

        // The standard library finds the same.
        let without_disk = |items: Vec<Item>| -> Vec<Item> {
            let kind = |kind| if let Kind::File(sizes) = kind { Kind::File(sizes.size.into()) } else { kind };
            items.into_iter().map(|item| Item { kind: kind(item.kind), ..item }).collect()
        };
        let (all, portable) = sorted(|each| read_portable(dir.path(), each));
        assert!(all);
        assert_eq!(without_disk(portable), without_disk(items));
    }

    #[test]
    fn a_folder_that_is_not_there_or_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(sorted(|each| read(dir.path(), false, each)), (true, vec![]));
        assert_eq!(sorted(|each| read(&dir.path().join("missing"), false, each)), (false, vec![]));
    }

    #[test]
    fn a_folder_with_a_very_long_path_can_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let deep = (0..12).fold(fs::canonicalize(dir.path()).unwrap(), |path, _| path.join("a name of thirty characters.."));
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("file"), "abc").unwrap();
        let plain = crate::scan::display_path(&deep);
        assert!(plain.as_os_str().len() > 300);
        assert_eq!(sorted(|each| read(&plain, false, each)).1.len(), 1);
    }

    /// A file that is mostly holes takes up less than its size, whichever way it was made.
    #[cfg(unix)]
    #[test]
    fn a_sparse_file_takes_up_only_what_was_written() {
        let dir = tempfile::tempdir().unwrap();
        fs::File::create(dir.path().join("sparse")).unwrap().set_len(50_000_000).unwrap();
        let (_, items) = sorted(|each| read(dir.path(), false, each));
        assert!(on_disk(&items, "sparse") < 1_000_000);
    }

    /// Compressed and sparse files, which are the ones that take up less than their size.
    #[cfg(windows)]
    #[test]
    fn files_that_take_up_less_than_their_size() {
        use std::process::Command;
        let dir = tempfile::tempdir().unwrap();
        let text = "the same few words over and over. ".repeat(30_000);
        for name in ["plain", "ntfs", "exe", "tiny"] {
            fs::write(dir.path().join(name), if name == "tiny" { "0123456789" } else { &text }).unwrap();
        }
        fs::File::create(dir.path().join("sparse")).unwrap();
        let run = |program: &str, args: &[&str]| {
            let done = Command::new(program).args(args).current_dir(dir.path()).output().unwrap();
            assert!(done.status.success(), "{program} {args:?}: {}", String::from_utf8_lossy(&done.stdout));
        };
        run("compact", &["/c", "ntfs"]);
        run("compact", &["/c", "/exe:lzx", "exe"]);
        run("fsutil", &["sparse", "setflag", "sparse"]);
        fs::OpenOptions::new().write(true).open(dir.path().join("sparse")).unwrap().set_len(50_000_000).unwrap();

        let (all, items) = sorted(|each| read(dir.path(), false, each));
        assert!(all);
        let size = text.len() as u64;
        assert!((size..size + 70_000).contains(&on_disk(&items, "plain")));
        for name in ["ntfs", "exe"] {
            let on_disk = on_disk(&items, name);
            assert!(on_disk > 0 && on_disk < size / 2, "{name} takes up {on_disk} of {size}");
        }
        assert!(on_disk(&items, "sparse") < 1_000_000);
        assert!((10..=4096).contains(&on_disk(&items, "tiny")));
        assert!(items.iter().all(|item| match item.kind {
            Kind::File(sizes) => [size, 10, 50_000_000].contains(&sizes.size),
            _ => false,
        }));

        // On a server there is no asking each file, so what the listing doesn't know is taken to
        // take up its size.
        let (_, items) = sorted(|each| read(dir.path(), true, each));
        assert_eq!(on_disk(&items, "exe"), size);
        assert!(on_disk(&items, "ntfs") < size / 2 && on_disk(&items, "sparse") < 1_000_000);
    }
}

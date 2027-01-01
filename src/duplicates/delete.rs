//! Moving the ticked files to the trash.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use super::{Progress, Stage};
use crate::model::NodeId;
use crate::platform::{self, FileFacts};

/// The files of one group that are to go, and those that stay.
#[derive(Clone, Debug)]
pub struct Doomed {
    pub files: Vec<(NodeId, PathBuf, FileFacts)>,
    pub stay: Vec<(PathBuf, FileFacts)>,
}

/// What [`delete`] has done.
#[derive(Clone, Debug, Default)]
pub struct Deleted {
    /// The files that are gone.
    pub gone: Vec<NodeId>,
    /// The files that were to go and are still there, and why.
    pub left: Vec<(PathBuf, String)>,
    /// It was cancelled before it got to all of them.
    pub cancelled: bool,
}

/// How many files go to the trash in one go. It is much faster than one by one, but between two goes it
/// can be cancelled.
const AT_A_TIME: usize = 50;

/// Moves files to the trash with `trash`, which returns what went wrong if anything did.
///
/// A file only goes if it is still as it was when it was read, and so is one of those that stay. That
/// one is held on to meanwhile: on Windows, nothing can delete it then. Not even this, if it turns out
/// to be the same file by another path.
pub fn delete(groups: Vec<Doomed>, progress: &Progress, trash: impl Fn(&[PathBuf]) -> Result<(), String>) -> Deleted {
    progress.begin(Stage::Deleting, groups.iter().map(|g| g.files.len() as u64).sum());
    let mut deleted = Deleted::default();
    let (mut ready, mut held) = (Vec::new(), Vec::new());
    'groups: for Doomed { files, stay } in groups {
        if ready.len() >= AT_A_TIME {
            throw_away(&mut ready, &mut deleted, progress, &trash);
            held.clear();
        }
        let Some(stays) = stay.iter().find_map(|(path, facts)| hold(path, facts)) else {
            progress.advance(files.len() as u64);
            let why = "the copy that was to stay has changed, or is gone";
            deleted.left.extend(files.into_iter().map(|(_, path, _)| (path, why.to_owned())));
            continue;
        };
        held.push(stays);
        for (node, path, facts) in files {
            if ready.len() >= AT_A_TIME {
                throw_away(&mut ready, &mut deleted, progress, &trash);
            }
            if progress.is_cancelled() {
                deleted.cancelled = true;
                break 'groups;
            }
            match platform::file_facts(&path) {
                Ok(now) if now.is_still(&facts) => ready.push((node, path)),
                result => {
                    progress.advance(1);
                    let why = result.map_or_else(|e| e.to_string(), |_| "it has changed since it was read".to_owned());
                    deleted.left.push((path, why));
                }
            }
        }
    }
    if !deleted.cancelled {
        throw_away(&mut ready, &mut deleted, progress, &trash);
    }
    deleted
}

/// Opens the file at `path` so that nothing can delete it, if it is still as `facts` say.
fn hold(path: &Path, facts: &FileFacts) -> Option<fs::File> {
    let file = platform::hold(path).ok()?;
    platform::facts_of(&file).is_ok_and(|now| now.is_still(facts)).then_some(file)
}

/// Moves the `ready` files to the trash, and finds out which of them are really gone.
fn throw_away(
    ready: &mut Vec<(NodeId, PathBuf)>,
    deleted: &mut Deleted,
    progress: &Progress,
    trash: &impl Fn(&[PathBuf]) -> Result<(), String>,
) {
    if ready.is_empty() {
        return;
    }
    let paths: Vec<PathBuf> = ready.iter().map(|(_, path)| path.clone()).collect();
    let all = trash(&paths);
    for (node, path) in ready.drain(..) {
        progress.advance(1);
        if is_gone(&path) {
            deleted.gone.push(node);
            continue;
        }
        // One that can't be deleted keeps the ones after it from being deleted, or the reason is about
        // another one.
        let alone = if paths.len() > 1 { trash(std::slice::from_ref(&path)) } else { all.clone() };
        if is_gone(&path) {
            deleted.gone.push(node);
        } else {
            deleted.left.push((path, alone.err().unwrap_or_else(|| "it is still there".to_owned())));
        }
    }
}

fn is_gone(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|e| e.kind() == ErrorKind::NotFound)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::duplicates::{Found, Keep, candidates, find};
    use crate::model::Tree;
    use crate::scan::{self, Method};

    /// A folder with files that are all the same, and a search of it.
    struct Copies {
        dir: tempfile::TempDir,
        tree: Tree,
        found: Found,
    }

    fn copies(names: &[&str]) -> Copies {
        let dir = tempfile::tempdir().unwrap();
        for name in names {
            fs::write(dir.path().join(name), "the same words").unwrap();
        }
        let tree = scan::scan(dir.path(), Method::Walk, &scan::Progress::new()).unwrap();
        let found = find(candidates(&tree, 0), &Progress::default()).unwrap();
        assert_eq!(found.groups()[0].files().len(), names.len());
        Copies { dir, tree, found }
    }

    impl Copies {
        /// Ticks all but the file called `stays`, and deletes them with `trash`.
        fn delete_all_but(&mut self, stays: &str, trash: impl Fn(&[PathBuf]) -> Result<(), String>) -> Deleted {
            self.found.untick_all();
            let named = |node| self.tree.node(node).name();
            for i in 0..self.found.groups()[0].files().len() {
                let ticked = named(self.found.groups()[0].files()[i].node) != stays;
                self.found.group_mut(0).tick(i, ticked);
            }
            delete(self.found.doomed(&self.tree), &Progress::default(), trash)
        }

        fn is_there(&self, name: &str) -> bool {
            self.dir.path().join(name).exists()
        }

        /// The names of the files that were left, and why.
        fn left(&self, deleted: &Deleted) -> Vec<(String, String)> {
            deleted.left.iter().map(|(path, why)| (path.file_name().unwrap().to_string_lossy().into_owned(), why.clone())).collect()
        }
    }

    /// Stands in for the trash: these tests have no business in the real one.
    fn erase(paths: &[PathBuf]) -> Result<(), String> {
        paths.iter().try_for_each(|path| fs::remove_file(path).map_err(|e| e.to_string()))
    }

    #[test]
    fn the_ticked_files_go_and_the_others_stay() {
        let mut c = copies(&["a", "b", "c"]);
        let deleted = c.delete_all_but("b", erase);
        assert_eq!((deleted.gone.len(), deleted.left.len(), deleted.cancelled), (2, 0, false));
        assert!(!c.is_there("a") && c.is_there("b") && !c.is_there("c"));
        // Nothing is ticked: nothing happens.
        c.found.untick_all();
        assert!(c.found.doomed(&c.tree).is_empty());
    }

    #[test]
    fn a_file_that_has_changed_is_not_deleted() {
        let mut c = copies(&["a", "b", "c"]);
        fs::write(c.dir.path().join("a"), "THE SAME WORDS").unwrap();
        fs::remove_file(c.dir.path().join("c")).unwrap();
        let deleted = c.delete_all_but("b", erase);
        assert!(deleted.gone.is_empty() && c.is_there("a"));
        let left = c.left(&deleted);
        assert_eq!(left[0], ("a".to_owned(), "it has changed since it was read".to_owned()));
        assert_eq!(left[1].0, "c");
    }

    #[test]
    fn nothing_is_deleted_when_the_file_that_was_to_stay_is_not_as_it_was() {
        for gone in [false, true] {
            let mut c = copies(&["a", "b", "c"]);
            let b = c.dir.path().join("b");
            if gone { fs::remove_file(b).unwrap() } else { fs::write(b, "other words").unwrap() }
            let deleted = c.delete_all_but("b", |_| panic!("nothing is to be deleted"));
            assert!(deleted.gone.is_empty() && c.is_there("a") && c.is_there("c"));
            assert!(deleted.left.len() == 2 && deleted.left[0].1.contains("was to stay"), "{deleted:?}");
        }
    }

    #[test]
    fn one_that_cannot_be_deleted_does_not_keep_the_others() {
        let mut c = copies(&["a", "b", "c", "d"]);
        // Like the real one, this stops at the first that fails.
        let trash = |paths: &[PathBuf]| {
            paths.iter().try_for_each(|path| if path.ends_with("a") { Err("it is in use".to_owned()) } else { erase(std::slice::from_ref(path)) })
        };
        let deleted = c.delete_all_but("b", trash);
        assert_eq!(deleted.gone.len(), 2);
        assert_eq!(c.left(&deleted), [("a".to_owned(), "it is in use".to_owned())]);
        assert!(c.is_there("a") && c.is_there("b") && !c.is_there("c") && !c.is_there("d"));
    }

    /// What the trash says doesn't count, only whether the file is still there.
    #[test]
    fn a_file_that_is_still_there_is_not_called_gone() {
        let mut c = copies(&["a", "b"]);
        let deleted = c.delete_all_but("b", |_| Ok(()));
        assert!(deleted.gone.is_empty());
        assert_eq!(c.left(&deleted), [("a".to_owned(), "it is still there".to_owned())]);
    }

    #[test]
    fn many_files_go_in_parts_and_it_can_be_cancelled_in_between() {
        let names: Vec<String> = (0..2 * AT_A_TIME + 11).map(|i| format!("{i:04}")).collect();
        let mut c = copies(&names.iter().map(String::as_str).collect::<Vec<_>>());
        c.found.tick_all_but(Keep::Newest);
        let (progress, parts) = (Progress::default(), RefCell::new(Vec::new()));
        let deleted = delete(c.found.doomed(&c.tree), &progress, |paths| {
            parts.borrow_mut().push(paths.len());
            if parts.borrow().len() == 2 {
                progress.cancel();
            }
            erase(paths)
        });
        assert_eq!(*parts.borrow(), [AT_A_TIME, AT_A_TIME]);
        assert!(deleted.cancelled && deleted.left.is_empty());
        assert_eq!(deleted.gone.len(), 2 * AT_A_TIME);
        assert_eq!(fs::read_dir(c.dir.path()).unwrap().count(), 11);
    }

    /// If the file that stays is really the same one by another path, deleting it must fail.
    #[cfg(windows)]
    #[test]
    fn the_file_that_stays_cannot_be_deleted_meanwhile() {
        let mut c = copies(&["a", "b"]);
        let b = c.dir.path().join("b");
        let deleted = c.delete_all_but("b", |paths| {
            let error = fs::remove_file(&b).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(32), "{error}");
            assert!(fs::rename(&b, b.with_extension("moved")).is_err());
            assert_eq!(fs::read(&b).unwrap(), b"the same words", "but it can be read");
            erase(paths)
        });
        assert_eq!(deleted.gone.len(), 1);
        fs::remove_file(&b).unwrap();
    }

    /// With the real trash, and files of its own that it takes out of there again:
    /// `cargo test --lib the_real_trash -- --ignored --nocapture`.
    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    #[ignore = "uses the real trash"]
    fn the_real_trash_takes_them() {
        let names: Vec<String> = (0..120).map(|i| format!("dirstat test {i:03}.txt")).collect();
        let mut c = copies(&names.iter().map(String::as_str).collect::<Vec<_>>());
        c.found.tick_all_but(Keep::Oldest);
        let start = std::time::Instant::now();
        let deleted = delete(c.found.doomed(&c.tree), &Progress::default(), |paths| trash::delete_all(paths).map_err(|e| e.to_string()));
        println!("{} files in {:.1?}", deleted.gone.len(), start.elapsed());
        let folder = scan::normalize_root(c.dir.path());
        let ours: Vec<_> = trash::os_limited::list()
            .unwrap()
            .into_iter()
            .filter(|item| {
                let same_folder = scan::normalize_root(&item.original_parent) == folder;
                same_folder && item.name.to_string_lossy().starts_with("dirstat test ")
            })
            .collect();
        let in_trash = ours.len();
        trash::os_limited::purge_all(ours).unwrap();
        assert!(deleted.left.is_empty(), "{:?}", deleted.left);
        assert_eq!((deleted.gone.len(), in_trash), (119, 119));
        assert_eq!(fs::read_dir(c.dir.path()).unwrap().count(), 1);
    }
}

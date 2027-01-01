//! Finding files with the same contents, and moving the copies nobody needs to the trash.
//!
//! - [`candidates`] picks the files of a scan that could have a copy: those that are as big as
//!   another one.
//! - [`find`] reads them, and returns the groups of files that are the same.
//! - In each [`Group`], copies can be ticked. One always stays: see [`Group::can_tick`].
//! - [`delete`] moves the ticked ones to the trash, after checking once more that nothing has changed
//!   since they were read.

mod delete;
mod find;

use std::cmp::Reverse;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

pub use self::delete::{Deleted, Doomed, delete};
pub use self::find::{Candidates, candidates, find};
use crate::model::{Measure, NodeId, Sizes, Tree};
use crate::platform::FileFacts;
use crate::util::{format_count, format_size};

/// The size of the smallest files that are looked at, to begin with.
pub const SMALLEST: u64 = 1 << 20;

/// What is going on, for whoever shows it. Also the way to stop it.
#[derive(Debug, Default)]
pub struct Progress {
    /// What is being done, and how much of it there is.
    stage: Mutex<(Stage, u64)>,
    done: AtomicU64,
    cancel: AtomicBool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Stage {
    /// Picking the files that are as big as another one.
    #[default]
    Picking,
    /// Asking the system about those files.
    Asking,
    /// Reading how they begin.
    Beginnings,
    /// Reading the rest of those that begin the same. (Counted in bytes, the others in files.)
    Contents,
    /// Moving copies to the trash.
    Deleting,
}

impl Progress {
    fn begin(&self, stage: Stage, total: u64) {
        let mut now = self.stage.lock().unwrap_or_else(|e| e.into_inner());
        self.done.store(0, Ordering::Relaxed);
        *now = (stage, total);
    }

    fn advance(&self, by: u64) {
        self.done.fetch_add(by, Ordering::Relaxed);
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// What is being done in words, and how far it is from 0 to 1.
    pub fn describe(&self) -> (String, f32) {
        let now = self.stage.lock().unwrap_or_else(|e| e.into_inner());
        let ((stage, total), done) = (*now, self.done.load(Ordering::Relaxed));
        let done = done.min(total);
        let (files, of) = (format_count(done), format_count(total));
        let text = match stage {
            Stage::Picking => "Looking for files of the same size".to_owned(),
            Stage::Asking => format!("Files of the same size: {files} of {of}"),
            Stage::Beginnings => format!("Comparing how files begin: {files} of {of}"),
            Stage::Contents => format!("Comparing the rest: {} of {}", format_size(done), format_size(total)),
            Stage::Deleting => format!("Files moved: {files} of {of}"),
        };
        (text, if total == 0 { 0.0 } else { done as f32 / total as f32 })
    }
}

/// One of several files with the same contents.
#[derive(Clone, Debug)]
pub struct Duplicate {
    pub node: NodeId,
    pub sizes: Sizes,
    /// The file as it was when it was read.
    pub facts: FileFacts,
    /// To be deleted.
    ticked: bool,
}

impl Duplicate {
    pub fn is_ticked(&self) -> bool {
        self.ticked
    }

    /// Whether the file has other names (hard links). Then deleting this one frees nothing.
    pub fn is_linked(&self) -> bool {
        self.facts.links > 1
    }
}

/// Files with the same contents: at least two, in the order of their paths. Different names of one
/// file (hard links) are in here as one.
#[derive(Clone, Debug)]
pub struct Group {
    files: Vec<Duplicate>,
}

/// Which file of every group stays when all the others are ticked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    Oldest,
    Newest,
}

impl Group {
    pub fn files(&self) -> &[Duplicate] {
        &self.files
    }

    /// How much more these files take up than one of them would.
    pub fn wasted(&self, measure: Measure) -> u64 {
        let weights = || self.files.iter().filter(|f| !f.is_linked()).map(|f| f.sizes.by(measure));
        // One that has other names stays anyway. Otherwise it may be the biggest one.
        let stays = if self.files.iter().any(Duplicate::is_linked) { 0 } else { weights().max().unwrap_or(0) };
        weights().sum::<u64>() - stays
    }

    /// Whether file number `i` can be ticked, or its tick taken away. The last one of a group can't be
    /// ticked, nor one whose deletion would free nothing.
    pub fn can_tick(&self, i: usize) -> bool {
        let file = &self.files[i];
        !file.is_linked() && (file.ticked || self.files.iter().filter(|f| !f.ticked).count() > 1)
    }

    /// Ticks file number `i`, if that can be, or takes its tick away.
    pub fn tick(&mut self, i: usize, ticked: bool) {
        if !ticked || self.can_tick(i) {
            self.files[i].ticked = ticked;
        }
    }

    /// Ticks every file but one.
    fn tick_all_but(&mut self, keep: Keep) {
        let files = self.files.iter().enumerate();
        // Of several that are equally old, the first one.
        let stays = match keep {
            Keep::Oldest => files.min_by_key(|(_, f)| f.facts.modified),
            Keep::Newest => files.min_by_key(|(_, f)| Reverse(f.facts.modified)),
        };
        let stays = stays.map(|(i, _)| i);
        for (i, file) in self.files.iter_mut().enumerate() {
            file.ticked = Some(i) != stays && !file.is_linked();
        }
    }

    /// Whether there is still something here to choose from.
    fn is_worth_showing(&self) -> bool {
        self.files.len() > 1 && self.files.iter().any(|f| !f.is_linked())
    }
}

/// What a search has found.
#[derive(Clone, Debug, Default)]
pub struct Found {
    /// The group that wastes the most space comes first.
    groups: Vec<Group>,
    /// Files that couldn't be read.
    pub unreadable: u64,
    /// Files that are kept online, which were left alone: reading them would have downloaded them.
    pub online: u64,
    /// Files that are not as they were when they were scanned, or that changed while they were read.
    pub changed: u64,
    /// Locations that were left out, because a program provides their files. It may have to download
    /// them first.
    pub left_out: Vec<PathBuf>,
    pub elapsed: Duration,
}

/// How many files something is about, and how much they take up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Total {
    pub files: u64,
    pub sizes: Sizes,
}

impl Found {
    pub fn groups(&self) -> &[Group] {
        &self.groups
    }

    pub fn group_mut(&mut self, i: usize) -> &mut Group {
        &mut self.groups[i]
    }

    /// Puts the groups in order of how much space they waste.
    pub fn sort(&mut self, measure: Measure) {
        self.groups.sort_by_cached_key(|g| (Reverse(g.wasted(measure)), g.files[0].node));
    }

    /// How much could be freed in all.
    pub fn wasted(&self, measure: Measure) -> u64 {
        self.groups.iter().map(|g| g.wasted(measure)).sum()
    }

    pub fn tick_all_but(&mut self, keep: Keep) {
        self.groups.iter_mut().for_each(|g| g.tick_all_but(keep));
    }

    pub fn untick_all(&mut self) {
        self.groups.iter_mut().flat_map(|g| &mut g.files).for_each(|f| f.ticked = false);
    }

    /// The files that are ticked.
    pub fn ticked(&self) -> Total {
        let mut total = Total::default();
        for file in self.groups.iter().flat_map(|g| &g.files).filter(|f| f.ticked) {
            total.files += 1;
            total.sizes += file.sizes;
        }
        total
    }

    /// Forgets the files that `is_gone` says are no longer in the tree.
    pub fn forget(&mut self, is_gone: impl Fn(NodeId) -> bool) {
        for group in &mut self.groups {
            let before = group.files.len();
            group.files.retain(|f| !is_gone(f.node));
            // The one that was to stay may be what has gone.
            if group.files.len() < before && group.files.iter().all(|f| f.ticked) {
                group.files.iter_mut().for_each(|f| f.ticked = false);
            }
        }
        self.groups.retain(Group::is_worth_showing);
    }

    /// The ticked files of `tree`, for [`delete`].
    pub fn doomed(&self, tree: &Tree) -> Vec<Doomed> {
        let with_path = |f: &Duplicate| Some((f.node, tree.path_of(f.node)?, f.facts));
        let some_ticked = self.groups.iter().filter(|g| g.files.iter().any(|f| f.ticked));
        some_ticked
            .map(|g| {
                let (doomed, stay): (Vec<_>, Vec<_>) = g.files.iter().partition(|f| f.ticked);
                Doomed {
                    files: doomed.into_iter().filter_map(with_path).collect(),
                    stay: stay.into_iter().filter_map(with_path).map(|(_, path, facts)| (path, facts)).collect(),
                }
            })
            .collect()
    }

    /// What was left out and why, if anything was.
    pub fn notes(&self) -> Vec<String> {
        let count = |n: u64, one: &str, many: &str| match n {
            0 => None,
            1 => Some(format!("1 file {one}")),
            n => Some(format!("{} files {many}", format_count(n))),
        };
        let left_out = self.left_out.iter().map(|path| {
            format!("{} was left out: a program provides its files, and may have to download them first", path.display())
        });
        let counts = [
            count(self.unreadable, "couldn't be read", "couldn't be read"),
            count(self.changed, "has changed since the scan", "have changed since the scan"),
            count(self.online, "is kept online and was not downloaded", "are kept online and were not downloaded"),
        ];
        left_out.chain(counts.into_iter().flatten()).collect()
    }
}

#[cfg(test)]
impl Found {
    /// What a search would have found if these files of `tree` were the same, each changed at that time.
    pub(crate) fn made_up(tree: &Tree, groups: &[Vec<(NodeId, std::time::SystemTime)>]) -> Self {
        let file = |&(node, modified): &(NodeId, std::time::SystemTime)| {
            let sizes = tree.node(node).sizes();
            let facts = FileFacts { id: (1, node.0.into()), links: 1, size: sizes.size, modified, online: false };
            Duplicate { node, sizes, facts, ticked: false }
        };
        Self { groups: groups.iter().map(|files| Group { files: files.iter().map(file).collect() }).collect(), ..Default::default() }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::*;

    /// A file that was changed on day `day` and has `links` names.
    fn file(node: u32, size: u64, day: u64, links: u64) -> Duplicate {
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(day * 86_400);
        let facts = FileFacts { id: (1, node.into()), links, size, modified, online: false };
        Duplicate { node: NodeId(node), sizes: Sizes { size, on_disk: size + 10 * u64::from(node) }, facts, ticked: false }
    }

    fn ticks(group: &Group) -> Vec<bool> {
        group.files.iter().map(Duplicate::is_ticked).collect()
    }

    #[test]
    fn one_file_of_a_group_always_stays() {
        let mut g = Group { files: vec![file(1, 100, 5, 1), file(2, 100, 5, 1), file(3, 100, 5, 1)] };
        g.tick(0, true);
        g.tick(2, true);
        assert!(!g.can_tick(1) && g.can_tick(0) && g.can_tick(2));
        g.tick(1, true);
        assert_eq!(ticks(&g), [true, false, true]);
        g.tick(0, false);
        g.tick(1, true);
        assert_eq!(ticks(&g), [false, true, true]);
    }

    #[test]
    fn a_file_with_other_names_stays_too() {
        let mut g = Group { files: vec![file(1, 100, 5, 2), file(2, 100, 1, 1), file(3, 100, 9, 1)] };
        assert!(!g.can_tick(0));
        // Deleting both of the others frees all they take up.
        assert_eq!((g.wasted(Measure::Size), g.wasted(Measure::Disk)), (200, 120 + 130));
        g.tick(1, true);
        g.tick(2, true);
        assert_eq!(ticks(&g), [false, true, true]);
        g.tick_all_but(Keep::Oldest);
        assert_eq!(ticks(&g), [false, false, true]);
        // Nothing can be freed when all of them have.
        assert!(!Group { files: vec![file(1, 100, 5, 2), file(2, 100, 5, 3)] }.is_worth_showing());
    }

    #[test]
    fn all_but_the_oldest_or_the_newest() {
        let mut g = Group { files: vec![file(1, 1, 5, 1), file(2, 1, 3, 1), file(3, 1, 3, 1), file(4, 1, 5, 1)] };
        g.tick_all_but(Keep::Oldest);
        assert_eq!(ticks(&g), [true, false, true, true]);
        g.tick_all_but(Keep::Newest);
        assert_eq!(ticks(&g), [false, true, true, true]);
    }

    #[test]
    fn the_most_wasteful_group_comes_first() {
        let pair = |a: u32, size| Group { files: vec![file(a, size, 1, 1), file(a + 1, size, 1, 1)] };
        let three = Group { files: vec![file(5, 60, 1, 1), file(6, 60, 1, 1), file(7, 60, 1, 1)] };
        let mut found = Found { groups: vec![pair(1, 10), pair(3, 100), three], ..Default::default() };
        let order = |found: &Found| found.groups.iter().map(|g| g.files[0].node.0).collect::<Vec<_>>();
        found.sort(Measure::Size);
        assert_eq!((order(&found), found.wasted(Measure::Size)), (vec![5, 3, 1], 120 + 100 + 10));
        // 60 + 50 and 60 + 60, without the biggest at 60 + 70; 100 + 30; 10 + 10.
        found.sort(Measure::Disk);
        assert_eq!((order(&found), found.wasted(Measure::Disk)), (vec![5, 3, 1], 230 + 130 + 20));
    }

    #[test]
    fn what_is_gone_is_forgotten() {
        let three = Group { files: vec![file(1, 1, 1, 1), file(2, 1, 1, 1), file(3, 1, 1, 1)] };
        let pair = Group { files: vec![file(4, 1, 1, 1), file(5, 1, 1, 1)] };
        let mut found = Found { groups: vec![three, pair], ..Default::default() };
        found.tick_all_but(Keep::Oldest);
        assert_eq!(found.ticked(), Total { files: 3, sizes: Sizes { size: 3, on_disk: 3 + 20 + 30 + 50 } });
        // The one that was to stay has gone: then neither of the others is to go without being asked.
        found.forget(|node| [1, 4].contains(&node.0));
        assert_eq!(found.groups.len(), 1, "one file alone is no duplicate");
        assert_eq!(ticks(&found.groups[0]), [false, false]);
        // But with that one still there, the ticks stay.
        found.groups[0].tick(1, true);
        found.forget(|node| node.0 == 9);
        assert_eq!(ticks(&found.groups[0]), [false, true]);
    }

    #[test]
    fn notes_say_what_was_left_out() {
        assert!(Found::default().notes().is_empty());
        let found = Found { unreadable: 1, online: 1200, left_out: vec!["G:\\".into()], ..Default::default() };
        let notes = found.notes();
        assert!(notes[0].starts_with("G:\\ was left out"), "{notes:?}");
        assert_eq!(notes[1..], ["1 file couldn't be read", "1,200 files are kept online and were not downloaded"]);
    }
}

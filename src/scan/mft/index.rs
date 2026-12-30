//! Joins the records of the MFT into folders, while the MFT is still being read.
//!
//! The MFT lists files in no particular order, and each only says which record its folder is.
//! An [`MftIndex`] is given the chunks of the MFT in whatever order they are read. It reports
//! each item as soon as it knows the way there from the top folder, and keeps it until then.

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use super::MftError;
use super::chunk::{BaseRec, ChunkOut, ExtPatch, RawLink};
use super::record::{FileRef, ROOT_RECORD};
use crate::model::{Entry, Sizes, flags};
use crate::scan::{Event, Feed, LISTING_CHUNK, Listing, Progress};

const F_IN_USE: u8 = 1;
const F_DIR: u8 = 2;
const F_SURROGATE: u8 = 4;
/// The folder has been reported, or is about to be. (A second link to it is left out.)
const F_FOUND: u8 = 8;
/// The folder has a key, so what is in it can be reported.
const F_PLACED: u8 = 16;
/// Something in the folder has been reported.
const F_LISTED: u8 = 32;

/// Records below this number are NTFS metafiles ($MFT, $LogFile, $Bitmap, $Extend, ...).
const FIRST_USER_RECORD: u32 = 16;
/// `$BadClus`: its `$Bad` stream is sparse with a real size equal to the volume size.
const BADCLUS_RECORD: u32 = 8;

/// What is known about a record. There can be millions, so this is kept small.
#[derive(Clone, Copy, Default)]
struct Record {
    sizes: Sizes,
    /// With [`F_PLACED`], the folder's key. Without it, the first of the links that wait for
    /// this folder to be placed: its number in [`MftIndex::waiting`] plus 1, or 0 for none.
    key_or_waiting: u32,
    seq: u16,
    flags: u8,
    /// What is still to come from extension records (see [`BaseRec::missing`]).
    missing: u8,
}

const _: () = assert!(size_of::<Record>() == 24);

impl Record {
    fn is(&self, flags: u8) -> bool {
        self.flags & flags == flags
    }
}

/// A link that waits for its folder to be placed. Its name is in [`MftIndex::names`].
#[derive(Clone, Copy)]
struct Waiting {
    link: RawLink,
    /// The next link that waits for the same folder, numbered like [`Record::key_or_waiting`].
    next: u32,
}

/// What can be done with a link.
enum Place {
    /// It belongs in the folder with this key.
    Folder(u32),
    /// Its folder hasn't been placed yet.
    WaitForFolder,
    /// Not everything that has to be known about the file or folder itself is there yet.
    WaitForChild,
    /// It is one of the NTFS metafiles, which get a group of their own at the end.
    Metadata,
    /// Its folder is stale or isn't a folder.
    Orphan,
    /// It is stale itself, or outside the folder that is scanned.
    Nowhere,
}

/// An item to report in the folder with key `folder`.
struct Found {
    folder: u32,
    record: u32,
    entry: Entry,
}

pub struct MftIndex<'a> {
    progress: &'a Progress,
    feed: &'a Feed<'a>,
    /// The folder to scan, and its key. (Sequence number 0 stands for any.)
    target: FileRef,
    target_key: u32,
    whole_volume: bool,
    records: Vec<Record>,
    /// On-disk size of named streams, by record. It only counts for metafiles.
    stream_alloc: HashMap<u32, u64>,
    /// The names of all links that had to be kept.
    names: Vec<u16>,
    waiting: Vec<Waiting>,
    /// Links to records that haven't been read, or not completely.
    waiting_for_child: HashMap<u32, Vec<RawLink>>,
    /// Extension records that were read before their base record.
    early: HashMap<u32, Vec<ExtPatch>>,
    metadata: Vec<RawLink>,
    orphans: Vec<RawLink>,
    in_metadata: bool,
    /// What to report next.
    found: Vec<Found>,
    bad_records: u64,
}

impl<'a> MftIndex<'a> {
    /// For a volume with `record_count` records. `target` is the folder to scan, which has been
    /// announced to `feed` with key `target_key`, or `None` for all of the volume.
    pub fn new(record_count: u64, target: Option<FileRef>, target_key: u32, progress: &'a Progress, feed: &'a Feed<'a>) -> Self {
        Self {
            progress,
            feed,
            target: target.unwrap_or(FileRef::new(ROOT_RECORD, 0)),
            target_key,
            whole_volume: target.is_none(),
            records: vec![Record::default(); record_count as usize],
            stream_alloc: HashMap::new(),
            names: Vec::new(),
            waiting: Vec::new(),
            waiting_for_child: HashMap::new(),
            early: HashMap::new(),
            metadata: Vec::new(),
            orphans: Vec::new(),
            in_metadata: false,
            found: Vec::new(),
            bad_records: 0,
        }
    }

    /// Takes in the next chunk and reports everything that can be placed now.
    pub fn add(&mut self, chunk: &ChunkOut) {
        self.bad_records += chunk.bad;
        // The records come first, because most links are to and from records of the same chunk.
        for base in &chunk.bases {
            self.add_base(base);
        }
        for patch in &chunk.patches {
            self.add_patch(patch);
        }
        for link in &chunk.links {
            let name = chunk.name(link);
            match self.place_of(link) {
                Place::Nowhere => {}
                Place::Folder(folder) => self.find(folder, link, decode(name)),
                later => {
                    let name_start = u32::try_from(self.names.len()).expect("more than 8 GB of names");
                    self.names.extend_from_slice(name);
                    self.keep(RawLink { name_start, ..*link }, later);
                }
            }
        }
        self.report();
    }

    fn add_base(&mut self, base: &BaseRec) {
        let Some(record) = self.records.get_mut(base.record as usize) else { return };
        record.seq = base.seq;
        record.flags = F_IN_USE | if base.is_dir { F_DIR } else { 0 } | if base.surrogate { F_SURROGATE } else { 0 };
        record.sizes = base.data.unwrap_or_default();
        record.sizes.on_disk += base.compressed.unwrap_or(0);
        record.missing = base.missing;
        if base.stream_alloc > 0 {
            *self.stream_alloc.entry(base.record).or_default() += base.stream_alloc;
        }
        if u64::from(base.record) == self.target.record() && self.is_folder(self.target) {
            self.open(base.record, self.target_key);
        }
        if !self.early.is_empty() {
            for patch in self.early.remove(&base.record).unwrap_or_default() {
                self.add_patch(&patch);
            }
        }
        self.try_links_to(base.record);
    }

    fn add_patch(&mut self, patch: &ExtPatch) {
        let Ok(number) = u32::try_from(patch.base.record()) else { return };
        let Some(record) = self.records.get_mut(number as usize) else { return };
        if !record.is(F_IN_USE) {
            self.early.entry(number).or_default().push(*patch);
            return;
        }
        if record.seq != patch.base.seq() {
            return;
        }
        if let Some(data) = patch.data {
            // (What the compressed contents take up may be known already.)
            record.sizes = Sizes { size: data.size, on_disk: record.sizes.on_disk + data.on_disk };
        }
        record.sizes.on_disk += patch.compressed.unwrap_or(0);
        if patch.surrogate {
            record.flags |= F_SURROGATE;
        }
        record.missing &= !patch.brings;
        if patch.stream_alloc > 0 {
            *self.stream_alloc.entry(number).or_default() += patch.stream_alloc;
        }
        self.try_links_to(number);
    }

    /// Whether `folder` is an existing folder (or a link to one) and not a stale reference.
    fn is_folder(&self, folder: FileRef) -> bool {
        let record = usize::try_from(folder.record()).ok().and_then(|n| self.records.get(n));
        record.is_some_and(|r| r.is(F_IN_USE | F_DIR) && (folder.seq() == 0 || folder.seq() == r.seq))
    }

    fn place_of(&self, link: &RawLink) -> Place {
        let Some(child) = self.records.get(link.child as usize) else { return Place::Nowhere };
        if !child.is(F_IN_USE) {
            return Place::WaitForChild;
        }
        if link.child_seq.is_some_and(|seq| seq != child.seq) {
            return Place::Nowhere;
        }
        if child.missing != 0 {
            return Place::WaitForChild;
        }
        let in_root = link.parent.record() == ROOT_RECORD;
        if in_root && u64::from(link.child) == ROOT_RECORD {
            return Place::Nowhere; // the root directory names itself "." in itself
        }
        if in_root && link.child < FIRST_USER_RECORD && self.whole_volume {
            return Place::Metadata;
        }
        match usize::try_from(link.parent.record()).ok().and_then(|n| self.records.get(n)) {
            Some(folder) if !folder.is(F_PLACED) => Place::WaitForFolder,
            Some(folder) if self.is_folder(link.parent) => Place::Folder(folder.key_or_waiting),
            _ => Place::Orphan,
        }
    }

    /// Keeps a link, whose name is in [`Self::names`], until it can be placed.
    fn keep(&mut self, link: RawLink, until: Place) {
        match until {
            Place::WaitForFolder => {
                let first = &mut self.records[link.parent.record() as usize].key_or_waiting;
                self.waiting.push(Waiting { link, next: *first });
                *first = u32::try_from(self.waiting.len()).expect("more than 4 billion links");
            }
            Place::WaitForChild => self.waiting_for_child.entry(link.child).or_default().push(link),
            Place::Metadata => self.metadata.push(link),
            Place::Orphan if self.whole_volume => self.orphans.push(link),
            Place::Orphan | Place::Nowhere | Place::Folder(_) => {}
        }
    }

    /// Places a link that was kept, or keeps it for longer.
    fn retry(&mut self, link: RawLink) {
        match self.place_of(&link) {
            Place::Folder(folder) => self.find(folder, &link, self.kept_name(&link)),
            later => self.keep(link, later),
        }
    }

    fn kept_name(&self, link: &RawLink) -> (String, u8) {
        let start = link.name_start as usize;
        decode(&self.names[start..start + link.name_len as usize])
    }

    /// Places the links to `record` that waited for it, if everything about it is known now.
    fn try_links_to(&mut self, record: u32) {
        if self.records[record as usize].missing == 0 && !self.waiting_for_child.is_empty() {
            for link in self.waiting_for_child.remove(&record).unwrap_or_default() {
                self.retry(link);
            }
        }
    }

    /// Notes that folder `record` has `key`, and places everything that waited for that.
    fn open(&mut self, record: u32, key: u32) {
        let folder = &mut self.records[record as usize];
        let mut next = std::mem::replace(&mut folder.key_or_waiting, key);
        folder.flags |= F_FOUND | F_PLACED;
        while let Some(at) = next.checked_sub(1) {
            let Waiting { link, next: following } = self.waiting[at as usize];
            self.retry(link);
            next = following;
        }
    }

    /// Adds what `link` leads to, called `name`, to what is reported next.
    fn find(&mut self, folder: u32, link: &RawLink, (name, name_flags): (String, u8)) {
        let child = &mut self.records[link.child as usize];
        let (sizes, kind) = if child.is(F_SURROGATE) {
            (Sizes::default(), flags::LINK)
        } else if child.is(F_DIR) {
            if child.is(F_FOUND) {
                return;
            }
            child.flags |= F_FOUND;
            (Sizes::default(), flags::DIR)
        } else if self.in_metadata && link.child != BADCLUS_RECORD {
            (child.sizes + self.stream_alloc.get(&link.child).copied().unwrap_or(0).into(), 0)
        } else {
            (child.sizes, 0)
        };
        if let Some(parent) = self.records.get_mut(link.parent.record() as usize)
            && parent.is(F_PLACED)
            && parent.key_or_waiting == folder
        {
            parent.flags |= F_LISTED;
        }
        self.found.push(Found { folder, record: link.child, entry: Entry { name, sizes, flags: kind | name_flags } });
    }

    /// Reports everything that has been found, a folder at a time. That gives the folders among
    /// it their keys, so what waited for them follows.
    fn report(&mut self) {
        let (mut files, mut dirs, mut bytes) = (0, 0, 0);
        while !self.found.is_empty() {
            let mut found = std::mem::take(&mut self.found);
            found.sort_unstable_by_key(|f| (f.folder, f.record));
            let mut found = found.into_iter().peekable();
            while let Some(folder) = found.peek().map(|f| f.folder) {
                let (mut entries, mut subdirs) = (Vec::new(), Vec::new());
                while entries.len() < LISTING_CHUNK
                    && let Some(Found { record, entry, .. }) = found.next_if(|f| f.folder == folder)
                {
                    match entry.flags & (flags::DIR | flags::LINK) {
                        0 => files += 1,
                        flags::DIR => subdirs.push(record),
                        _ => {}
                    }
                    bytes += entry.sizes.size;
                    entries.push(entry);
                }
                dirs += subdirs.len() as u64;
                self.list(folder, entries, &subdirs);
            }
        }
        self.progress.files.fetch_add(files, Ordering::Relaxed);
        self.progress.dirs.fetch_add(dirs, Ordering::Relaxed);
        self.progress.bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Reports `entries` in the folder with key `folder`. `subdirs` are the records of the
    /// folders among them.
    fn list(&mut self, folder: u32, entries: Vec<Entry>, subdirs: &[u32]) {
        let first_subdir = self.feed.reserve_keys(subdirs.len());
        self.feed.send(Event::Listing(Listing { dir: folder, first_subdir, unreadable: false, entries }));
        for (&record, key) in subdirs.iter().zip(first_subdir..) {
            self.open(record, key);
        }
    }

    /// Reports a group in the top folder that holds what `links` lead to.
    fn list_group(&mut self, name: &str, group_flags: u8, links: Vec<RawLink>) {
        let key = self.feed.reserve_keys(1);
        let entry = Entry { name: name.into(), sizes: Sizes::default(), flags: flags::DIR | group_flags };
        self.feed.send(Event::Listing(Listing { dir: self.target_key, first_subdir: key, unreadable: false, entries: vec![entry] }));
        for link in links {
            self.find(key, &link, self.kept_name(&link));
        }
        if self.found.is_empty() {
            self.list(key, Vec::new(), &[]);
        }
        self.report();
    }

    /// Reports what is left, once every chunk has been added. For a whole volume, metafiles are
    /// grouped under `<NTFS metadata>` and items with a broken parent link under `<Orphaned>`.
    /// Returns how many records were malformed.
    pub fn finish(mut self) -> Result<u64, MftError> {
        // Whatever is still missing is not going to come.
        for (child, links) in std::mem::take(&mut self.waiting_for_child) {
            self.records[child as usize].missing = 0;
            links.into_iter().for_each(|link| self.retry(link));
        }
        self.report();
        if self.whole_volume {
            let (metadata, broken) = std::mem::take(&mut self.metadata).into_iter().partition(|link| self.is_folder(link.parent));
            self.orphans.extend::<Vec<RawLink>>(broken);
            self.in_metadata = true;
            self.list_group("<NTFS metadata>", flags::GROUP, metadata);
            self.in_metadata = false;

            let mut orphans = std::mem::take(&mut self.orphans);
            for record in self.records.iter().filter(|r| !r.is(F_PLACED)) {
                let mut next = record.key_or_waiting;
                while let Some(at) = next.checked_sub(1) {
                    let Waiting { link, next: following } = self.waiting[at as usize];
                    // (What waits for a real folder is out of reach: the folder is inside itself.)
                    if !self.is_folder(link.parent) {
                        orphans.push(link);
                    }
                    next = following;
                }
            }
            if !orphans.is_empty() {
                self.list_group("<Orphaned>", flags::NO_PATH, orphans);
            }
        } else if !self.records.get(self.target.record() as usize).is_some_and(|r| r.is(F_PLACED)) {
            return Err(MftError::NotFound("folder not found in the MFT (it may be newer than the last flush)".into()));
        }
        // An empty folder is reported too: that says it has been read.
        for at in 0..self.records.len() {
            let record = self.records[at];
            if record.is(F_PLACED) && !record.is(F_LISTED) {
                self.list(record.key_or_waiting, Vec::new(), &[]);
            }
        }
        if self.progress.is_cancelled() { Err(MftError::Cancelled) } else { Ok(self.bad_records) }
    }
}

/// A name as it is shown, and the flags that go with it. A name that isn't valid Unicode is
/// shown with the bad parts replaced, which doesn't lead back to the file.
fn decode(name: &[u16]) -> (String, u8) {
    match String::from_utf16(name) {
        Ok(name) => (name, 0),
        Err(_) => (String::from_utf16_lossy(name), flags::NO_PATH),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::super::chunk::parse_chunk;
    use super::super::record::{ATTR_DATA, ATTR_FILE_NAME, ATTR_REPARSE_POINT, RECORD_IN_USE, RECORD_IS_DIRECTORY};
    use super::super::testutil::RecordBuilder;
    use super::*;
    use crate::model::Tree;
    use crate::scan::collect;

    const RS: usize = 1024;

    /// The records of an MFT, cut into chunks of `per_chunk` records.
    fn chunks(count: u64, per_chunk: u64, records: &[RecordBuilder]) -> Vec<ChunkOut> {
        let mut buf = vec![0u8; count as usize * RS];
        for rb in records {
            let n = rb.record_number() as usize;
            buf[n * RS..(n + 1) * RS].copy_from_slice(&rb.build());
        }
        let parts = buf.chunks_mut(per_chunk as usize * RS).zip((0..).step_by(per_chunk as usize));
        parts.map(|(part, first)| parse_chunk(part, first, RS)).collect()
    }

    /// What a scan of `target` makes of an MFT with `count` records, read as `chunks`.
    fn tree_of(count: u64, chunks: &[ChunkOut], target: Option<FileRef>) -> Result<Tree, MftError> {
        let progress = Progress::new();
        let paths = [PathBuf::from("X:\\")];
        let tree = collect(&paths, |feed| {
            let mut index = MftIndex::new(count, target, feed.root(0, &paths[0]), &progress, feed);
            chunks.iter().for_each(|chunk| index.add(chunk));
            index.finish().map(|bad| assert_eq!(bad, 0))
        })?;
        let root = tree.node(tree.root());
        assert_eq!(progress.counters(), [root.files, root.dirs - groups(&tree), root.size]);
        assert!(!tree.preorder(tree.root(), None).any(|(id, _)| tree.node(id).is_pending()), "a folder was never reported");
        Ok(tree)
    }

    /// How many of the folders aren't on the disk.
    fn groups(tree: &Tree) -> u64 {
        tree.node(tree.root()).children.iter().filter(|&&c| tree.node(c).name().starts_with('<')).count() as u64
    }

    fn dir(n: u32, seq: u16, parent: u64, pseq: u16, name: &str) -> RecordBuilder {
        let mut rb = RecordBuilder::new(RS, n, seq);
        rb.flags(RECORD_IN_USE | RECORD_IS_DIRECTORY).file_name(parent, pseq, 1, name, 0x10, 0);
        rb
    }

    fn file(n: u32, seq: u16, parent: u64, pseq: u16, name: &str, size: usize) -> RecordBuilder {
        let mut rb = RecordBuilder::new(RS, n, seq);
        rb.flags(RECORD_IN_USE).file_name(parent, pseq, 1, name, 0, 0).resident_data("", &vec![0; size]);
        rb
    }

    fn sample() -> Vec<RecordBuilder> {
        let root = {
            let mut rb = dir(5, 5, 5, 5, ".");
            rb.flags(RECORD_IN_USE | RECORD_IS_DIRECTORY);
            rb
        };
        let mft = {
            let mut rb = RecordBuilder::new(RS, 0, 1);
            rb.flags(RECORD_IN_USE).file_name(5, 5, 3, "$MFT", 0, 0).non_resident_data("", 0, 9, 40960, 40960, 40960, None, &[0x11, 10, 0x10, 0]);
            rb
        };
        let secure = {
            let mut rb = RecordBuilder::new(RS, 9, 9);
            rb.flags(RECORD_IN_USE).file_name(5, 5, 3, "$Secure", 0, 0).non_resident_data("$SDS", 0, 0, 4096, 300, 300, None, &[0x11, 1, 0x40, 0]);
            rb
        };
        let hardlinked = {
            let mut rb = file(22, 1, 20, 1, "a.txt", 10);
            rb.file_name(21, 1, 1, "a-link.txt", 0, 0);
            rb
        };
        let ext = {
            // Extension record of 23 holding a second hard link and the $DATA size.
            let mut rb = RecordBuilder::new(RS, 24, 1);
            rb.flags(RECORD_IN_USE).base(FileRef::new(23, 2)).file_name(5, 5, 1, "big.bin", 0, 0).non_resident_data(
                "",
                0,
                24,
                102400,
                100000,
                100000,
                None,
                &[0x11, 25, 0x50, 0],
            );
            rb
        };
        let base23 = {
            let mut rb = RecordBuilder::new(RS, 23, 2);
            let ext = FileRef::new(24, 1);
            rb.flags(RECORD_IN_USE)
                .attribute_list(&[(ATTR_FILE_NAME, 0, FileRef::new(23, 2)), (ATTR_FILE_NAME, 0, ext), (ATTR_DATA, 0, ext)])
                .file_name(20, 1, 1, "big.bin", 0, 0);
            rb
        };
        let stale_ext = {
            let mut rb = RecordBuilder::new(RS, 25, 1);
            rb.flags(RECORD_IN_USE).base(FileRef::new(23, 1)).resident_data("", &[0; 7]);
            rb
        };
        let orphan = file(26, 1, 27, 1, "lost.txt", 3); // parent 27 is a file
        let parent_is_file = file(27, 1, 5, 5, "plain", 1);
        let stale_parent = file(28, 1, 20, 7, "stale.txt", 4); // 20 has seq 1
        let cycle_a = dir(29, 1, 30, 1, "cycA");
        let cycle_b = dir(30, 1, 29, 1, "cycB");
        let junction = {
            let mut rb = RecordBuilder::new(RS, 31, 1);
            rb.flags(RECORD_IN_USE | RECORD_IS_DIRECTORY).file_name(20, 1, 1, "junction", 0x410, 0xA000_0003);
            rb
        };
        vec![
            root,
            mft,
            secure,
            dir(20, 1, 5, 5, "Users"),
            dir(21, 1, 20, 1, "Other"),
            hardlinked,
            base23,
            ext,
            stale_ext,
            orphan,
            parent_is_file,
            stale_parent,
            cycle_a,
            cycle_b,
            junction,
        ]
    }

    fn paths(tree: &Tree) -> Vec<(String, u64)> {
        let mut v: Vec<_> = tree
            .preorder(tree.root(), None)
            .skip(1)
            .map(|(id, _)| {
                let names: Vec<_> = tree.ancestry(id).iter().skip(1).map(|&a| tree.node(a).name().to_string()).collect();
                (names.join("/"), tree.node(id).size)
            })
            .collect();
        v.sort();
        v
    }

    #[test]
    fn whole_volume_tree() {
        let t = tree_of(40, &chunks(40, 40, &sample()), None).unwrap();
        let p = paths(&t);
        let expect = |path: &str, size: u64| {
            assert!(p.contains(&(path.to_string(), size)), "missing {path} ({size}) in {p:#?}");
        };
        expect("<NTFS metadata>/$MFT", 40960);
        expect("<NTFS metadata>/$Secure", 4096); // named $SDS stream counted on disk for metafiles
        let on_disk = |name: &str| t.preorder(t.root(), None).map(|(id, _)| t.node(id)).find(|n| n.name() == name).unwrap().on_disk;
        // What is in the record itself takes up a multiple of 8 bytes.
        assert_eq!((on_disk("$MFT"), on_disk("$Secure"), on_disk("a.txt")), (40960, 4096, 16));
        expect("Users/a.txt", 10);
        expect("Users/Other/a-link.txt", 10); // hard links count once per link
        expect("Users/big.bin", 100000); // size from extension record, stale extension ignored
        expect("big.bin", 100000); // second link stored in the extension record
        expect("plain", 1);
        expect("Users/junction", 0);
        expect("<Orphaned>/lost.txt", 3);
        expect("<Orphaned>/stale.txt", 4);
        assert!(t.preorder(t.root(), None).any(|(id, _)| t.node(id).is_link()));
        // The cycle is unreachable from the root and has no orphan link, so it is skipped.
        assert!(!p.iter().any(|(path, _)| path.contains("cyc")));
        // "." self link of the root is dropped.
        assert!(!p.iter().any(|(path, _)| path == "."));
    }

    #[test]
    fn subdirectory_tree() {
        let mft = chunks(40, 40, &sample());
        let t = tree_of(40, &mft, Some(FileRef::new(20, 1))).unwrap();
        assert_eq!(t.node(t.root()).size, 10 + 10 + 100000);
        assert_eq!(groups(&t), 0);
        // An earlier folder with the same number, a file, and a number past the end.
        for (record, seq) in [(20, 9), (27, 1), (4000, 1)] {
            let gone = tree_of(40, &mft, Some(FileRef::new(record, seq)));
            assert!(matches!(gone, Err(MftError::NotFound(_))), "{record}");
        }
    }

    #[test]
    fn items_are_reported_as_soon_as_their_folder_is_known() {
        // Reports what comes out of an index after each of these records.
        let steps = [
            file(10, 1, 20, 1, "early.txt", 7), // before its folder
            dir(5, 5, 5, 5, "."),
            dir(21, 1, 20, 1, "Sub"), // the same
            file(16, 1, 5, 5, "top.txt", 1),
            dir(20, 1, 5, 5, "Docs"),
            file(22, 1, 21, 1, "deep.txt", 3),
        ];
        let expected: [&[&[&str]]; 6] = [&[], &[], &[], &[&["top.txt"]], &[&["Docs"], &["early.txt", "Sub"]], &[&["deep.txt"]]];
        let (progress, reported) = (Progress::new(), std::sync::Mutex::new(Vec::new()));
        let sink = |event| {
            if let Event::Listing(listing) = event {
                reported.lock().unwrap().push(listing.entries.into_iter().map(|e| e.name).collect::<Vec<_>>());
            }
        };
        let feed = Feed::new(&sink);
        let mut index = MftIndex::new(40, None, feed.root(0, "X:\\".as_ref()), &progress, &feed);
        for (record, expected) in steps.iter().zip(expected) {
            index.add(&parse_chunk(&mut record.build(), record.record_number().into(), RS));
            assert_eq!(std::mem::take(&mut *reported.lock().unwrap()), expected, "after record {}", record.record_number());
        }
        assert_eq!(progress.counters(), [3, 2, 11]);
        index.finish().unwrap();
        assert_eq!(*reported.lock().unwrap(), [vec!["<NTFS metadata>".to_string()], vec![]]);
    }

    /// Makes up an MFT with everything in it that can be out of the ordinary.
    fn random_mft(count: u32, rnd: &mut impl FnMut(u32) -> u32) -> Vec<RecordBuilder> {
        // Folders are the records that can be divided by 4, extension records come after each
        // file that needs one. About one record in ten is not in use.
        let is_dir = |n: u32| n.is_multiple_of(4);
        let mut records = vec![dir(5, 5, 5, 5, "."), file(0, 1, 5, 5, "$MFT", 9), dir(11, 1, 5, 5, "$Extend")];
        let mut n = 16;
        while n < count - 1 {
            let mut parent = || match rnd(20) {
                0..4 => (5, 5),
                4 => (11, 1),                              // a metafile further down
                5 => (rnd(count + 20).into(), 1),          // perhaps a file, unused or past the end
                6 => ((rnd(count / 4) * 4).into(), 2),     // stale
                _ => ((rnd(count / 4 - 4) * 4 + 16).into(), 1), // anywhere, so also in a circle
            };
            let ((parent, parent_seq), (parent2, parent2_seq)) = (parent(), parent());
            let (name, name2) = (format!("{n}.{}", rnd(5)), format!("{n} again"));
            let here = FileRef::new(n.into(), 1);
            let mut rb = RecordBuilder::new(RS, n, 1);
            rb.flags(if is_dir(n) { RECORD_IN_USE | RECORD_IS_DIRECTORY } else { RECORD_IN_USE });
            match rnd(10) {
                0 => {} // not in use
                1 if !is_dir(n) && !is_dir(n + 1) => {
                    // The size, and a second name, are in the next record. And there's an older
                    // record that still says it belongs to this one.
                    let elsewhere = FileRef::new(u64::from(n) + 1, 1);
                    rb.attribute_list(&[(ATTR_FILE_NAME, 0, here), (ATTR_FILE_NAME, 0, elsewhere), (ATTR_DATA, 0, elsewhere)]);
                    rb.file_name(parent, parent_seq, 1, &name, 0, 0);
                    let mut ext = RecordBuilder::new(RS, n + 1, 1);
                    ext.base(here).file_name(parent2, parent2_seq, 1, &name2, 0, 0).resident_data("", &vec![0; rnd(300) as usize]);
                    records.extend([rb, ext]);
                    n += 1;
                }
                2 if !is_dir(n + 1) => {
                    // Whether this is a link is in the next record.
                    let elsewhere = FileRef::new(u64::from(n) + 1, 1);
                    rb.attribute_list(&[(ATTR_FILE_NAME, 0, here), (ATTR_REPARSE_POINT, 0, elsewhere)]);
                    rb.file_name(parent, parent_seq, 1, &name, 0, 0);
                    let tag = [0xA000_0003u32, 0x8000_0017][rnd(2) as usize];
                    let mut ext = RecordBuilder::new(RS, n + 1, 1);
                    ext.base(here).resident(ATTR_REPARSE_POINT, "", &tag.to_le_bytes());
                    records.extend([rb, ext]);
                    n += 1;
                }
                3 if !is_dir(n) => {
                    let mut stale = RecordBuilder::new(RS, n, 1);
                    stale.base(FileRef::new(rnd(count).into(), 7)).file_name(5, 5, 1, "stale", 0, 0).resident_data("", &[0; 5]);
                    records.push(stale);
                }
                4 if !is_dir(n) => {
                    let mut hard_link = file(n, 1, parent, parent_seq, &name, rnd(300) as usize);
                    hard_link.file_name(parent2, parent2_seq, 1, &name2, 0, 0);
                    records.push(hard_link);
                }
                5 => {
                    rb.file_name(parent, parent_seq, 1, &name, 0x400, 0xA000_000C);
                    records.push(rb);
                }
                6 if !is_dir(n) && !is_dir(n + 1) => {
                    // Compressed as a program is, with its contents in the next record. What is
                    // left of its own stream can be there too.
                    const STREAM: &str = "WofCompressedData";
                    let elsewhere = FileRef::new(u64::from(n) + 1, 1);
                    let mut ext = RecordBuilder::new(RS, n + 1, 1);
                    ext.base(here).non_resident_data(STREAM, 0, 9, 40960, 40000, 40000, None, &[0x11, 10, 0x10, 0]);
                    let data_at = if rnd(2) == 0 { here } else { elsewhere };
                    rb.attribute_list_with_names(&[(ATTR_DATA, "", 0, data_at), (ATTR_DATA, STREAM, 0, elsewhere)]);
                    rb.file_name(parent, parent_seq, 1, &name, 0, 0);
                    let with_data = if data_at == here { &mut rb } else { &mut ext };
                    with_data.non_resident_data("", 0, 24, 102_400, 100_000, 100_000, Some(0), &[0x01, 25, 0]);
                    records.extend([rb, ext]);
                    n += 1;
                }
                _ if is_dir(n) => records.push(dir(n, 1, parent, parent_seq, &name)),
                _ => records.push(file(n, 1, parent, parent_seq, &name, rnd(300) as usize)),
            }
            n += 1;
        }
        records
    }

    #[test]
    fn the_order_of_the_chunks_makes_no_difference() {
        let mut seed = 0x1234_5678_9ABC_DEF0u64;
        let mut rnd = move |below: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 16) as u32 % below
        };
        let everything = |t: &Tree| -> Vec<String> {
            let nodes = t.preorder(t.root(), None).map(|(id, depth)| (depth, t.node(id)));
            nodes.map(|(depth, n)| format!("{depth} {} {:?} {} {} {:#x}", n.name(), n.sizes(), n.files, n.dirs, n.flags)).collect()
        };
        let (mut items, mut compressed) = (0, 0);
        for round in 0..200 {
            let count = 40 + rnd(400);
            let records = random_mft(count, &mut rnd);
            let whole = chunks(count.into(), count.into(), &records);
            let some_dir = records.iter().map(|r| r.record_number()).filter(|n| n.is_multiple_of(4)).nth(5).unwrap_or(16);
            for target in [None, Some(FileRef::new(some_dir.into(), 1))] {
                let in_order = tree_of(count.into(), &whole, target);
                let expected = in_order.as_ref().map(everything).map_err(|e| e.to_string());
                items += expected.as_ref().map_or(0, Vec::len);
                if let Ok(tree) = &in_order {
                    let nodes = tree.preorder(tree.root(), None).map(|(id, _)| tree.node(id));
                    for file in nodes.filter(|n| n.is_file() && n.size == 100_000) {
                        assert_eq!(file.on_disk, 40960, "round {round}: {}", file.name());
                        compressed += 1;
                    }
                }
                for _ in 0..3 {
                    let mut pieces = chunks(count.into(), (1 + rnd(30)).into(), &records);
                    for i in (1..pieces.len()).rev() {
                        pieces.swap(i, rnd(i as u32 + 1) as usize);
                    }
                    let shuffled = tree_of(count.into(), &pieces, target);
                    assert_eq!(shuffled.as_ref().map(everything).map_err(|e| e.to_string()), expected, "round {round}, {target:?}");
                }
            }
        }
        assert!(items > 10_000 && compressed > 100, "only {items} items were compared, {compressed} of them compressed");
    }

    #[test]
    fn a_name_that_is_not_unicode_has_no_path() {
        assert_eq!(decode(&"Straße".encode_utf16().collect::<Vec<_>>()), ("Straße".to_string(), 0));
        assert_eq!(decode(&[0x61, 0xD800]), ("a\u{FFFD}".to_string(), flags::NO_PATH));
    }
}

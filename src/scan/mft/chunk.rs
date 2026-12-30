//! Parses a contiguous run of MFT records (one read chunk) into compact per-record facts.
//! Pure and allocation-light: no per-record heap allocations, names go into one buffer.

use super::error::ParseError;
use super::fixup::apply_fixups;
use super::le::u32_at;
use super::record::{
    ATTR_ATTRIBUTE_LIST, ATTR_DATA, ATTR_FILE_NAME, ATTR_REPARSE_POINT, AttrBody, AttrIter, FileRef,
    NAMESPACE_DOS, NonResident, REPARSE_TAG_NAME_SURROGATE, RecordHeader, parse_attribute_list, parse_file_name,
    parse_header,
};
use crate::model::Sizes;

/// The stream that has the contents of a file compressed with `compact /exe`, as UTF-16LE. Its
/// unnamed stream then takes up nothing.
const COMPRESSED_STREAM: &[u8] = b"W\0o\0f\0C\0o\0m\0p\0r\0e\0s\0s\0e\0d\0D\0a\0t\0a\0";

/// [`BaseRec::missing`]: the size of the file.
pub const SIZE: u8 = 1;
/// [`BaseRec::missing`]: the reparse point, so whether this is a link.
pub const REPARSE_POINT: u8 = 2;
/// [`BaseRec::missing`]: what the file takes up while it is compressed with `compact /exe`.
pub const COMPRESSED: u8 = 4;
/// All of these.
const ANYTHING: u8 = SIZE | REPARSE_POINT | COMPRESSED;

/// Facts about an in-use base record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BaseRec {
    pub record: u32,
    pub seq: u16,
    pub is_dir: bool,
    /// Symlink / junction / mount point.
    pub surrogate: bool,
    /// The sizes of the unnamed `$DATA` stream, if its first piece lives in this record.
    pub data: Option<Sizes>,
    /// On-disk bytes of the stream with the compressed contents, if the file has one here.
    pub compressed: Option<u64>,
    /// On-disk bytes of named `$DATA` streams found in this record (used for NTFS metafiles).
    pub stream_alloc: u64,
    /// What is in an extension record instead, going by the `$ATTRIBUTE_LIST`: a combination of
    /// [`SIZE`], [`REPARSE_POINT`] and [`COMPRESSED`].
    pub missing: u8,
}

/// Facts from an extension record, to be merged into its base record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtPatch {
    pub base: FileRef,
    pub data: Option<Sizes>,
    pub compressed: Option<u64>,
    pub stream_alloc: u64,
    pub surrogate: bool,
    /// What of [`BaseRec::missing`] is in this record.
    pub brings: u8,
}

/// One hard link (`$FILE_NAME` that is not a DOS 8.3 alias): `child` is named `name` in `parent`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawLink {
    pub child: u32,
    /// For links found in extension records: the base record's expected sequence number.
    pub child_seq: Option<u16>,
    pub parent: FileRef,
    pub name_start: u32,
    pub name_len: u32,
}

#[derive(Debug, Default)]
pub struct ChunkOut {
    pub bases: Vec<BaseRec>,
    pub patches: Vec<ExtPatch>,
    pub links: Vec<RawLink>,
    /// UTF-16 code units of all link names in this chunk.
    pub names: Vec<u16>,
    /// Records that were skipped as malformed or torn.
    pub bad: u64,
}

impl ChunkOut {
    pub fn name(&self, link: &RawLink) -> &[u16] {
        let start = link.name_start as usize;
        self.names.get(start..start + link.name_len as usize).unwrap_or(&[])
    }
}

/// Parses `buf`, which holds consecutive records starting at `first_record`. Fixups are applied
/// in place. A trailing partial record is ignored.
pub fn parse_chunk(buf: &mut [u8], first_record: u64, record_size: usize) -> ChunkOut {
    let mut out = ChunkOut::default();
    for (i, rec) in buf.chunks_exact_mut(record_size).enumerate() {
        let recno = first_record + i as u64;
        let (links_mark, names_mark) = (out.links.len(), out.names.len());
        if parse_record(rec, recno, &mut out).is_err() {
            out.links.truncate(links_mark);
            out.names.truncate(names_mark);
            out.bad += 1;
        }
    }
    out
}

#[derive(Default)]
struct Summary {
    data: Option<Sizes>,
    compressed: Option<u64>,
    stream_alloc: u64,
    /// This is a link, going by its name.
    named_surrogate: bool,
    /// The same going by its reparse point, if that is in this record.
    reparse_surrogate: Option<bool>,
    /// What the `$ATTRIBUTE_LIST` says is in another record.
    missing: u8,
}

fn parse_record(rec: &mut [u8], recno: u64, out: &mut ChunkOut) -> Result<(), ParseError> {
    match rec.get(0..4) {
        Some(b"FILE") => {}
        Some(b"BAAD") => return Err(ParseError("record marked BAAD")),
        // Never-used slots are zero-filled or hold stale garbage; they are not errors.
        _ => return Ok(()),
    }
    apply_fixups(rec)?;
    let rec: &[u8] = rec;
    let header = parse_header(rec)?;
    if !header.in_use() {
        return Ok(());
    }
    if header.record_number.is_some_and(|n| u64::from(n) != recno & 0xFFFF_FFFF) {
        return Err(ParseError("record number mismatch"));
    }
    let record = u32::try_from(recno).map_err(|_| ParseError("record number too large"))?;
    let (child, child_seq) = if header.is_base() {
        (record, None)
    } else {
        let base = u32::try_from(header.base.record()).map_err(|_| ParseError("base record too large"))?;
        (base, Some(header.base.seq()))
    };
    let s = scan_attributes(rec, &header, recno, child, child_seq, out)?;
    if header.is_base() {
        out.bases.push(BaseRec {
            record,
            seq: header.seq,
            is_dir: header.is_dir(),
            surrogate: s.named_surrogate || s.reparse_surrogate == Some(true),
            data: s.data,
            compressed: s.compressed,
            stream_alloc: s.stream_alloc,
            missing: s.missing,
        });
    } else {
        out.patches.push(ExtPatch {
            base: header.base,
            data: s.data,
            compressed: s.compressed,
            stream_alloc: s.stream_alloc,
            surrogate: s.reparse_surrogate == Some(true),
            brings: if s.data.is_some() { SIZE } else { 0 }
                | if s.reparse_surrogate.is_some() { REPARSE_POINT } else { 0 }
                | if s.compressed.is_some() { COMPRESSED } else { 0 },
        });
    }
    Ok(())
}

fn scan_attributes(
    rec: &[u8],
    header: &RecordHeader,
    recno: u64,
    child: u32,
    child_seq: Option<u16>,
    out: &mut ChunkOut,
) -> Result<Summary, ParseError> {
    let mut s = Summary::default();
    let links_mark = out.links.len();
    for attr in AttrIter::new(rec, header) {
        let attr = attr?;
        match (attr.type_code, attr.body) {
            (ATTR_FILE_NAME, AttrBody::Resident { value }) => {
                let fname = parse_file_name(value)?;
                s.named_surrogate |= fname.is_name_surrogate();
                if fname.namespace == NAMESPACE_DOS {
                    continue;
                }
                let units = fname.name.as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c));
                let duplicate = out.links[links_mark..].iter().any(|l| {
                    l.parent == fname.parent
                        && l.name_len as usize == fname.name.len() / 2
                        && out.name(l).iter().copied().eq(units.clone())
                });
                if duplicate {
                    continue;
                }
                let start = out.names.len();
                out.names.extend(units);
                out.links.push(RawLink {
                    child,
                    child_seq,
                    parent: fname.parent,
                    name_start: u32::try_from(start).map_err(|_| ParseError("name buffer overflow"))?,
                    name_len: (out.names.len() - start) as u32,
                });
            }
            (ATTR_DATA, AttrBody::Resident { value }) => {
                // It is in the record itself, so it doesn't take up any room besides. What Windows says
                // it takes up is the next multiple of 8 bytes, or of 4 KB if it is compressed.
                let rounded = |to: usize| value.len().next_multiple_of(to) as u64;
                match attr.name {
                    [] => s.data = Some(Sizes { size: value.len() as u64, on_disk: rounded(8) }),
                    COMPRESSED_STREAM => s.compressed = Some(rounded(4096)),
                    _ => {}
                }
            }
            (ATTR_DATA, AttrBody::NonResident(nr @ NonResident { lowest_vcn: 0, .. })) => match attr.name {
                [] => s.data = Some(Sizes { size: nr.size, on_disk: nr.on_disk() }),
                name => {
                    s.stream_alloc += nr.on_disk();
                    if name == COMPRESSED_STREAM {
                        s.compressed = Some(nr.on_disk());
                    }
                }
            },
            (ATTR_REPARSE_POINT, body) => {
                let surrogate = match body {
                    AttrBody::Resident { value } => u32_at(value, 0).is_some_and(|tag| tag & REPARSE_TAG_NAME_SURROGATE != 0),
                    AttrBody::NonResident(_) => false,
                };
                s.reparse_surrogate = Some(surrogate);
            }
            (ATTR_ATTRIBUTE_LIST, body) => {
                s.missing = match body {
                    AttrBody::Resident { value } => in_other_records(value, recno),
                    // The list itself is somewhere else on the disk, so it could be anything.
                    AttrBody::NonResident(_) => ANYTHING,
                };
            }
            _ => {}
        }
    }
    Ok(s)
}

/// Which of the facts in [`BaseRec::missing`] record `recno` doesn't hold itself, according to
/// its `$ATTRIBUTE_LIST`.
fn in_other_records(list: &[u8], recno: u64) -> u8 {
    let Ok(entries) = parse_attribute_list(list) else { return ANYTHING };
    let elsewhere = entries.iter().filter(|e| e.frn.record() != recno);
    elsewhere.fold(0, |missing, e| {
        missing
            | match e.type_code {
                ATTR_DATA if e.name.is_empty() && e.lowest_vcn == 0 => SIZE,
                ATTR_DATA if e.name == COMPRESSED_STREAM && e.lowest_vcn == 0 => COMPRESSED,
                ATTR_REPARSE_POINT => REPARSE_POINT,
                _ => 0,
            }
    })
}

#[cfg(test)]
mod tests {
    use super::super::record::{RECORD_IN_USE, RECORD_IS_DIRECTORY};
    use super::super::testutil::RecordBuilder;
    use super::*;

    fn names(out: &ChunkOut) -> Vec<String> {
        out.links.iter().map(|l| String::from_utf16_lossy(out.name(l))).collect()
    }

    #[test]
    fn base_record_with_win32_and_dos_names() {
        let mut rb = RecordBuilder::new(1024, 30, 4);
        rb.flags(RECORD_IN_USE)
            .file_name(5, 5, 1, "Long File Name.txt", 0, 0)
            .file_name(5, 5, 2, "LONGFI~1.TXT", 0, 0)
            .resident_data("", &[1; 300]);
        let mut buf = rb.build();
        let out = parse_chunk(&mut buf, 30, 1024);
        assert_eq!(out.bad, 0);
        assert_eq!(out.bases, vec![BaseRec { record: 30, seq: 4, is_dir: false, surrogate: false, data: Some(Sizes { size: 300, on_disk: 304 }), compressed: None, stream_alloc: 0, missing: 0 }]);
        assert_eq!(names(&out), ["Long File Name.txt"]);
        assert_eq!(out.links[0].parent, FileRef::new(5, 5));
    }

    #[test]
    fn posix_only_and_win32_dos_combined() {
        let mut rb = RecordBuilder::new(1024, 31, 1);
        rb.flags(RECORD_IN_USE).file_name(5, 5, 0, "posix", 0, 0).file_name(40, 2, 3, "SHORT.TXT", 0, 0);
        let mut buf = rb.build();
        let out = parse_chunk(&mut buf, 31, 1024);
        assert_eq!(names(&out), ["posix", "SHORT.TXT"]);
    }

    #[test]
    fn dos_only_name_is_skipped() {
        let mut rb = RecordBuilder::new(1024, 32, 1);
        rb.flags(RECORD_IN_USE).file_name(5, 5, 2, "A~1", 0, 0);
        let mut buf = rb.build();
        let out = parse_chunk(&mut buf, 32, 1024);
        assert!(out.links.is_empty());
        assert_eq!(out.bases.len(), 1);
    }

    #[test]
    fn data_variants() {
        let runs = [0x11, 4, 0x10, 0];
        let mut rb = RecordBuilder::new(1024, 33, 1);
        rb.flags(RECORD_IN_USE)
            .file_name(5, 5, 1, "big.bin", 0, 0)
            .non_resident_data("", 0, 3, 16384, 15000, 15000, None, &runs)
            .non_resident_data("ads", 0, 3, 16384, 16000, 16000, Some(4096), &runs)
            .non_resident_data("", 4, 7, 0, 0, 0, None, &runs);
        let mut buf = rb.build();
        let out = parse_chunk(&mut buf, 33, 1024);
        assert_eq!(out.bases[0].data, Some(Sizes { size: 15000, on_disk: 16384 }));
        assert_eq!(out.bases[0].stream_alloc, 4096);
    }

    #[test]
    fn extension_record_yields_patch_and_links() {
        let mut rb = RecordBuilder::new(1024, 60, 9);
        rb.flags(RECORD_IN_USE).base(FileRef::new(33, 1)).file_name(70, 3, 1, "second link.bin", 0, 0).non_resident_data(
            "",
            0,
            1,
            8192,
            8000,
            8000,
            None,
            &[0x11, 2, 0x30, 0],
        );
        let mut buf = rb.build();
        let out = parse_chunk(&mut buf, 60, 1024);
        assert!(out.bases.is_empty());
        assert_eq!(out.patches, vec![ExtPatch { base: FileRef::new(33, 1), data: Some(Sizes { size: 8000, on_disk: 8192 }), compressed: None, stream_alloc: 0, surrogate: false, brings: SIZE }]);
        assert_eq!(out.links[0].child, 33);
        assert_eq!(out.links[0].child_seq, Some(1));
    }

    #[test]
    fn what_other_records_hold_is_noted() {
        let (here, there) = (FileRef::new(33, 1), FileRef::new(60, 9));
        let missing = |list: &[(u32, u64, FileRef)]| {
            let mut rb = RecordBuilder::new(1024, 33, 1);
            rb.flags(RECORD_IN_USE).attribute_list(list).file_name(5, 5, 1, "file", 0, 0);
            parse_chunk(&mut rb.build(), 33, 1024).bases[0].missing
        };
        assert_eq!(missing(&[(ATTR_FILE_NAME, 0, here), (ATTR_FILE_NAME, 0, there), (ATTR_DATA, 0, here), (ATTR_DATA, 7, there)]), 0);
        assert_eq!(missing(&[(ATTR_FILE_NAME, 0, here), (ATTR_DATA, 0, there)]), SIZE);
        assert_eq!(missing(&[(ATTR_REPARSE_POINT, 0, there), (ATTR_DATA, 0, there)]), SIZE | REPARSE_POINT);

        // A record that holds a reparse point says so, whether it makes a link or not.
        for (tag, surrogate) in [(0xA000_0003u32, true), (0x8000_0017, false)] {
            let mut rb = RecordBuilder::new(1024, 60, 9);
            rb.flags(RECORD_IN_USE).base(here).resident(ATTR_REPARSE_POINT, "", &tag.to_le_bytes());
            let patch = parse_chunk(&mut rb.build(), 60, 1024).patches[0];
            assert_eq!((patch.brings, patch.surrogate), (REPARSE_POINT, surrogate));
        }
    }

    /// `compact /exe` moves the contents of a file to another stream, compressed. What is left is
    /// a sparse stream that takes up nothing.
    #[test]
    fn a_file_compressed_as_a_program_takes_up_its_other_stream() {
        let (here, there) = (FileRef::new(33, 1), FileRef::new(60, 9));
        let runs = [0x11, 4, 0x10, 0];
        let mut rb = RecordBuilder::new(1024, 33, 1);
        rb.flags(RECORD_IN_USE).file_name(5, 5, 1, "app.exe", 0, 0).non_resident_data("", 0, 15, 65536, 60000, 60000, Some(0), &runs);
        let mut whole = rb.build();
        rb.non_resident_data("WofCompressedData", 0, 3, 16384, 15000, 15000, None, &runs);
        let base = parse_chunk(&mut rb.build(), 33, 1024).bases[0];
        assert_eq!((base.data, base.compressed), (Some(Sizes { size: 60000, on_disk: 0 }), Some(16384)));
        assert_eq!(parse_chunk(&mut whole, 33, 1024).bases[0].compressed, None);

        // A small one is in the record itself.
        let mut rb = RecordBuilder::new(1024, 33, 1);
        rb.flags(RECORD_IN_USE).resident_data("WofCompressedData", &[1; 100]).resident_data("other", &[1; 50]);
        assert_eq!(parse_chunk(&mut rb.build(), 33, 1024).bases[0].compressed, Some(4096));

        // Or it is in another record, which the first one says.
        let mut rb = RecordBuilder::new(1024, 33, 1);
        let name: Vec<u8> = "WofCompressedData".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(name, COMPRESSED_STREAM);
        rb.flags(RECORD_IN_USE).attribute_list_with_names(&[(ATTR_DATA, "WofCompressedData", 0, there), (ATTR_DATA, "x", 0, there), (ATTR_DATA, "", 0, here)]);
        assert_eq!(parse_chunk(&mut rb.build(), 33, 1024).bases[0].missing, COMPRESSED);
        let mut rb = RecordBuilder::new(1024, 60, 9);
        rb.flags(RECORD_IN_USE).base(here).non_resident_data("WofCompressedData", 0, 3, 16384, 15000, 15000, None, &runs);
        let patch = parse_chunk(&mut rb.build(), 60, 1024).patches[0];
        assert_eq!((patch.data, patch.compressed, patch.brings), (None, Some(16384), COMPRESSED));
    }

    #[test]
    fn junction_is_flagged() {
        let mut rb = RecordBuilder::new(1024, 34, 1);
        rb.flags(RECORD_IN_USE | RECORD_IS_DIRECTORY).file_name(5, 5, 1, "junction", 0x400 | 0x10, 0xA000_0003);
        let mut buf = rb.build();
        let out = parse_chunk(&mut buf, 34, 1024);
        assert!(out.bases[0].surrogate && out.bases[0].is_dir);
    }

    #[test]
    fn unused_garbage_and_mismatched_records() {
        let mut buf = vec![0u8; 4096];
        // Record 0: never used (zeros). Record 1: not in use. Record 2: wrong number. Record 3: torn.
        let mut free = RecordBuilder::new(1024, 101, 1);
        free.flags(0).file_name(5, 5, 1, "deleted", 0, 0);
        buf[1024..2048].copy_from_slice(&free.build());
        let mut wrong = RecordBuilder::new(1024, 999, 1);
        wrong.flags(RECORD_IN_USE);
        buf[2048..3072].copy_from_slice(&wrong.build());
        let mut torn = RecordBuilder::new(1024, 103, 1);
        torn.flags(RECORD_IN_USE);
        let mut t = torn.build();
        t[1022] ^= 1;
        buf[3072..].copy_from_slice(&t);
        let out = parse_chunk(&mut buf, 100, 1024);
        assert!(out.bases.is_empty() && out.links.is_empty());
        assert_eq!(out.bad, 2);
    }

    #[test]
    fn fuzz_never_panics() {
        let mut seed = 0x1234_5678_9ABC_DEF0u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut rb = RecordBuilder::new(1024, 10, 1);
        rb.flags(RECORD_IN_USE)
            .file_name(5, 5, 1, "fuzz target.txt", 0, 0)
            .non_resident_data("", 0, 3, 16384, 15000, 15000, Some(8192), &[0x11, 4, 0x10, 0]);
        let valid = rb.build();
        for i in 0..100_000u32 {
            let mut rec = valid.clone();
            if i % 10 == 0 {
                for b in rec.iter_mut().skip(4) {
                    *b = rnd() as u8;
                }
            } else {
                for _ in 0..(rnd() % 4 + 1) {
                    let pos = (rnd() % 1024) as usize;
                    rec[pos] = rnd() as u8;
                }
            }
            let _ = parse_chunk(&mut rec, 10, 1024);
        }
    }
}

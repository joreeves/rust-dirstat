//! CSV and JSON export of a scanned tree, and CSV export of a comparison and of duplicate files.

use std::io::Write;
use std::path::MAIN_SEPARATOR;

use serde::Serialize;

use crate::diff::{Diff, Side};
use crate::duplicates::Found;
use crate::model::{NodeId, Tree, flags};
use crate::util::format_time;

fn kind(tree: &Tree, id: NodeId) -> &'static str {
    let n = tree.node(id);
    if n.is_link() {
        "link"
    } else if n.is_dir() {
        "dir"
    } else {
        "file"
    }
}

fn extension(tree: &Tree, id: NodeId) -> &str {
    let n = tree.node(id);
    if n.is_file() { tree.ext(n.ext).map_or("", |e| &e.name) } else { "" }
}

fn join(parent: &str, name: &str) -> String {
    if parent.ends_with(['\\', '/']) { format!("{parent}{name}") } else { format!("{parent}{MAIN_SEPARATOR}{name}") }
}

/// Writes one CSV row per node under `from` (pre-order, largest first), down to `max_depth`.
/// Synthetic grouping nodes do not add a path component; `<Orphaned>` does.
pub fn write_csv<W: Write>(tree: &Tree, from: NodeId, max_depth: Option<usize>, out: W) -> anyhow::Result<()> {
    let mut w = csv::Writer::from_writer(out);
    w.write_record(["path", "type", "size_bytes", "files", "folders", "extension", "depth", "on_disk_bytes"])?;
    // A multi-drive tree's virtual root has no path; its children ("C:\", "D:\") are absolute.
    let virtual_root = from == tree.root() && tree.path_of(from).is_none();
    let base = tree.path_or_name(from);
    let mut paths: Vec<String> = Vec::new();
    for (id, depth) in tree.preorder(from, max_depth) {
        let n = tree.node(id);
        paths.truncate(depth);
        let path = match paths.last() {
            None => base.clone(),
            Some(_) if virtual_root && depth == 1 => n.name().to_string(),
            Some(parent) if n.flags & flags::GROUP != 0 => parent.clone(),
            Some(parent) => join(parent, n.name()),
        };
        let (files, folders) = if n.is_dir() { (n.files.to_string(), n.dirs.to_string()) } else { (String::new(), String::new()) };
        w.write_record([
            path.as_str(),
            kind(tree, id),
            &n.size.to_string(),
            &files,
            &folders,
            extension(tree, id),
            &depth.to_string(),
            &n.on_disk.to_string(),
        ])?;
        paths.push(path);
    }
    w.flush()?;
    Ok(())
}

/// Writes one CSV row per item of a comparison that differs, in pre-order with the biggest
/// difference first, after a row for the two roots (path `.`). Paths are relative to the roots;
/// sizes are empty for the side an item is missing from.
pub fn write_diff_csv<W: Write>(diff: &Diff, out: W) -> anyhow::Result<()> {
    let mut w = csv::Writer::from_writer(out);
    w.write_record(["path", "type", "status", "left_bytes", "right_bytes", "difference_bytes", "depth"])?;
    let tree = &diff.tree;
    let mut stack = vec![(tree.root(), 0usize)];
    while let Some((id, depth)) = stack.pop() {
        let e = diff.entry(id);
        let path = if id == tree.root() { ".".to_owned() } else { diff.display_path(id) };
        let size = |side: Side| if e.on(side) { e.size(side).to_string() } else { String::new() };
        let difference = (i128::from(e.right) - i128::from(e.left)).to_string();
        w.write_record([
            path.as_str(),
            kind(tree, id),
            e.status.slug(),
            &size(Side::Left),
            &size(Side::Right),
            &difference,
            &depth.to_string(),
        ])?;
        let children = tree.node(id).children;
        stack.extend(children.iter().rev().filter(|&&c| diff.entry(c).changes > 0).map(|&c| (c, depth + 1)));
    }
    w.flush()?;
    Ok(())
}

/// Writes one CSV row per duplicate file in `tree`. Those with the same contents have the same group
/// number, and come one after the other.
pub fn write_duplicates_csv<W: Write>(tree: &Tree, found: &Found, out: W) -> anyhow::Result<()> {
    let mut w = csv::Writer::from_writer(out);
    w.write_record(["group", "path", "size_bytes", "on_disk_bytes", "modified", "hard_links"])?;
    for (i, group) in found.groups().iter().enumerate() {
        for file in group.files() {
            w.write_record([
                &(i + 1).to_string(),
                &tree.path_or_name(file.node),
                &file.sizes.size.to_string(),
                &file.sizes.on_disk.to_string(),
                &format_time(file.facts.modified),
                &file.facts.links.to_string(),
            ])?;
        }
    }
    w.flush()?;
    Ok(())
}

/// Writes the tree under `from` as nested JSON, down to `max_depth`.
pub fn write_json<W: Write>(tree: &Tree, from: NodeId, max_depth: Option<usize>, mut out: W) -> anyhow::Result<()> {
    let info = &tree.info;
    let root = tree.path_of(from).map(|p| p.display().to_string());
    json_field(&mut out, "{", "root", &root)?;
    json_field(&mut out, ",", "method", info.method)?;
    json_field(&mut out, ",", "note", &info.note)?;
    json_field(&mut out, ",", "elapsed_ms", &(info.elapsed.as_millis() as u64))?;
    out.write_all(b",\"tree\":")?;

    // The lists that are being written, one inside the other, each with what is still to come.
    // (A function that calls itself for every level would run out of stack in a deep tree.)
    let top = [from];
    let mut open = vec![top.iter()];
    let mut first = true;
    while let Some(list) = open.last_mut() {
        let Some(&id) = list.next() else {
            open.pop();
            if !open.is_empty() {
                out.write_all(b"]}")?;
            }
            first = false;
            continue;
        };
        if !first {
            out.write_all(b",")?;
        }
        let n = tree.node(id);
        json_field(&mut out, "{", "name", n.name())?;
        json_field(&mut out, ",", "type", kind(tree, id))?;
        json_field(&mut out, ",", "size", &n.size)?;
        json_field(&mut out, ",", "on_disk", &n.on_disk)?;
        if n.is_dir() {
            json_field(&mut out, ",", "files", &n.files)?;
            json_field(&mut out, ",", "folders", &n.dirs)?;
            if n.is_unreadable() {
                json_field(&mut out, ",", "unreadable", &true)?;
            }
        } else if n.is_file() {
            json_field(&mut out, ",", "extension", extension(tree, id))?;
        }
        let depth = open.len() - 1;
        first = !n.children.is_empty() && max_depth.is_none_or(|max| depth < max);
        if first {
            out.write_all(b",\"children\":[")?;
            open.push(n.children.iter());
        } else {
            out.write_all(b"}")?;
        }
    }
    out.write_all(b"}")?;
    // The end of it can still be in `out`'s buffer, and dropping that would hide an error.
    out.flush()?;
    Ok(())
}

/// Writes `before`, which opens an object or continues it, and then one field.
fn json_field<T: Serialize + ?Sized>(mut out: impl Write, before: &str, name: &str, value: &T) -> anyhow::Result<()> {
    write!(out, "{before}\"{name}\":")?;
    serde_json::to_writer(out, value)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ScanNode;

    fn sample() -> Tree {
        let file = |n: &str, s: u64| ScanNode { name: n.into(), size: s, flags: 0, children: vec![] };
        Tree::from_scan(
            "C:\\data",
            ScanNode {
                name: "data".into(),
                size: 0,
                flags: flags::DIR,
                children: vec![
                    file("b, with comma.TXT", 7),
                    ScanNode { name: "sub".into(), size: 0, flags: flags::DIR, children: vec![file("a.bin", 20)] },
                ],
            },
        )
    }

    #[test]
    fn csv_rows() {
        let t = sample();
        let mut out = Vec::new();
        write_csv(&t, t.root(), None, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        let sep = MAIN_SEPARATOR;
        let expected = format!(
            "path,type,size_bytes,files,folders,extension,depth,on_disk_bytes\n\
             C:\\data,dir,27,2,1,,0,27\n\
             C:\\data{sep}sub,dir,20,1,0,,1,20\n\
             C:\\data{sep}sub{sep}a.bin,file,20,,,bin,2,20\n\
             \"C:\\data{sep}b, with comma.TXT\",file,7,,,txt,1,7\n"
        );
        assert_eq!(text, expected);
        let mut shallow = Vec::new();
        write_csv(&t, t.root(), Some(1), &mut shallow).unwrap();
        assert_eq!(String::from_utf8(shallow).unwrap().lines().count(), 4);
    }

    #[test]
    fn csv_paths_for_multi_drive_tree() {
        use crate::model::{Entry, NodeId};
        let entry = |n: &str, size: u64, flags: u8| Entry { name: n.into(), sizes: size.into(), flags };
        let mut t = Tree::virtual_root("C:\\ + D:\\");
        let c = t.add_listing(t.root(), false, [entry("C:\\", 0, flags::DIR), entry("D:\\", 0, flags::DIR)]);
        t.add_listing(c, false, [entry("a.txt", 5, 0)]);
        t.add_listing(NodeId(c.0 + 1), false, [entry("b.bin", 9, 0)]);
        t.settle();
        let mut out = Vec::new();
        write_csv(&t, t.root(), None, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        let paths: Vec<&str> = text.lines().skip(1).map(|l| l.split(',').next().unwrap()).collect();
        assert_eq!(paths, ["C:\\ + D:\\", "D:\\", "D:\\b.bin", "C:\\", "C:\\a.txt"]);
    }

    #[test]
    fn diff_csv_lists_only_differences() {
        let file = |n: &str, s: u64| ScanNode { name: n.into(), size: s, flags: 0, children: vec![] };
        let dir = |n: &str, children| ScanNode { name: n.into(), size: 0, flags: flags::DIR, children };
        let left = Tree::from_scan("L:\\", dir("L", vec![file("same.txt", 5), dir("sub", vec![file("a.bin", 20)]), file("old.log", 3)]));
        let right = Tree::from_scan("R:\\", dir("R", vec![file("same.txt", 5), dir("sub", vec![file("a.bin", 32)])]));
        let d = Diff::new(&left, &right);
        let mut out = Vec::new();
        write_diff_csv(&d, &mut out).unwrap();
        let sep = MAIN_SEPARATOR;
        let expected = format!(
            "path,type,status,left_bytes,right_bytes,difference_bytes,depth\n\
             .,dir,larger_right,28,37,9,0\n\
             sub,dir,larger_right,20,32,12,1\n\
             sub{sep}a.bin,file,larger_right,20,32,12,2\n\
             old.log,file,only_left,3,,-3,1\n"
        );
        assert_eq!(String::from_utf8(out).unwrap(), expected);
    }

    /// Fails once `room` bytes have been written, as a full disk does.
    struct FullDisk {
        room: usize,
    }

    impl Write for FullDisk {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if buf.len() > self.room {
                return Err(std::io::ErrorKind::StorageFull.into());
            }
            self.room -= buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn an_export_that_does_not_fit_on_the_disk_fails() {
        // Everything fits in the buffer, so the disk only gets to see it at the very end.
        let t = sample();
        let full = || std::io::BufWriter::new(FullDisk { room: 10 });
        assert!(write_csv(&t, t.root(), None, full()).is_err());
        assert!(write_diff_csv(&Diff::new(&t, &t), full()).is_err());
        assert!(write_json(&t, t.root(), None, full()).is_err());
    }

    #[test]
    fn json_is_written_exactly_like_this() {
        let file = |n: &str, s: u64| ScanNode { name: n.into(), size: s, flags: 0, children: vec![] };
        let dir = |n: &str, f: u8, children| ScanNode { name: n.into(), size: 0, flags: flags::DIR | f, children };
        let link = ScanNode { name: "link".into(), size: 0, flags: flags::LINK, children: vec![] };
        let children = vec![dir("a", 0, vec![dir("b", 0, vec![file("\"q\".TXT", 7)]), file("c", 5)]), dir("no", flags::UNREADABLE, vec![]), link];
        let t = Tree::from_scan("/data", dir("data", 0, children));
        let json = |depth| {
            let mut out = Vec::new();
            write_json(&t, t.root(), depth, &mut out).unwrap();
            String::from_utf8(out).unwrap()
        };
        let head = r#"{"root":"/data","method":"","note":null,"elapsed_ms":0,"tree":{"name":"/data","type":"dir","size":12,"on_disk":12,"files":2,"folders":3"#;
        let a = r#"{"name":"a","type":"dir","size":12,"on_disk":12,"files":2,"folders":1"#;
        let b = r#"{"name":"b","type":"dir","size":7,"on_disk":7,"files":1,"folders":0"#;
        let q = r#"{"name":"\"q\".TXT","type":"file","size":7,"on_disk":7,"extension":"txt"}"#;
        let c = r#"{"name":"c","type":"file","size":5,"on_disk":5,"extension":""}"#;
        let rest = r#"{"name":"link","type":"link","size":0,"on_disk":0},{"name":"no","type":"dir","size":0,"on_disk":0,"files":0,"folders":0,"unreadable":true}"#;
        assert_eq!(json(None), format!(r#"{head},"children":[{a},"children":[{b},"children":[{q}]}},{c}]}},{rest}]}}}}"#));
        assert_eq!(json(Some(1)), format!(r#"{head},"children":[{a}}},{rest}]}}}}"#));
        assert_eq!(json(Some(0)), format!("{head}}}}}"));
    }

    #[test]
    fn a_very_deep_tree_can_be_exported() {
        let mut t = Tree::new("/data");
        let mut at = t.root();
        for _ in 0..20_000 {
            at = t.add_child(at, "d", 0, flags::DIR);
        }
        t.add_child(at, "f", 5, 0);
        t.finalize();
        let mut out = Vec::new();
        write_json(&t, t.root(), None, &mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap().matches(r#""name":"d","type":"dir","size":5"#).count(), 20_000);
    }

    #[test]
    fn json_structure() {
        let t = sample();
        let mut out = Vec::new();
        write_json(&t, t.root(), None, &mut out).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["root"], "C:\\data");
        assert_eq!(v["tree"]["size"], 27);
        assert_eq!(v["tree"]["children"][0]["name"], "sub");
        assert_eq!(v["tree"]["children"][0]["children"][0]["extension"], "bin");
        let mut out = Vec::new();
        write_json(&t, t.root(), Some(1), &mut out).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert!(v["tree"]["children"][0].get("children").is_none());
    }
}

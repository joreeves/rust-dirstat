//! Headless text reports for `rust-dirstat scan`, `rust-dirstat diff` and `rust-dirstat duplicates`.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::io::{self, Write};
use std::path::MAIN_SEPARATOR;

use crate::diff::{Diff, Side, Status, format_delta};
use crate::duplicates::Found;
use crate::model::{NodeId, Tree};
use crate::util::{format_count, format_size, format_sizes, format_time, percent};

#[derive(Clone, Debug)]
pub struct ReportOptions {
    /// Children listed per directory.
    pub top: usize,
    /// Directory levels to expand.
    pub depth: usize,
    /// Extensions listed.
    pub extensions: usize,
    /// Largest files listed.
    pub files: usize,
}

/// Prints a report on `tree`, which goes by its [`Tree::measure`].
pub fn print_report(tree: &Tree, opts: &ReportOptions, out: &mut impl Write) -> io::Result<()> {
    let root = tree.node(tree.root());
    let info = &tree.info;
    let title = tree.path_or_name(tree.root());
    let size = tree.measure().label();
    writeln!(
        out,
        "{}  {} in {} files, {} folders",
        title,
        format_sizes(root.sizes()),
        format_count(root.files),
        format_count(root.dirs)
    )?;
    write!(out, "Scanned with {} in {:.2} s", info.method, info.elapsed.as_secs_f64())?;
    if tree.is_saved() {
        write!(out, ", {}", info.ago())?;
    }
    if let Some(note) = &info.note {
        write!(out, " ({note})")?;
    }
    writeln!(out)?;
    if info.unreadable > 0 {
        writeln!(out, "Warning: {} folders could not be read", format_count(info.unreadable))?;
    }

    if opts.depth > 0 && opts.top > 0 {
        writeln!(out, "\nLargest entries:")?;
        writeln!(out, "{size:>11} {:>7} {:>11}  Name", "%", "Files")?;
        print_children(tree, tree.root(), 0, opts, out)?;
    }

    if opts.extensions > 0 {
        writeln!(out, "\nFile types:")?;
        writeln!(out, "{size:>11} {:>7} {:>11}  Extension", "%", "Files")?;
        for (_, e) in tree.exts_by_size().filter(|(_, e)| e.files > 0).take(opts.extensions) {
            writeln!(
                out,
                "{:>11} {:>6.1}% {:>11}  {}",
                format_size(e.weight_in(tree)),
                percent(e.weight_in(tree), root.weight),
                format_count(e.files),
                e.display_name()
            )?;
        }
    }

    if opts.files > 0 {
        writeln!(out, "\nLargest files:")?;
        for id in largest_files(tree, opts.files) {
            let n = tree.node(id);
            writeln!(out, "{:>11}  {}", format_size(n.weight), tree.path_or_name(id))?;
        }
    }
    Ok(())
}

fn print_children(tree: &Tree, dir: NodeId, level: usize, opts: &ReportOptions, out: &mut impl Write) -> io::Result<()> {
    let parent = tree.node(dir);
    let children = &parent.children;
    for &c in children.iter().take(opts.top) {
        let n = tree.node(c);
        let name = if n.is_dir() { format!("{}{MAIN_SEPARATOR}", n.name()) } else { n.name().to_string() };
        let files = if n.is_dir() { format_count(n.files) } else { String::new() };
        writeln!(
            out,
            "{:>11} {:>6.1}% {:>11}  {}{}",
            format_size(n.weight),
            percent(n.weight, parent.weight),
            files,
            "  ".repeat(level),
            name
        )?;
        if n.is_dir() && level + 1 < opts.depth {
            print_children(tree, c, level + 1, opts, out)?;
        }
    }
    if children.len() > opts.top {
        let rest: u64 = children[opts.top..].iter().map(|&c| tree.node(c).weight).sum();
        writeln!(
            out,
            "{:>11} {:>6.1}% {:>11}  {}… {} more",
            format_size(rest),
            percent(rest, parent.weight),
            "",
            "  ".repeat(level),
            format_count((children.len() - opts.top) as u64)
        )?;
    }
    Ok(())
}

/// The `n` largest files in the tree, largest first. Files of the same size come in the order
/// the tree lists them, whatever order the scan found them in.
pub fn largest_files(tree: &Tree, n: usize) -> Vec<NodeId> {
    largest(tree, n, |id| tree.node(id).is_file())
}

/// The `n` largest nodes that `wanted` accepts, largest first, and in tree order where sizes are
/// the same.
fn largest(tree: &Tree, n: usize, wanted: impl Fn(NodeId) -> bool) -> Vec<NodeId> {
    // The smallest of the `n` largest so far is on top, ready to make room for a larger one.
    let mut heap = BinaryHeap::with_capacity(n + 1);
    for (position, (id, _)) in tree.preorder(tree.root(), None).enumerate().filter(|&(_, (id, _))| wanted(id)) {
        heap.push(Reverse((tree.node(id).weight, Reverse(position), id)));
        if heap.len() > n {
            heap.pop();
        }
    }
    heap.into_sorted_vec().into_iter().map(|Reverse((_, _, id))| id).collect()
}

/// Prints which files in `tree` have the same contents: the `top` groups that waste the most space.
pub fn print_duplicates(tree: &Tree, found: &Found, top: usize, out: &mut impl Write) -> io::Result<()> {
    let measure = tree.measure();
    let groups = found.groups();
    if groups.is_empty() {
        writeln!(out, "No duplicate files found in {}.", tree.path_or_name(tree.root()))?;
    } else {
        let files: usize = groups.iter().map(|g| g.files().len()).sum();
        writeln!(
            out,
            "{}  {} duplicate files in {} groups, {} could be freed",
            tree.path_or_name(tree.root()),
            format_count(files as u64),
            format_count(groups.len() as u64),
            format_size(found.wasted(measure))
        )?;
    }
    writeln!(out, "Searched in {:.2} s", found.elapsed.as_secs_f64())?;
    for note in found.notes() {
        writeln!(out, "Note: {note}")?;
    }
    for group in groups.iter().take(top) {
        let files = group.files();
        writeln!(
            out,
            "\n{} files of {}, {} could be freed",
            format_count(files.len() as u64),
            format_size(files[0].sizes.size),
            format_size(group.wasted(measure))
        )?;
        for file in files {
            let links = if file.is_linked() { format!("  ({} hard links)", file.facts.links) } else { String::new() };
            writeln!(out, "  {}  {}{links}", format_time(file.facts.modified), tree.path_or_name(file.node))?;
        }
    }
    if groups.len() > top {
        let more = groups.len() - top;
        writeln!(out, "\n… {} more group{}", format_count(more as u64), if more == 1 { "" } else { "s" })?;
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct DiffReportOptions {
    /// Differences listed per folder.
    pub top: usize,
    /// Folder levels to expand.
    pub depth: usize,
    /// Largest file differences listed.
    pub files: usize,
}

/// Prints both locations, the totals per kind of difference, the folders with the most bytes
/// that differ and the largest file differences.
pub fn print_diff_report(diff: &Diff, opts: &DiffReportOptions, out: &mut impl Write) -> io::Result<()> {
    for (label, loc) in [("Left: ", &diff.left), ("Right:", &diff.right)] {
        write!(
            out,
            "{label} {}  {} in {} files, {} folders ({}",
            loc.title(),
            format_size(loc.size),
            format_count(loc.files),
            format_count(loc.dirs),
            loc.source()
        )?;
        if let Some(note) = &loc.info.note {
            write!(out, "; {note}")?;
        }
        writeln!(out, ")")?;
        if loc.info.unreadable > 0 {
            writeln!(out, "Warning: {} folders could not be read", format_count(loc.info.unreadable))?;
        }
    }
    writeln!(out, "{}. Compared in {:.2} s.", diff.net_text(), diff.elapsed.as_secs_f64())?;
    if diff.changes() == 0 {
        writeln!(out, "\nNo differences: the same items with the same sizes on both sides.")?;
        return Ok(());
    }

    writeln!(out, "\n{:<16} {:>11} {:>11}", "", "Items", "Size")?;
    for status in [Status::OnlyLeft, Status::OnlyRight, Status::LargerLeft, Status::LargerRight, Status::Same] {
        let t = diff.totals[status.index()];
        writeln!(out, "{:<16} {:>11} {:>11}", status.label(), format_count(t.items), format_size(t.bytes))?;
    }

    writeln!(out, "\nDifferences, most bytes first:")?;
    writeln!(out, "{:>11} {:>11} {:>12}  Name", "Left", "Right", "Difference")?;
    print_diff_children(diff, diff.tree.root(), 0, opts, out)?;

    if opts.files > 0 {
        writeln!(out, "\nLargest file differences:")?;
        for id in largest_differences(diff, opts.files) {
            let e = diff.entry(id);
            writeln!(out, "{:>12}  {:<15}  {}", format_delta(e.left, e.right), e.status.label(), diff.display_path(id))?;
        }
    }
    Ok(())
}

fn print_diff_children(diff: &Diff, dir: NodeId, level: usize, opts: &DiffReportOptions, out: &mut impl Write) -> io::Result<()> {
    let tree = &diff.tree;
    let children: Vec<NodeId> = tree.node(dir).children.iter().copied().filter(|&c| diff.entry(c).changes > 0).collect();
    for &c in children.iter().take(opts.top) {
        let n = tree.node(c);
        let e = diff.entry(c);
        let name = if n.is_dir() { format!("{}{MAIN_SEPARATOR}", n.name()) } else { n.name().to_string() };
        let size = |side: Side| if e.on(side) { format_size(e.size(side)) } else { "-".to_owned() };
        let what = diff.status_text(c).to_lowercase();
        writeln!(
            out,
            "{:>11} {:>11} {:>12}  {}{}  ({what})",
            size(Side::Left),
            size(Side::Right),
            format_delta(e.left, e.right),
            "  ".repeat(level),
            name
        )?;
        if n.is_dir() && level + 1 < opts.depth {
            print_diff_children(diff, c, level + 1, opts, out)?;
        }
    }
    if children.len() > opts.top {
        writeln!(out, "{:>11} {:>11} {:>12}  {}… {} more", "", "", "", "  ".repeat(level), format_count((children.len() - opts.top) as u64))?;
    }
    Ok(())
}

/// The `n` files (and links) with the most bytes that differ, largest first.
pub fn largest_differences(diff: &Diff, n: usize) -> Vec<NodeId> {
    largest(&diff.tree, n, |id| !diff.tree.node(id).is_dir() && diff.entry(id).status != Status::Same)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ScanNode, flags};

    #[test]
    fn report_mentions_largest_items() {
        let file = |n: &str, s: u64| ScanNode { name: n.into(), size: s, flags: 0, children: vec![] };
        let t = Tree::from_scan(
            "C:\\x",
            ScanNode {
                name: "x".into(),
                size: 0,
                flags: flags::DIR,
                children: vec![
                    file("a.iso", 5000),
                    ScanNode { name: "d".into(), size: 0, flags: flags::DIR, children: vec![file("b.mp4", 3000), file("c.txt", 1)] },
                    file("e.txt", 2),
                ],
            },
        );
        let opts = ReportOptions { top: 2, depth: 2, extensions: 5, files: 2 };
        let mut out = Vec::new();
        print_report(&t, &opts, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("a.iso"));
        assert!(text.contains("  b.mp4"));
        assert!(text.contains("… 1 more"));
        assert!(text.contains(".iso"));
        let ids = largest_files(&t, 2);
        assert_eq!(ids.iter().map(|&i| t.node(i).name()).collect::<Vec<_>>(), ["a.iso", "b.mp4"]);
    }

    #[test]
    fn equal_sized_files_are_listed_in_tree_order() {
        use crate::model::Entry;
        let entry = |n: &str, size: u64, flags: u8| Entry { name: n.into(), sizes: size.into(), flags };
        // The same two folders, found in either order, as a parallel scan may find them.
        let build = |first: &str, second: &str| {
            let mut t = Tree::new("root");
            let dirs = t.add_listing(t.root(), false, [entry(first, 0, flags::DIR), entry(second, 0, flags::DIR)]);
            for i in 0..2 {
                t.add_listing(NodeId(dirs.0 + i), false, [entry("same.bin", 500, 0), entry("small.txt", 1, 0)]);
            }
            t.settle();
            t
        };
        let largest = |t: &Tree, n: usize| largest_files(t, n).iter().map(|&id| t.path_of(id).unwrap()).collect::<Vec<_>>();
        let in_a = std::path::Path::new("root").join("a");
        let in_b = std::path::Path::new("root").join("b");
        for t in [build("a", "b"), build("b", "a")] {
            assert_eq!(largest(&t, 3), [in_a.join("same.bin"), in_b.join("same.bin"), in_a.join("small.txt")]);
            assert_eq!(largest(&t, 1), [in_a.join("same.bin")], "the cut-off is the same too");
        }
    }

    #[test]
    fn diff_report_lists_totals_and_differences() {
        let file = |n: &str, s: u64| ScanNode { name: n.into(), size: s, flags: 0, children: vec![] };
        let dir = |n: &str, children| ScanNode { name: n.into(), size: 0, flags: flags::DIR, children };
        let left = Tree::from_scan(
            "L:\\",
            dir("L", vec![file("same.txt", 5), dir("Photos", vec![file("a.jpg", 2000), file("b.jpg", 100)]), file("old.iso", 9000)]),
        );
        let right = Tree::from_scan(
            "R:\\",
            dir("R", vec![file("same.txt", 5), dir("Photos", vec![file("a.jpg", 2000), file("b.jpg", 600), file("c.jpg", 50)])]),
        );
        let d = Diff::new(&left, &right);
        let opts = DiffReportOptions { top: 1, depth: 2, files: 2 };
        let mut out = Vec::new();
        print_diff_report(&d, &opts, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Right is 8.25 KiB smaller"), "{text}");
        assert!(text.contains(&format!("{:<16} {:>11} {:>11}", "Only in left", 1, "8.79 KiB")), "{text}");
        // Only the biggest difference per folder (top 1), then a count of the rest.
        assert!(text.contains("  old.iso  (only in left)"), "{text}");
        assert!(text.contains("… 1 more"), "{text}");
        assert!(!text.contains("same.txt"), "identical items are left out: {text}");
        let lines: Vec<&str> = text.lines().skip_while(|l| !l.starts_with("Largest file")).collect();
        assert!(lines[1].contains("-8.79 KiB") && lines[1].contains("old.iso"), "{text}");
        assert!(lines[2].contains("+500 B") && lines[2].contains(&format!("Photos{MAIN_SEPARATOR}b.jpg")), "{text}");

        let same = Diff::new(&left, &left);
        let mut out = Vec::new();
        print_diff_report(&same, &opts, &mut out).unwrap();
        assert!(String::from_utf8(out).unwrap().contains("No differences"));
    }
}

//! What must not flicker while the pointer moves over the window: the highlight of a table's row,
//! which went out and came back, and the treemap's tooltip, which was drawn in the wrong place
//! first.

use super::*;
use crate::model::flags;

/// Folders in folders with files of many sizes, whose names (and so their tooltips) are short and
/// long in turn.
fn varied_tree() -> Tree {
    let mut t = Tree::new("D:\\");
    let root = t.root();
    for d in 0..12u64 {
        let dir = t.add_child(root, &format!("folder {d:02}"), 0, flags::DIR);
        let inner = t.add_child(dir, &format!("a folder with quite a long name, number {d}"), 0, flags::DIR);
        for f in 0..30u64 {
            let size = 1_000_000 + (d * 7919 + f * 104_729) % 5_000_000;
            let (parent, name) = if f % 2 == 0 {
                (dir, format!("{f}.dat"))
            } else {
                (inner, format!("a file with a longer name {}.txt", "and more ".repeat((f % 9) as usize)))
            };
            t.add_child(parent, &name, size, 0);
        }
    }
    t.finalize();
    t
}

/// The parts of rows that are painted as highlighted.
fn highlighted(h: &Harness<'_, App>) -> Vec<egui::Rect> {
    let fill = h.ctx.global_style().visuals.widgets.hovered.bg_fill;
    let shapes = h.output().shapes.iter();
    shapes
        .filter_map(|s| match &s.shape {
            // (A button has round corners.)
            egui::Shape::Rect(r) if r.fill == fill && r.corner_radius == egui::CornerRadius::ZERO => Some(r.rect),
            _ => None,
        })
        .collect()
}

/// Moves the pointer along a row of the table called `name`, from its first column to its last.
/// The row has to stay highlighted all the way.
fn cross(h: &mut Harness<'_, App>, name: &'static str, row: egui::Rect) {
    let lines = columns::shown(&h.ctx, name).lines;
    let y = row.center().y;
    // From one side of each line to the other, and over the row's icon and arrow.
    let icon = (0..60).step_by(4).map(|x| row.left() - 20.0 + x as f32);
    let around = lines.iter().flat_map(|line| (-9..=9).step_by(3).map(move |x| line + x as f32));
    for x in icon.chain(around) {
        h.hover_at(egui::pos2(x, y));
        // The table finds out in one frame where the pointer is, and shows it in the next.
        h.run_steps(2);
        let bars = highlighted(h);
        assert!(!bars.is_empty(), "{name}: nothing is highlighted with the pointer at x = {x} (lines at {lines:?})");
        assert!(bars.iter().all(|bar| bar.y_range().contains(y)), "{name}: another row is highlighted: {bars:?}, not {y}");
    }
}

#[test]
fn a_row_of_a_comparison_stays_highlighted_too() {
    let (a, b) = differing_fixtures();
    let mut h = idle_harness();
    let ctx = h.ctx.clone();
    h.state_mut().start_compare([a.root.clone(), b.root.clone()], &ctx);
    wait(&mut h, "comparison", |app| app.compared.is_some() && app.treemap.is_current());
    let folder = h.get_by_label("📄 small.txt").rect();
    cross(&mut h, "diff", folder);
}

#[test]
fn a_row_stays_highlighted_while_the_pointer_crosses_its_columns() {
    let mut h = start_with_tree(varied_tree());
    let folder = h.get_by_label("📁 folder 03").rect();
    cross(&mut h, "tree", folder);
    let kind = h.get_by_label(".txt").rect();
    cross(&mut h, "exts", kind);

    // Dragging a line isn't about the rows on its way.
    let from = egui::pos2(columns::shown(&h.ctx, "tree").lines[1], folder.center().y);
    h.hover_at(from);
    h.step();
    h.drag_at(from);
    h.step();
    for step in 1..=3 {
        h.hover_at(from + egui::vec2(-10.0, 25.0) * step as f32);
        h.step();
    }
    h.step();
    assert_eq!(highlighted(&h), [], "while a line is dragged");
}

/// Where the path and the last line of the treemap's tooltip are.
fn tooltip(h: &Harness<'_, App>) -> Option<[egui::Rect; 2]> {
    // (With the separator that this system puts between folders.)
    let folders = Path::new("D:\\").join("folder").display().to_string();
    Some([h.query_by_label_contains(&folders)?.rect(), h.query_by_label_contains("Type: ")?.rect()])
}

#[test]
fn the_treemap_tooltip_is_in_its_place_from_the_first_frame_on_every_tile() {
    let mut h = start_with_tree(varied_tree());
    let map = {
        let app = h.state();
        app.treemap.tile_rect(tree(app), tree(app).root()).unwrap()
    };
    // Near the top of the treemap there is room for it below the pointer, near the bottom only
    // above, and in between it depends on how many lines the tile's path takes.
    let mut heights = BTreeSet::new();
    for part in [0.1, 0.5, 0.6, 0.7, 0.9] {
        let y = map.top() + map.height() * part;
        let at = |step: i32| egui::pos2(map.left() + map.width() * (0.03 + 0.94 * step as f32 / 60.0), y);
        h.hover_at(at(0));
        h.run_steps(45);
        assert!(tooltip(&h).is_some(), "it opens after half a second");
        let mut above = Vec::new();
        for step in 0..=60 {
            h.hover_at(at(step));
            h.step();
            let first = tooltip(&h).expect("it stays open");
            h.step();
            assert_eq!(Some(first), tooltip(&h), "it moved without the pointer, at {:?}", at(step));
            above.push(first[1].center().y < y);
            heights.insert(first[0].height() as u32);
        }
        above.dedup();
        assert!(above.len() <= 2, "at {part} of the height it jumped {} times between above and below", above.len() - 1);
    }
    assert!(heights.len() > 1, "every path takes the same number of lines, so this proves nothing");
}

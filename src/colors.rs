//! Extension colors shared by the treemap and the extension list.

use crate::model::Tree;

/// Distinct hues for the file types with the most bytes (the largest type gets the first).
pub const PALETTE: [[u8; 3]; 12] = [
    [66, 133, 244],  // blue
    [234, 67, 53],   // red
    [52, 168, 83],   // green
    [251, 188, 5],   // amber
    [171, 71, 188],  // purple
    [0, 172, 193],   // cyan
    [255, 112, 67],  // orange
    [124, 179, 66],  // lime
    [92, 107, 192],  // indigo
    [240, 98, 146],  // pink
    [38, 166, 154],  // teal
    [161, 136, 127], // brown
];

/// Color for every extension outside the top [`PALETTE`] entries.
pub const OTHER: [u8; 3] = [158, 158, 158];

/// Color for file type `ext` of `tree`, which depends on its place among the types by size.
pub fn ext_color(tree: &Tree, ext: u32) -> [u8; 3] {
    tree.ext_rank(ext).and_then(|rank| PALETTE.get(rank)).copied().unwrap_or(OTHER)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Entry, NO_EXT};

    #[test]
    fn the_largest_types_get_the_palette() {
        // 13 types, found from the smallest to the largest.
        let mut t = Tree::new("X:\\");
        t.add_listing(t.root(), false, (1..=13).map(|i| Entry { name: format!("f.x{i}"), sizes: i.into(), flags: 0 }));
        t.settle();
        t.sort_exts();
        let exts: Vec<u32> = t.exts_by_size().map(|(ext, _)| ext).collect();
        assert_eq!(t.ext(exts[0]).map(|e| &*e.name), Some("x13"));
        assert_eq!(ext_color(&t, exts[0]), PALETTE[0]);
        assert_eq!(ext_color(&t, exts[11]), PALETTE[11]);
        assert_eq!(ext_color(&t, exts[12]), OTHER);
        assert_eq!(ext_color(&t, NO_EXT), OTHER);
    }
}

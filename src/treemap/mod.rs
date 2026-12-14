//! Squarified treemap layout and WinDirStat-style cushion rendering.

pub mod layout;
pub mod render;

pub use layout::{Layout, LayoutItem, Outline, Rect, layout};
pub use render::{Paint, render, render_with};

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use eframe::egui::Color32;

    use super::*;
    use crate::scan::{self, Method, Progress};

    /// Times the steps of drawing a treemap of a real folder:
    /// `DIRSTAT_TREEMAP_DIR=C:\Windows cargo test --release --lib treemap_cost -- --ignored --nocapture`.
    /// Only the layout and the image are made again when the treemap is resized.
    #[test]
    #[ignore]
    fn treemap_cost() {
        let Some(dir) = std::env::var_os("DIRSTAT_TREEMAP_DIR") else { return };
        let tree = scan::scan(std::path::Path::new(&dir), Method::Walk, &Progress::default()).unwrap();
        let root = tree.node(tree.root());
        println!("{}: {} files, {} folders", dir.display(), root.files, root.dirs);
        // The best of a few runs, in milliseconds, and what the last run made.
        fn best<T>(mut make: impl FnMut() -> T) -> (f64, T) {
            let mut best = (f64::MAX, None);
            for _ in 0..10 {
                let start = Instant::now();
                let made = make();
                best = (best.0.min(start.elapsed().as_secs_f64() * 1e3), Some(made));
            }
            (best.0, best.1.unwrap())
        }
        let (ms, outline) = best(|| Outline::new(&tree));
        println!("outline (once per tree): {ms:.1} ms");
        for (w, h) in [(1904, 400), (1904, 700), (3824, 1400)] {
            let (layout_ms, layout) = best(|| outline.layout(&tree, tree.root(), w as f32, h as f32));
            let (render_ms, _) = best(|| render(&layout, &tree, w, h, Color32::BLACK, None));
            println!("{w} x {h}: {} tiles, layout {layout_ms:.1} ms, image {render_ms:.1} ms", layout.items.len());
        }
    }
}

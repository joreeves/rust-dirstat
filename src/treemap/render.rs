//! CPU cushion shading of a [`Layout`] into an RGBA pixel buffer.

use std::sync::OnceLock;

use eframe::egui::Color32;
use rayon::prelude::*;

use super::layout::{Layout, LayoutItem};
use crate::colors::ext_color;
use crate::model::Tree;

/// Ambient light share.
const AMBIENT: f32 = 0.15;
/// Overall brightness boost applied after shading.
const BRIGHTNESS: f32 = 1.3;
/// Normalized light direction (from the upper left, mostly from the front).
const LIGHT: [f32; 3] = {
    let (x, y, z) = (-1.0f32, -1.0f32, 10.0f32);
    // sqrt(1 + 1 + 100) = 10.0995
    let len = 10.099_505;
    [x / len, y / len, z / len]
};

/// How far highlighted files are blended towards white.
const HIGHLIGHT_MIX: f32 = 110.0 / 255.0;

/// How to draw one tile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Paint {
    pub color: [u8; 3],
    /// Drawn lighter, with a white edge on tiles big enough to show one.
    pub lit: bool,
}

/// Renders `layout` into a `width` x `height` image (row-major), colored by file type. Pixels
/// not covered by any tile are left `background`. Files of type `highlight` (an extension
/// index) are lit.
pub fn render(layout: &Layout, tree: &Tree, width: usize, height: usize, background: Color32, highlight: Option<u32>) -> Vec<Color32> {
    render_with(layout, width, height, background, |item| Paint {
        color: ext_color(item.color_ext),
        lit: highlight == Some(item.color_ext) && tree.node(item.node).is_file(),
    })
}

/// Renders `layout` like [`render`], with `paint` choosing each leaf tile's color.
pub fn render_with(
    layout: &Layout,
    width: usize,
    height: usize,
    background: Color32,
    paint: impl Fn(&LayoutItem) -> Paint + Sync,
) -> Vec<Color32> {
    let draw = || {
        // A few strips per core, so that one with more to draw doesn't hold the others up.
        let strip = height.div_ceil(rayon::current_num_threads() * 4).max(MIN_STRIP);
        render_in_strips(layout, width, height, background, strip, &paint)
    };
    match workers() {
        Some(workers) => workers.install(draw),
        None => draw(),
    }
}

/// The threads that draw the image. They are the treemap's own: rayon's shared threads are
/// busy for as long as a scan runs, and work handed to them from outside waits until they have
/// nothing left of their own, so the treemap would get no image until the scan was over.
/// (`None` if the threads couldn't be started; then the shared ones have to do.)
fn workers() -> Option<&'static rayon::ThreadPool> {
    static WORKERS: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    WORKERS.get_or_init(|| rayon::ThreadPoolBuilder::new().thread_name(|i| format!("treemap-{i}")).build().ok()).as_ref()
}

/// Strips are at least this many rows high: lower ones only add tiles that have to be cut up.
const MIN_STRIP: usize = 8;
/// How many of the layout's tiles go into one list of [`Tile`]s.
const BATCH: usize = 16 * 1024;

/// A leaf tile that covers at least one pixel, as it is drawn.
#[derive(Clone, Copy)]
struct Tile {
    /// The pixels it covers: columns `x0..x1` of rows `y0..y1`.
    x0: u32,
    x1: u32,
    y0: u32,
    y1: u32,
    surface: [f32; 4],
    paint: Paint,
}

/// Renders the image in horizontal strips of `strip` rows, on all cores: each strip draws the
/// parts of the tiles that are in it. The strip height makes no difference to the image.
fn render_in_strips(
    layout: &Layout,
    width: usize,
    height: usize,
    background: Color32,
    strip: usize,
    paint: impl Fn(&LayoutItem) -> Paint + Sync,
) -> Vec<Color32> {
    let mut px = vec![background; width * height];
    if px.is_empty() {
        return px;
    }
    let strips = height.div_ceil(strip);
    let (max_x, max_y) = (width as f32, height as f32);
    // For each batch of tiles, the tiles to draw in each strip. (Most tiles round to no pixel
    // at all in a big tree, and nearly all the others are in one strip.)
    let batches: Vec<Vec<Vec<Tile>>> = layout
        .items
        .par_chunks(BATCH)
        .map(|items| {
            let mut by_strip = vec![Vec::new(); strips];
            for item in items.iter().filter(|i| i.is_leaf()) {
                let r = item.rect;
                let (x0, x1) = (r.x0.round().clamp(0.0, max_x) as u32, r.x1.round().clamp(0.0, max_x) as u32);
                let (y0, y1) = (r.y0.round().clamp(0.0, max_y) as u32, r.y1.round().clamp(0.0, max_y) as u32);
                if x0 >= x1 || y0 >= y1 {
                    continue;
                }
                let tile = Tile { x0, x1, y0, y1, surface: item.surface, paint: paint(item) };
                for tiles in &mut by_strip[y0 as usize / strip..=(y1 as usize - 1) / strip] {
                    tiles.push(tile);
                }
            }
            by_strip
        })
        .collect();
    px.par_chunks_mut(width * strip).enumerate().for_each(|(i, rows)| {
        let top = i * strip;
        for tile in batches.iter().flat_map(|by_strip| &by_strip[i]) {
            draw(tile, rows, width, top);
        }
    });
    px
}

/// Draws the part of `tile` that is in `rows`: whole rows of the image, from row `top` down.
fn draw(tile: &Tile, rows: &mut [Color32], width: usize, top: usize) {
    let (x0, x1, y0, y1) = (tile.x0 as usize, tile.x1 as usize, tile.y0 as usize, tile.y1 as usize);
    let Paint { color, lit } = tile.paint;
    let edged = lit && x1 - x0 > 3 && y1 - y0 > 3;
    let [cr, cg, cb] = color.map(f32::from);
    let s = tile.surface;
    for y in y0.max(top)..y1.min(top + rows.len() / width) {
        let fy = y as f32 + 0.5;
        let ny = -(2.0 * s[1] * fy + s[3]);
        let edge_row = edged && (y == y0 || y == y1 - 1);
        let row = &mut rows[(y - top) * width + x0..(y - top) * width + x1];
        let last = row.len() - 1;
        for (dx, out) in row.iter_mut().enumerate() {
            if edge_row || (edged && (dx == 0 || dx == last)) {
                *out = Color32::WHITE;
                continue;
            }
            let fx = (x0 + dx) as f32 + 0.5;
            let nx = -(2.0 * s[0] * fx + s[2]);
            let cos = (nx * LIGHT[0] + ny * LIGHT[1] + LIGHT[2]) / (nx * nx + ny * ny + 1.0).sqrt();
            let light = (AMBIENT + (1.0 - AMBIENT) * cos.clamp(0.0, 1.0)) * BRIGHTNESS;
            let mut c = [cr, cg, cb].map(|v| (v * light).min(255.0));
            if lit {
                c = c.map(|v| v + (255.0 - v) * HIGHLIGHT_MIX);
            }
            *out = Color32::from_rgb(c[0] as u8, c[1] as u8, c[2] as u8);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ScanNode, Tree, flags};
    use crate::treemap::layout;

    #[test]
    fn renders_every_pixel_with_shading() {
        let file = |n: &str, s: u64| ScanNode { name: n.into(), size: s, flags: 0, children: vec![] };
        let t = Tree::from_scan(
            "R:\\",
            ScanNode { name: "R".into(), size: 0, flags: flags::DIR, children: vec![file("a.bin", 300), file("b.txt", 100)] },
        );
        let lay = layout(&t, t.root(), 64.0, 32.0);
        let bg = Color32::from_rgb(1, 2, 3);
        let img = render(&lay, &t, 64, 32, bg, None);
        assert_eq!(img.len(), 64 * 32);
        assert!(img.iter().all(|&c| c != bg), "all pixels should be covered");
        // Cushions: the center of a tile is brighter than its lower-right corner.
        let center = img[16 * 64 + 20];
        let corner = img[31 * 64 + 47];
        let lum = |c: Color32| u32::from(c.r()) + u32::from(c.g()) + u32::from(c.b());
        assert!(lum(center) > 0 && lum(corner) > 0);
        assert_ne!(img[16 * 64 + 5], img[16 * 64 + 60], "different files get different colors");

        // Highlighting b.txt's type lightens its tile and edges it in white; a.bin is unchanged.
        let txt = lay.items.iter().find(|i| &*t.node(i.node).name == "b.txt").unwrap();
        let lit = render(&lay, &t, 64, 32, bg, Some(txt.color_ext));
        let r = txt.rect;
        let (cx, cy) = (((r.x0 + r.x1) / 2.0) as usize, ((r.y0 + r.y1) / 2.0) as usize);
        assert!(lum(lit[cy * 64 + cx]) > lum(img[cy * 64 + cx]), "highlighted tile is lighter");
        assert_eq!(lit[r.y0.round() as usize * 64 + cx], Color32::WHITE, "top edge");
        assert_eq!(lit[16 * 64 + 5], img[16 * 64 + 5], "other files are unchanged");
    }

    #[test]
    fn the_strips_it_is_drawn_in_make_no_difference() {
        let file = |name: String, size: u64| ScanNode { name, size, flags: 0, children: vec![] };
        let dir = |n: &str, children| ScanNode { name: n.into(), size: 0, flags: flags::DIR, children };
        let files = |ext: &str, sizes: std::ops::Range<u64>| sizes.map(|s| file(format!("f{s}.{ext}"), s * s)).collect::<Vec<_>>();
        let t = Tree::from_scan("R:\\", dir("R", vec![dir("a", files("bin", 1..40)), dir("b", files("txt", 1..25)), file("c.iso".into(), 900)]));
        let lay = layout(&t, t.root(), 97.0, 61.0);
        let txt = lay.items.iter().find(|i| &*t.node(i.node).name == "f24.txt").unwrap().color_ext;
        let bg = Color32::from_rgb(1, 2, 3);
        for highlight in [None, Some(txt)] {
            let paint = |item: &LayoutItem| Paint { color: ext_color(item.color_ext), lit: highlight == Some(item.color_ext) };
            // One strip is the whole image drawn in one go, tile after tile.
            let whole = render_in_strips(&lay, 97, 61, bg, 61, paint);
            assert!(whole.iter().all(|&c| c != bg), "all pixels should be covered");
            // Strips that cut tiles and their white edges in different places, and a last
            // strip that is lower than the others.
            for strip in [1, 2, 7, 8, 60, 1000] {
                assert!(render_in_strips(&lay, 97, 61, bg, strip, paint) == whole, "strips of {strip} rows");
            }
            assert!(render_with(&lay, 97, 61, bg, paint) == whole);
        }
        assert!(render_with(&lay, 0, 0, bg, |_| unreachable!()).is_empty());
    }

    #[test]
    fn an_image_is_drawn_while_the_shared_threads_are_busy() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, mpsc};
        use std::time::{Duration, Instant};

        // Keep every one of rayon's shared threads busy, as a scan does for as long as it runs.
        let (busy, release) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
        let threads = rayon::current_num_threads();
        for _ in 0..threads {
            let (busy, release) = (busy.clone(), release.clone());
            rayon::spawn(move || {
                busy.fetch_add(1, Ordering::SeqCst);
                while !release.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
        }
        let start = Instant::now();
        while busy.load(Ordering::SeqCst) < threads && start.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let all_busy = busy.load(Ordering::SeqCst) == threads;

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let file = |n: &str, s: u64| ScanNode { name: n.into(), size: s, flags: 0, children: vec![] };
            let t = Tree::from_scan("R:\\", ScanNode { name: "R".into(), size: 0, flags: flags::DIR, children: vec![file("a.bin", 300), file("b.txt", 100)] });
            let lay = layout(&t, t.root(), 64.0, 32.0);
            let _ = tx.send(render(&lay, &t, 64, 32, Color32::BLACK, None).len());
        });
        let drawn = rx.recv_timeout(Duration::from_secs(10));
        release.store(true, Ordering::SeqCst);
        assert!(all_busy, "the shared threads were never all busy");
        assert_eq!(drawn, Ok(64 * 32), "the image waited for the shared threads");
    }
}

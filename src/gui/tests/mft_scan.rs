//! MFT scans on screen, of made-up volumes in memory.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::scan::Feed;
use crate::scan::mft::io::ReadAt;
use crate::scan::mft::scan_volume;
use crate::scan::mft::testutil::{AlignedMemVolume, big_volume};

/// A volume of which only the first part can be read until the rest is released.
#[derive(Clone)]
struct SlowVolume {
    volume: AlignedMemVolume,
    readable: u64,
    released: Arc<AtomicBool>,
}

impl ReadAt for SlowVolume {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        while offset >= self.readable && !self.released.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.volume.read_exact_at(buf, offset)
    }
}

/// Starts an MFT scan of `volume`.
fn scan_mft(h: &mut Harness<'_, App>, volume: impl ReadAt + Clone + 'static) {
    let ctx = h.ctx.clone();
    let (progress, rx) = h.state().spawn_scan(&ctx, move |progress, found| {
        let feed = Feed::new(found);
        let info = scan_volume(&volume, || Ok(volume.clone()), None, Path::new("T:\\"), 0, progress, &feed)?;
        feed.send(scan::Event::Done { part: 0, info });
        Ok(())
    });
    h.state_mut().show_scan(vec!["T:\\".into()], progress, rx);
}

#[test]
fn an_mft_scan_shows_its_tree_while_it_reads() {
    let mut h = idle_harness();
    // Three chunks, of which the first can be read: 4 MiB, behind the boot sector's cluster.
    let released = Arc::new(AtomicBool::new(false));
    let readable = 4096 + 4 * 1024 * 1024;
    scan_mft(&mut h, SlowVolume { volume: big_volume(3 * 4096), readable, released: released.clone() });

    // The tree can be a little ahead of the treemap, so this waits for a tile of the largest folder.
    wait(&mut h, "the first files in the treemap", |app| {
        let Some(t) = app.loaded.as_ref().map(|l| &l.tree).filter(|t| t.node(t.root()).files > 1000) else { return false };
        let leaf = t.dominant_leaf(t.root());
        app.treemap.is_current() && app.treemap.tile_center(t, leaf).is_some()
    });
    h.get_by_label("File types");
    h.get_by_label("Scanning T:\\");
    h.get_by_label("Cancel");
    h.get_by_label_contains("so far");
    let app = h.state();
    assert!(app.scan.is_some() && view(app).scanning);
    let root = tree(app).node(tree(app).root());
    let (files, largest) = (root.files, root.children[0]);
    let name = tree(app).node(largest).name().to_string();
    h.get_by_label(&format!("📁 {name}")).click();
    h.run_steps(2);
    assert_eq!(view(h.state()).selected, Some(largest));

    released.store(true, Ordering::Relaxed);
    wait(&mut h, "the finished scan", scanned);
    let app = h.state();
    let t = tree(app);
    assert!(t.node(t.root()).files > 2 * files, "{} files after {files}", t.node(t.root()).files);
    assert_eq!((view(app).selected, t.node(largest).name()), (Some(largest), &*name), "the selection is kept");
    assert!(!t.preorder(t.root(), None).any(|(id, _)| t.node(id).is_pending()));
    assert_eq!(t.info.method, "MFT");
}

/// Like `live_scan_cost`, for the MFT of a volume with a million files that is in memory. So
/// it is read faster than any disk could: `cargo test --release --lib live_mft_scan_cost -- --ignored --nocapture`.
#[test]
#[ignore]
fn live_mft_scan_cost() {
    let volume = big_volume(1_000_000);
    for _ in 0..3 {
        let mut h = Harness::builder()
            .with_size(egui::vec2(1280.0, 840.0))
            .with_step_dt(1.0 / 60.0)
            .with_accessibility_check(false)
            .allow_missing_glyphs()
            .build_eframe(|cc| app(cc, vec![], Method::Walk));
        scan_mft(&mut h, volume.clone());
        measure_live_scan(&mut h);
    }
}

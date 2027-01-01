//! Headless GUI tests driven through egui_kittest (AccessKit queries + simulated input).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use eframe::egui::{self, Event, Key, Modifiers, PointerButton, Pos2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

use super::actions::ExportFormat;
use super::jobs::JobKind;
use super::scan_job::ScanMessage;
use super::screens::drive_label;
use super::*;
use crate::diff::Side;
use crate::model::{Measure, Sizes, flags};
use crate::platform::{FILE_MANAGER, IGNORES_CASE, TRASH};
use crate::scan::{self, Cancelled, Progress};
use crate::util::{format_count, format_size};

mod duplicates;
mod flicker;
mod mft_scan;
mod saved_scans;
mod screenshots;
mod settings;

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    for (rel, len) in [
        ("alpha_dir/big.bin", 600_000),
        ("alpha_dir/nested_dir/nested.dat", 250_000),
        ("small.txt", 120_000),
        ("tiny.log", 30_000),
    ] {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, vec![0u8; len]).unwrap();
    }
    Fixture { _dir: dir, root }
}

/// Stands in for the trash: deletes files that tests have made, and refuses anything else.
fn erase(paths: &[PathBuf]) -> Result<(), String> {
    let ours = scan::normalize_root(&std::env::temp_dir());
    for path in paths {
        let folder = scan::normalize_root(path.parent().unwrap());
        assert!(folder.starts_with(&ours) && folder != ours, "{} is not a test's file", path.display());
        fs::remove_file(path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The app as it opens for the first time. It has no file to keep settings in: tests never read or
/// write the real one. Nor does it put anything in the real trash.
fn app(cc: &eframe::CreationContext<'_>, initial: Vec<PathBuf>, method: Method) -> App {
    let mut app = App::new(cc, Some(method), Store::default());
    app.trash = erase;
    app.start_scan(initial, &cc.egui_ctx);
    app
}

fn start(root: &Path) -> Harness<'static, App> {
    let root = root.to_path_buf();
    let mut h = Harness::builder()
        .with_size(egui::vec2(1200.0, 800.0))
        .with_step_dt(1.0 / 60.0)
        .with_accessibility_check(false)
        // Emoji icons come from system fonts at runtime; the headless harness only has egui's.
        .allow_missing_glyphs()
        .build_eframe(move |cc| app(cc, vec![root], Method::Walk));
    wait(&mut h, "scan and first treemap render", scanned);
    h
}

fn wait(h: &mut Harness<'_, App>, what: &str, cond: impl Fn(&App) -> bool) {
    let start = Instant::now();
    while !cond(h.state()) {
        assert!(start.elapsed() < Duration::from_secs(30), "timed out waiting for {what}");
        h.step();
        std::thread::sleep(Duration::from_millis(5));
    }
    h.step();
}

/// A finished scan is on screen, treemap included.
fn scanned(app: &App) -> bool {
    app.scan.is_none() && app.loaded.is_some() && app.treemap.is_current()
}

fn tree(app: &App) -> &Tree {
    &app.loaded.as_ref().unwrap().tree
}

fn view(app: &App) -> &View {
    &app.loaded.as_ref().unwrap().view
}

fn node_named(app: &App, name: &str) -> NodeId {
    let t = tree(app);
    t.preorder(t.root(), None).map(|(id, _)| id).find(|&id| t.node(id).name() == name).unwrap()
}

/// The number of the file type called `name`.
fn ext_named(app: &App, name: &str) -> u32 {
    tree(app).exts_by_size().find(|(_, e)| &*e.name == name).unwrap().0
}

/// The file type that takes up the most space.
fn largest_ext(app: &App) -> &str {
    tree(app).exts_by_size().next().map(|(_, e)| &*e.name).unwrap()
}

/// The highlighted file type.
fn highlighted_ext(app: &App) -> Option<&str> {
    view(app).highlight_ext.and_then(|ext| tree(app).ext(ext)).map(|e| &*e.name)
}

fn click_at(h: &mut Harness<'_, App>, pos: Pos2, button: PointerButton) {
    h.hover_at(pos);
    h.step();
    h.event(Event::PointerButton { pos, button, pressed: true, modifiers: Modifiers::NONE });
    h.event(Event::PointerButton { pos, button, pressed: false, modifiers: Modifiers::NONE });
    h.step();
    h.step();
}

fn tile_center(h: &Harness<'_, App>, id: NodeId) -> Pos2 {
    let app = h.state();
    app.treemap.tile_center(tree(app), id).expect("tile on screen")
}

/// Renders the main layout to PNGs for visual inspection:
/// `DIRSTAT_SNAPSHOT_DIR=... cargo test --lib render_layout -- --ignored`.
#[test]
#[ignore]
fn render_layout() {
    let Some(out) = std::env::var_os("DIRSTAT_SNAPSHOT_DIR").map(PathBuf::from) else { return };
    let fx = fixture();
    let root = fx.root.clone();
    let mut h = Harness::builder()
        .with_size(egui::vec2(1280.0, 840.0))
        .with_step_dt(1.0 / 60.0)
        .with_accessibility_check(false)
        .allow_missing_glyphs()
        .wgpu()
        .build_eframe(move |cc| app(cc, vec![root], Method::Walk));
    wait(&mut h, "scan and first treemap render", scanned);
    h.render().unwrap().save(out.join("layout-default.png")).unwrap();
    // Drag the File types panel edge to the left, then far to the right.
    let edge = h.get_by_label("File types").rect().left() - 9.0;
    for (name, dx) in [("layout-wide-types.png", -350.0), ("layout-narrow-types.png", 500.0)] {
        let y = 300.0;
        h.hover_at(egui::pos2(edge, y));
        h.step();
        h.drag_at(egui::pos2(edge, y));
        h.step();
        for i in 1..=10 {
            h.hover_at(egui::pos2(edge + dx * i as f32 / 10.0, y));
            h.step();
        }
        h.drop_at(egui::pos2(edge + dx, y));
        h.run_steps(3);
        h.render().unwrap().save(out.join(name)).unwrap();
        // Return to the default width for the next case.
        let now = h.get_by_label("File types").rect().left() - 9.0;
        h.hover_at(egui::pos2(now, y));
        h.step();
        h.drag_at(egui::pos2(now, y));
        h.step();
        h.hover_at(egui::pos2(edge, y));
        h.step();
        h.drop_at(egui::pos2(edge, y));
        h.run_steps(3);
    }
}

/// Renders the welcome screen and the open Drives menu (see `render_layout`).
#[test]
#[ignore]
fn render_welcome() {
    let Some(out) = std::env::var_os("DIRSTAT_SNAPSHOT_DIR").map(PathBuf::from) else { return };
    let mut h = Harness::builder()
        .with_size(egui::vec2(1280.0, 840.0))
        .with_step_dt(1.0 / 60.0)
        .with_accessibility_check(false)
        .allow_missing_glyphs()
        .wgpu()
        .build_eframe(|cc| app(cc, Vec::new(), Method::Auto));
    wait(&mut h, "the list of drives", |app| app.drives_task.is_none());
    h.run_steps(3);
    let first = h.state().drives.first().map(|d| d.root.clone());
    if let Some(root) = first {
        h.state_mut().selected_drives.insert(root);
    }
    h.run_steps(2);
    h.render().unwrap().save(out.join("welcome.png")).unwrap();
    h.get_by_label("💽 Drives").click();
    h.run_steps(3);
    h.render().unwrap().save(out.join("drives-menu.png")).unwrap();
}

#[test]
fn welcome_screen_offers_drives_and_folder_picker() {
    let mut h = Harness::builder()
        .with_size(egui::vec2(1200.0, 800.0))
        .with_step_dt(1.0 / 60.0)
        .with_accessibility_check(false)
        .allow_missing_glyphs()
        // Walk, so an elevated run (CI) does not start a raw-volume MFT read of a real drive.
        .build_eframe(|cc| app(cc, Vec::new(), Method::Walk));
    wait(&mut h, "the list of drives", |app| app.drives_task.is_none());
    h.run_steps(3);
    assert!(h.state().loaded.is_none() && h.state().scan.is_none());
    h.get_by_label(crate::APP_NAME);
    h.get_by_label_contains("Select one or more drives");
    assert_eq!(h.query_all_by_label("📂 Open folder…").count(), 2, "toolbar + welcome button");
    for d in &h.state().drives {
        h.get_by_label(&drive_label(&d.root));
    }
    // Clicking a drive only selects it; the Scan button starts the scan (cancelled right away).
    if let Some(d) = h.state().drives.first().cloned() {
        h.get_by_label(&drive_label(&d.root)).click();
        h.run_steps(2);
        assert!(h.state().scan.is_none(), "selecting a drive must not scan");
        assert!(h.state().selected_drives.contains(&d.root));
        h.get_by_label("Scan 1 selected drive").click();
        h.step();
        h.step();
        assert!(h.state().scan.is_some(), "scan started for {}", d.root.display());
        // Cancel moves from the progress page to the strip above the tree when the first
        // folders arrive. A click aimed at the old one is lost, so click until one lands.
        for _ in 0..100 {
            if h.state().scan.as_ref().is_none_or(|job| job.progress.is_cancelled()) {
                break;
            }
            if let Some(cancel) = h.query_by_label("Cancel") {
                cancel.click();
            }
            h.step();
        }
        wait(&mut h, "cancelled scan", |app| app.scan.is_none());
        assert!(h.state().message.as_ref().is_some_and(|m| m.text == "Scan cancelled"));
    }
}

#[test]
fn update_notice_appears_when_a_newer_release_is_found() {
    let mut h = Harness::builder()
        .with_size(egui::vec2(1200.0, 800.0))
        .with_step_dt(1.0 / 60.0)
        .with_accessibility_check(false)
        .allow_missing_glyphs()
        .build_eframe(|cc| app(cc, Vec::new(), Method::Walk));
    h.run_steps(2);
    assert!(h.query_by_label_contains("Update available").is_none());
    // Stand in for the background check (tests never call GitHub).
    let (tx, check) = Task::played();
    h.state_mut().update_check = Some(check);
    h.run_steps(2);
    assert!(h.query_by_label_contains("Update available").is_none(), "nothing until the check answers");
    let url = "https://github.com/joreeves/rust-dirstat/releases/tag/v9.0.0";
    let release = update::Release { version: update::Version(9, 0, 0), tag: "v9.0.0".into(), url: url.into(), installer: None };
    tx.send(Some(release)).unwrap();
    h.run_steps(2);
    // Tests run from target\, not an installed copy: the notice links to the release page.
    h.get_by_label("⬆ Update available: v9.0.0");
    assert!(h.state().update_check.is_none());
    assert_eq!(h.state().update.as_ref().map(|r| r.url.as_str()), Some(url));
}

#[test]
fn an_installed_copy_offers_to_update_itself() {
    let mut h = Harness::builder()
        .with_size(egui::vec2(1200.0, 800.0))
        .with_step_dt(1.0 / 60.0)
        .with_accessibility_check(false)
        .allow_missing_glyphs()
        .build_eframe(|cc| app(cc, Vec::new(), Method::Walk));
    h.state_mut().installed = Installed::Yes;
    // Nothing listens on port 9 here, so the download fails straight away (tests never download).
    let installer = update::Asset {
        name: "rust-dirstat-v9.0.0-windows-x64-setup.exe".into(),
        url: "http://127.0.0.1:9/setup.exe".into(),
        size: 1000,
    };
    let url = "https://github.com/joreeves/rust-dirstat/releases/tag/v9.0.0";
    h.state_mut().update =
        Some(update::Release { version: update::Version(9, 0, 0), tag: "v9.0.0".into(), url: url.into(), installer: Some(installer) });
    h.run_steps(2);
    h.get_by_label("What's new");
    h.get_by_label("⬆ Update to v9.0.0").click();
    h.step();
    assert!(h.state().updating.is_some(), "the download started");
    wait(&mut h, "the download to fail", |app| app.update_error.is_some());
    h.run_steps(2);
    assert!(h.state().updating.is_none());
    h.get_by_label_contains("Update failed: could not reach GitHub");
    h.get_by_label("Try again to v9.0.0");
}

#[test]
fn window_icon_is_the_256px_app_icon() {
    let icon = window_icon();
    assert_eq!((icon.width, icon.height), (256, 256));
    assert_eq!(icon.rgba.len(), 256 * 256 * 4);
    // Transparent corners (rounded tile), opaque centre.
    assert_eq!(icon.rgba[3], 0, "top-left corner is transparent");
    assert_eq!(icon.rgba[(128 * 256 + 128) * 4 + 3], 255, "centre is opaque");
}

fn wheel_event(unit: egui::MouseWheelUnit, y: f32, modifiers: Modifiers) -> Event {
    Event::MouseWheel {
        unit,
        delta: egui::vec2(0.0, y),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Wheel,
        modifiers,
    }
}

#[test]
fn wheel_notches_are_passed_on_as_steps_egui_applies_at_once() {
    let moved = Event::PointerMoved(egui::pos2(5.0, 5.0));
    let touchpad = wheel_event(egui::MouseWheelUnit::Point, 30.0, Modifiers::NONE);
    let mut events = vec![moved.clone(), wheel_event(egui::MouseWheelUnit::Line, -3.0, Modifiers::SHIFT), touchpad.clone()];
    scroll_wheel_immediately(&mut events, 40.0);

    assert_eq!(events.first(), Some(&moved));
    assert_eq!(events.last(), Some(&touchpad), "point deltas are left as they are");
    let steps = &events[1..events.len() - 1];
    assert!(steps.len() > 1);
    let mut total = egui::Vec2::ZERO;
    for step in steps {
        let Event::MouseWheel { unit, delta, phase, source, modifiers } = step else { panic!("{step:?}") };
        assert_eq!(*unit, egui::MouseWheelUnit::Point);
        assert_eq!((*phase, *source, *modifiers), (egui::TouchPhase::Move, egui::MouseWheelSource::Wheel, Modifiers::SHIFT));
        assert!(delta.length() < 8.0, "{delta:?} is under egui's smoothing threshold");
        total += *delta;
    }
    assert!((total - egui::vec2(0.0, -120.0)).length() < 1e-3, "3 lines at 40 points each, got {total:?}");
}

/// Shows a tree built in memory, without scanning.
fn start_with_tree(t: Tree) -> Harness<'static, App> {
    let mut h = Harness::builder()
        .with_size(egui::vec2(1200.0, 800.0))
        .with_step_dt(1.0 / 60.0)
        .with_accessibility_check(false)
        .allow_missing_glyphs()
        .build_eframe(|cc| app(cc, Vec::new(), Method::Walk));
    h.state_mut().set_tree(t, vec![PathBuf::from("D:\\")]);
    wait(&mut h, "treemap", scanned);
    h
}

#[test]
fn clicking_among_many_small_files_selects_a_file_not_their_folder() {
    // Like a browser cache: a few large files and thousands of small ones in one folder.
    use crate::model::flags;
    let mut t = Tree::new("D:\\");
    let root = t.root();
    let cache = t.add_child(root, "cache", 0, flags::DIR);
    for i in 0..4u64 {
        t.add_child(cache, &format!("large{i}_0"), 25_000_000, 0);
    }
    // Each under 2 px² of the treemap: together about an eighth of it.
    for i in 0..40_000u64 {
        t.add_child(cache, &format!("small{i:05}_0"), 400 + (i * 37) % 600, 0);
    }
    t.add_child(root, "video.mp4", 100_000_000, 0);
    t.finalize();
    let mut h = start_with_tree(t);

    // Each small file has a tile, and clicking it selects that file.
    for name in ["small00000_0", "small20000_0", "small39999_0"] {
        let id = node_named(h.state(), name);
        let pos = tile_center(&h, id);
        click_at(&mut h, pos, PointerButton::Primary);
        assert_eq!(view(h.state()).selected, Some(id), "{name}");
    }
    // Nowhere in the folder's area does a click select the folder itself.
    let cache = node_named(h.state(), "cache");
    let area = h.state().treemap.tile_rect(tree(h.state()), cache).expect("folder tile");
    for fy in [0.05, 0.35, 0.65, 0.95] {
        for fx in [0.05, 0.35, 0.65, 0.95] {
            let pos = area.lerp_inside(egui::vec2(fx, fy));
            click_at(&mut h, pos, PointerButton::Primary);
            let selected = view(h.state()).selected.expect("a selection");
            let n = tree(h.state()).node(selected);
            assert!(n.is_file(), "clicking {pos:?} selected {}", n.name());
        }
    }
}

#[test]
fn a_wheel_notch_scrolls_the_folder_list_by_a_full_step_right_away() {
    let mut big = Tree::new("D:\\");
    let root = big.root();
    for f in 0..300u64 {
        big.add_child(root, &format!("file{f:03}.bin"), 1_000_000 - f, 0);
    }
    big.finalize();
    let mut h = start_with_tree(big);
    let row_top = |h: &Harness<'_, App>| h.get_by_label("📄 file012.bin").rect().top();
    h.hover_at(h.get_by_label("📄 file008.bin").rect().center());
    h.run_steps(2);
    let before = row_top(&h);

    // The app does this in raw_input_hook, which the test harness does not call.
    let speed = h.ctx.options(|o| o.input_options.line_scroll_speed);
    let mut events = vec![wheel_event(egui::MouseWheelUnit::Line, -1.0, Modifiers::NONE)];
    scroll_wheel_immediately(&mut events, speed);
    for event in events {
        h.event(event);
    }
    // egui takes the wheel input after laying out the list, so it shows in the next frame.
    h.run_steps(2);
    let moved = before - row_top(&h);
    assert!((moved - speed).abs() < 0.5, "moved {moved} of {speed} points");
}

/// Prints frame times (UI pass plus tessellation) on a 400,000-file tree while hovering and
/// scrolling: `cargo test --release --lib frame_cost -- --ignored --nocapture`.
#[test]
#[ignore]
fn frame_cost() {
    use crate::model::flags;
    let mut big = Tree::new("D:\\");
    let root = big.root();
    for d in 0..200u64 {
        let dir = big.add_child(root, &format!("folder {d:03}"), 0, flags::DIR);
        for f in 0..2000u64 {
            let size = 1000 + (d * 7919 + f * 104_729) % 5_000_000;
            big.add_child(dir, &format!("file{f:04}.e{}", (d * 7 + f) % 40), size, 0);
        }
    }
    big.finalize();
    let mut h = Harness::builder()
        .with_size(egui::vec2(1280.0, 840.0))
        .with_step_dt(1.0 / 60.0)
        .with_accessibility_check(false)
        .allow_missing_glyphs()
        .build_eframe(|cc| app(cc, Vec::new(), Method::Walk));
    h.state_mut().set_tree(big, vec![PathBuf::from("D:\\")]);
    wait(&mut h, "treemap", scanned);
    // Expand the first folder so the table has 2,000+ rows.
    let first = tree(h.state()).node(tree(h.state()).root()).children[0];
    let view = &mut h.state_mut().loaded.as_mut().unwrap().view;
    view.expanded.insert(first);
    view.rows_dirty = true;
    h.run_steps(2);
    let tiles: Vec<Pos2> = {
        let t = tree(h.state());
        t.node(first).children.iter().take(40).filter_map(|&c| h.state().treemap.tile_center(t, c)).collect()
    };
    assert!(!tiles.is_empty());

    fn measure(h: &mut Harness<'_, App>, name: &str, mut input: impl FnMut(&mut Harness<'_, App>, usize)) {
        let mut times: Vec<f64> = (0..120)
            .map(|i| {
                input(h, i);
                let start = Instant::now();
                h.step();
                let shapes = h.output().shapes.clone();
                h.ctx.tessellate(shapes, 1.0);
                start.elapsed().as_secs_f64() * 1000.0
            })
            .collect();
        times.sort_by(f64::total_cmp);
        let avg = times.iter().sum::<f64>() / times.len() as f64;
        println!("{name:<28} avg {avg:6.2} ms   p95 {:6.2} ms   max {:6.2} ms", times[times.len() * 95 / 100], times[times.len() - 1]);
    }
    let wheel = |h: &mut Harness<'_, App>, dy: f32| {
        h.event(Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, dy),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: Modifiers::NONE,
        });
    };
    measure(&mut h, "hover tree rows", |h, i| h.hover_at(egui::pos2(300.0, 90.0 + (i % 14) as f32 * 22.0)));
    measure(&mut h, "scroll tree (wheel)", |h, i| {
        h.hover_at(egui::pos2(300.0, 200.0));
        wheel(h, if i % 40 < 20 { -1.0 } else { 1.0 });
    });
    measure(&mut h, "hover treemap", |h, i| h.hover_at(tiles[i % tiles.len()]));
    h.state_mut().loaded.as_mut().unwrap().view.highlight_ext = Some(0);
    measure(&mut h, "hover treemap + type shown", |h, i| h.hover_at(tiles[i % tiles.len()]));
}

/// Two temp folders stand in for drives so the test does not depend on the machine.
fn fake_drives(h: &mut Harness<'_, App>, roots: &[&Path]) {
    // The list that is being read for the start of the app must not replace these.
    h.state_mut().drives_task = None;
    h.state_mut().drives = roots
        .iter()
        .map(|r| DriveInfo { root: r.to_path_buf(), filesystem: "NTFS".into(), total: 10_000_000, free: 1_000_000 })
        .collect();
    h.run_steps(2);
}

#[test]
fn multiple_drives_can_be_ticked_and_scanned_together() {
    let (a, b) = (fixture(), fixture());
    fs::write(b.root.join("extra.iso"), vec![0u8; 500_000]).unwrap();
    let mut h = Harness::builder()
        .with_size(egui::vec2(1200.0, 800.0))
        .with_step_dt(1.0 / 60.0)
        .with_accessibility_check(false)
        .allow_missing_glyphs()
        .build_eframe(|cc| app(cc, Vec::new(), Method::Walk));
    fake_drives(&mut h, &[&a.root, &b.root]);

    // Nothing ticked: the multi-drive button is disabled.
    h.get_by_label("Scan selected drives").click();
    h.run_steps(2);
    assert!(h.state().scan.is_none());

    // The drive button and the checkbox both select a drive, and neither starts a scan.
    h.get_by_label(&drive_label(&a.root)).click();
    h.run_steps(2);
    assert_eq!(h.state().selected_drives.len(), 1);
    h.get_by_label(&drive_label(&a.root)).click();
    h.run_steps(2);
    assert!(h.state().selected_drives.is_empty(), "clicking again deselects");
    for checkbox in h.get_all_by_role(egui::accesskit::Role::CheckBox) {
        checkbox.click();
    }
    h.run_steps(2);
    assert_eq!(h.state().selected_drives.len(), 2);
    assert!(h.state().scan.is_none());
    h.get_by_label("Scan 2 selected drives").click();
    h.step();
    wait(&mut h, "multi-drive scan", scanned);

    let app = h.state();
    let t = tree(app);
    let root = t.node(t.root());
    assert_eq!(root.size, 2_500_000);
    assert_eq!(root.children.len(), 2);
    // Ticked drives are scanned in drive order. The tree shows each location by its full path
    // (temp folders can be 8.3 short names, e.g. RUNNER~1 on CI).
    let mut expected = vec![a.root.clone(), b.root.clone()];
    expected.sort();
    let shown: Vec<PathBuf> = expected.iter().map(|p| scan::normalize_root(p)).collect();
    assert_eq!(root.name(), format!("{} + {}", shown[0].display(), shown[1].display()));
    assert_eq!(app.loaded.as_ref().unwrap().targets, expected);
    // Each drive shows as its own top-level row, and paths below it stay absolute.
    let b_shown = scan::normalize_root(&b.root);
    h.get_by_label(&format!("📁 {}", b_shown.display()));
    let extra = node_named(app, "extra.iso");
    assert_eq!(t.path_of(extra).unwrap(), b_shown.join("extra.iso"));

    // Rescan repeats the same multi-drive scan.
    h.get_by_label("⟳ Rescan").click();
    h.step();
    assert!(h.state().scan.as_ref().is_some_and(|s| s.paths.len() == 2));
    wait(&mut h, "multi-drive rescan", |app| app.scan.is_none() && app.loaded.is_some());
}

#[test]
fn drives_menu_stays_open_while_ticking() {
    let (a, b) = (fixture(), fixture());
    let mut h = start(&a.root);
    fake_drives(&mut h, &[&a.root, &b.root]);
    h.get_by_label("💽 Drives").click();
    h.run_steps(2);
    let boxes = h.get_all_by_role(egui::accesskit::Role::CheckBox).count();
    assert_eq!(boxes, 2);
    let before = h.state().loaded.as_ref().unwrap().targets.clone();
    for i in 0..2 {
        h.get_all_by_role(egui::accesskit::Role::CheckBox).nth(i).unwrap().click();
        h.run_steps(2);
        assert_eq!(h.state().selected_drives.len(), i + 1);
        assert!(h.state().scan.is_none(), "ticking a drive must not scan");
    }
    // Still open: the checkboxes and scan buttons are still there.
    assert_eq!(h.get_all_by_role(egui::accesskit::Role::CheckBox).count(), 2);
    assert_eq!(h.state().loaded.as_ref().unwrap().targets, before);
    h.get_by_label("Scan 2 selected drives").click();
    h.step();
    assert!(h.state().scan.as_ref().is_some_and(|s| s.paths.len() == 2));
    wait(&mut h, "multi-drive scan from the menu", |app| app.scan.is_none() && app.loaded.is_some());
}

#[test]
fn scan_populates_tree_types_and_status() {
    let fx = fixture();
    let h = start(&fx.root);
    let app = h.state();
    assert_eq!(tree(app).node(tree(app).root()).size, 1_000_000);
    assert_eq!(tree(app).info.method, "walk");
    // Root is expanded: its children are listed; grandchildren are not.
    h.get_by_label("📁 alpha_dir");
    h.get_by_label("📄 small.txt");
    assert!(h.query_by_label("📄 big.bin").is_none());
    // File type list, largest first.
    h.get_by_label(".bin");
    h.get_by_label(".dat");
    // Status bar summary.
    let sizes = tree(app).node(tree(app).root()).sizes();
    assert!((1_000_000..1_100_000).contains(&sizes.on_disk), "{sizes:?}");
    h.get_by_label_contains(&format!("{} ({} on disk)  •  4 files  •  2 folders", format_size(1_000_000), format_size(sizes.on_disk)));
}

#[test]
fn clicking_rows_and_keyboard_navigation() {
    let fx = fixture();
    let mut h = start(&fx.root);
    h.get_by_label("📁 alpha_dir").click();
    h.step();
    let alpha = node_named(h.state(), "alpha_dir");
    assert_eq!(view(h.state()).selected, Some(alpha));

    h.key_press(Key::ArrowRight); // expand
    h.step();
    h.step();
    h.get_by_label("📄 big.bin");
    h.key_press(Key::ArrowDown); // first child: nested_dir (250 KB) < big.bin (600 KB) -> big.bin first
    h.step();
    h.step();
    assert_eq!(view(h.state()).selected, Some(node_named(h.state(), "big.bin")));
    h.key_press(Key::ArrowLeft); // file: go to parent
    h.step();
    h.key_press(Key::ArrowLeft); // collapse
    h.step();
    h.step();
    assert_eq!(view(h.state()).selected, Some(alpha));
    assert!(h.query_by_label("📄 big.bin").is_none());
}

#[test]
fn treemap_click_selects_and_reveals_in_tree() {
    let fx = fixture();
    let mut h = start(&fx.root);
    let nested = node_named(h.state(), "nested.dat");
    let pos = tile_center(&h, nested);
    click_at(&mut h, pos, PointerButton::Primary);
    assert_eq!(view(h.state()).selected, Some(nested));
    // Its folders were expanded so the row is visible.
    h.get_by_label("📄 nested.dat");
    let path = tree(h.state()).path_of(nested).unwrap();
    h.get_by_label(&path.display().to_string());
    h.get_by_label(&format!("({})", format_size(250_000)));
}

#[test]
fn treemap_double_click_zooms_and_toolbar_zooms_out() {
    let fx = fixture();
    let mut h = start(&fx.root);
    let nested = node_named(h.state(), "nested.dat");
    let nested_dir = node_named(h.state(), "nested_dir");
    let alpha = node_named(h.state(), "alpha_dir");
    let pos = tile_center(&h, nested);
    h.hover_at(pos);
    h.step();
    // Two clicks one frame (1/60 s) apart: inside egui's double-click window.
    for _ in 0..2 {
        h.event(Event::PointerButton { pos, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE });
        h.event(Event::PointerButton { pos, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE });
        h.step();
    }
    h.step();
    assert_eq!(view(h.state()).zoom, nested_dir, "double-clicking a file zooms to its folder");
    wait(&mut h, "zoomed render", |app| app.treemap.is_current());

    h.get_by_label("🔍 Zoom out").click();
    h.step();
    h.step();
    assert_eq!(view(h.state()).zoom, alpha);
    h.get_by_label("Reset").click();
    h.step();
    h.step();
    assert_eq!(view(h.state()).zoom, tree(h.state()).root());
}

#[test]
fn context_menu_copy_path() {
    let fx = fixture();
    let mut h = start(&fx.root);
    h.get_by_label("📄 small.txt").click_secondary();
    h.step();
    h.step();
    h.get_by_label("Copy path").click();
    h.step();
    h.step();
    let msg = h.state().message.as_ref().map(|m| m.text.clone()).unwrap_or_default();
    assert!(msg.starts_with("Copied") && msg.ends_with("small.txt"), "{msg}");
    // The menu also offers deletion and closes after a choice.
    assert!(h.query_by_label(&format!("Move to {TRASH}…")).is_none());
}

/// A file dialog that is still open, as it is outside Windows while the window goes on.
fn open_file_dialog(h: &mut Harness<'_, App>, purpose: Purpose) -> mpsc::Sender<Option<PathBuf>> {
    let (tx, task) = Task::played();
    h.state_mut().dialog = Some(OpenDialog { purpose, task });
    h.run_steps(2);
    tx
}

#[test]
fn the_window_waits_for_an_open_file_dialog() {
    let fx = fixture();
    let mut h = idle_harness();
    assert!(!is_disabled(h.get_by_label("↔ Compare…")));

    // Canceled: the window can be used again, and nothing has happened.
    let tx = open_file_dialog(&mut h, Purpose::Scan);
    assert!(is_disabled(h.get_by_label("↔ Compare…")));
    tx.send(None).unwrap();
    h.run_steps(2);
    assert!(h.state().dialog.is_none() && h.state().scan.is_none() && h.state().loaded.is_none());
    assert!(!is_disabled(h.get_by_label("↔ Compare…")));

    // A folder for one side of the Compare dialog.
    h.get_by_label("↔ Compare…").click();
    h.run_steps(4);
    let tx = open_file_dialog(&mut h, Purpose::Compare(Side::Right));
    assert!(is_disabled(h.get_by_label("Cancel")));
    tx.send(Some(fx.root.clone())).unwrap();
    h.run_steps(2);
    assert_eq!(h.state().compare_dialog.as_ref().unwrap().right, fx.root.display().to_string());
    h.get_by_label("Cancel").click();
    h.run_steps(2);

    // A folder to scan, then a file to export that to.
    let tx = open_file_dialog(&mut h, Purpose::Scan);
    tx.send(Some(fx.root.clone())).unwrap();
    wait(&mut h, "the scan of the chosen folder", scanned);
    let file = fx.root.join("export.csv");
    let tx = open_file_dialog(&mut h, Purpose::Export(ExportFormat::Csv));
    tx.send(Some(file.clone())).unwrap();
    wait(&mut h, "the export", |app| app.dialog.is_none() && app.jobs.is_empty());
    assert!(fs::read_to_string(file).unwrap().contains("nested.dat"));

    // A dialog that ends without an answer doesn't lock the window for good.
    drop(open_file_dialog(&mut h, Purpose::Scan));
    h.run_steps(2);
    assert!(h.state().dialog.is_none());
}

#[test]
fn extension_row_toggles_treemap_highlight() {
    let fx = fixture();
    let mut h = start(&fx.root);
    let bin = ext_named(h.state(), "bin");
    h.get_by_label(".bin").click();
    h.step();
    h.step();
    assert_eq!(view(h.state()).highlight_ext, Some(bin));
    wait(&mut h, "highlighted treemap", |app| app.treemap.shown_highlight() == Some(Some(bin)));
    h.get_by_label("Clear highlight").click();
    h.step();
    h.step();
    assert_eq!(view(h.state()).highlight_ext, None);
    wait(&mut h, "plain treemap", |app| app.treemap.shown_highlight() == Some(None));
}

#[test]
fn delete_key_opens_confirmation_and_cancel_keeps_file() {
    let fx = fixture();
    let mut h = start(&fx.root);
    h.get_by_label("📄 small.txt").click();
    h.step();
    h.key_press(Key::Delete);
    h.step();
    h.step();
    assert!(h.state().confirm_delete.is_some());
    h.get_by_label(&format!("Move to {TRASH}?"));
    h.get_by_label("Cancel").click();
    h.step();
    h.step();
    assert!(h.state().confirm_delete.is_none());
    assert!(fx.root.join("small.txt").exists());
}

/// Otherwise Enter would open the file that is about to be deleted.
#[test]
fn keys_do_not_reach_the_tree_behind_a_dialog_or_menu() {
    let fx = fixture();
    let mut h = start(&fx.root);
    let press_all = |h: &mut Harness<'_, App>| {
        let before = (view(h.state()).selected, view(h.state()).expanded.clone());
        for key in [Key::Enter, Key::ArrowDown, Key::ArrowRight, Key::End] {
            h.key_press(key);
            h.run_steps(2);
            assert_eq!((view(h.state()).selected, view(h.state()).expanded.clone()), before, "{key:?}");
        }
    };
    h.get_by_label("📁 alpha_dir").click();
    h.step();
    // Also in the very first frame that shows the dialog.
    h.key_press(Key::Delete);
    h.step();
    assert!(h.state().confirm_delete.is_some());
    press_all(&mut h);
    assert!(h.state().confirm_delete.is_some(), "no key but Escape answers the question");
    h.key_press(Key::Escape);
    h.run_steps(2);
    assert!(h.state().confirm_delete.is_none());

    h.get_by_label("↔ Compare…").click();
    h.run_steps(4);
    press_all(&mut h);
    h.get_by_label("Cancel").click();
    h.run_steps(2);

    h.get_by_label("📁 alpha_dir").click_secondary();
    h.run_steps(2);
    h.get_by_label("Copy path");
    press_all(&mut h);
    h.key_press(Key::Escape);
    h.run_steps(2);

    // And then they work again.
    h.key_press(Key::ArrowRight);
    h.run_steps(2);
    assert!(view(h.state()).expanded.contains(&node_named(h.state(), "alpha_dir")));
}

#[test]
fn a_whole_drive_cannot_be_deleted_with_the_delete_key() {
    use crate::model::{Entry, flags};
    let drive = if cfg!(windows) { "D:\\" } else { "/" };
    let mut t = Tree::virtual_root("both");
    let root = t.root();
    let entry = |name: &str, size: u64, flags| Entry { name: name.into(), sizes: size.into(), flags };
    let first = t.add_listing(root, false, [entry(drive, 0, flags::DIR), entry("<Orphaned>", 0, flags::DIR | flags::NO_PATH)]);
    let file = t.add_listing(first, false, [entry("a.txt", 5, 0)]);
    t.settle();
    t.sort_exts();
    let orphaned = NodeId(first.0 + 1);
    let mut h = start_with_tree(t);
    for (id, asks) in [(root, false), (first, false), (orphaned, false), (file, true)] {
        let shown = tree_of(&h);
        h.state_mut().loaded.as_mut().unwrap().view.reveal(&shown, id);
        drop(shown);
        h.step();
        h.key_press(Key::Delete);
        h.run_steps(2);
        assert_eq!(h.state().confirm_delete, asks.then_some(id), "{:?}", tree(h.state()).node(id).name());
    }
}

/// The tree on screen, held on to.
fn tree_of(h: &Harness<'_, App>) -> Arc<Tree> {
    h.state().loaded.as_ref().unwrap().tree.clone()
}

#[test]
fn drives_are_read_again_when_the_window_gets_the_focus() {
    let fx = fixture();
    let mut h = idle_harness();
    wait(&mut h, "the list of drives", |app| app.drives_task.is_none());
    let real: Vec<PathBuf> = h.state().drives.iter().map(|d| d.root.clone()).collect();
    assert!(!real.is_empty());

    // As if this one had been unplugged, and the others plugged in, since the list was read.
    fake_drives(&mut h, &[&fx.root]);
    h.state_mut().selected_drives.insert(fx.root.clone());
    h.run_steps(3);
    assert_eq!(h.state().drives.len(), 1, "nothing has asked for a new list");
    h.event(Event::WindowFocused(true));
    h.step();
    wait(&mut h, "the new list of drives", |app| app.drives_task.is_none());
    assert_eq!(h.state().drives.iter().map(|d| d.root.clone()).collect::<Vec<_>>(), real);
    assert!(h.state().selected_drives.is_empty(), "a drive that has gone can't be scanned");
}

/// A long path must not push the message and the rest of the bar out of the window.
#[test]
fn the_status_bar_keeps_a_long_path_short() {
    use crate::model::{Entry, flags};
    let entry = |name: String, size: u64, flags| Entry { name, sizes: size.into(), flags };
    let mut t = Tree::new(if cfg!(windows) { "D:\\data" } else { "/data" });
    let mut at = t.root();
    for i in 0..12 {
        at = t.add_listing(at, false, [entry(format!("a folder with a long name, number {i}"), 0, flags::DIR)]);
    }
    let file = t.add_listing(at, false, [entry("file.bin".into(), 5_000, 0)]);
    t.settle();
    t.sort_exts();
    let mut h = start_with_tree(t);
    h.set_size(egui::vec2(1000.0, 600.0));
    let shown = tree_of(&h);
    h.state_mut().loaded.as_mut().unwrap().view.reveal(&shown, file);
    let path = shown.path_of(file).unwrap().display().to_string();
    drop(shown);
    for message in ["Copied".to_string(), format!("Copied {path}")] {
        h.state_mut().info(message.clone());
        h.run_steps(3);
        let user = if h.state().elevated { "Administrator" } else { "Standard user" };
        let user = if cfg!(windows) || !h.state().elevated { user } else { "root" };
        // From left to right, each one ends before the next begins, and all are in the window.
        let mut end = 0.0;
        for label in [&path, "(4.88 KiB)", &message, user] {
            let rect = h.get_by_label(label).rect();
            assert!(rect.left() >= end && rect.width() > 5.0, "{label:?} is at {rect:?}, after {end}");
            end = rect.right();
        }
        assert!(end <= 1000.0, "the bar ends at {end}");
    }
}

/// Gives the app a turn the way eframe does while the window is minimized: there is no frame.
fn turn_while_minimized(h: &mut Harness<'_, App>) {
    let mut input = egui::RawInput::default();
    input.viewports.entry(egui::ViewportId::ROOT).or_default().minimized = Some(true);
    let ctx = h.ctx.clone();
    let app = h.state_mut();
    let _ = ctx.run_logic(&input, |ctx| eframe::App::logic(app, ctx, &mut eframe::Frame::_new_kittest()));
}

#[test]
fn a_scan_goes_on_while_the_window_is_minimized() {
    let mut h = idle_harness();
    let (tx, _progress) = played_scan(&mut h, "D:\\");
    found_root(&tx, "D:\\");
    found_listing(&tx, 0, 1, vec![dir_entry("Videos"), file_entry("a.txt", 5)]);
    turn_while_minimized(&mut h);
    assert_eq!(tree(h.state()).node(tree(h.state()).root()).size, 5);
    found_listing(&tx, 1, 2, vec![file_entry("b.mp4", 90)]);
    let _ = tx.send(ScanMessage::Finished(Ok(())));
    turn_while_minimized(&mut h);
    assert!(h.state().scan.is_none(), "the scan is over");
    assert_eq!(tree(h.state()).node(tree(h.state()).root()).size, 95);
    h.run_steps(3);
    h.get_by_label("📁 Videos");
}

#[test]
fn a_task_says_when_it_is_done_and_when_it_crashed() {
    let ctx = egui::Context::default();
    let end = |task: Task<u32>| {
        let start = Instant::now();
        loop {
            if let Some(result) = task.poll() {
                return result;
            }
            assert!(start.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    assert_eq!(end(Task::spawn("fine", &ctx, || 5).unwrap()), Ok(5));
    assert_eq!(end(Task::spawn("crash", &ctx, || panic!("meant to happen")).unwrap()), Err(super::task::Crashed));
}

/// Moving a mounted disk to the trash would copy everything on it and then erase it.
#[cfg(target_os = "linux")]
#[test]
fn a_folder_with_a_mount_in_it_cannot_be_deleted() {
    use crate::model::flags;
    let mut h = idle_harness();
    let mut t = Tree::new("/");
    // `/dev/pts` is mounted on every system. (Never apply `Action::Delete` here.)
    let dev = t.add_child(t.root(), "dev", 0, flags::DIR);
    let pts = t.add_child(dev, "pts", 0, flags::LINK);
    let null = t.add_child(dev, "null", 1, 0);
    t.finalize();
    h.state_mut().set_tree(t, vec![PathBuf::from("/")]);
    h.run_steps(2);
    let ctx = h.ctx.clone();
    for id in [pts, dev] {
        h.state_mut().apply(Action::AskDelete(id), &ctx);
        assert!(h.state().confirm_delete.is_none());
        assert!(h.state_mut().message.take().is_some_and(|m| m.error && m.text.contains("is mounted there")));
        assert!(h.state().has_mounts(id));
    }
    h.state_mut().apply(Action::AskDelete(null), &ctx);
    assert_eq!(h.state().confirm_delete, Some(null));
}

#[test]
fn completed_delete_and_rescan_update_tree_and_treemap() {
    let fx = fixture();
    let mut h = start(&fx.root);
    let big = node_named(h.state(), "big.bin");
    let alpha = node_named(h.state(), "alpha_dir");

    // A finished Recycle Bin job removes the node and re-renders.
    let path = tree(h.state()).path_of(big).unwrap();
    let epoch = h.state().epoch;
    assert!(h.state_mut().finish_job(JobKind::Delete { epoch, node: big }, &path, &Ok(())));
    assert_eq!(tree(h.state()).node(tree(h.state()).root()).size, 400_000);
    assert!(!h.state().treemap.is_current());
    wait(&mut h, "re-render after delete", |app| app.treemap.is_current());
    assert!(h.state().treemap.tile_center(tree(h.state()), big).is_none());

    // Rescan of a folder picks up changes on disk.
    fs::write(fx.root.join("alpha_dir").join("fresh.iso"), vec![1u8; 70_000]).unwrap();
    let ctx = h.ctx.clone();
    h.state_mut().apply(Action::Rescan(alpha), &ctx);
    assert!(h.state().scan.is_some() && view(h.state()).scanning, "it runs as a scan, on screen");
    wait(&mut h, "rescan", scanned);
    let t = tree(h.state());
    // big.bin still exists on disk (only the job result was simulated), so it reappears.
    assert_eq!(t.node(alpha).size, 600_000 + 250_000 + 70_000);
    assert_eq!(t.node(t.root()).size, 1_070_000);
    assert!(!view(h.state()).scanning && t.preorder(t.root(), None).all(|(id, _)| !t.node(id).is_pending()));
    // (The path as the tree has it: a temporary folder can go by a short name as well.)
    let rescanned = format!("Rescanned {}", t.path_of(alpha).unwrap().display());
    assert_eq!(h.state().message.as_ref().map(|m| m.text.as_str()), Some(rescanned.as_str()));

    // While a delete or an export is still running, a rescan has to wait.
    let _export = played_job(&mut h, JobKind::Export, fx.root.join("export.csv"));
    h.state_mut().apply(Action::Rescan(alpha), &ctx);
    assert!(h.state().scan.is_none());
    assert!(h.state().message.as_ref().is_some_and(|m| m.text.starts_with("Rescanning has to wait")));
    h.state_mut().jobs.clear();

    // Rescanning the top folder is a scan of everything, into a new tree.
    fs::write(fx.root.join("top.iso"), vec![1u8; 5_000]).unwrap();
    let (epoch, root) = (h.state().epoch, tree(h.state()).root());
    h.state_mut().apply(Action::Rescan(root), &ctx);
    wait(&mut h, "rescan of everything", scanned);
    assert_eq!(h.state().epoch, epoch + 1);
    assert_eq!(tree(h.state()).node(tree(h.state()).root()).size, 1_075_000);
    assert!(h.state().message.as_ref().is_some_and(|m| m.text.starts_with("Scanned 6 files")));
}

fn compared(app: &App) -> &Compared {
    app.compared.as_ref().expect("a comparison on screen")
}

/// The node of the comparison at `rel` (a path relative to the compared roots).
fn diff_node(app: &App, rel: &str) -> NodeId {
    let d = &compared(app).diff;
    d.tree
        .preorder(d.tree.root(), None)
        .map(|(id, _)| id)
        .find(|&id| d.relative_path(id).is_some_and(|p| p == Path::new(rel)))
        .unwrap_or_else(|| panic!("{rel} not in the comparison"))
}

/// Two fixtures where small.txt is larger on the right, tiny.log is only on the left and
/// extra.iso only on the right.
fn differing_fixtures() -> (Fixture, Fixture) {
    let (a, b) = (fixture(), fixture());
    fs::write(b.root.join("small.txt"), vec![0u8; 150_000]).unwrap();
    fs::remove_file(b.root.join("tiny.log")).unwrap();
    fs::write(b.root.join("extra.iso"), vec![0u8; 500_000]).unwrap();
    (a, b)
}

fn idle_harness() -> Harness<'static, App> {
    Harness::builder()
        .with_size(egui::vec2(1200.0, 800.0))
        .with_step_dt(1.0 / 60.0)
        .with_accessibility_check(false)
        .allow_missing_glyphs()
        .build_eframe(|cc| app(cc, Vec::new(), Method::Walk))
}

/// The summary panel's button for a kind of difference (the table shows the same words).
fn summary_button<'a>(h: &'a Harness<'_, App>, label: &'a str) -> egui_kittest::Node<'a> {
    h.get_by(move |n| n.role() == egui::accesskit::Role::Button && n.label().as_deref() == Some(label))
}

fn is_disabled(node: egui_kittest::Node<'_>) -> bool {
    use egui_kittest::kittest::NodeT;
    node.accesskit_node().is_disabled()
}

#[test]
fn compare_two_folders_from_the_dialog() {
    let (a, b) = differing_fixtures();
    let mut h = idle_harness();
    fake_drives(&mut h, &[&a.root, &b.root]);

    // The dialog suggests the first two drives.
    h.get_by_label("↔ Compare…").click();
    // The dialog's grid is laid out invisibly in its first frame.
    h.run_steps(4);
    let dialog = h.state().compare_dialog.as_ref().expect("dialog open");
    assert_eq!(dialog.left, a.root.display().to_string());
    assert_eq!(dialog.right, b.root.display().to_string());
    wait_until_comparable(&mut h);
    h.get_by_label("Compare").click();
    h.step();
    assert!(h.state().compare_job.is_some());
    assert!(h.state().compare_dialog.is_none());
    wait(&mut h, "comparison", |app| app.compared.is_some() && app.treemap.is_current());

    let app = h.state();
    let d = &compared(app).diff;
    assert_eq!(d.changes(), 3);
    assert_eq!((d.left.size, d.right.size), (1_000_000, 1_500_000));
    assert!(app.message.as_ref().is_some_and(|m| m.text.starts_with("Found 3 differences")));
    h.get_by_label_contains("  •  3 differences  •  ");
    h.get_by_label("Right is 488 KiB larger");

    // Differences are listed; identical items only on request.
    h.get_by_label("📄 extra.iso");
    h.get_by_label("📄 small.txt");
    h.get_by_label("📄 tiny.log");
    h.get_by_label("+29.3 KiB");
    assert!(h.query_by_label("📁 alpha_dir").is_none());
    h.get_by_label("Show identical items in the table").click();
    h.run_steps(2);
    h.get_by_label("📁 alpha_dir");
    assert!(compared(h.state()).show_identical);

    // A kind of difference in the summary highlights its tiles.
    summary_button(&h, "Only in right").click();
    h.run_steps(2);
    let only_right = crate::diff::Status::OnlyRight.index() as u32;
    assert_eq!(compared(h.state()).view.highlight_ext, Some(only_right));
    wait(&mut h, "highlighted treemap", |app| app.treemap.shown_highlight() == Some(Some(only_right)));
    assert!(is_disabled(summary_button(&h, "Same size")), "identical items have no tiles");

    // Clicking a tile selects the item and the status bar shows both sizes.
    let extra = diff_node(h.state(), "extra.iso");
    let pos = h.state().treemap.tile_center(&compared(h.state()).diff.tree, extra).expect("extra.iso tile");
    click_at(&mut h, pos, PointerButton::Primary);
    assert_eq!(compared(h.state()).view.selected, Some(extra));
    h.get_by_label("extra.iso");
    h.get_by_label(&format!("(left —, right {})", format_size(500_000)));

    // The right-click menu works per side: extra.iso is only on the right.
    h.get_by_label("📄 extra.iso").click_secondary();
    h.run_steps(2);
    assert!(is_disabled(h.get_by_label(&format!("Reveal left in {FILE_MANAGER}"))));
    h.get_by_label("Copy right path").click();
    h.run_steps(2);
    let msg = h.state().message.as_ref().map(|m| m.text.clone()).unwrap_or_default();
    let expected = scan::normalize_root(&b.root).join("extra.iso");
    assert_eq!(msg, format!("Copied {}", expected.display()));

    // Rescan compares the same two locations again.
    fs::write(a.root.join("tiny.log"), vec![0u8; 10]).unwrap();
    h.get_by_label("⟳ Rescan").click();
    h.step();
    assert!(h.state().compare_job.as_ref().is_some_and(|j| j.paths == [a.root.clone(), b.root.clone()]));
    wait(&mut h, "second comparison", |app| app.compared.is_some());
    let tiny = diff_node(h.state(), "tiny.log");
    assert_eq!(compared(h.state()).diff.entry(tiny).left, 10);

    // Scanning a single location replaces the comparison.
    h.state_mut().selected_drives.insert(a.root.clone());
    h.get_by_label("💽 Drives").click();
    h.run_steps(2);
    h.get_by_label("Scan 1 selected drive").click();
    h.step();
    wait(&mut h, "single scan", |app| app.scan.is_none() && app.loaded.is_some());
    assert!(h.state().compared.is_none());
}

/// Waits until the Compare dialog says `text` about the two locations.
fn wait_for_label(h: &mut Harness<'_, App>, text: &str) {
    let start = Instant::now();
    while h.query_by_label(text).is_none() {
        assert!(start.elapsed() < Duration::from_secs(30), "the dialog never said {text:?}");
        h.step();
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Waits until the Compare dialog has found nothing wrong with the two locations.
fn wait_until_comparable(h: &mut Harness<'_, App>) {
    let start = Instant::now();
    while is_disabled(h.get_by_label("Compare")) {
        assert!(start.elapsed() < Duration::from_secs(30), "the locations can't be compared");
        h.step();
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A server can take seconds to answer. The window goes on meanwhile, and what comes back for a
/// text that has changed since doesn't count.
#[test]
fn compare_dialog_does_not_wait_for_a_slow_location() {
    let (a, b) = differing_fixtures();
    let mut h = idle_harness();
    fake_drives(&mut h, &[&a.root, &b.root]);
    h.get_by_label("↔ Compare…").click();
    h.run_steps(4);
    wait_until_comparable(&mut h);
    // Once it is known, it isn't asked again for every frame.
    for _ in 0..20 {
        h.step();
        assert!(h.state().compare_dialog.as_ref().unwrap().check.task.is_none());
        std::thread::sleep(Duration::from_millis(20));
    }

    // Back from another program it is asked again. Until then the last answer counts, so that a
    // click on the button that also brings the window to the front isn't lost.
    h.event(Event::WindowFocused(true));
    h.run_steps(2);
    assert!(!is_disabled(h.get_by_label("Compare")));
    fs::remove_dir_all(&b.root).unwrap();
    h.event(Event::WindowFocused(true));
    wait_for_label(&mut h, "The right location isn't a drive, folder or saved scan.");

    let slow = "\\\\slow-server\\share".to_string();
    h.state_mut().compare_dialog.as_mut().unwrap().right = slow;
    h.step();
    let (answer, task) = Task::played();
    h.state_mut().compare_dialog.as_mut().unwrap().check.task = Some(task);
    h.run_steps(10);
    h.get_by_label("Checking the locations…");
    assert!(is_disabled(h.get_by_label("Compare")));

    // The user gives up on that one. Its answer, when it comes, is about another text.
    h.state_mut().compare_dialog.as_mut().unwrap().right = a.root.join("missing").display().to_string();
    h.step();
    let _ = answer.send(Ok(()));
    h.run_steps(2);
    assert!(is_disabled(h.get_by_label("Compare")));
    wait_for_label(&mut h, "The right location isn't a drive, folder or saved scan.");
}

#[test]
fn compare_dialog_checks_the_locations() {
    let (a, _) = differing_fixtures();
    let mut h = idle_harness();
    fake_drives(&mut h, &[&a.root]);
    h.get_by_label("↔ Compare two drives or folders…").click();
    h.run_steps(4);
    // One drive: the right side is left for the user to choose.
    assert_eq!(h.state().compare_dialog.as_ref().unwrap().right, "");
    h.get_by_label("Choose a drive, folder or saved scan for both sides.");
    assert!(is_disabled(h.get_by_label("Compare")));

    let same = a.root.join("alpha_dir").display().to_string();
    let dialog = h.state_mut().compare_dialog.as_mut().unwrap();
    dialog.left = same.clone();
    // The same folder, written differently.
    dialog.right = format!("{}{}", if IGNORES_CASE { same.to_uppercase() } else { same.clone() }, std::path::MAIN_SEPARATOR);
    wait_for_label(&mut h, "Choose two different locations.");
    h.get_by_label("Compare").click();
    h.run_steps(2);
    assert!(h.state().compare_job.is_none(), "nothing to compare");

    h.state_mut().compare_dialog.as_mut().unwrap().right = a.root.join("missing").display().to_string();
    wait_for_label(&mut h, "The right location isn't a drive, folder or saved scan.");

    h.state_mut().compare_dialog.as_mut().unwrap().right = a.root.display().to_string();
    h.run_steps(2);
    h.get_by_label("⇄ Swap sides").click();
    h.run_steps(2);
    wait_until_comparable(&mut h);
    let dialog = h.state().compare_dialog.as_ref().unwrap();
    assert_eq!((dialog.left.as_str(), dialog.right.as_str()), (a.root.display().to_string().as_str(), same.as_str()));
    assert!(!is_disabled(h.get_by_label("Compare")));

    // Clicking next to the dialog keeps it; Escape closes it.
    click_at(&mut h, egui::pos2(5.0, 790.0), PointerButton::Primary);
    assert!(h.state().compare_dialog.is_some());
    h.key_press(Key::Escape);
    h.run_steps(2);
    assert!(h.state().compare_dialog.is_none());
    h.get_by_label("↔ Compare…").click();
    h.run_steps(4);
    h.get_by_label("Cancel").click();
    h.run_steps(2);
    assert!(h.state().compare_dialog.is_none());
}

#[test]
fn a_failed_comparison_is_reported() {
    let (a, _) = differing_fixtures();
    let mut h = idle_harness();
    let ctx = h.ctx.clone();
    h.state_mut().apply(Action::Compare(a.root.clone(), a.root.join("missing")), &ctx);
    wait(&mut h, "failed comparison", |app| app.compare_job.is_none());
    let msg = h.state().message.as_ref().unwrap();
    assert!(msg.error && msg.text.starts_with("Comparison failed: could not scan"), "{}", msg.text);
    assert!(h.state().compared.is_none());
    h.get_by_label("↔ Compare two drives or folders…");
}

/// Renders the comparison view and the Compare dialog (see `render_layout`).
#[test]
#[ignore]
fn render_compare() {
    let Some(out) = std::env::var_os("DIRSTAT_SNAPSHOT_DIR").map(PathBuf::from) else { return };
    let (a, b) = differing_fixtures();
    for i in 0..40 {
        fs::write(b.root.join("alpha_dir").join(format!("added-{i}.dat")), vec![0u8; 5_000 + i * 3_000]).unwrap();
    }
    let mut h = Harness::builder()
        .with_size(egui::vec2(1280.0, 840.0))
        .with_step_dt(1.0 / 60.0)
        .with_accessibility_check(false)
        .wgpu()
        .build_eframe(|cc| {
            // System fonts for the icons, like the real window.
            cc.egui_ctx.add_font_provider(std::sync::Arc::new(egui_system_font_provider::SystemFontProvider::new()));
            app(cc, Vec::new(), Method::Walk)
        });
    fake_drives(&mut h, &[&a.root, &b.root]);
    h.get_by_label("↔ Compare…").click();
    h.run_steps(4);
    h.render().unwrap().save(out.join("compare-dialog.png")).unwrap();
    wait_until_comparable(&mut h);
    h.get_by_label("Compare").click();
    h.step();
    wait(&mut h, "comparison", |app| app.compared.is_some() && app.treemap.is_current());
    let alpha = diff_node(h.state(), "alpha_dir");
    let ctx = h.ctx.clone();
    h.state_mut().apply(Action::Toggle(alpha), &ctx);
    h.run_steps(3);
    h.render().unwrap().save(out.join("compare-view.png")).unwrap();
}

/// Starts a scan whose findings the test sends by hand, so each stage can be looked at.
fn played_scan(h: &mut Harness<'_, App>, path: &str) -> (mpsc::Sender<ScanMessage>, Arc<Progress>) {
    let (tx, rx) = mpsc::channel();
    let progress = Arc::new(Progress::new());
    h.state_mut().show_scan(vec![PathBuf::from(path)], progress.clone(), rx);
    h.step();
    (tx, progress)
}

fn found(tx: &mpsc::Sender<ScanMessage>, event: scan::Event) {
    tx.send(ScanMessage::Found(event)).unwrap();
}

fn found_root(tx: &mpsc::Sender<ScanMessage>, path: &str) {
    found(tx, scan::Event::Root { part: 0, path: path.into(), key: 0 });
}

fn found_listing(tx: &mpsc::Sender<ScanMessage>, dir: u32, first_subdir: u32, entries: Vec<crate::model::Entry>) {
    found(tx, scan::Event::Listing(scan::Listing { dir, first_subdir, unreadable: false, entries }));
}

fn file_entry(name: &str, size: u64) -> crate::model::Entry {
    crate::model::Entry { name: name.into(), sizes: size.into(), flags: 0 }
}

fn dir_entry(name: &str) -> crate::model::Entry {
    crate::model::Entry { name: name.into(), sizes: 0.into(), flags: crate::model::flags::DIR }
}

fn finish_scan(tx: &mpsc::Sender<ScanMessage>, result: anyhow::Result<()>) {
    if result.is_ok() {
        let info = crate::model::ScanInfo { method: "walk", elapsed: Duration::from_millis(1500), ..Default::default() };
        found(tx, scan::Event::Done { part: 0, info });
    }
    tx.send(ScanMessage::Finished(result)).unwrap();
}

fn child_names(app: &App, id: NodeId) -> Vec<String> {
    tree(app).node(id).children.iter().map(|&c| tree(app).node(c).name().to_string()).collect()
}

#[test]
fn a_scan_shows_its_tree_while_it_runs() {
    let mut h = idle_harness();
    let (tx, _progress) = played_scan(&mut h, "X:\\data");
    // Nothing found yet: progress only.
    h.get_by_label("Scanning X:\\data");
    assert!(h.query_by_label("File types").is_none());

    // The top folder arrives: the tree, the file types and the treemap show it right away.
    found_root(&tx, "X:\\data");
    found_listing(&tx, 0, 1, vec![file_entry("notes.txt", 300_000), dir_entry("photos"), dir_entry("video"), file_entry("setup.exe", 200_000)]);
    wait(&mut h, "the top folder in the treemap", |app| app.treemap.is_current());
    h.get_by_label("File types");
    h.get_by_label(".txt");
    h.get_by_label("📄 notes.txt");
    h.get_by_label("📁 photos");
    let app = h.state();
    assert!(app.scan.is_some() && view(app).scanning);
    assert!(tree(app).node(node_named(app, "photos")).is_pending(), "found, but not read yet");
    assert_eq!(tree(app).node(tree(app).root()).size, 500_000);
    assert_eq!(child_names(app, tree(app).root()), ["notes.txt", "setup.exe", "photos", "video"]);
    // Progress stays on screen above the tree, and the totals say they aren't final.
    h.get_by_label("Scanning X:\\data");
    h.get_by_label("Cancel");
    h.get_by_label_contains(&format!("{0} ({0} on disk)  •  2 files  •  2 folders  •  so far", format_size(500_000)));

    // A folder further down fills up: it moves to the top, and gets its tile.
    found_listing(&tx, 2, 3, vec![file_entry("film.mkv", 900_000)]);
    h.run_steps(3);
    let app = h.state();
    assert_eq!(child_names(app, tree(app).root()), ["video", "notes.txt", "setup.exe", "photos"]);
    assert!(h.get_by_label("📁 video").rect().top() < h.get_by_label("📄 notes.txt").rect().top());
    let film = node_named(h.state(), "film.mkv");
    wait(&mut h, "the new file in the treemap", |app| app.treemap.is_current() && app.treemap.tile_center(tree(app), film).is_some());

    // The tree can be used meanwhile: clicking a tile selects the file and shows its row.
    let pos = tile_center(&h, film);
    click_at(&mut h, pos, PointerButton::Primary);
    assert_eq!(view(h.state()).selected, Some(film));
    h.get_by_label("📄 film.mkv");

    // But nothing can be deleted or rescanned until the scan has finished.
    h.get_by_label("📁 video").click_secondary();
    h.run_steps(2);
    assert!(!is_disabled(h.get_by_label("Copy path")));
    assert!(is_disabled(h.get_by_label(&format!("Move to {TRASH}…"))));
    assert!(is_disabled(h.get_by_label("Rescan this folder")));
    h.get_by_label("Select in tree").click();
    h.run_steps(2);
    h.key_press(Key::Delete);
    h.run_steps(2);
    assert!(h.state().confirm_delete.is_none());
    assert!(h.state().message.as_ref().is_some_and(|m| m.text.starts_with("Deleting and rescanning have to wait")));

    // The rest arrives and the scan ends: the same tree, now complete.
    found_listing(&tx, 1, 3, vec![file_entry("cat.jpg", 50_000)]);
    finish_scan(&tx, Ok(()));
    wait(&mut h, "the finished scan", scanned);
    let app = h.state();
    assert!(!view(app).scanning);
    assert!(!tree(app).node(node_named(app, "photos")).is_pending());
    assert_eq!(view(app).selected, Some(node_named(app, "video")), "the selection is kept");
    assert_eq!(tree(app).node(tree(app).root()).size, 1_450_000);
    assert_eq!(tree(app).info.method, "walk");
    let message = app.message.as_ref().map(|m| m.text.clone()).unwrap_or_default();
    assert!(message.starts_with("Scanned 4 files"), "{message}");
    assert!(h.query_by_label("Cancel").is_none());
    h.get_by_label_contains("4 files  •  2 folders  •  walk in 1.5 s");
    h.get_by_label("📁 video").click_secondary();
    h.run_steps(2);
    assert!(!is_disabled(h.get_by_label(&format!("Move to {TRASH}…"))));
}

#[test]
fn a_cancelled_or_failed_scan_takes_its_tree_away() {
    let mut h = idle_harness();
    let (tx, _progress) = played_scan(&mut h, "X:\\data");
    found_root(&tx, "X:\\data");
    found_listing(&tx, 0, 1, vec![file_entry("notes.txt", 300_000)]);
    wait(&mut h, "the top folder in the treemap", |app| app.treemap.is_current());
    h.get_by_label("📄 notes.txt");

    finish_scan(&tx, Err(Cancelled.into()));
    wait(&mut h, "the cancelled scan", |app| app.scan.is_none());
    assert!(h.state().loaded.is_none());
    assert!(h.state().message.as_ref().is_some_and(|m| m.text == "Scan cancelled" && !m.error));
    assert!(h.query_by_label("📄 notes.txt").is_none());
    h.get_by_label_contains("See where your disk space goes");

    let (tx, _progress) = played_scan(&mut h, "X:\\data");
    found_root(&tx, "X:\\data");
    found_listing(&tx, 0, 1, vec![file_entry("notes.txt", 300_000)]);
    h.run_steps(3);
    finish_scan(&tx, Err(anyhow::anyhow!("the drive went away")));
    wait(&mut h, "the failed scan", |app| app.scan.is_none());
    assert!(h.state().loaded.is_none());
    let message = h.state().message.as_ref().unwrap();
    assert!(message.error);
    assert_eq!(message.text, "Scan of X:\\data failed: the drive went away");
}

#[test]
fn the_highlighted_file_type_is_followed_while_a_scan_reorders_them() {
    let mut h = idle_harness();
    let (tx, _progress) = played_scan(&mut h, "X:\\data");
    found_root(&tx, "X:\\data");
    found_listing(&tx, 0, 1, vec![file_entry("a.txt", 10_000), file_entry("b.bin", 5_000)]);
    h.run_steps(3);
    h.get_by_label(".txt").click();
    h.run_steps(2);
    assert_eq!((largest_ext(h.state()), highlighted_ext(h.state())), ("txt", Some("txt")));

    // More .bin files than .txt now: the two types swap places.
    found_listing(&tx, 1, 1, vec![]);
    found(&tx, scan::Event::Listing(scan::Listing { dir: 0, first_subdir: 1, unreadable: false, entries: vec![file_entry("c.bin", 90_000)] }));
    finish_scan(&tx, Ok(()));
    wait(&mut h, "the finished scan", scanned);
    let app = h.state();
    assert_eq!((largest_ext(app), highlighted_ext(app)), ("bin", Some("txt")));
    assert_eq!(app.treemap.shown_highlight(), Some(Some(ext_named(app, "txt"))));
}

#[test]
fn the_highlighted_file_type_is_followed_when_a_delete_reorders_them() {
    let fx = fixture();
    let mut h = start(&fx.root);
    assert_eq!(largest_ext(h.state()), "bin");
    let dat = ext_named(h.state(), "dat");
    h.get_by_label(".dat").click();
    wait(&mut h, "the highlight", |app| app.treemap.shown_highlight() == Some(Some(dat)));

    // Without big.bin, .dat is the largest file type.
    let big = node_named(h.state(), "big.bin");
    let path = tree(h.state()).path_of(big).unwrap();
    let epoch = h.state().epoch;
    assert!(h.state_mut().finish_job(JobKind::Delete { epoch, node: big }, &path, &Ok(())));
    assert_eq!((largest_ext(h.state()), highlighted_ext(h.state())), ("dat", Some("dat")));
}

#[test]
fn the_highlighted_file_type_is_followed_when_a_rescan_reorders_them() {
    let mut h = idle_harness();
    played_tree(&mut h);
    h.get_by_label(".txt").click();
    h.run_steps(2);
    assert_eq!((largest_ext(h.state()), highlighted_ext(h.state())), ("mkv", Some("txt")));

    // Emptying the folder with the .mkv file makes .txt the largest type; cancelling undoes it.
    let video = node_named(h.state(), "video");
    let (tx, _progress) = played_rescan(&mut h, video);
    assert_eq!((largest_ext(h.state()), highlighted_ext(h.state())), ("txt", Some("txt")));
    finish_scan(&tx, Err(Cancelled.into()));
    wait(&mut h, "the cancelled rescan", |app| app.scan.is_none());
    assert_eq!((largest_ext(h.state()), highlighted_ext(h.state())), ("mkv", Some("txt")));
}

#[test]
fn a_change_waits_while_something_else_reads_the_tree() {
    let fx = fixture();
    let mut h = start(&fx.root);
    let (big, alpha) = (node_named(h.state(), "big.bin"), node_named(h.state(), "alpha_dir"));
    let path = tree(h.state()).path_of(big).unwrap();
    let on_screen = |app: &App| Arc::as_ptr(&app.loaded.as_ref().unwrap().tree);
    let shown = on_screen(h.state());

    // A delete finishes while the tree is being read, as the treemap or an export does.
    let reader = h.state().loaded.as_ref().unwrap().tree.clone();
    let epoch = h.state().epoch;
    played_job(&mut h, JobKind::Delete { epoch, node: big }, path).send(Ok(())).unwrap();
    h.run_steps(3);
    assert!(tree(h.state()).is_reachable(big), "not yet");
    assert_eq!(h.state().jobs.len(), 1, "still at it");
    drop(reader);
    h.run_steps(1);
    assert!(!tree(h.state()).is_reachable(big));
    assert!(h.state().jobs.is_empty());
    assert!(h.state().message.as_ref().is_some_and(|m| m.text.starts_with("Moved ")));
    assert_eq!(on_screen(h.state()), shown, "the same tree, not a changed copy");

    // And so does the start of a rescan.
    wait(&mut h, "the treemap without the file", |app| app.treemap.is_current());
    let reader = h.state().loaded.as_ref().unwrap().tree.clone();
    let ctx = h.ctx.clone();
    h.state_mut().apply(Action::Rescan(alpha), &ctx);
    h.run_steps(3);
    assert!(h.state().scan.is_none() && !tree(h.state()).node(alpha).is_pending());
    drop(reader);
    h.run_steps(1);
    assert!(h.state().scan.is_some());
    wait(&mut h, "the rescan", scanned);
    assert_eq!(tree(h.state()).node(alpha).size, 850_000);
    assert_eq!(on_screen(h.state()), shown);

    // Cancelling one waits before it puts the folder back.
    let (tx, progress) = played_rescan(&mut h, alpha);
    let reader = h.state().loaded.as_ref().unwrap().tree.clone();
    progress.cancel.store(true, Ordering::Relaxed);
    finish_scan(&tx, Err(Cancelled.into()));
    h.run_steps(3);
    assert!(h.state().scan.is_some() && tree(h.state()).node(alpha).is_pending());
    drop(reader);
    wait(&mut h, "the cancelled rescan", |app| app.scan.is_none());
    assert_eq!(tree(h.state()).node(alpha).size, 850_000);
    assert_eq!(on_screen(h.state()), shown);
}

/// `online\film.mp4`, which takes up nothing on the disk, and `local.zip` and `notes.txt`, which do.
fn partly_online() -> Tree {
    let mut t = Tree::new("D:\\");
    let online = t.add_child(t.root(), "online", 0, flags::DIR);
    t.add_child(online, "film.mp4", Sizes { size: 900_000, on_disk: 0 }, 0);
    t.add_child(t.root(), "local.zip", Sizes { size: 500_000, on_disk: 200_704 }, 0);
    t.add_child(t.root(), "notes.txt", Sizes { size: 100_000, on_disk: 102_400 }, 0);
    t.finalize();
    t
}

#[test]
fn everything_goes_by_the_size_that_is_chosen() {
    let mut h = start_with_tree(partly_online());
    let root = tree(h.state()).root();
    let [film, local] = ["film.mp4", "local.zip"].map(|name| node_named(h.state(), name));
    assert_eq!(child_names(h.state(), root), ["online", "local.zip", "notes.txt"]);
    assert_eq!(largest_ext(h.state()), "mp4");
    let area = |h: &Harness<'_, App>, id| h.state().treemap.tile_rect(tree(h.state()), id).map(|r| r.area());
    let before = area(&h, local).unwrap();
    // Both sizes of everything are on screen, whichever counts.
    h.get_by_label_contains("1.43 MiB (296 KiB on disk)");
    h.get_by_label("196 KiB");

    // The list next to "Measure by:" has the two.
    h.get_all_by_role(egui::accesskit::Role::ComboBox).next().unwrap().click();
    h.run_steps(2);
    h.get_by_role_and_label(egui::accesskit::Role::Button, "On disk").click();
    h.run_steps(2);
    wait(&mut h, "the treemap by size on disk", |app| tree(app).measure() == Measure::Disk && app.treemap.is_current());
    assert_eq!(child_names(h.state(), root), ["local.zip", "notes.txt", "online"]);
    assert_eq!(largest_ext(h.state()), "zip");
    let shown = tree_of(&h);
    h.state_mut().loaded.as_mut().unwrap().view.reveal(&shown, local);
    drop(shown);
    h.run_steps(2);
    h.get_by_label("(196 KiB on disk)");
    assert!(area(&h, film).is_none(), "nothing on the disk, so nothing in the treemap");
    assert!(area(&h, local).unwrap() > 1.5 * before, "two thirds of it instead of a third");
    assert_eq!(h.get_all_by_label("On disk").count(), 2, "the file types follow too");
    h.get_by_label_contains("1.43 MiB (296 KiB on disk)");
}

#[test]
fn the_other_size_waits_until_nothing_reads_the_tree() {
    let mut h = start_with_tree(partly_online());
    let (ctx, online) = (h.ctx.clone(), node_named(h.state(), "online"));
    h.state_mut().apply(Action::Zoom(online), &ctx);
    wait(&mut h, "the zoomed treemap", |app| app.treemap.is_showing(online) && app.treemap.is_current());
    let reader = h.state().loaded.as_ref().unwrap().tree.clone();
    h.state_mut().apply(Action::MeasureBy(Measure::Disk), &ctx);
    h.run_steps(3);
    assert_eq!(tree(h.state()).measure(), Measure::Size);
    drop(reader);
    h.run_steps(2);
    assert_eq!(tree(h.state()).measure(), Measure::Disk);
    // The folder in the treemap has nothing to show by this size.
    assert_eq!(view(h.state()).zoom, tree(h.state()).root());
    h.state_mut().apply(Action::Zoom(online), &ctx);
    assert_eq!(view(h.state()).zoom, tree(h.state()).root());
}

#[test]
fn a_waiting_rescan_is_forgotten_when_another_tree_is_shown() {
    let fx = fixture();
    let mut h = start(&fx.root);
    let alpha = node_named(h.state(), "alpha_dir");
    let reader = h.state().loaded.as_ref().unwrap().tree.clone();
    let ctx = h.ctx.clone();
    h.state_mut().apply(Action::Rescan(alpha), &ctx);
    assert!(h.state().rescan_waiting.is_some());
    let root = fx.root.clone();
    h.state_mut().apply(Action::Scan(vec![root]), &ctx);
    drop(reader);
    wait(&mut h, "the new scan", scanned);
    h.run_steps(3);
    assert!(h.state().rescan_waiting.is_none() && h.state().scan.is_none());
    assert!(h.state().message.as_ref().is_some_and(|m| m.text.starts_with("Scanned ")));
}

/// A delete or an export that ends when the test says how.
fn played_job(h: &mut Harness<'_, App>, kind: JobKind, path: PathBuf) -> mpsc::Sender<Result<(), String>> {
    let (tx, task) = Task::played();
    h.state_mut().jobs.push(Job { kind, path, task, outcome: None });
    tx
}

#[test]
fn a_crashed_delete_or_export_is_over() {
    let fx = fixture();
    let mut h = start(&fx.root);
    let (big, alpha) = (node_named(h.state(), "big.bin"), node_named(h.state(), "alpha_dir"));
    let delete = JobKind::Delete { epoch: h.state().epoch, node: big };
    for (kind, message) in [
        (JobKind::Export, "Export to some.file failed: it stopped unexpectedly"),
        (delete, "Could not delete some.file: it stopped unexpectedly"),
    ] {
        // A thread that panics lets go of its end without having sent anything.
        drop(played_job(&mut h, kind, "some.file".into()));
        h.run_steps(1);
        let shown = h.state_mut().message.take().unwrap();
        assert_eq!((shown.text.as_str(), shown.error), (message, true));
        assert!(h.state().jobs.is_empty());
    }
    assert!(tree(h.state()).is_reachable(big));

    // So a folder can be rescanned again.
    let ctx = h.ctx.clone();
    h.state_mut().apply(Action::Rescan(alpha), &ctx);
    assert!(h.state().scan.is_some() || h.state().rescan_waiting.is_some());
    wait(&mut h, "the rescan", |app| scanned(app) && app.rescan_waiting.is_none());
    assert!(h.state().message.as_ref().is_some_and(|m| m.text.starts_with("Rescanned ")));
}

#[test]
fn a_result_for_an_earlier_tree_is_not_applied() {
    let fx = fixture();
    let mut h = start(&fx.root);
    let big = node_named(h.state(), "big.bin");
    let path = tree(h.state()).path_of(big).unwrap();
    let earlier = h.state().epoch - 1;
    assert!(h.state_mut().finish_job(JobKind::Delete { epoch: earlier, node: big }, &path, &Ok(())));
    assert!(tree(h.state()).is_reachable(big));
    assert_eq!(tree(h.state()).node(tree(h.state()).root()).size, 1_000_000);
}

#[test]
fn cancelling_drops_what_was_found_but_not_shown_yet() {
    let mut h = idle_harness();
    let (tx, progress) = played_scan(&mut h, "X:\\data");
    found_root(&tx, "X:\\data");
    found_listing(&tx, 0, 1, vec![file_entry("notes.txt", 300_000), dir_entry("photos")]);
    h.run_steps(3);
    h.get_by_label("Cancel").click();
    h.step();
    assert!(progress.is_cancelled());
    // Still waiting for the scan to stop: the tree stays, with the button saying so.
    h.run_steps(2);
    assert!(h.state().scan.is_some());
    h.get_by_label("Cancelling…");

    // Even a scan that got to its end before it noticed counts as cancelled.
    found_listing(&tx, 1, 2, vec![file_entry("cat.jpg", 50_000)]);
    finish_scan(&tx, Ok(()));
    h.run_steps(2);
    assert!(h.state().scan.is_none() && h.state().loaded.is_none());
    assert!(h.state().message.as_ref().is_some_and(|m| m.text == "Scan cancelled"));
}

/// A finished scan of `X:\data` on screen: `notes.txt`, `photos\cat.jpg` and `video\film.mkv`.
fn played_tree(h: &mut Harness<'_, App>) {
    let (tx, _progress) = played_scan(h, "X:\\data");
    found_root(&tx, "X:\\data");
    found_listing(&tx, 0, 1, vec![file_entry("notes.txt", 300_000), dir_entry("photos"), dir_entry("video")]);
    found_listing(&tx, 1, 3, vec![file_entry("cat.jpg", 50_000)]);
    found_listing(&tx, 2, 3, vec![file_entry("film.mkv", 900_000)]);
    finish_scan(&tx, Ok(()));
    wait(h, "the finished scan", scanned);
}

/// The folder `video` in it.
fn video_path() -> String {
    Path::new("X:\\data").join("video").display().to_string()
}

/// Starts reading folder `id` of the tree on screen again, with findings the test sends by hand.
fn played_rescan(h: &mut Harness<'_, App>, id: NodeId) -> (mpsc::Sender<ScanMessage>, Arc<Progress>) {
    let (tx, rx) = mpsc::channel();
    let progress = Arc::new(Progress::new());
    let path = tree(h.state()).path_of(id).unwrap();
    h.state_mut().show_rescan(id, path, progress.clone(), rx);
    h.step();
    (tx, progress)
}

#[test]
fn a_rescanned_folder_grows_back_while_the_rest_stays() {
    let mut h = idle_harness();
    played_tree(&mut h);
    let (video, old_film, notes) = (node_named(h.state(), "video"), node_named(h.state(), "film.mkv"), node_named(h.state(), "notes.txt"));
    let ctx = h.ctx.clone();
    h.state_mut().apply(Action::Select { id: notes, reveal: true }, &ctx);
    assert_eq!(child_names(h.state(), tree(h.state()).root()), ["video", "notes.txt", "photos"]);

    // The folder is emptied and waits to be read. Everything else stays on screen, with the
    // progress of the scan above it.
    let (tx, _progress) = played_rescan(&mut h, video);
    h.run_steps(2);
    h.get_by_label(&format!("Scanning {}", video_path()));
    h.get_by_label("Cancel");
    h.get_by_label("File types");
    h.get_by_label("📄 notes.txt");
    h.get_by_label("📁 photos");
    h.get_by_label_contains(&format!("{0} ({0} on disk)  •  2 files  •  2 folders  •  so far", format_size(350_000)));
    let app = h.state();
    assert!(app.scan.is_some() && view(app).scanning);
    assert!(tree(app).node(video).is_pending() && !tree(app).is_reachable(old_film));
    assert_eq!(child_names(app, tree(app).root()), ["notes.txt", "photos", "video"]);
    assert!(tree(app).exts_by_size().all(|(_, e)| &*e.name != "mkv" || e.files == 0));
    wait(&mut h, "the treemap without the folder's files", |app| app.treemap.is_current());
    assert!(h.state().treemap.tile_center(tree(h.state()), notes).is_some());

    // What the scan finds in it shows up as it arrives: in the tree, the file types and the treemap.
    found_root(&tx, &video_path());
    found_listing(&tx, 0, 1, vec![file_entry("film.mkv", 900_000), dir_entry("clips")]);
    wait(&mut h, "the folder's first files", |app| tree(app).node(video).size == 900_000);
    let app = h.state();
    assert_eq!(view(app).selected, Some(notes), "the selection is kept");
    assert_eq!(child_names(app, tree(app).root()), ["video", "notes.txt", "photos"]);
    assert_eq!(tree(app).node(tree(app).root()).size, 1_250_000);
    assert!(!tree(app).node(video).is_pending() && tree(app).node(node_named(app, "clips")).is_pending());
    assert!(h.get_by_label("📁 video").rect().top() < h.get_by_label("📄 notes.txt").rect().top());
    h.get_by_label(".mkv");
    let film = node_named(h.state(), "film.mkv");
    assert_ne!(film, old_film);
    wait(&mut h, "the file in the treemap", |app| app.treemap.is_current() && app.treemap.tile_center(tree(app), film).is_some());
    // Until it has finished, nothing can be deleted or rescanned.
    h.get_by_label("📁 photos").click_secondary();
    h.run_steps(2);
    assert!(is_disabled(h.get_by_label(&format!("Move to {TRASH}…"))));
    assert!(is_disabled(h.get_by_label("Rescan this folder")));
    h.key_press(Key::Escape);
    h.run_steps(2);

    // The rest arrives and the scan ends: the folder is complete, in the tree it was in.
    found_listing(&tx, 1, 2, vec![file_entry("new.mp4", 400_000)]);
    let epoch = h.state().epoch;
    finish_scan(&tx, Ok(()));
    wait(&mut h, "the finished rescan", scanned);
    let app = h.state();
    assert!(!view(app).scanning && app.epoch == epoch);
    assert_eq!(tree(app).node(video).size, 1_300_000);
    assert_eq!(tree(app).node(tree(app).root()).size, 1_650_000);
    assert_eq!(tree(app).path_of(node_named(app, "new.mp4")).unwrap(), Path::new("X:\\data").join("video/clips/new.mp4"));
    assert!(app.message.as_ref().is_some_and(|m| m.text == format!("Rescanned {}", video_path()) && !m.error));
    h.get_by_label_contains(&format!("{0} ({0} on disk)  •  4 files  •  3 folders  •  walk in 1.5 s", format_size(1_650_000)));
}

#[test]
fn a_cancelled_or_failed_rescan_puts_the_folder_back_as_it_was() {
    let mut h = idle_harness();
    played_tree(&mut h);
    let (video, film) = (node_named(h.state(), "video"), node_named(h.state(), "film.mkv"));
    let as_it_was = |app: &App| {
        let t = tree(app);
        app.scan.is_none()
            && !view(app).scanning
            && t.is_reachable(film)
            && !t.node(video).is_pending()
            && child_names(app, video) == ["film.mkv"]
            && child_names(app, t.root()) == ["video", "notes.txt", "photos"]
            && (t.node(t.root()).size, t.node(t.root()).files, t.node(t.root()).dirs) == (1_250_000, 3, 2)
            && largest_ext(app) == "mkv"
            && t.preorder(t.root(), None).all(|(id, _)| t.node(id).name() != "other.bin")
    };
    assert!(as_it_was(h.state()));

    let (tx, progress) = played_rescan(&mut h, video);
    found_root(&tx, &video_path());
    found_listing(&tx, 0, 1, vec![file_entry("other.bin", 5)]);
    wait(&mut h, "what the rescan found", |app| tree(app).node(video).size == 5);
    h.get_by_label("Cancel").click();
    h.step();
    assert!(progress.is_cancelled());
    finish_scan(&tx, Err(Cancelled.into()));
    wait(&mut h, "the cancelled rescan", |app| app.scan.is_none());
    assert!(as_it_was(h.state()));
    assert!(h.state().message.as_ref().is_some_and(|m| m.text == "Rescan cancelled" && !m.error));
    wait(&mut h, "the treemap as it was", |app| app.treemap.is_current() && app.treemap.tile_center(tree(app), film).is_some());
    h.get_by_label(".mkv");

    let (tx, _progress) = played_rescan(&mut h, video);
    found_root(&tx, &video_path());
    found_listing(&tx, 0, 1, vec![file_entry("other.bin", 5)]);
    wait(&mut h, "what the rescan found", |app| tree(app).node(video).size == 5);
    drop(tx);
    wait(&mut h, "the failed rescan", |app| app.scan.is_none());
    assert!(as_it_was(h.state()));
    let message = h.state().message.as_ref().unwrap();
    assert!(message.error);
    assert_eq!(message.text, format!("Rescan of {} failed: the scan stopped unexpectedly", video_path()));
}

#[test]
fn a_scan_that_starts_over_forgets_what_was_selected() {
    let mut h = idle_harness();
    let (tx, _progress) = played_scan(&mut h, "X:\\data");
    found_root(&tx, "X:\\data");
    found_listing(&tx, 0, 1, vec![file_entry("notes.txt", 300_000), dir_entry("video")]);
    found_listing(&tx, 1, 2, vec![file_entry("film.mkv", 900_000)]);
    wait(&mut h, "the treemap", |app| app.treemap.is_current());
    let (video, film) = (node_named(h.state(), "video"), node_named(h.state(), "film.mkv"));
    h.state_mut().loaded.as_mut().unwrap().view.zoom = video;
    let pos = tile_center(&h, film);
    click_at(&mut h, pos, PointerButton::Primary);
    assert_eq!(view(h.state()).selected, Some(film));

    // The MFT turns out to be unreadable further on, so the folders are walked instead.
    found(&tx, scan::Event::Root { part: 0, path: "X:\\data".into(), key: 2 });
    wait(&mut h, "the empty tree", |app| tree(app).node(tree(app).root()).size == 0);
    let app = h.state();
    assert_eq!((view(app).selected, view(app).zoom), (None, tree(app).root()));
    h.get_by_label("Scanning X:\\data");
    found_listing(&tx, 2, 3, vec![file_entry("notes.txt", 200_000), dir_entry("video")]);
    found_listing(&tx, 3, 4, vec![file_entry("film.mkv", 900_000)]);
    finish_scan(&tx, Ok(()));
    wait(&mut h, "the finished scan", scanned);
    assert_eq!(child_names(h.state(), tree(h.state()).root()), ["video", "notes.txt"]);
    assert_eq!(tree(h.state()).node(tree(h.state()).root()).size, 1_100_000);
}

/// Frame times while a real scan grows the tree on screen, and how far the window lags behind
/// the scan: `DIRSTAT_LIVE_SCAN_DIR=<folder> cargo test --release --lib live_scan_cost -- --ignored --nocapture`.
#[test]
#[ignore]
fn live_scan_cost() {
    let Some(dir) = std::env::var_os("DIRSTAT_LIVE_SCAN_DIR").map(PathBuf::from) else { return };
    let mut h = Harness::builder()
        .with_size(egui::vec2(1280.0, 840.0))
        .with_step_dt(1.0 / 60.0)
        .with_accessibility_check(false)
        .allow_missing_glyphs()
        .build_eframe(move |cc| app(cc, vec![dir], Method::Walk));
    measure_live_scan(&mut h);
}

/// Draws the scan that has just started until it is done, and prints how that went.
fn measure_live_scan(h: &mut Harness<'_, App>) {
    let start = Instant::now();
    let (mut times, mut first_shown) = (Vec::new(), None);
    // When the treemap first had an image, and how many different ones it showed.
    let (mut first_image, mut images, mut last_image) = (None, 0, None);
    while h.state().scan.is_some() {
        let frame = Instant::now();
        h.step();
        let shapes = h.output().shapes.clone();
        h.ctx.tessellate(shapes, 1.0);
        times.push(frame.elapsed().as_secs_f64() * 1000.0);
        if first_shown.is_none() && h.state().loaded.as_ref().is_some_and(|l| !l.tree.node(l.tree.root()).children.is_empty()) {
            first_shown = Some(start.elapsed());
        }
        let image = h.state().treemap.shown_generation();
        if image.is_some() && image != last_image {
            first_image.get_or_insert(start.elapsed());
            images += 1;
            last_image = image;
        }
        // The real window draws a frame about every 16 ms while a scan runs.
        std::thread::sleep(Duration::from_millis(16).saturating_sub(frame.elapsed()));
    }
    let total = start.elapsed();
    let t = tree(h.state());
    let root = t.node(t.root());
    println!("{} files, {} folders, {}", format_count(root.files), format_count(root.dirs), format_size(root.size));
    println!("first shown after {:.2} s", first_shown.unwrap_or(total).as_secs_f64());
    println!("scan took {:.2} s; the window had it all after {:.2} s", t.info.elapsed.as_secs_f64(), total.as_secs_f64());
    match first_image {
        Some(at) => println!("treemap: first image after {:.2} s, {images} images while scanning", at.as_secs_f64()),
        None => println!("treemap: no image while scanning"),
    }
    times.sort_by(f64::total_cmp);
    let at = |q: usize| times[(times.len() * q / 100).min(times.len() - 1)];
    let avg = times.iter().sum::<f64>() / times.len() as f64;
    println!("{} frames: avg {avg:.2} ms   p95 {:.2} ms   p99 {:.2} ms   max {:.2} ms", times.len(), at(95), at(99), at(100));
}

/// Drags the line behind column `line` of the table called `table` by `by` points, in a few
/// steps and with the button held at the end. `header` is one of the table's column headers.
fn hold_column_line(h: &mut Harness<'_, App>, table: &'static str, header: &str, line: usize, by: f32) -> Pos2 {
    let y = h.get_all_by_label(header).next().expect("the header").rect().center().y;
    let from = Pos2::new(columns::shown(&h.ctx, table).lines[line], y);
    h.hover_at(from);
    h.run_steps(2);
    h.drag_at(from);
    h.run_steps(2);
    for step in 1..=5 {
        h.hover_at(from + egui::vec2(by * step as f32 / 5.0, 0.0));
        h.run_steps(1);
    }
    h.run_steps(2);
    from + egui::vec2(by, 0.0)
}

fn drag_column_line(h: &mut Harness<'_, App>, table: &'static str, header: &str, line: usize, by: f32) {
    let to = hold_column_line(h, table, header, line, by);
    h.drop_at(to);
    h.run_steps(3);
}

fn assert_close(got: &[f32], want: &[f32], what: &str) {
    assert!(got.len() == want.len() && got.iter().zip(want).all(|(g, w)| (g - w).abs() < 0.01), "{what}: got {got:?}, want {want:?}");
}

/// Every line of `table` goes where it is dragged, and only the columns on its two sides change.
fn every_line_follows_the_pointer(h: &mut Harness<'_, App>, table: &'static str, header: &str) {
    let lines = columns::shown(&h.ctx, table).lines.len();
    for line in 0..lines {
        for by in [-8.0, 8.0] {
            let before = columns::shown(&h.ctx, table);
            drag_column_line(h, table, header, line, by);
            let after = columns::shown(&h.ctx, table);
            let mut lines = before.lines.clone();
            lines[line] += by;
            assert_close(&after.lines, &lines, &format!("{table}: lines after dragging line {line} by {by}"));
            let mut widths = before.widths.clone();
            widths[line] += by;
            widths[line + 1] -= by;
            assert_close(&after.widths, &widths, &format!("{table}: widths after dragging line {line} by {by}"));
        }
    }
}

#[test]
fn a_column_line_goes_where_it_is_dragged() {
    let fx = fixture();
    let mut h = start(&fx.root);
    // Name, % of parent, Size, On disk, Files, Folders: Name has what the others leave.
    let at_first = columns::shown(&h.ctx, "tree");
    assert_close(&at_first.widths[1..], &[120.0, 85.0, 85.0, 80.0, 70.0], "default widths");
    every_line_follows_the_pointer(&mut h, "tree", "Name");
    every_line_follows_the_pointer(&mut h, "exts", "Extension");

    // Further than the next column can give: Size (85) stops at its narrowest (60), then On disk
    // (85, narrowest 60) gives the rest.
    let to = hold_column_line(&mut h, "tree", "Name", 1, 40.0);
    let pushed = columns::shown(&h.ctx, "tree");
    assert_close(&pushed.widths[1..], &[160.0, 60.0, 70.0, 80.0, 70.0], "pushed");
    assert_close(&[pushed.lines[1], pushed.lines[2], pushed.lines[3]], &[at_first.lines[1] + 40.0, at_first.lines[2] + 15.0, at_first.lines[3]], "pushed lines");
    // Much further than there is: the line stops when everything ahead is at its narrowest.
    h.hover_at(to + egui::vec2(400.0, 0.0));
    h.run_steps(3);
    assert_close(&columns::shown(&h.ctx, "tree").widths[1..], &[220.0, 60.0, 60.0, 50.0, 50.0], "stopped");
    // Going back in the same drag gives the pushed columns their widths back.
    h.hover_at(to + egui::vec2(-30.0, 0.0));
    h.run_steps(3);
    assert_close(&columns::shown(&h.ctx, "tree").widths, &{
        let mut w = at_first.widths.clone();
        w[1] += 10.0;
        w[2] -= 10.0;
        w
    }, "back");
    // To the left, the same the other way round: 100 left of where the drag began, % of parent
    // (120, narrowest 60) gives 60 and Name the other 40.
    h.hover_at(to + egui::vec2(-140.0, 0.0));
    h.run_steps(3);
    let left = columns::shown(&h.ctx, "tree");
    assert_close(&left.widths, &[at_first.widths[0] - 40.0, 60.0, 185.0, 85.0, 80.0, 70.0], "to the left");
    h.drop_at(to + egui::vec2(-140.0, 0.0));
    h.run_steps(3);
    assert_close(&columns::shown(&h.ctx, "tree").widths, &left.widths, "kept after letting go");
    // The File types panel may not cover what the columns were given.
    assert_eq!(view(h.state()).tree_min_width, 140.0 + 60.0 + 185.0 + 85.0 + 80.0 + 70.0 + 48.0);

    // Double-clicking a line puts the defaults back.
    let y = h.get_by_label("Name").rect().center().y;
    let line = Pos2::new(columns::shown(&h.ctx, "tree").lines[2], y);
    click_at(&mut h, line, PointerButton::Primary);
    click_at(&mut h, line, PointerButton::Primary);
    h.run_steps(2);
    assert_close(&columns::shown(&h.ctx, "tree").widths, &at_first.widths, "after a double-click");
    assert_eq!(view(h.state()).tree_min_width, tree_view::MIN_WIDTH);
}

#[test]
fn columns_give_way_when_the_window_gets_too_narrow_for_them() {
    let fx = fixture();
    let mut h = start(&fx.root);
    // Make % of parent as wide as it goes, which takes Name down to its narrowest.
    drag_column_line(&mut h, "tree", "Name", 0, -2000.0);
    let wide = columns::shown(&h.ctx, "tree");
    assert_close(&wide.widths[..1], &[140.0], "name at its narrowest");
    assert!(wide.widths[1] > 300.0, "{:?}", wide.widths);
    // Where the table's last column ends, and where the File types panel begins.
    let table_end = |h: &Harness<'_, App>| {
        let shown = columns::shown(&h.ctx, "tree");
        shown.lines[4] + shown.widths[5]
    };
    let panel_start = |h: &Harness<'_, App>| h.get_by_label("File types").rect().left();
    assert!(table_end(&h) < panel_start(&h));
    // In a window too narrow for those widths, the columns shrink so that the table still ends
    // inside its panel...
    h.set_size(egui::vec2(700.0, 800.0));
    h.run_steps(4);
    let narrow = columns::shown(&h.ctx, "tree");
    assert!(table_end(&h) < panel_start(&h), "table ends at {}, panel starts at {}: {:?}", table_end(&h), panel_start(&h), narrow.widths);
    assert!(narrow.widths[1] < wide.widths[1] - 100.0 && narrow.widths[0] >= 140.0, "{:?}", narrow.widths);
    // ...and get their widths back with the room. (Name gets more than before: the File types
    // panel was squeezed too, and stays as narrow as it was made.)
    h.set_size(egui::vec2(1200.0, 800.0));
    h.run_steps(4);
    assert_close(&columns::shown(&h.ctx, "tree").widths[1..], &wide.widths[1..], "back at the old size");
}

#[test]
fn the_comparison_table_has_the_same_column_lines() {
    let (a, b) = differing_fixtures();
    let mut h = idle_harness();
    fake_drives(&mut h, &[&a.root, &b.root]);
    h.get_by_label("↔ Compare…").click();
    h.run_steps(4);
    wait_until_comparable(&mut h);
    h.get_by_label("Compare").click();
    h.step();
    wait(&mut h, "comparison", |app| app.compared.is_some() && app.treemap.is_current());
    assert_close(&columns::shown(&h.ctx, "diff").widths[1..], &[85.0, 85.0, 90.0, 150.0], "default widths");
    every_line_follows_the_pointer(&mut h, "diff", "Name");
}

#[test]
fn the_treemap_is_drawn_again_as_soon_as_its_size_changes() {
    let fx = fixture();
    let mut h = start(&fx.root);
    let before = h.state().treemap.shown_size().unwrap();
    let outline = h.state().treemap.outline().unwrap();
    // A new size starts a new image in the very next frame, without waiting for the resizing
    // to come to rest.
    h.set_size(egui::vec2(1000.0, 700.0));
    h.step();
    assert!(h.state().treemap.is_rendering());
    wait(&mut h, "treemap at the new size", scanned);
    // (The panel keeps its height when the window changes, so only the width is new.)
    let after = h.state().treemap.shown_size().unwrap();
    assert!(after[0] < before[0], "{before:?} then {after:?}");
    // And again for the next size, as often as it changes.
    h.set_size(egui::vec2(1100.0, 760.0));
    h.step();
    assert!(h.state().treemap.is_rendering());
    wait(&mut h, "treemap at the next size", scanned);
    assert!(h.state().treemap.shown_size().unwrap()[0] > after[0]);
    // The tree is the same, so its outline is too: only the layout and the image are new. The
    // same goes for zooming in.
    let alpha = node_named(h.state(), "alpha_dir");
    let ctx = h.ctx.clone();
    h.state_mut().apply(Action::Zoom(alpha), &ctx);
    wait(&mut h, "zoomed treemap", |app| app.treemap.is_showing(alpha));
    assert!(Arc::ptr_eq(&outline, &h.state().treemap.outline().unwrap()));
    // A changed tree gets a new one.
    h.state_mut().treemap.invalidate();
    h.step();
    wait(&mut h, "treemap of the changed tree", scanned);
    assert!(!Arc::ptr_eq(&outline, &h.state().treemap.outline().unwrap()));
}

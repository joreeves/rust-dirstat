//! Saving the scan on screen, and opening a saved one.

use super::*;
use crate::saved;

/// The file `name` in a folder that is gone when the test is over.
fn in_new_folder(name: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(name);
    (dir, file)
}

/// Does what choosing `path` in a file dialog does.
fn choose(h: &mut Harness<'_, App>, purpose: Purpose, path: &Path) {
    let ctx = h.ctx.clone();
    h.state_mut().use_path(purpose, path.to_path_buf(), &ctx);
}

fn save_to(h: &mut Harness<'_, App>, file: &Path) {
    choose(h, Purpose::Save, file);
    wait(h, "the scan to be saved", |app| app.jobs.is_empty());
    assert_eq!(message(h), format!("Saved the scan to {}", file.display()));
}

fn open_from(h: &mut Harness<'_, App>, file: &Path) {
    choose(h, Purpose::Open, file);
    assert!(h.state().opening.is_some());
    wait(h, "the saved scan", |app| app.opening.is_none() && app.treemap.is_current());
}

fn message(h: &Harness<'_, App>) -> String {
    h.state().message.as_ref().map(|m| m.text.clone()).unwrap_or_default()
}

/// The names and sizes in the tree on screen.
fn listed(app: &App) -> Vec<(String, Sizes)> {
    let t = tree(app);
    t.preorder(t.root(), None).map(|(id, _)| (t.node(id).name().to_owned(), t.node(id).sizes())).collect()
}

#[test]
fn a_saved_scan_shows_how_things_were() {
    let fx = fixture();
    let (_dir, file) = in_new_folder("before.dirstat");
    let mut h = start(&fx.root);
    let before = listed(h.state());
    save_to(&mut h, &file);
    assert!(!tree(h.state()).is_saved(), "the one on screen is still what is on the disk");

    fs::remove_file(fx.root.join("small.txt")).unwrap();
    let epoch = h.state().epoch;
    open_from(&mut h, &file);
    assert_eq!(listed(h.state()), before);
    assert!(tree(h.state()).is_saved() && h.state().epoch > epoch, "nothing that was going on may change it");
    assert_eq!(message(&h), "Opened before.dirstat: 4 files (977 KiB), scanned just now");
    h.get_by_label_contains("4 files  •  2 folders  •  saved scan, made just now");

    // Rescan looks at the disk again.
    h.get_by_label("⟳ Rescan").click();
    h.step();
    wait(&mut h, "the scan", scanned);
    assert!(!tree(h.state()).is_saved());
    assert_eq!(listed(h.state()).len(), before.len() - 1);
}

#[test]
fn nothing_can_be_deleted_from_a_saved_scan() {
    let fx = fixture();
    let (_dir, file) = in_new_folder("before.dirstat");
    let mut h = start(&fx.root);
    save_to(&mut h, &file);
    open_from(&mut h, &file);

    let alpha = node_named(h.state(), "alpha_dir");
    h.get_by_label("📁 alpha_dir").click_secondary();
    h.run_steps(2);
    for item in ["Rescan this folder", &format!("Move to {TRASH}…")] {
        assert!(is_disabled(h.get_by_label(item)), "{item}");
    }
    assert!(!is_disabled(h.get_by_label("Copy path")));
    h.get_by_label("Saved scan: click Rescan to make changes");
    h.key_press(Key::Escape);
    h.run_steps(2);

    let ctx = h.ctx.clone();
    for action in [Action::AskDelete(alpha), Action::Delete(alpha), Action::Rescan(alpha)] {
        h.state_mut().message = None;
        h.state_mut().apply(action, &ctx);
        let app = h.state();
        assert!(app.confirm_delete.is_none() && app.jobs.is_empty() && app.scan.is_none() && app.rescan_waiting.is_none());
        assert!(message(&h).starts_with("This is a saved scan"));
    }
    h.key_press(Key::Delete);
    h.run_steps(2);
    assert!(h.state().confirm_delete.is_none() && fx.root.join("alpha_dir").exists());
}

#[test]
fn the_save_menu_offers_what_makes_sense() {
    let offers = |h: &mut Harness<'_, App>, save: bool, export: Option<&str>| {
        h.get_by_label("💾 Save").click();
        h.run_steps(2);
        assert_eq!(!is_disabled(h.get_by_label("Save scan…")), save);
        // (The welcome screen has a button for it too, whose label begins with an icon.)
        assert!(!is_disabled(h.get_by_label("Open saved scan…")));
        for label in ["Export as CSV (one row per file and folder)…", "Export as CSV (one row per difference)…"] {
            let enabled = h.query_by_label(label).is_some_and(|item| !is_disabled(item));
            assert_eq!(enabled, export == Some(label), "{label}");
        }
        h.key_press(Key::Escape);
        h.run_steps(2);
    };
    let mut h = idle_harness();
    h.run_steps(3);
    offers(&mut h, false, None);
    h.get_by_label("💾 Open saved scan…");
    let (a, b) = differing_fixtures();
    h.state_mut().set_tree(partly_online(), vec!["X:\\data".into()]);
    h.run_steps(3);
    offers(&mut h, true, Some("Export as CSV (one row per file and folder)…"));
    let ctx = h.ctx.clone();
    h.state_mut().apply(Action::Compare(a.root.clone(), b.root.clone()), &ctx);
    wait(&mut h, "comparison", |app| app.compared.is_some());
    offers(&mut h, false, Some("Export as CSV (one row per difference)…"));
}

#[test]
fn a_file_that_cannot_be_opened_takes_nothing_away() {
    let fx = fixture();
    let (dir, file) = in_new_folder("damaged.dirstat");
    let mut h = start(&fx.root);
    save_to(&mut h, &file);
    let whole = fs::read(&file).unwrap();
    fs::write(&file, &whole[..whole.len() / 2]).unwrap();
    let (before, epoch) = (listed(h.state()), h.state().epoch);
    let missing = dir.path().join("missing.dirstat");
    for (path, why) in [(&file, "is damaged"), (&fx.root.join("small.txt"), "is not a saved scan"), (&missing, "")] {
        choose(&mut h, Purpose::Open, path);
        wait(&mut h, "the end of it", |app| app.opening.is_none());
        let shown = h.state_mut().message.take().unwrap();
        assert!(shown.error && shown.text.starts_with("Could not open the saved scan: ") && shown.text.contains(why), "{}", shown.text);
        assert!(listed(h.state()) == before && h.state().epoch == epoch && !tree(h.state()).is_saved());
    }
}

#[test]
fn opening_a_big_file_can_be_cancelled() {
    let mut h = idle_harness();
    let (tx, task) = Task::played();
    let progress = Arc::new(Progress::new());
    progress.restore_counters([1234, 56, 0]);
    h.state_mut().opening = Some(OpenJob { path: "big.dirstat".into(), progress: progress.clone(), task, started: Instant::now() });
    h.run_steps(2);
    h.get_by_label("Opening big.dirstat");
    h.get_by_label_contains("1,234 files");
    // Nothing else can be started meanwhile.
    assert!(is_disabled(h.get_by_label("💾 Open saved scan…")) && is_disabled(h.get_by_label("↔ Compare…")));
    h.get_by_label("Cancel").click();
    h.run_steps(2);
    assert!(progress.is_cancelled() && h.state().opening.is_some());
    h.get_by_label("Cancelling…");

    // It had just finished.
    tx.send(Ok(saved::Saved { tree: partly_online(), locations: vec!["X:\\data".into()] })).unwrap();
    h.run_steps(2);
    assert!(h.state().opening.is_none() && h.state().loaded.is_none());
    assert_eq!(message(&h), "Opening cancelled");
}

#[test]
fn a_saved_scan_goes_by_the_size_that_is_chosen() {
    let (dir, file) = in_new_folder("online.dirstat");
    // (Saving looks the folder up. A made-up one could be on a network drive, and take its time.)
    let scanned = scan::normalize_root(dir.path());
    let mut h = idle_harness();
    h.state_mut().set_tree(partly_online(), vec![scanned.clone()]);
    h.run_steps(2);
    save_to(&mut h, &file);
    let (by_size, ctx) = (listed(h.state()), h.ctx.clone());
    h.state_mut().apply(Action::MeasureBy(Measure::Disk), &ctx);
    wait(&mut h, "the other order", |app| !app.measure_changed());
    let by_disk = listed(h.state());
    assert_ne!(by_size, by_disk);
    open_from(&mut h, &file);
    assert_eq!(listed(h.state()), by_disk);
    assert_eq!(h.state().loaded.as_ref().unwrap().targets, [scanned]);
}

#[test]
fn a_file_is_only_replaced_if_the_dialog_asked_about_it() {
    let fx = fixture();
    let (dir, file) = in_new_folder("mine.dirstat");
    let mut h = start(&fx.root);
    // Not every file dialog adds the ending.
    choose(&mut h, Purpose::Save, &dir.path().join("mine"));
    wait(&mut h, "the scan to be saved", |app| app.jobs.is_empty());
    assert!(file.exists() && !dir.path().join("mine").exists());
    fs::write(&file, "something else").unwrap();
    choose(&mut h, Purpose::Save, &dir.path().join("mine"));
    assert!(h.state().jobs.is_empty() && message(&h).contains("is there already"));
    assert_eq!(fs::read_to_string(&file).unwrap(), "something else");
    save_to(&mut h, &file);
    assert!(saved::is_saved_scan(&file));

    choose(&mut h, Purpose::Save, &dir.path().join("no folder").join("x.dirstat"));
    wait(&mut h, "the failure", |app| app.jobs.is_empty());
    assert!(message(&h).starts_with("Could not save the scan to "));
}

#[test]
fn a_saved_scan_is_compared_with_how_it_is_now() {
    let fx = fixture();
    let (_dir, file) = in_new_folder("before.dirstat");
    let mut h = start(&fx.root);
    save_to(&mut h, &file);
    fs::write(fx.root.join("new.iso"), vec![0u8; 500_000]).unwrap();
    // As from the command line.
    let ctx = h.ctx.clone();
    h.state_mut().open_or_scan(vec![file.clone()], &ctx);
    assert!(h.state().opening.is_some() && h.state().scan.is_none());
    wait(&mut h, "the saved scan", |app| app.opening.is_none());

    h.get_by_label("↔ Compare…").click();
    h.run_steps(4);
    let now = scan::normalize_root(&fx.root);
    let dialog = h.state().compare_dialog.as_ref().unwrap();
    assert_eq!([&dialog.left, &dialog.right], [&file.display().to_string(), &now.display().to_string()]);
    wait_until_comparable(&mut h);
    h.get_by_label("Compare").click();
    h.step();
    wait(&mut h, "comparison", |app| app.compared.is_some() && app.treemap.is_current());
    assert_eq!(compared(h.state()).diff.changes(), 1);
    h.get_by_label("📄 new.iso");
    h.get_by_label(&format!("{} (just now)", now.display()));
    h.get_by_label_contains("  •  saved scan + walk in ");
    // Its items are where they were when it was made.
    let big = diff_node(h.state(), &Path::new("alpha_dir").join("big.bin").display().to_string());
    assert_eq!(compared(h.state()).diff.path(big, Side::Left), Some(now.join("alpha_dir").join("big.bin")));

    // The dialog also takes one from a file dialog, and says so if it isn't one.
    h.get_by_label("↔ Compare…").click();
    h.run_steps(4);
    choose(&mut h, Purpose::CompareSaved(Side::Right), &fx.root.join("small.txt"));
    wait_for_label(&mut h, "The right location isn't a drive, folder or saved scan.");
    choose(&mut h, Purpose::CompareSaved(Side::Right), &file);
    wait_for_label(&mut h, "Choose two different locations.");
}

/// Renders a saved scan, its right-click menu and a comparison with it (see `render_layout`).
#[test]
#[ignore]
fn render_saved() {
    let Some(out) = std::env::var_os("DIRSTAT_SNAPSHOT_DIR").map(PathBuf::from) else { return };
    let (fx, (_dir, file)) = (fixture(), in_new_folder("before.dirstat"));
    let mut t = scan::scan(&fx.root, Method::Walk, &Progress::new()).unwrap();
    t.info.began = std::time::SystemTime::now().checked_sub(Duration::from_secs(5 * 86_400));
    saved::save(&t, std::slice::from_ref(&fx.root), &file).unwrap();
    fs::write(fx.root.join("new.iso"), vec![0u8; 500_000]).unwrap();
    let mut h = Harness::builder()
        .with_size(egui::vec2(1280.0, 840.0))
        .with_step_dt(1.0 / 60.0)
        .with_accessibility_check(false)
        .wgpu()
        .build_eframe(|cc| {
            cc.egui_ctx.add_font_provider(Arc::new(egui_system_font_provider::SystemFontProvider::new()));
            app(cc, Vec::new(), Method::Walk)
        });
    open_from(&mut h, &file);
    h.get_by_label("📁 alpha_dir").click_secondary();
    h.run_steps(3);
    h.render().unwrap().save(out.join("saved-menu.png")).unwrap();
    h.key_press(Key::Escape);
    h.run_steps(2);
    h.get_by_label("💾 Save").click();
    h.run_steps(3);
    h.render().unwrap().save(out.join("save-menu.png")).unwrap();
    let ctx = h.ctx.clone();
    h.state_mut().apply(Action::Compare(file, fx.root.clone()), &ctx);
    wait(&mut h, "comparison", |app| app.compared.is_some() && app.treemap.is_current());
    h.run_steps(3);
    h.render().unwrap().save(out.join("saved-compare.png")).unwrap();
}

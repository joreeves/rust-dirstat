//! The Duplicates tab: searching, ticking and deleting.

use super::*;
use crate::duplicates::{Found, Progress as SearchProgress};
use crate::gui::duplicates_view::{Duplicates, Row};

/// A folder with three copies of one file, two of a bigger one, and one file that is like no other.
/// The copies were last changed on different days, in the order of their names.
fn copies() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let day = Duration::from_secs(86_400);
    for (rel, len, byte, age) in [
        ("photos/a.jpg", 3_000_000, 1u8, 30),
        ("photos/old/b.jpg", 3_000_000, 1, 20),
        ("backup/c.jpg", 3_000_000, 1, 10),
        ("films/long.mp4", 8_000_000, 2, 5),
        ("backup/long.mp4", 8_000_000, 2, 9),
        ("films/other.mp4", 8_000_000, 3, 1),
        ("small 1.txt", 1000, 4, 1),
        ("small 2.txt", 1000, 4, 1),
    ] {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, vec![byte; len]).unwrap();
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(std::time::SystemTime::now() - day * age).unwrap();
    }
    Fixture { _dir: dir, root }
}

fn act(h: &mut Harness<'_, App>, action: Action) {
    let ctx = h.ctx.clone();
    h.state_mut().apply(action, &ctx);
    h.run_steps(2);
}

fn found(app: &App) -> &Duplicates {
    app.loaded.as_ref().unwrap().duplicates.as_ref().expect("something was found")
}

fn message(h: &Harness<'_, App>) -> String {
    h.state().message.as_ref().map(|m| m.text.clone()).unwrap_or_default()
}

/// The names of the files in each group, with a `*` behind those that are ticked.
fn listed(app: &App) -> Vec<Vec<String>> {
    let t = tree(app);
    let name = |f: &crate::duplicates::Duplicate| format!("{}{}", t.node(f.node).name(), if f.is_ticked() { "*" } else { "" });
    found(app).found().groups().iter().map(|g| g.files().iter().map(name).collect()).collect()
}

/// A search has just ended.
fn searched(app: &App) -> bool {
    app.duplicates_job.is_none() && app.treemap.is_current()
}

/// Opens the tab and searches the folder.
fn search(fx: &Fixture) -> Harness<'static, App> {
    let mut h = start(&fx.root);
    h.get_by_label("📑 Duplicates").click();
    h.run_steps(2);
    h.get_by_label("🔍 Find duplicates").click();
    h.step();
    wait(&mut h, "the search", searched);
    h
}

#[test]
fn duplicates_are_found_ticked_and_deleted() {
    let fx = copies();
    let mut h = search(&fx);
    assert!(message(&h).starts_with("Found 5 duplicate files: 13.4 MiB could be freed"), "{}", message(&h));
    assert_eq!(listed(h.state()), [vec!["long.mp4", "long.mp4"], vec!["c.jpg", "a.jpg", "b.jpg"]]);
    h.get_by_label("5 files in 2 groups, 13.4 MiB could be freed");
    let button = |h: &Harness<'_, App>, what: &str| is_disabled(h.get_by_label_contains(&format!("Move {what} to")));
    assert!(button(&h, "0 files"), "nothing is ticked yet");

    h.get_by_label("☑ Tick").click();
    h.run_steps(2);
    h.get_by_label("All but the oldest of each group").click();
    h.run_steps(2);
    assert_eq!(listed(h.state()), [vec!["long.mp4", "long.mp4*"], vec!["c.jpg*", "a.jpg", "b.jpg*"]]);
    assert!(!button(&h, "3 files"));
    h.get_by_label_contains("Move 3 files to").click();
    h.run_steps(3);
    h.get_by_label(&format!("Move 3 files to {TRASH}?"));
    assert!(h.state().duplicates_job.is_none(), "it asks first");
    h.get_by_label(&format!("Move to {TRASH}")).click();
    h.step();
    wait(&mut h, "the delete", searched);
    assert_eq!(message(&h), format!("Moved 3 files to the {TRASH}"));
    let there = |rel: &str| fx.root.join(rel).exists();
    assert!(there("photos/a.jpg") && there("backup/long.mp4") && there("films/other.mp4"));
    assert!(!there("photos/old/b.jpg") && !there("backup/c.jpg") && !there("films/long.mp4"));
    // The tree knows too, and the list has nothing left to show.
    let t = tree(h.state());
    assert_eq!((t.node(t.root()).files, t.node(t.root()).size), (5, 3_000_000 + 2 * 8_000_000 + 2000));
    assert!(found(h.state()).rows.is_empty() && !h.state().confirm_ticked);
    h.get_by_label("No duplicate files.");
}

#[test]
fn one_copy_always_stays() {
    let fx = copies();
    let mut h = search(&fx);
    let boxes = |h: &Harness<'_, App>| -> Vec<bool> {
        let boxes = h.get_all_by_role(egui::accesskit::Role::CheckBox);
        boxes.map(|node| !is_disabled(node)).collect()
    };
    assert_eq!(boxes(&h), [true; 5]);
    for (file, can) in [(0, [true, true, true]), (2, [true, false, true])] {
        act(&mut h, Action::Tick { group: 1, file, ticked: true });
        assert_eq!(boxes(&h)[2..], can);
    }
    // Not by any other way either.
    act(&mut h, Action::Tick { group: 1, file: 1, ticked: true });
    assert_eq!(listed(h.state())[1], ["c.jpg*", "a.jpg", "b.jpg*"]);
    act(&mut h, Action::UntickAll);
    assert_eq!(found(h.state()).ticked().files, 0);
}

#[test]
fn cancelling_the_question_deletes_nothing() {
    let fx = copies();
    let mut h = search(&fx);
    act(&mut h, Action::AskDeleteTicked);
    assert!(!h.state().confirm_ticked, "nothing is ticked");
    act(&mut h, Action::TickAllBut(crate::duplicates::Keep::Newest));
    act(&mut h, Action::AskDeleteTicked);
    // The keys are meant for the dialog.
    let before = listed(h.state());
    for key in [Key::Space, Key::ArrowDown, Key::Enter] {
        h.key_press(key);
        h.run_steps(2);
    }
    assert!(h.state().confirm_ticked && view(h.state()).selected.is_none());
    h.get_by_label("Cancel").click();
    h.run_steps(2);
    assert!(!h.state().confirm_ticked && h.state().duplicates_job.is_none());
    assert_eq!(listed(h.state()), before);
    assert!(fx.root.join("photos/a.jpg").exists());
}

#[test]
fn what_could_not_be_deleted_is_still_listed() {
    let fx = copies();
    let mut h = search(&fx);
    act(&mut h, Action::TickAllBut(crate::duplicates::Keep::Oldest));
    // This one is not as it was when it was read.
    fs::write(fx.root.join("backup/c.jpg"), "something else").unwrap();
    act(&mut h, Action::DeleteTicked);
    wait(&mut h, "the delete", searched);
    let m = h.state().message.as_ref().unwrap();
    assert!(m.error && m.text.starts_with(&format!("Moved 2 files to the {TRASH}, but 1 could not be: ")), "{}", m.text);
    assert!(m.text.ends_with("c.jpg: it has changed since it was read"), "{}", m.text);
    h.get_by_label(&format!("⚠ 1 file was not moved to the {TRASH}"));
    assert_eq!(listed(h.state()), [["c.jpg*", "a.jpg"]]);
    assert_eq!(fs::read(fx.root.join("backup/c.jpg")).unwrap(), b"something else");
}

/// It must not take away the copy that was to stay, so the others lose their ticks.
#[test]
fn deleting_or_rescanning_something_else_keeps_the_list_right() {
    let fx = copies();
    let mut h = search(&fx);
    act(&mut h, Action::TickAllBut(crate::duplicates::Keep::Oldest));
    let a = node_named(h.state(), "a.jpg");
    fs::remove_file(fx.root.join("photos/a.jpg")).unwrap();
    let (epoch, path) = (h.state().epoch, fx.root.join("photos/a.jpg"));
    wait(&mut h, "the tree to be free", |app| Arc::strong_count(&app.loaded.as_ref().unwrap().tree) == 1);
    assert!(h.state_mut().finish_job(JobKind::Delete { epoch, node: a }, &path, &Ok(())));
    assert_eq!(listed(h.state()), [vec!["long.mp4", "long.mp4*"], vec!["c.jpg", "b.jpg"]]);

    // What is in a folder that is read again is not known to be the same any more.
    let backup = node_named(h.state(), "backup");
    act(&mut h, Action::Rescan(backup));
    wait(&mut h, "the rescan", |app| scanned(app) && app.rescan_waiting.is_none());
    assert!(found(h.state()).found().groups().is_empty());
}

#[test]
fn nothing_else_is_deleted_during_a_search() {
    let fx = copies();
    let mut h = start(&fx.root);
    let (a, photos) = (node_named(h.state(), "a.jpg"), node_named(h.state(), "photos"));
    let played = |h: &mut Harness<'_, App>| {
        let (tx, task) = Task::played();
        let progress = Arc::new(SearchProgress::default());
        let epoch = h.state().epoch;
        h.state_mut().duplicates_job = Some(DuplicatesJob { epoch, progress: progress.clone(), work: Work::Find(task) });
        (tx, progress)
    };
    let (tx, progress) = played(&mut h);
    for action in [Action::AskDelete(a), Action::Delete(a), Action::Rescan(photos)] {
        act(&mut h, action);
        let app = h.state();
        assert!(app.confirm_delete.is_none() && app.jobs.is_empty() && app.scan.is_none());
        assert_eq!(message(&h), "Deleting and rescanning have to wait until the search for duplicates has finished");
    }
    act(&mut h, Action::CancelDuplicates);
    assert!(progress.is_cancelled());
    tx.send(Err(Cancelled.into())).unwrap();
    h.run_steps(2);
    assert!(h.state().duplicates_job.is_none());
    assert_eq!(message(&h), "Search cancelled");

    // A thread that panics lets go of its end without having sent anything.
    drop(played(&mut h).0);
    h.run_steps(2);
    assert_eq!(message(&h), "The search for duplicates stopped unexpectedly");

    // A new scan makes the search pointless.
    let (tx, progress) = played(&mut h);
    let ctx = h.ctx.clone();
    h.state_mut().start_scan(vec![fx.root.clone()], &ctx);
    assert!(progress.is_cancelled() && h.state().duplicates_job.is_none());
    assert!(tx.send(Ok(Found::default())).is_err());
    wait(&mut h, "the scan", scanned);
    assert!(h.state().loaded.as_ref().unwrap().duplicates.is_none());

    // And the other way round: a search waits for a delete.
    let epoch = h.state().epoch;
    let _delete = played_job(&mut h, JobKind::Delete { epoch, node: a }, "some.file".into());
    act(&mut h, Action::FindDuplicates);
    assert!(h.state().duplicates_job.is_none() && message(&h).starts_with("The search has to wait"));
}

/// The treemap or an export can be reading the tree when the delete is over.
#[test]
fn deleted_files_stay_listed_until_the_tree_is_free() {
    let fx = copies();
    let mut h = search(&fx);
    act(&mut h, Action::TickAllBut(crate::duplicates::Keep::Oldest));
    let held = tree_of(&h);
    act(&mut h, Action::DeleteTicked);
    wait(&mut h, "the files to go", |_| !fx.root.join("films/long.mp4").exists() && !fx.root.join("photos/old/b.jpg").exists());
    h.run_steps(20);
    assert!(h.state().duplicates_job.is_some());
    assert_eq!(tree(h.state()).node(tree(h.state()).root()).files, 8);
    drop(held);
    wait(&mut h, "the tree to change", searched);
    assert_eq!(tree(h.state()).node(tree(h.state()).root()).files, 5);
}

#[test]
fn a_saved_scan_is_not_searched() {
    let mut t = Tree::new(if cfg!(windows) { "D:\\data" } else { "/data" });
    t.add_child(t.root(), "a.bin", 5_000_000, 0);
    t.add_child(t.root(), "b.bin", 5_000_000, 0);
    t.finalize();
    t.info.file = Some("before.dirstat".into());
    let mut h = start_with_tree(t);
    act(&mut h, Action::ShowTab(Tab::Duplicates));
    assert!(is_disabled(h.get_by_label("🔍 Find duplicates")));
    act(&mut h, Action::FindDuplicates);
    assert!(h.state().duplicates_job.is_none());
}

#[test]
fn a_copy_that_is_selected_is_shown_in_the_other_views() {
    let fx = copies();
    let mut h = search(&fx);
    // The keys go from file to file, past the rows that stand for a group.
    for (key, name) in [
        (Key::ArrowDown, "backup"),
        (Key::ArrowDown, "films"),
        (Key::ArrowDown, "backup"),
        (Key::End, "old"),
        (Key::ArrowUp, "photos"),
        (Key::Home, "backup"),
    ] {
        h.key_press(key);
        h.run_steps(2);
        let t = tree(h.state());
        let selected = t.node(view(h.state()).selected.expect("a file is selected"));
        assert_eq!(t.node(selected.parent.unwrap()).name(), name, "{key:?}");
    }
    h.key_press(Key::Space);
    h.run_steps(2);
    assert_eq!(listed(h.state())[0], ["long.mp4*", "long.mp4"]);
    h.key_press(Key::Space);
    h.run_steps(2);
    assert_eq!(listed(h.state())[0], ["long.mp4", "long.mp4"]);

    // The tree has it in view when it is back.
    let selected = view(h.state()).selected;
    h.get_by_label("📁 Folders").click();
    h.run_steps(3);
    assert_eq!(view(h.state()).selected, selected);
    h.get_by_label("📄 long.mp4");

    // And so does "Select in tree".
    act(&mut h, Action::ShowTab(Tab::Duplicates));
    let b = node_named(h.state(), "b.jpg");
    act(&mut h, Action::SelectInTree(b));
    assert_eq!((h.state().loaded.as_ref().unwrap().tab, view(h.state()).selected), (Tab::Folders, Some(b)));
    h.get_by_label("📄 b.jpg");
}

#[test]
fn groups_can_be_closed_and_small_files_looked_at_too() {
    let fx = copies();
    let mut h = search(&fx);
    assert_eq!(found(h.state()).rows.len(), 2 + 5);
    act(&mut h, Action::ToggleGroup(0));
    assert_eq!(found(h.state()).rows[..2], [Row::Group(0), Row::Group(1)]);
    act(&mut h, Action::ToggleGroup(0));
    assert_eq!(found(h.state()).rows.len(), 2 + 5);

    act(&mut h, Action::SetSmallestDuplicate(1));
    act(&mut h, Action::FindDuplicates);
    wait(&mut h, "the search", searched);
    assert_eq!(listed(h.state())[2], ["small 1.txt", "small 2.txt"]);
}

/// Pictures of the tab before, during and after a search:
/// `DIRSTAT_SNAPSHOT_DIR=... cargo test --lib render_duplicates -- --ignored`.
#[test]
#[ignore]
fn render_duplicates() {
    let Some(out) = std::env::var_os("DIRSTAT_SNAPSHOT_DIR").map(PathBuf::from) else { return };
    let fx = copies();
    fs::hard_link(fx.root.join("photos/a.jpg"), fx.root.join("photos/a second name.jpg")).unwrap();
    let root = fx.root.clone();
    let mut h = Harness::builder()
        .with_size(egui::vec2(1280.0, 840.0))
        .with_step_dt(1.0 / 60.0)
        .with_accessibility_check(false)
        .wgpu()
        .build_eframe(|cc| {
            cc.egui_ctx.add_font_provider(Arc::new(egui_system_font_provider::SystemFontProvider::new()));
            app(cc, vec![root], Method::Walk)
        });
    wait(&mut h, "the scan", scanned);
    let save = |h: &mut Harness<'_, App>, name: &str| {
        h.run_steps(3);
        h.render().unwrap().save(out.join(name)).unwrap();
    };
    act(&mut h, Action::ShowTab(Tab::Duplicates));
    save(&mut h, "duplicates-before.png");
    let (tx, task) = Task::played();
    let epoch = h.state().epoch;
    h.state_mut().duplicates_job = Some(DuplicatesJob { epoch, progress: Arc::default(), work: Work::Find(task) });
    save(&mut h, "duplicates-during.png");
    tx.send(Err(Cancelled.into())).unwrap();
    h.run_steps(2);
    act(&mut h, Action::FindDuplicates);
    wait(&mut h, "the search", searched);
    act(&mut h, Action::TickAllBut(crate::duplicates::Keep::Oldest));
    h.key_press(Key::ArrowDown);
    save(&mut h, "duplicates-after.png");
    act(&mut h, Action::AskDeleteTicked);
    save(&mut h, "duplicates-question.png");
}

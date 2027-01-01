//! The Settings dialog, and what is remembered from one start to the next. The settings are in a
//! temporary folder here, never where the real ones are.

use eframe::App as _;
use eframe::egui::{Theme, ThemePreference};

use super::*;
use crate::model::{Entry, Measure, Sizes};
use crate::scan::automatic_threads;
use crate::settings::{Layout, Settings};

/// A settings file that doesn't exist yet.
struct SettingsFile {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl SettingsFile {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self { path: dir.path().join("rust-dirstat").join("settings.json"), _dir: dir }
    }

    /// The window as it opens with this file.
    fn open_window(&self) -> Harness<'static, App> {
        self.open_window_with(None)
    }

    /// The same when the command line says which `method` to use.
    fn open_window_with(&self, method: Option<Method>) -> Harness<'static, App> {
        let store = Store::open(Some(self.path.clone()));
        let mut h = Harness::builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .with_step_dt(1.0 / 60.0)
            .with_accessibility_check(false)
            .allow_missing_glyphs()
            .build_eframe(|cc| {
                let mut app = App::new(cc, method, store);
                app.trash = erase;
                app
            });
        h.run_steps(2);
        h
    }

    /// The settings in the file.
    fn saved(&self) -> Settings {
        Store::open(Some(self.path.clone())).settings
    }
}

fn open_dialog(h: &mut Harness<'_, App>) {
    h.get_by_label("⚙ Settings").click();
    // The dialog's grid is laid out invisibly in its first frame.
    h.run_steps(4);
    h.get_by_label("Settings");
}

/// Clicks what is called `label` in the dialog.
fn click(h: &mut Harness<'_, App>, label: &str) {
    h.get_by_label(label).click();
    h.run_steps(2);
}

#[test]
fn a_change_in_the_dialog_counts_and_is_saved_right_away() {
    let file = SettingsFile::new();
    let mut h = file.open_window();
    open_dialog(&mut h);
    let numbers = format!("Automatic is {} for a local disk and {} for a network drive", automatic_threads(false), automatic_threads(true));
    h.get_by_label_contains(&numbers);
    assert!(!file.path.exists(), "nothing has changed");

    for (name, preference, theme) in [("Light", ThemePreference::Light, Theme::Light), ("Dark", ThemePreference::Dark, Theme::Dark)] {
        click(&mut h, name);
        assert_eq!((h.ctx.theme(), file.saved().theme), (theme, preference));
    }

    click(&mut h, "Always");
    assert_eq!(file.saved().threads, Some(automatic_threads(false)), "it starts from the automatic number");
    h.state_mut().store.settings.threads = Some(3);
    let used = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (seen, ctx) = (used.clone(), h.ctx.clone());
    let (_, rx) = h.state().spawn_scan(&ctx, move |_, _| {
        seen.store(rayon::current_num_threads(), Ordering::SeqCst);
        Ok(())
    });
    assert!(matches!(rx.recv_timeout(Duration::from_secs(30)), Ok(ScanMessage::Finished(Ok(())))));
    assert_eq!(used.load(Ordering::SeqCst), 3, "the next scan uses them");
    click(&mut h, "Automatic");
    assert_eq!(file.saved().threads, None);

    if !update::disabled() {
        assert!(h.state().checks_for_updates());
        click(&mut h, "Check for updates when the window opens");
        assert!(!h.state().checks_for_updates() && !file.saved().check_for_updates);
    }

    h.key_press(Key::Escape);
    h.run_steps(2);
    assert!(h.state().settings_dialog.is_none());

    // The next window starts with them.
    let h = file.open_window();
    assert_eq!(h.state().store.settings.theme, ThemePreference::Dark);
    assert!(!h.state().checks_for_updates());
}

#[test]
fn a_number_that_is_dragged_is_saved_when_it_is_let_go() {
    let file = SettingsFile::new();
    let mut h = file.open_window();
    h.state_mut().store.settings.threads = Some(20);
    open_dialog(&mut h);
    let number = h.get_by_role(egui::accesskit::Role::SpinButton).rect().center();
    h.hover_at(number);
    h.step();
    h.drag_at(number);
    h.step();
    for by in 1..=5 {
        h.hover_at(number + egui::vec2(10.0 * by as f32, 0.0));
        h.step();
    }
    let dragged = h.state().store.settings.threads.unwrap();
    assert!(dragged > 20, "{dragged}");
    assert!(!file.path.exists(), "not while it is still moving");
    h.drop_at(number + egui::vec2(50.0, 0.0));
    h.run_steps(2);
    assert_eq!(file.saved().threads, h.state().store.settings.threads);
}

#[test]
fn the_defaults_can_be_restored() {
    let file = SettingsFile::new();
    let mut h = file.open_window();
    let layout = Layout { types: Some(500.0), ..h.state().store.settings.layout.clone() };
    let method = Method::Walk;
    h.state_mut().store.settings =
        Settings { threads: Some(5), check_for_updates: false, theme: ThemePreference::Light, method, measure: Measure::Disk, layout: layout.clone() };
    open_dialog(&mut h);
    click(&mut h, "Restore defaults");
    // What isn't in the dialog stays.
    assert_eq!(file.saved(), Settings { method, measure: Measure::Disk, layout, ..Settings::default() });
    click(&mut h, "Close");
    assert!(h.state().settings_dialog.is_none());
}

#[test]
fn settings_that_cannot_be_saved_are_reported() {
    let file = SettingsFile::new();
    // Where the folder would have to be, there is a file.
    fs::write(file.path.parent().unwrap(), "").unwrap();
    let mut h = file.open_window();
    open_dialog(&mut h);
    click(&mut h, "Light");
    assert_eq!(h.ctx.theme(), Theme::Light, "it counts all the same");
    h.get_by_label_contains("Could not save the settings");
}

#[test]
fn keys_do_not_reach_the_tree_behind_the_settings() {
    let file = SettingsFile::new();
    let mut h = file.open_window();
    played_tree(&mut h);
    let root = tree(h.state()).root();
    h.state_mut().loaded.as_mut().unwrap().view.selected = Some(root);
    open_dialog(&mut h);
    h.key_press(Key::ArrowDown);
    h.run_steps(2);
    assert_eq!(view(h.state()).selected, Some(root));
}

/// Renders the dialog in both themes (see `render_layout`).
#[test]
#[ignore]
fn render_settings() {
    let Some(out) = std::env::var_os("DIRSTAT_SNAPSHOT_DIR").map(PathBuf::from) else { return };
    for (theme, name) in [(ThemePreference::Dark, "settings-dark.png"), (ThemePreference::Light, "settings-light.png")] {
        let mut h = Harness::builder()
            .with_size(egui::vec2(1280.0, 840.0))
            .with_step_dt(1.0 / 60.0)
            .with_accessibility_check(false)
            .allow_missing_glyphs()
            .wgpu()
            .build_eframe(|cc| app(cc, Vec::new(), Method::Auto));
        h.state_mut().store.settings.theme = theme;
        h.ctx.set_theme(theme);
        played_tree(&mut h);
        open_dialog(&mut h);
        h.render().unwrap().save(out.join(name)).unwrap();
    }
}

#[test]
fn labels_cannot_be_selected_in_any_theme() {
    let file = SettingsFile::new();
    let h = file.open_window();
    for theme in [Theme::Light, Theme::Dark] {
        assert!(!h.ctx.style_of(theme).interaction.selectable_labels, "{theme:?}");
    }
}

#[test]
fn the_scan_method_is_remembered_but_not_the_one_from_the_command_line() {
    let file = SettingsFile::new();
    let mut h = file.open_window();
    assert_eq!(h.state().method, Method::Auto);
    let ctx = h.ctx.clone();
    h.state_mut().apply(Action::SetMethod(Method::Walk), &ctx);
    assert_eq!(file.saved().method, Method::Walk);
    let h = file.open_window();
    assert_eq!(h.state().method, Method::Walk);

    let mut h = file.open_window_with(Some(Method::Auto));
    assert_eq!(h.state().method, Method::Auto);
    h.state_mut().on_exit();
    assert_eq!(file.saved().method, Method::Walk);
}

#[test]
fn the_mft_is_not_the_only_method_without_the_rights_for_it() {
    use super::super::settings::usable_method;
    assert_eq!(usable_method(Method::Mft, false), Method::Auto);
    assert_eq!(usable_method(Method::Mft, true), if cfg!(windows) { Method::Mft } else { Method::Auto });
    for method in [Method::Auto, Method::Walk] {
        assert_eq!((usable_method(method, false), usable_method(method, true)), (method, method));
    }
}

#[test]
fn the_size_to_go_by_is_remembered() {
    let file = SettingsFile::new();
    let mut h = file.open_window();
    assert_eq!(h.state().store.settings.measure, Measure::Size);
    let ctx = h.ctx.clone();
    h.state_mut().apply(Action::MeasureBy(Measure::Disk), &ctx);
    assert_eq!(file.saved().measure, Measure::Disk);
    // A scan goes by it from the start.
    let mut h = file.open_window();
    let (tx, _progress) = played_scan(&mut h, "X:\\data");
    found_root(&tx, "X:\\data");
    let entry = |name: &str, size, on_disk| Entry { sizes: Sizes { size, on_disk }, ..file_entry(name, 0) };
    found_listing(&tx, 0, 1, vec![entry("online.mp4", 900_000, 0), entry("local.txt", 10_000, 12_288)]);
    wait_for_label(&mut h, "📄 local.txt");
    let root = tree(h.state()).root();
    assert_eq!(child_names(h.state(), root), ["local.txt", "online.mp4"]);
}

/// Up to version 0.8.2 there was no On disk column.
#[test]
fn columns_from_before_there_was_one_more_keep_their_widths() {
    let file = SettingsFile::new();
    fs::create_dir_all(file.path.parent().unwrap()).unwrap();
    fs::write(&file.path, r#"{"columns": {"tree": [130, 90, 75, 65], "exts": [80, 50, 60]}}"#).unwrap();
    let mut h = file.open_window();
    played_tree(&mut h);
    assert_close(&columns::shown(&h.ctx, "tree").widths[1..], &[130.0, 90.0, 85.0, 75.0, 65.0], "the tree");
    assert_close(&columns::shown(&h.ctx, "exts").widths[1..], &[80.0, 50.0, 60.0], "the file types");
}

/// Drags the line at `from` by `by`.
fn drag(h: &mut Harness<'_, App>, from: Pos2, by: egui::Vec2) {
    h.hover_at(from);
    h.step();
    h.drag_at(from);
    h.step();
    h.hover_at(from + by);
    h.step();
    h.drop_at(from + by);
    h.run_steps(3);
}

/// Where everything is that can be dragged: the top of the treemap, the left side of the file types
/// and the lines between the columns of both tables.
fn lines(h: &Harness<'_, App>) -> Vec<f32> {
    let mut lines = vec![h.get_by_label("Treemap").rect().top(), h.get_by_label("File types").rect().left()];
    lines.extend(columns::shown(&h.ctx, "tree").lines);
    lines.extend(columns::shown(&h.ctx, "exts").lines);
    lines
}

#[test]
fn the_layout_is_the_same_after_a_restart() {
    let file = SettingsFile::new();
    let mut h = file.open_window();
    played_tree(&mut h);
    let at_first = lines(&h);
    let treemap = h.get_by_label("Treemap").rect();
    drag(&mut h, treemap.left_top() + egui::vec2(100.0, -7.0), egui::vec2(0.0, -80.0));
    let types = h.get_by_label("File types").rect();
    drag(&mut h, egui::pos2(types.left() - 9.0, 200.0), egui::vec2(-90.0, 0.0));
    drag_column_line(&mut h, "tree", "Folders", 1, -30.0);
    drag_column_line(&mut h, "exts", "Extension", 0, -20.0);
    let changed = lines(&h);
    assert!((at_first[0] - changed[0] - 80.0).abs() < 8.0, "the treemap: {at_first:?} then {changed:?}");
    assert!((at_first[1] - changed[1] - 90.0).abs() < 10.0, "the file types: {at_first:?} then {changed:?}");
    h.state_mut().on_exit();

    for restart in 1..=3 {
        let mut h = file.open_window();
        played_tree(&mut h);
        for (line, (before, now)) in changed.iter().zip(lines(&h)).enumerate() {
            assert!((before - now).abs() <= 1.5, "line {line} is at {now} instead of {before} after restart {restart}");
        }
        h.state_mut().on_exit();
    }
}

#[test]
fn the_treemap_does_not_shrink_with_every_start() {
    let file = SettingsFile::new();
    let mut heights = Vec::new();
    for _ in 0..4 {
        let mut h = file.open_window();
        // The panels appear while the scan is running, with its progress above them.
        let (tx, _progress) = played_scan(&mut h, "X:\\data");
        found_root(&tx, "X:\\data");
        found_listing(&tx, 0, 1, vec![file_entry("notes.txt", 300_000)]);
        h.run_steps(3);
        h.get_by_label("Scanning X:\\data");
        finish_scan(&tx, Ok(()));
        wait(&mut h, "the finished scan", scanned);
        heights.push(h.state().treemap.shown_size().unwrap()[1]);
        h.state_mut().on_exit();
    }
    assert!(heights.iter().all(|height| height.abs_diff(heights[0]) <= 1), "{heights:?}");
}

#[test]
fn a_treemap_never_takes_all_the_room_at_the_start() {
    let file = SettingsFile::new();
    for (share, expected) in [(1.0, 0.9), (0.0, 0.2), (0.5, 0.5)] {
        let mut h = file.open_window();
        h.state_mut().store.settings.layout.treemap = Some(share);
        played_tree(&mut h);
        let got = h.state().store.settings.layout.treemap.unwrap();
        assert!((got - expected).abs() < 0.05, "{share} became {got}");
    }
}

#[test]
fn the_window_has_the_same_size_after_a_restart() {
    let window = |layout: &Layout| {
        let viewport = super::super::settings::sized_window(layout);
        (viewport.inner_size.unwrap(), viewport.maximized.unwrap())
    };
    assert_eq!(window(&Layout::default()), (egui::vec2(1280.0, 840.0), false));

    let file = SettingsFile::new();
    let mut h = file.open_window();
    h.set_size(egui::vec2(1000.0, 700.0));
    h.run_steps(2);
    // While it is maximized, it is remembered what size it goes back to.
    h.input_mut().viewports.get_mut(&egui::ViewportId::ROOT).unwrap().maximized = Some(true);
    h.set_size(egui::vec2(1920.0, 1080.0));
    h.run_steps(2);
    h.state_mut().on_exit();
    assert_eq!(window(&file.saved().layout), (egui::vec2(1000.0, 700.0), true));

    let tiny = Layout { window: Some([10.0, 2000.0]), ..Layout::default() };
    assert_eq!(window(&tiny), (egui::vec2(720.0, 2000.0), false), "not smaller than a window can be made");
}

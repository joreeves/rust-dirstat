//! The directory tree table (virtualized: only visible rows are laid out).

use eframe::egui::{self, Align, Align2, Color32, FontId, Key, Layout, RichText, Sense};
use egui_extras::TableBuilder;

use super::actions::{Action, can_delete, context_menu};
use super::columns::Columns;
use super::{View, WARNING_COLOR};
use crate::model::{Measure, Node, NodeId, Tree};
use crate::util::{format_count, format_size};

/// Bar colors per nesting level, like WinDirStat's subtree percentage column.
const LEVEL_COLORS: [Color32; 6] = [
    Color32::from_rgb(70, 110, 200),
    Color32::from_rgb(200, 90, 70),
    Color32::from_rgb(70, 160, 90),
    Color32::from_rgb(190, 150, 50),
    Color32::from_rgb(140, 90, 180),
    Color32::from_rgb(60, 150, 160),
];

/// Narrowest width of the Name column.
pub(super) const NAME_MIN_WIDTH: f32 = 140.0;
/// Room for column spacing, the scroll bar and panel margins.
pub(super) const CHROME_WIDTH: f32 = 48.0;
/// The default and the narrowest width of the columns after Name: % of parent, Size, On disk, Files
/// and Folders.
pub(super) const COLUMNS: [(f32, f32); 5] = [(120.0, 60.0), (85.0, 60.0), (85.0, 60.0), (80.0, 50.0), (70.0, 50.0)];
/// Which of these is On disk. Until version 0.9.0 it wasn't there.
pub(super) const ON_DISK_COLUMN: usize = 2;
/// Width the tree table needs with its default column sizes (keeps the File types panel from
/// covering it).
pub const MIN_WIDTH: f32 =
    NAME_MIN_WIDTH + COLUMNS[0].0 + COLUMNS[1].0 + COLUMNS[2].0 + COLUMNS[3].0 + COLUMNS[4].0 + CHROME_WIDTH;

pub fn show(ui: &mut egui::Ui, tree: &Tree, view: &mut View, actions: &mut Vec<Action>) {
    if view.rows_dirty {
        view.rebuild_rows(tree);
    }
    handle_keys(ui, tree, view, actions, true);
    let row_height = row_height(ui);
    // Name takes whatever width is left. The other columns keep the widths the user gave them
    // and clip, so they never grow on their own and the table always fits its panel.
    let columns = Columns::new(ui, "tree", NAME_MIN_WIDTH, &COLUMNS);
    // The size that the tree doesn't go by is less prominent.
    let sized = |measure: Measure, text: RichText| if measure == tree.measure() { text } else { text.weak() };
    node_table(ui, "tree", &columns, view)
        .header(22.0, |mut header| {
            header.col(|ui| {
                ui.strong("Name");
            });
            header.col(|ui| {
                ui.strong("% of parent");
            });
            for measure in Measure::ALL {
                let heading = RichText::new(measure.label());
                header.col(|ui| right(ui, if measure == tree.measure() { heading.strong() } else { heading.weak() }));
            }
            header.col(|ui| right(ui, RichText::new("Files").strong()));
            header.col(|ui| right(ui, RichText::new("Folders").strong()));
        })
        .body(|body| {
            body.rows(row_height, view.rows.len(), |mut row| {
                let (id, depth) = view.rows[row.index()];
                let n = tree.node(id);
                row.set_selected(view.selected == Some(id));
                columns.highlight(&mut row);
                row.col(|ui| {
                    ui.add_space(f32::from(depth) * 16.0);
                    if n.is_dir() && !n.children.is_empty() {
                        if expander(ui, view.expanded.contains(&id)).clicked() {
                            actions.push(Action::Toggle(id));
                        }
                    } else {
                        ui.add_space(18.0);
                    }
                    let mut text = RichText::new(format!("{} {}", icon(n), n.name()));
                    if n.is_synthetic() {
                        text = text.italics();
                    }
                    if n.is_unreadable() {
                        text = text.color(WARNING_COLOR);
                    }
                    if n.is_pending() {
                        text = text.weak();
                    }
                    let label = ui.label(text);
                    if n.is_unreadable() {
                        label.on_hover_text("This folder, or part of it, could not be read (access denied?)");
                    } else if n.is_pending() {
                        label.on_hover_text("The scan hasn't read this folder yet");
                    }
                });
                row.col(|ui| percent_bar(ui, tree, id, depth));
                for measure in Measure::ALL {
                    row.col(|ui| right(ui, sized(measure, RichText::new(format_size(n.sizes().by(measure))))));
                }
                row.col(|ui| {
                    if n.is_dir() {
                        right(ui, format_count(n.files));
                    }
                });
                row.col(|ui| {
                    if n.is_dir() {
                        right(ui, format_count(n.dirs));
                    }
                });
                columns.note_pointer(&row);
                let response = row.response();
                if response.double_clicked() {
                    actions.push(if n.is_dir() { Action::Toggle(id) } else { Action::Open(id) });
                } else if response.clicked() || response.secondary_clicked() {
                    actions.push(Action::Select { id, reveal: false });
                }
                response.context_menu(|ui| context_menu(ui, tree, id, view.scanning, actions));
            });
        });
    view.tree_min_width = columns.chosen_width() + CHROME_WIDTH;
    columns.lines(ui);
}

/// The height of a table row.
pub(super) fn row_height(ui: &egui::Ui) -> f32 {
    ui.text_style_height(&egui::TextStyle::Body).max(16.0) + 4.0
}

/// A table of nodes (`view.rows`), scrolled to the selected one if it was just selected from
/// elsewhere.
pub(super) fn node_table<'a>(ui: &'a mut egui::Ui, id: &'static str, columns: &Columns, view: &mut View) -> TableBuilder<'a> {
    let scroll_row = if std::mem::take(&mut view.scroll_to_selected) {
        view.selected.and_then(|s| view.rows.iter().position(|&(id, _)| id == s))
    } else {
        None
    };
    table(ui, id, columns, scroll_row)
}

/// A table whose rows can be clicked, with row number `scroll_row` in view.
pub(super) fn table<'a>(ui: &'a mut egui::Ui, id: &'static str, columns: &Columns, scroll_row: Option<usize>) -> TableBuilder<'a> {
    let table = columns.add_to(
        TableBuilder::new(ui)
            .id_salt(id)
            .striped(true)
            .animate_scrolling(false)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center)),
    );
    match scroll_row {
        // Instant, and only as far as needed (no movement if the row is already visible).
        Some(row) => table.scroll_to_row(row, None),
        None => table,
    }
}

/// The icon shown before a node's name.
pub(super) fn icon(n: Node) -> &'static str {
    if n.is_synthetic() {
        "🗄"
    } else if n.is_link() {
        "🔗"
    } else if n.is_dir() {
        "📁"
    } else {
        "📄"
    }
}

/// A painted disclosure triangle (the default fonts lack the arrow glyphs).
pub(super) fn expander(ui: &mut egui::Ui, open: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(18.0, 16.0), Sense::click());
    let color = if response.hovered() { ui.visuals().strong_text_color() } else { ui.visuals().weak_text_color() };
    let c = rect.center();
    let points = if open {
        vec![c + egui::vec2(-4.5, -2.5), c + egui::vec2(4.5, -2.5), c + egui::vec2(0.0, 3.5)]
    } else {
        vec![c + egui::vec2(-2.5, -4.5), c + egui::vec2(3.5, 0.0), c + egui::vec2(-2.5, 4.5)]
    };
    ui.painter().add(egui::Shape::convex_polygon(points, color, egui::Stroke::NONE));
    response
}

pub(super) fn right(ui: &mut egui::Ui, text: impl Into<egui::WidgetText>) {
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.label(text);
    });
}

fn percent_bar(ui: &mut egui::Ui, tree: &Tree, id: NodeId, depth: u16) {
    let n = tree.node(id);
    let whole = n.parent.map_or(n.weight, |p| tree.node(p).weight);
    let frac = if whole == 0 { 0.0 } else { n.weight as f32 / whole as f32 };
    let height = (ui.available_height() - 6.0).max(8.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), height), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 2.0, ui.visuals().extreme_bg_color);
    let mut fill = rect;
    fill.set_width(rect.width() * frac.clamp(0.0, 1.0));
    painter.rect_filled(fill, 2.0, LEVEL_COLORS[usize::from(depth) % LEVEL_COLORS.len()]);
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        format!("{:.1}%", frac * 100.0),
        FontId::proportional(11.0),
        ui.visuals().strong_text_color(),
    );
}

/// Arrow keys move the selection and Left/Right collapse/expand. When `editable`, Enter opens
/// a file and Delete deletes; otherwise Enter only expands or collapses folders. While a dialog
/// or a menu is open the keys are meant for that.
pub(super) fn handle_keys(ui: &egui::Ui, tree: &Tree, view: &View, actions: &mut Vec<Action>, editable: bool) {
    let elsewhere = !view.keys || ui.ctx().egui_wants_keyboard_input() || egui::Popup::is_any_open(ui.ctx());
    if elsewhere || view.rows.is_empty() {
        return;
    }
    let (down, up, right, left, enter, delete, home, end) = ui.input(|i| {
        (
            i.key_pressed(Key::ArrowDown),
            i.key_pressed(Key::ArrowUp),
            i.key_pressed(Key::ArrowRight),
            i.key_pressed(Key::ArrowLeft),
            i.key_pressed(Key::Enter),
            i.key_pressed(Key::Delete),
            i.key_pressed(Key::Home),
            i.key_pressed(Key::End),
        )
    });
    let select = |actions: &mut Vec<Action>, id: NodeId| actions.push(Action::Select { id, reveal: true });
    if home {
        select(actions, view.rows[0].0);
    }
    if end {
        select(actions, view.rows[view.rows.len() - 1].0);
    }
    let Some(sel) = view.selected else {
        if down {
            select(actions, view.rows[0].0);
        }
        return;
    };
    let Some(idx) = view.rows.iter().position(|&(id, _)| id == sel) else { return };
    let node = tree.node(sel);
    if down && idx + 1 < view.rows.len() {
        select(actions, view.rows[idx + 1].0);
    }
    if up && idx > 0 {
        select(actions, view.rows[idx - 1].0);
    }
    if right && node.is_dir() && !view.expanded.contains(&sel) {
        actions.push(Action::Toggle(sel));
    }
    if left {
        if node.is_dir() && view.expanded.contains(&sel) {
            actions.push(Action::Toggle(sel));
        } else if let Some(p) = node.parent {
            select(actions, p);
        }
    }
    if enter && node.is_dir() {
        actions.push(Action::Toggle(sel));
    } else if enter && editable {
        actions.push(Action::Open(sel));
    }
    if editable && delete && can_delete(tree, sel) {
        actions.push(Action::AskDelete(sel));
    }
}

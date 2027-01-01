//! Column widths that the user changes by dragging the lines between a table's columns.
//!
//! `egui_extras` tables can resize their own columns, but that only works when the column that
//! takes the leftover width is the last one. Here it's the first one (the name), and then a
//! dragged line stays where it is while its column jumps to its widest or narrowest. So these
//! tables get plain fixed widths from [`Columns`], which also draws the lines and moves them.
//!
//! Dragging a line moves that line and nothing else: the column on one side gets wider, the
//! one on the other side narrower. A column that is as narrow as it gets passes the push on to
//! the column behind it. Double-clicking a line puts all columns back to their default widths.

use eframe::egui::{self, CursorIcon, Id, Rect, Sense};
use egui_extras::{Column, TableBuilder, TableRow};

/// What is remembered about a table's columns from frame to frame.
#[derive(Clone, Default)]
struct State {
    /// The widths chosen for every column but the first, which takes what is left.
    rest: Vec<f32>,
    drag: Option<Drag>,
}

/// A line being dragged.
#[derive(Clone)]
struct Drag {
    /// The line after this column.
    line: usize,
    /// All the widths when the drag began. The drag is worked out from these each frame, so
    /// moving the pointer back also gives back what other columns were pushed out of.
    widths: Vec<f32>,
}

/// The tables whose columns are remembered from one start to the next: a scan, its file types, its
/// duplicate files and a comparison.
pub const TABLES: [&str; 4] = ["tree", "exts", "duplicates", "diff"];

/// Where the columns of the table called `name` are remembered.
fn state_id(name: &'static str) -> Id {
    Id::unique(("columns", name))
}

/// The widths of the columns after the first one as the user chose them, once the table has been
/// on screen.
pub fn widths(ctx: &egui::Context, name: &'static str) -> Option<Vec<f32>> {
    ctx.data(|d| d.get_temp::<State>(state_id(name))).map(|state| state.rest)
}

/// Gives the table the widths that [`widths`] returned some other time.
pub fn set_widths(ctx: &egui::Context, name: &'static str, widths: Vec<f32>) {
    ctx.data_mut(|d| d.insert_temp(state_id(name), State { rest: widths, drag: None }));
}

/// The columns of one table, for one frame.
pub struct Columns {
    id: Id,
    /// The narrowest each column gets.
    mins: Vec<f32>,
    /// The widths of all columns but the first before the user changes any.
    defaults: Vec<f32>,
    /// Every column's width in this frame.
    widths: Vec<f32>,
    state: State,
    /// Where the table starts.
    left: f32,
    top: f32,
    spacing: f32,
    row_spacing: f32,
    /// The row the pointer was in when the last frame was drawn.
    pointed_at: Option<usize>,
}

impl Columns {
    /// Works out this frame's widths. Call it right before building the table, in the `Ui` the
    /// table goes into.
    ///
    /// The first column is at least `first_min` wide and takes the width the others leave.
    /// `rest` gives the default and the narrowest width of each of the others.
    pub fn new(ui: &egui::Ui, name: &'static str, first_min: f32, rest: &[(f32, f32)]) -> Self {
        let id = state_id(name);
        let defaults: Vec<f32> = rest.iter().map(|c| c.0).collect();
        let mins: Vec<f32> = std::iter::once(first_min).chain(rest.iter().map(|c| c.1)).collect();
        let mut state = ui.data(|d| d.get_temp::<State>(id)).unwrap_or_default();
        if state.rest.len() != defaults.len() {
            state = State { rest: defaults.clone(), drag: None };
        }
        let egui::Vec2 { x: spacing, y: row_spacing } = ui.spacing().item_spacing;
        // What the table has for its columns: it keeps room for its scroll bar.
        let room = ui.available_width() - ui.spacing().scroll.allocated_width() - spacing * rest.len() as f32;
        let widths = fit(&state.rest, &mins, room);
        let start = ui.cursor().min;
        let pointed_at = ui.data_mut(|d| d.remove_temp(id.with("pointed at")));
        Self { id, mins, defaults, widths, state, left: start.x, top: start.y, spacing, row_spacing, pointed_at }
    }

    /// Gives `table` its columns.
    pub fn add_to<'a>(&self, table: TableBuilder<'a>) -> TableBuilder<'a> {
        self.widths.iter().fold(table.resizable(false), |table, &width| table.column(Column::exact(width).clip(true)))
    }

    /// Highlights `row` if the pointer is in it. Call this before adding the row's cells, and
    /// [`Self::note_pointer`] after.
    ///
    /// The table would do it too, but only while nothing in the row takes the pointer for itself.
    /// The lines between the columns do, and so does the arrow that opens a folder: the whole row
    /// flickered whenever the pointer crossed one of them.
    pub fn highlight(&self, row: &mut TableRow<'_, '_>) {
        row.set_hovered(self.pointed_at == Some(row.index()));
    }

    /// Remembers for the next frame whether the pointer is in `row`. (Not while something is being
    /// dragged, like a line: that isn't about the rows it passes.)
    pub fn note_pointer(&self, row: &TableRow<'_, '_>) {
        let cells = row.response();
        let ctx = &cells.ctx;
        // Up to the middle of the space around the row, so there is no gap between two rows.
        let rect = cells.interact_rect.expand2(egui::vec2(self.spacing, self.row_spacing) / 2.0);
        if cells.enabled() && ctx.dragged_id().is_none() && ctx.rect_contains_pointer(cells.layer_id, rect) {
            ctx.data_mut(|d| d.insert_temp(self.id.with("pointed at"), row.index()));
        }
    }

    /// The width the columns need as the user sized them, with the first one at its narrowest.
    pub fn chosen_width(&self) -> f32 {
        self.mins[0] + self.state.rest.iter().sum::<f32>()
    }

    /// Draws the lines between the columns and lets the pointer drag them. Call it right after
    /// the table.
    pub fn lines(mut self, ui: &mut egui::Ui) {
        let bottom = ui.min_rect().bottom();
        let grab = ui.style().interaction.resize_grab_radius_side;
        let pointer_busy = ui.input(|i| i.pointer.any_down() || i.pointer.any_pressed());
        let mut changed = false;
        let mut x = self.left - self.spacing / 2.0;
        #[cfg(test)]
        let mut shown = Vec::new();
        for line in 0..self.widths.len() - 1 {
            x += self.widths[line] + self.spacing;
            #[cfg(test)]
            shown.push(x);
            let rect = Rect::from_x_y_ranges(x..=x, self.top..=bottom).expand2(egui::vec2(grab, 0.0));
            let response = ui.interact(rect, self.id.with(line), Sense::click_and_drag());
            if response.double_clicked() {
                self.state = State { rest: self.defaults.clone(), drag: None };
                changed = true;
            } else if response.dragged() {
                let drag = self.state.drag.get_or_insert_with(|| Drag { line, widths: self.widths.clone() });
                let moved = ui.input(|i| Some(i.pointer.latest_pos()?.x - i.pointer.press_origin()?.x));
                if let Some(moved) = moved.filter(|_| drag.line == line) {
                    self.state.rest = shift(&drag.widths, &self.mins, line, moved).split_off(1);
                    changed = true;
                }
            } else if self.state.drag.as_ref().is_some_and(|d| d.line == line) {
                self.state.drag = None;
            }
            let hovered = response.hovered() && !pointer_busy;
            if hovered || response.dragged() {
                ui.set_cursor_icon(CursorIcon::ResizeColumn);
            }
            let stroke = if response.dragged() {
                ui.visuals().widgets.active.bg_stroke
            } else if hovered {
                ui.visuals().widgets.hovered.bg_stroke
            } else {
                ui.visuals().widgets.noninteractive.bg_stroke
            };
            ui.painter().vline(x, self.top..=bottom, stroke);
        }
        #[cfg(test)]
        ui.data_mut(|d| d.insert_temp(self.id.with("shown"), Shown { lines: shown, widths: self.widths.clone() }));
        if changed {
            // The table was laid out before the line moved: show the new widths right away.
            ui.ctx().request_repaint();
        }
        ui.data_mut(|d| d.insert_temp(self.id, self.state));
    }
}

/// The widths of all columns when there are `room` points for them: the first column takes what
/// the chosen widths of the `rest` leave. When that isn't enough for its narrowest width, every
/// column gives up the same share of what it has above its own narrowest. (Only when even the
/// narrowest widths don't fit is the result wider than `room`.)
fn fit(rest: &[f32], mins: &[f32], room: f32) -> Vec<f32> {
    let mut widths: Vec<f32> = mins.to_vec();
    for (width, &chosen) in widths.iter_mut().skip(1).zip(rest) {
        *width = width.max(chosen);
    }
    let spare = room - widths.iter().sum::<f32>();
    if spare >= 0.0 {
        widths[0] += spare;
        return widths;
    }
    let above: f32 = widths.iter().zip(mins).map(|(width, min)| width - min).sum();
    let keep = if above > 0.0 { ((above + spare) / above).max(0.0) } else { 0.0 };
    for (width, min) in widths.iter_mut().zip(mins) {
        *width = min + (*width - min) * keep;
    }
    widths
}

/// The widths after the line behind column `line` has been dragged `by` points (to the right
/// when positive). The column the line moves away from grows by what the columns ahead of the
/// line can give: the nearest one first, down to its narrowest, then the one behind that. The
/// sum stays the same.
fn shift(widths: &[f32], mins: &[f32], line: usize, by: f32) -> Vec<f32> {
    let mut widths = widths.to_vec();
    let (grows, mut gives): (usize, Box<dyn Iterator<Item = usize>>) =
        if by > 0.0 { (line, Box::new(line + 1..widths.len())) } else { (line + 1, Box::new((0..=line).rev())) };
    let mut wanted = by.abs();
    while wanted > 0.0
        && let Some(i) = gives.next()
    {
        let given = wanted.min((widths[i] - mins[i]).max(0.0));
        widths[i] -= given;
        widths[grows] += given;
        wanted -= given;
    }
    widths
}

/// What a table's columns looked like in the last frame, for tests to aim at.
#[cfg(test)]
#[derive(Clone)]
pub struct Shown {
    /// Where the lines between the columns are (x).
    pub lines: Vec<f32>,
    /// Every column's width.
    pub widths: Vec<f32>,
}

#[cfg(test)]
pub fn shown(ctx: &egui::Context, name: &'static str) -> Shown {
    ctx.data(|d| d.get_temp(state_id(name).with("shown"))).expect("the table has been shown")
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINS: [f32; 4] = [140.0, 60.0, 60.0, 50.0];

    #[test]
    fn a_dragged_line_takes_from_the_column_it_moves_into() {
        let widths = [300.0, 120.0, 85.0, 80.0];
        // To the right: the column before the line grows, the one after it shrinks.
        assert_eq!(shift(&widths, &MINS, 1, 10.0), [300.0, 130.0, 75.0, 80.0]);
        // To the left: the other way round.
        assert_eq!(shift(&widths, &MINS, 1, -10.0), [300.0, 110.0, 95.0, 80.0]);
        assert_eq!(shift(&widths, &MINS, 0, -25.0), [275.0, 145.0, 85.0, 80.0]);
        assert_eq!(shift(&widths, &MINS, 1, 0.0), widths);
    }

    #[test]
    fn a_column_at_its_narrowest_passes_the_push_on() {
        let widths = [300.0, 120.0, 85.0, 80.0];
        // 25 from the third column, the other 15 from the fourth.
        assert_eq!(shift(&widths, &MINS, 1, 40.0), [300.0, 160.0, 60.0, 65.0]);
        // Everything to the right is at its narrowest: the line stops there.
        assert_eq!(shift(&widths, &MINS, 1, 500.0), [300.0, 175.0, 60.0, 50.0]);
        // To the left: the second column first, then the first.
        assert_eq!(shift(&widths, &MINS, 1, -100.0), [260.0, 60.0, 185.0, 80.0]);
        assert_eq!(shift(&widths, &MINS, 1, -500.0), [140.0, 60.0, 305.0, 80.0]);
        for by in [-500.0, -33.0, 7.5, 500.0] {
            for line in 0..3 {
                assert_eq!(shift(&widths, &MINS, line, by).iter().sum::<f32>(), 585.0, "line {line} by {by}");
            }
        }
    }

    #[test]
    fn the_first_column_takes_what_the_others_leave() {
        let chosen = [120.0, 85.0, 80.0];
        assert_eq!(fit(&chosen, &MINS, 600.0), [315.0, 120.0, 85.0, 80.0]);
        assert_eq!(fit(&chosen, &MINS, 425.0), [140.0, 120.0, 85.0, 80.0]);
        // A chosen width below a column's narrowest counts as its narrowest.
        assert_eq!(fit(&[10.0, 85.0, 80.0], &MINS, 600.0), [375.0, 60.0, 85.0, 80.0]);
    }

    #[test]
    fn columns_shrink_together_when_the_table_is_too_narrow_for_them() {
        // 115 above the narrowest widths in all (60, 25 and 30); room for 46 of it, which is 40%.
        assert_eq!(fit(&[120.0, 85.0, 80.0], &MINS, 356.0), [140.0, 84.0, 70.0, 62.0]);
        // Too narrow even for the narrowest widths: those are kept.
        assert_eq!(fit(&[120.0, 85.0, 80.0], &MINS, 200.0), MINS);
    }
}

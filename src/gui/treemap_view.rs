//! The treemap panel: renders on a background thread into a texture, then handles hover,
//! selection, zoom and the context menu on top of it.

use std::sync::Arc;

use eframe::egui::{
    self, Align2, Color32, ColorImage, FontId, Pos2, Rect, RectAlign, Response, RichText, Sense, Stroke, StrokeKind,
    TextureHandle, TextureOptions, Tooltip, Vec2, pos2,
};

use super::actions::{Action, context_menu};
use super::task::{Crashed, Task};
use super::{View, diff_view};
use crate::diff::Diff;
use crate::model::{NodeId, Tree};
use crate::treemap::{self, Layout, Outline, Paint};
use crate::util::{format_count, format_size, percent};

/// What the treemap shows: a scan, colored by file type, or a comparison, where tile areas are
/// the bytes that differ and colors show how they differ.
#[derive(Clone)]
pub enum Source {
    Scan(Arc<Tree>),
    Diff(Arc<Diff>),
}

impl Source {
    pub fn tree(&self) -> &Tree {
        match self {
            Source::Scan(tree) => tree,
            Source::Diff(diff) => &diff.tree,
        }
    }
}

/// Everything that determines the rendered image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Key {
    zoom: NodeId,
    size: [usize; 2],
    generation: u64,
    dark: bool,
    /// File type drawn highlighted (baked into the image, so hovering costs nothing extra).
    highlight: Option<u32>,
}

struct Rendered {
    outline: Arc<Outline>,
    layout: Arc<Layout>,
    image: ColorImage,
}

#[derive(Default)]
pub struct TreemapView {
    texture: Option<TextureHandle>,
    /// Layout matching the current texture.
    layout: Option<Arc<Layout>>,
    shown: Option<Key>,
    /// The image being rendered, and what it shows.
    pending: Option<(Key, Task<Rendered>)>,
    /// What an image couldn't be rendered of (the work crashed). It would fail again, so that has
    /// to wait until something is different.
    failed: Option<Key>,
    /// The tree's sizes as the layout wants them, and the generation they were taken at. Kept
    /// so that a new size or zoom only needs a new layout, which is quick enough to follow a
    /// resize as it happens.
    outline: Option<(u64, Arc<Outline>)>,
    /// Bumped whenever the tree changes.
    generation: u64,
    context_node: Option<NodeId>,
    /// The tooltip on screen: its size, and which side of the pointer it is on.
    tooltip: Option<(Vec2, RectAlign)>,
    /// Screen area of the treemap in the last frame.
    last_rect: Option<Rect>,
}

impl TreemapView {
    /// Forget everything (new tree).
    pub fn reset(&mut self) {
        *self = Self { generation: self.generation + 1, ..Default::default() };
    }

    /// The tree changed in place (delete, rescan, a running scan): re-render, keeping the old image meanwhile.
    pub fn invalidate(&mut self) {
        self.generation += 1;
    }

    /// Screen rectangle of the tile showing `id`, if it has its own tile.
    #[cfg(test)]
    pub(crate) fn tile_rect(&self, tree: &Tree, id: NodeId) -> Option<Rect> {
        let (layout, rect) = (self.layout.as_ref()?, self.last_rect?);
        let (idx, exact) = layout.find(tree, id)?;
        let r = layout.items[idx].rect;
        let (sx, sy) = (rect.width() / layout.width, rect.height() / layout.height);
        exact.then(|| {
            Rect::from_min_max(
                pos2(rect.min.x + r.x0 * sx, rect.min.y + r.y0 * sy),
                pos2(rect.min.x + r.x1 * sx, rect.min.y + r.y1 * sy),
            )
        })
    }

    /// Screen position of the center of the tile showing `id`, if it has its own tile.
    #[cfg(test)]
    pub(crate) fn tile_center(&self, tree: &Tree, id: NodeId) -> Option<Pos2> {
        self.tile_rect(tree, id).map(|r| r.center())
    }

    /// True once a rendered image for the current tree is on screen.
    #[cfg(test)]
    pub(crate) fn is_current(&self) -> bool {
        self.shown.is_some_and(|k| k.generation == self.generation) && self.pending.is_none()
    }

    /// The file type highlighted in the image on screen (`None` before the first image).
    #[cfg(test)]
    pub(crate) fn shown_highlight(&self) -> Option<Option<u32>> {
        self.shown.map(|k| k.highlight)
    }

    /// True while an image is being rendered.
    #[cfg(test)]
    pub(crate) fn is_rendering(&self) -> bool {
        self.pending.is_some()
    }

    /// Which state of the tree the image on screen shows (`None` before the first image).
    #[cfg(test)]
    pub(crate) fn shown_generation(&self) -> Option<u64> {
        self.shown.map(|k| k.generation)
    }

    /// The size in pixels of the image on screen.
    #[cfg(test)]
    pub(crate) fn shown_size(&self) -> Option<[usize; 2]> {
        self.shown.map(|k| k.size)
    }

    /// The outline the image on screen was laid out from.
    #[cfg(test)]
    pub(crate) fn outline(&self) -> Option<Arc<Outline>> {
        self.outline.as_ref().map(|(_, outline)| outline.clone())
    }

    /// True once the image on screen is current and rooted at `zoom`.
    #[cfg(test)]
    pub(crate) fn is_showing(&self, zoom: NodeId) -> bool {
        self.is_current() && self.shown.is_some_and(|k| k.zoom == zoom)
    }
}

pub fn show(ui: &mut egui::Ui, source: &Source, view: &mut View, tm: &mut TreemapView, actions: &mut Vec<Action>) {
    let tree = source.tree();
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.strong("Treemap");
        let zoom_path = match source {
            Source::Scan(_) => tree.path_or_name(view.zoom),
            Source::Diff(diff) => diff.display_path(view.zoom),
        };
        ui.label(RichText::new(zoom_path).monospace());
        if view.zoom != tree.root() {
            if ui.small_button("⬆ Zoom out").clicked() {
                actions.push(Action::ZoomOut);
            }
            if ui.small_button("Reset").clicked() {
                actions.push(Action::ZoomReset);
            }
        }
        let hint = match source {
            Source::Scan(_) => "double-click a tile to zoom in • right-click for actions",
            Source::Diff(_) => "areas show the bytes that differ • double-click a tile to zoom in • right-click for actions",
        };
        ui.label(RichText::new(hint).weak());
    });
    ui.add_space(2.0);

    let rect = ui.available_rect_before_wrap();
    if rect.width() < 2.0 || rect.height() < 2.0 {
        return;
    }
    let response = ui.allocate_rect(rect, Sense::click());
    tm.last_rect = Some(rect);
    let ctx = ui.ctx().clone();
    let ppp = ctx.pixels_per_point();
    let max_side = ctx.input(|i| i.max_texture_side).max(1);
    let size = [
        ((rect.width() * ppp).round() as usize).clamp(1, max_side),
        ((rect.height() * ppp).round() as usize).clamp(1, max_side),
    ];
    let background = ui.visuals().extreme_bg_color;
    let key = Key { zoom: view.zoom, size, generation: tm.generation, dark: ui.visuals().dark_mode, highlight: view.highlight_ext };

    receive(tm, &ctx);
    request(tm, source, key, background, &ctx);

    let painter = ui.painter_at(rect);
    match &tm.texture {
        Some(tex) => {
            painter.image(tex.id(), rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
        }
        None => {
            painter.rect_filled(rect, 0.0, background);
            painter.text(rect.center(), Align2::CENTER_CENTER, "Rendering…", FontId::proportional(16.0), ui.visuals().weak_text_color());
        }
    }
    let zoomed = tree.node(view.zoom);
    if zoomed.weight == 0 {
        let text = match source {
            Source::Scan(_) if zoomed.size > 0 => "Nothing in here takes up space on the disk",
            Source::Scan(_) => "Nothing to show (empty)",
            Source::Diff(_) => "No differences in size here",
        };
        painter.text(rect.center(), Align2::CENTER_CENTER, text, FontId::proportional(16.0), ui.visuals().weak_text_color());
    }
    let Some(layout) = &tm.layout else { return };
    if layout.width <= 0.0 || layout.height <= 0.0 {
        return;
    }

    let (sx, sy) = (rect.width() / layout.width, rect.height() / layout.height);
    let to_screen = |r: treemap::Rect| {
        Rect::from_min_max(
            pos2(rect.min.x + r.x0 * sx, rect.min.y + r.y0 * sy),
            pos2(rect.min.x + r.x1 * sx, rect.min.y + r.y1 * sy),
        )
    };
    let hit = |p: Pos2| layout.hit_test((p.x - rect.min.x) / sx, (p.y - rect.min.y) / sy);

    if let Some(sel) = view.selected
        && tree.is_reachable(sel)
        && let Some((idx, _)) = layout.find(tree, sel)
    {
        let r = to_screen(layout.items[idx].rect);
        painter.rect_stroke(r, 0.0, Stroke::new(3.0, Color32::BLACK), StrokeKind::Inside);
        painter.rect_stroke(r.shrink(1.0), 0.0, Stroke::new(1.5, Color32::WHITE), StrokeKind::Inside);
    }

    let hovered = response.hover_pos().and_then(hit);
    if let Some(i) = hovered {
        let r = to_screen(layout.items[i].rect);
        painter.rect_stroke(r, 0.0, Stroke::new(1.0, Color32::from_white_alpha(200)), StrokeKind::Inside);
    }

    if response.double_clicked() {
        if let Some(i) = hovered {
            actions.push(Action::Zoom(layout.items[i].node));
        }
    } else if (response.clicked() || response.secondary_clicked())
        && let Some(i) = hovered {
            actions.push(Action::Select { id: layout.items[i].node, reveal: true });
        }
    if response.secondary_clicked() {
        tm.context_node = hovered.map(|i| layout.items[i].node);
    }

    match hovered {
        Some(i) => tooltip_at_pointer(&response, &mut tm.tooltip, |ui| match source {
            Source::Scan(tree) => tooltip(ui, tree, view.zoom, layout, i),
            Source::Diff(diff) => diff_view::tooltip(ui, diff, layout.items[i].node),
        }),
        None => tm.tooltip = None,
    }
    let context_node = tm.context_node;
    response.context_menu(|ui| {
        if let Some(id) = context_node.filter(|&id| tree.is_reachable(id)) {
            match source {
                Source::Scan(tree) => context_menu(ui, tree, id, view.scanning, actions),
                Source::Diff(diff) => diff_view::context_menu(ui, diff, id, actions),
            }
        }
    });
}

/// Which sides of the pointer a tooltip can be on, the best one first.
const TOOLTIP_SIDES: [RectAlign; 4] = [RectAlign::BOTTOM_START, RectAlign::TOP_START, RectAlign::BOTTOM_END, RectAlign::TOP_END];
/// How far from the pointer it is.
const TOOLTIP_GAP: f32 = 12.0;

/// Like [`Response::on_hover_ui_at_pointer`], for a tooltip that says something else for every
/// tile. `shown` is what is remembered about it from frame to frame.
///
/// egui lays a tooltip out as wide as it was in the last frame, and places it as if it still had
/// that size. With other text in it, it would be in the wrong place for one frame when the pointer
/// gets to another tile. That shows near the bottom of the window, where it goes above the pointer.
fn tooltip_at_pointer(response: &Response, shown: &mut Option<(Vec2, RectAlign)>, contents: impl FnOnce(&mut egui::Ui)) {
    let before = *shown;
    // It stays on its side of the pointer for as long as it fits there, instead of jumping to and
    // fro between a tile with a short path and one with a long path.
    let side = before.map_or(TOOLTIP_SIDES[0], |(_, side)| side);
    let mut tooltip = Tooltip::for_enabled(response).at_pointer().gap(TOOLTIP_GAP);
    tooltip.popup = tooltip.popup.align(side).align_alternatives(&TOOLTIP_SIDES);
    let area = tooltip.show(|ui| {
        ui.set_max_width(ui.spacing().tooltip_width);
        contents(ui);
    });
    let ctx = &response.ctx;
    *shown = area.zip(ctx.pointer_hover_pos()).map(|(area, pointer)| {
        let size = area.response.rect.size();
        let sides = std::iter::once(side).chain(TOOLTIP_SIDES);
        let side = RectAlign::find_best_align(sides, ctx.content_rect(), Rect::from_pos(pointer), TOOLTIP_GAP, size);
        (size, side.unwrap_or_default())
    });
    // Now that its size is known, do this frame over before anyone sees it. (When it has just
    // opened, egui keeps it invisible for the first frame.)
    if before.is_some() && shown.is_some() && *shown != before {
        ctx.request_discard("the treemap's tooltip has another size");
    }
}

fn tooltip(ui: &mut egui::Ui, tree: &Tree, zoom: NodeId, layout: &Layout, i: usize) {
    let item = &layout.items[i];
    let n = tree.node(item.node);
    let of_view = percent(n.weight, tree.node(zoom).weight);
    ui.strong(n.name());
    ui.label(RichText::new(tree.path_or_name(item.node)).monospace().weak());
    ui.label(format!("{}, {} on disk  ({of_view:.2}% of view)", format_size(n.size), format_size(n.on_disk)));
    if n.is_dir() {
        ui.label(format!("{} files, {} folders", format_count(n.files), format_count(n.dirs)));
    } else if let Some(e) = tree.ext(n.ext) {
        ui.label(format!("Type: {}", e.display_name()));
    }
}

fn receive(tm: &mut TreemapView, ctx: &egui::Context) {
    let Some((key, result)) = tm.pending.as_ref().and_then(|(key, task)| Some((*key, task.poll()?))) else { return };
    tm.pending = None;
    match result {
        Ok(r) => {
            match &mut tm.texture {
                Some(t) => t.set(r.image, TextureOptions::NEAREST),
                None => tm.texture = Some(ctx.load_texture("treemap", r.image, TextureOptions::NEAREST)),
            }
            tm.layout = Some(r.layout);
            tm.outline = Some((key.generation, r.outline));
            tm.shown = Some(key);
        }
        Err(Crashed) => tm.failed = Some(key),
    }
}

/// Starts a render for `key` unless that is what's shown or a render is running. (A running one
/// asks for a new frame when it's done, and that frame starts the next: while the panel is being
/// resized, one render follows the other.)
fn request(tm: &mut TreemapView, source: &Source, key: Key, background: Color32, ctx: &egui::Context) {
    if tm.shown == Some(key) || tm.failed == Some(key) || tm.pending.is_some() {
        return;
    }
    // Only the highlight changed: draw the same layout again.
    let same_layout = tm.shown.is_some_and(|s| Key { highlight: key.highlight, ..s } == key);
    let layout = tm.layout.clone().filter(|_| same_layout);
    let outline = tm.outline.as_ref().filter(|(generation, _)| *generation == key.generation).map(|(_, outline)| outline.clone());
    let source = source.clone();
    let render = move || {
        let [w, h] = key.size;
        let outline = outline.unwrap_or_else(|| Arc::new(Outline::new(source.tree())));
        let layout = layout.unwrap_or_else(|| Arc::new(outline.layout(source.tree(), key.zoom, w as f32, h as f32)));
        let pixels = match &source {
            Source::Scan(tree) => treemap::render(&layout, tree, w, h, background, key.highlight),
            // Here the highlight is a status: light up the files that differ that way.
            Source::Diff(diff) => treemap::render_with(&layout, w, h, background, |item| {
                let status = diff.color_status(item.node);
                let lit = key.highlight == Some(status.index() as u32) && diff.tree.node(item.node).is_file();
                Paint { color: status.rgb(), lit }
            }),
        };
        Rendered { outline, layout, image: ColorImage::new([w, h], pixels) }
    };
    // (If the thread can't be started, the next frame tries again.)
    tm.pending = Task::spawn("treemap", ctx, render).ok().map(|task| (key, task));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_image_that_crashes_is_not_tried_again_until_something_changes() {
        let ctx = egui::Context::default();
        let source = Source::Scan(Arc::new(Tree::new("X:/data")));
        let key = Key { zoom: source.tree().root(), size: [40, 30], generation: 0, dark: true, highlight: None };
        // Rendering this one ended without an image.
        let mut tm = TreemapView { pending: Some((key, Task::played().1)), ..Default::default() };
        receive(&mut tm, &ctx);
        request(&mut tm, &source, key, Color32::BLACK, &ctx);
        assert!(tm.pending.is_none(), "it would crash again, in every frame");

        tm.invalidate();
        let changed = Key { generation: tm.generation, ..key };
        request(&mut tm, &source, changed, Color32::BLACK, &ctx);
        assert!(tm.pending.is_some());
    }
}

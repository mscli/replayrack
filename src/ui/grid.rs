//! Virtualized clip grid with sticky, collapsible group headers.
//!
//! ```text
//! let mut grid = Grid::new(ctx);                     // once; spawns the thumbnail decoder
//! let actions = grid.show(ui, &index, &view, &mut state, &collapsed); // every frame
//! ```
//!
//! `show` fills the available space with a vertical scroll area and returns what the
//! user asked for: `Edit` (double click), `Open` (middle click), `ToggleGroup` (header
//! click), `Rename` (Enter while `state.renaming` is set), menu actions, and
//! `Visible` whenever the set of cards on screen changes. It sets `state.columns`,
//! `state.selected` on click, clears `state.renaming` when editing ends, and
//! scrolls a newly selected card into view.
//!
//! Only rows intersecting the viewport are laid out. Cards are snapped to whole
//! pixels. Thumbnails are decoded and scaled to their exact on-screen pixel size on
//! a background thread (again when the card size or display scale changes), so the
//! renderer copies them without filtering; they are uploaded lazily (a few per
//! frame) for visible cards only, and the least recently drawn are evicted beyond
//! a memory cap.
//!
//! With `set_hover_preview(Some(thumb_dir))`, hovering a card shows the frame of its
//! scrub strip under the pointer (see `preview`), with a progress line at the bottom.

use super::preview::{frame_uv, Previews};
use super::{header, menu, UiAction, UiState, View};
use crate::library::Index;
use crate::media::preview::{frame_at, FRAMES};
use crate::model::{Clip, ThumbState};
use crossbeam_channel::{Receiver, Sender};
use egui::epaint::text::{LayoutJob, TextWrapping};
use egui::epaint::RectShape;
use egui::{
    self, Color32, ColorImage, CornerRadius, Id, Key, Pos2, Rect, Sense, Shape, Stroke, StrokeKind,
    TextEdit, TextStyle, TextureHandle, TextureOptions, Vec2,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Preferred card width; cards stretch to fill the row.
pub const CARD_WIDTH: f32 = 240.0;
/// Space between cards, horizontally and vertically.
pub const GAP: f32 = 12.0;
/// Space below a group before the next header.
pub const GROUP_GAP: f32 = 12.0;
/// Height of the two text lines below the thumbnail.
pub const TEXT_HEIGHT: f32 = 48.0;
/// Font size of the duration · size · date line.
pub const META_SIZE: f32 = 11.5;
/// Thumbnail texture memory (about 110 cards at 125 % scale, a 4K screenful; cards
/// on screen are never evicted). Textures live in system memory, as the CPU
/// renders the window.
pub const MAX_TEXTURE_BYTES: usize = 24 << 20;
/// Most texture uploads per frame.
pub const UPLOADS_PER_FRAME: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RowKind {
    Header {
        group: usize,
    },
    /// Items `start..end` of the group's `items`.
    Cards {
        group: usize,
        start: usize,
        end: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Row {
    pub y: f32,
    pub height: f32,
    pub kind: RowKind,
}

impl Row {
    pub fn group(&self) -> usize {
        match self.kind {
            RowKind::Header { group } | RowKind::Cards { group, .. } => group,
        }
    }
}

/// Row geometry of a view at a given width, in content coordinates (y = 0 at the top).
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    pub columns: usize,
    pub card: Vec2,
    pub rows: Vec<Row>,
    /// Row index of each group's header.
    pub headers: Vec<usize>,
    pub height: f32,
}

impl Layout {
    pub fn new(view: &View, collapsed: &HashSet<Arc<str>>, width: f32) -> Self {
        let columns = columns_for(width);
        let card_w = ((width - GAP * (columns - 1) as f32) / columns as f32).max(1.0);
        let card = Vec2::new(card_w, card_w * 9.0 / 16.0 + TEXT_HEIGHT);
        let mut rows = Vec::new();
        let mut headers = Vec::with_capacity(view.groups.len());
        let mut y = 0.0;
        for (group, g) in view.groups.iter().enumerate() {
            headers.push(rows.len());
            rows.push(Row {
                y,
                height: header::HEIGHT,
                kind: RowKind::Header { group },
            });
            y += header::HEIGHT;
            if collapsed.contains(&g.name) || g.items.is_empty() {
                y += GROUP_GAP;
                continue;
            }
            y += GAP;
            for start in (0..g.items.len()).step_by(columns) {
                let end = (start + columns).min(g.items.len());
                rows.push(Row {
                    y,
                    height: card.y,
                    kind: RowKind::Cards { group, start, end },
                });
                y += card.y + GAP;
            }
            y += GROUP_GAP - GAP;
        }
        Self {
            columns,
            card,
            rows,
            headers,
            height: y,
        }
    }

    /// Rows intersecting `top..bottom`.
    pub fn visible(&self, top: f32, bottom: f32) -> Range<usize> {
        let first = self.rows.partition_point(|r| r.y + r.height <= top);
        let last = self.rows.partition_point(|r| r.y < bottom);
        first..last.max(first)
    }

    /// The header to pin at `top`, if the group's own header has scrolled above it:
    /// `(group, y)`, where `y` is pushed up by the next group's header.
    pub fn sticky(&self, top: f32) -> Option<(usize, f32)> {
        let i = self.rows.partition_point(|r| r.y <= top).checked_sub(1)?;
        let group = self.rows[i].group();
        if self.rows[self.headers[group]].y >= top {
            return None;
        }
        let y = match self.headers.get(group + 1) {
            Some(&next) => top.min(self.rows[next].y - header::HEIGHT),
            None => top,
        };
        Some((group, y))
    }

    /// Content rect of the `col`-th card in row `row`.
    pub fn card_rect(&self, row: &Row, col: usize) -> Rect {
        let x = col as f32 * (self.card.x + GAP);
        Rect::from_min_size(Pos2::new(x, row.y), self.card)
    }

    /// Content rect of item `pos` (index into the group's items) of `group`, unless collapsed.
    pub fn item_rect(&self, group: usize, pos: usize) -> Option<Rect> {
        let row = self
            .rows
            .get(self.headers.get(group)? + 1 + pos / self.columns)?;
        match row.kind {
            RowKind::Cards { group: g, .. } if g == group => {
                Some(self.card_rect(row, pos % self.columns))
            }
            _ => None,
        }
    }
}

/// Number of card columns that fit in `width`.
pub fn columns_for(width: f32) -> usize {
    (((width + GAP) / (CARD_WIDTH + GAP)).floor() as usize).max(1)
}

pub struct Grid {
    id: Id,
    thumbs: Thumbs,
    /// Hover-scrub strips; `None` when hover preview is off.
    previews: Option<Previews>,
    visible: Vec<u32>,
    last_selected: Option<u32>,
    /// A Shift-click this frame, extending the selection to this clip.
    range_to: Option<u32>,
    /// Whether the card being renamed was drawn this frame.
    rename_drawn: bool,
    scroll_to: Option<f32>,
}

impl Grid {
    pub fn new(ctx: &egui::Context) -> Self {
        Self {
            id: Id::unique("clip_grid"),
            thumbs: Thumbs::new(ctx.clone()),
            previews: None,
            visible: Vec::new(),
            last_selected: None,
            range_to: None,
            rename_drawn: false,
            scroll_to: None,
        }
    }

    /// Enables hover scrubbing with strips cached in `thumb_dir`, or disables it.
    pub fn set_hover_preview(&mut self, ctx: &egui::Context, thumb_dir: Option<PathBuf>) {
        self.previews = thumb_dir.map(|dir| Previews::new(ctx.clone(), dir));
    }

    /// Scrolls to a content offset on the next frame.
    pub fn scroll_to(&mut self, offset: f32) {
        self.scroll_to = Some(offset);
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        index: &Index,
        view: &View,
        state: &mut UiState,
        collapsed: &HashSet<Arc<str>>,
    ) -> Vec<UiAction> {
        let mut actions = Vec::new();
        if let Some(previews) = &mut self.previews {
            previews.begin_frame();
        }
        self.rename_drawn = false;

        let mut area = egui::ScrollArea::vertical()
            .id_salt(self.id)
            .auto_shrink([false, false]);
        if let Some(offset) = self.scroll_to.take() {
            area = area.vertical_scroll_offset(offset);
        }
        let mut visible = Vec::new();
        area.show_viewport(ui, |ui, viewport| {
            let layout = Layout::new(view, collapsed, ui.available_width());
            state.columns = layout.columns;
            let ppp = ui.ctx().pixels_per_point();
            self.thumbs.begin_frame(thumb_pixels(layout.card.x, ppp));
            ui.set_height(layout.height);
            let origin = ui.max_rect().min.to_vec2();

            if state.selected != self.last_selected {
                // Retried each frame while the clip is in the index but not laid out.
                match state.selected {
                    Some(id) if index.get(id).is_some() => {
                        if let Some(mut rect) = find(view, index, &layout, id) {
                            // Keep it clear of the pinned header.
                            rect.min.y -= header::HEIGHT;
                            ui.scroll_to_rect(rect.translate(origin), None);
                            self.last_selected = state.selected;
                        }
                    }
                    _ => self.last_selected = state.selected,
                }
            }

            for row in &layout.rows[layout.visible(viewport.min.y, viewport.max.y)] {
                match row.kind {
                    RowKind::Header { group } => {
                        let g = &view.groups[group];
                        let rect = Rect::from_min_size(
                            Pos2::new(0.0, row.y),
                            Vec2::new(ui.max_rect().width(), row.height),
                        );
                        let response = header::show(
                            ui,
                            rect.translate(origin),
                            self.id.with(("header", &g.name)),
                            &g.name,
                            g.items.len(),
                            collapsed.contains(&g.name),
                            false,
                        );
                        if response.clicked() {
                            actions.push(UiAction::ToggleGroup(g.name.clone()));
                        }
                    }
                    RowKind::Cards { group, start, end } => {
                        let items = &view.groups[group].items[start..end];
                        for (col, &pos) in items.iter().enumerate() {
                            let Some(clip) = index.clips.get(pos) else {
                                continue;
                            };
                            let rect = layout.card_rect(row, col).translate(origin);
                            self.card(ui, rect, clip, state, &mut actions);
                            visible.push(clip.id);
                        }
                    }
                }
            }

            if let Some((group, y)) = layout.sticky(viewport.min.y) {
                let g = &view.groups[group];
                let rect = Rect::from_min_size(
                    Pos2::new(0.0, y),
                    Vec2::new(ui.max_rect().width(), header::HEIGHT),
                );
                let response = header::show(
                    ui,
                    rect.translate(origin),
                    self.id.with("sticky"),
                    &g.name,
                    g.items.len(),
                    collapsed.contains(&g.name),
                    true,
                );
                if response.clicked() {
                    actions.push(UiAction::ToggleGroup(g.name.clone()));
                    // Land on the toggled header rather than somewhere in the next group.
                    self.scroll_to = Some(layout.rows[layout.headers[group]].y);
                }
            }
        });

        if let Some(id) = self.range_to.take() {
            state.extend_to(id, &super::screen_order(view, index, collapsed));
            self.last_selected = state.selected;
        }
        if state.renaming.is_some() && !self.rename_drawn {
            state.renaming = None;
        }

        self.thumbs.end_frame(index, &visible);
        if let Some(previews) = &mut self.previews {
            previews.end_frame();
        }
        if visible != self.visible {
            actions.push(UiAction::Visible(visible.clone()));
            self.visible = visible;
        }
        actions
    }

    fn card(
        &mut self,
        ui: &mut egui::Ui,
        rect: Rect,
        clip: &Clip,
        state: &mut UiState,
        actions: &mut Vec<UiAction>,
    ) {
        // Whole pixels, so the thumbnail maps one to one onto its texture.
        let ppp = ui.ctx().pixels_per_point();
        let min = ((rect.min.to_vec2() * ppp).round() / ppp).to_pos2();
        let size = Vec2::new(self.thumbs.size[0] as f32, (rect.height() * ppp).round()) / ppp;
        let rect = Rect::from_min_size(min, size);
        let response = ui.interact(rect, self.id.with(("card", clip.id)), Sense::click());
        if response.double_clicked() {
            actions.push(UiAction::Edit(clip.id));
        } else if response.middle_clicked() {
            state.select(clip.id);
            self.last_selected = state.selected;
            actions.push(UiAction::Open(clip.id));
        } else if response.clicked() {
            let modifiers = ui.input(|i| i.modifiers);
            if modifiers.shift {
                // Needs the order of the clips on screen: resolved after drawing.
                self.range_to = Some(clip.id);
            } else if modifiers.command {
                state.toggle(clip.id);
            } else {
                state.select(clip.id);
            }
            self.last_selected = state.selected;
        } else if response.secondary_clicked() && !state.is_selected(clip.id) {
            // A right-click inside the selection keeps it, as in Explorer.
            state.select(clip.id);
            self.last_selected = state.selected;
        }
        response.context_menu(|ui| {
            let targets = if state.is_selected(clip.id) {
                state.targets()
            } else {
                vec![clip.id]
            };
            let starred = targets.iter().all(|t| state.starred.contains(t));
            menu::clip_menu(ui, clip, &targets, starred, actions);
        });

        let selected = state.is_selected(clip.id);
        let visuals = ui.visuals().clone();
        let painter = ui.painter().clone();
        let radius = CornerRadius::same(6);
        let bg = if selected {
            visuals.selection.bg_fill.gamma_multiply(0.35)
        } else if response.hovered() {
            visuals.widgets.hovered.weak_bg_fill
        } else {
            visuals.faint_bg_color
        };
        let [tw, th] = self.thumbs.size;
        let thumb = Rect::from_min_size(rect.min, Vec2::new(tw as f32, th as f32) / ppp);
        // The thumbnail (or its placeholder) is opaque and covers the top of the card.
        let text_area = Rect::from_min_max(Pos2::new(rect.left(), thumb.bottom()), rect.max);
        let text_radius = CornerRadius {
            nw: 0,
            ne: 0,
            sw: 6,
            se: 6,
        };
        painter.rect_filled(text_area, text_radius, bg);
        let thumb_radius = CornerRadius {
            nw: 6,
            ne: 6,
            sw: 0,
            se: 0,
        };
        let scrub = match (&mut self.previews, response.hover_pos()) {
            (Some(previews), Some(pointer)) => previews.hover(clip).map(|tex| {
                let frame = frame_at(pointer.x, thumb.left(), thumb.width(), FRAMES);
                (tex.id(), tex.resolution_vec2(), frame)
            }),
            _ => None,
        };
        if let Some((tex, size, frame)) = scrub {
            let uv = frame_uv(frame, FRAMES, size, thumb.size());
            painter
                .add(RectShape::filled(thumb, thumb_radius, Color32::WHITE).with_texture(tex, uv));
            let progress = Rect::from_min_max(
                Pos2::new(thumb.left(), thumb.bottom() - 2.0),
                Pos2::new(
                    thumb.left() + thumb.width() * (frame + 1) as f32 / FRAMES as f32,
                    thumb.bottom(),
                ),
            );
            painter.rect_filled(progress, CornerRadius::ZERO, visuals.selection.bg_fill);
        } else if let Some((tex, exact)) = self.thumbs.texture(clip) {
            // A texture of the exact pixel size maps one to one; others are scaled.
            let uv = if exact {
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0))
            } else {
                cover_uv(tex.resolution_vec2(), thumb.size())
            };
            painter.add(
                RectShape::filled(thumb, thumb_radius, Color32::WHITE).with_texture(tex.id(), uv),
            );
        } else {
            painter.rect_filled(thumb, thumb_radius, visuals.extreme_bg_color);
            painter.add(play_icon(thumb.center(), 12.0, visuals.weak_text_color()));
        }
        if clip.is_new {
            let font = TextStyle::Small.resolve(ui.style());
            let galley = painter.layout_no_wrap("NEW".into(), font, visuals.selection.stroke.color);
            let badge = Rect::from_min_size(
                thumb.min + Vec2::splat(6.0),
                galley.size() + Vec2::new(10.0, 4.0),
            );
            painter.rect_filled(badge, CornerRadius::same(3), visuals.selection.bg_fill);
            painter.galley(badge.min + Vec2::new(5.0, 2.0), galley, Color32::WHITE);
        }
        if state.starred.contains(&clip.id) {
            // Drawn: the system font has no star character.
            let side = 20.0;
            let badge = Rect::from_min_size(
                Pos2::new(thumb.right() - side - 6.0, thumb.top() + 6.0),
                Vec2::splat(side),
            );
            painter.rect_filled(badge, CornerRadius::same(3), Color32::from_black_alpha(150));
            star(
                &painter,
                badge.center(),
                7.5,
                Color32::from_rgb(250, 204, 21),
            );
        }
        if selected {
            painter.rect_stroke(
                rect,
                radius,
                Stroke::new(2.0, visuals.selection.stroke.color),
                StrokeKind::Inside,
            );
        }

        let inner_w = rect.width() - 16.0;
        let name_rect = Rect::from_min_size(
            Pos2::new(rect.left() + 8.0, thumb.bottom() + 6.0),
            Vec2::new(inner_w, 20.0),
        );
        let name = file_name(&clip.path);
        let name_color = if selected {
            visuals.strong_text_color()
        } else {
            visuals.text_color()
        };
        let mut editing = None;
        if let Some((_, text)) = state.renaming.as_mut().filter(|(id, _)| *id == clip.id) {
            let edit = ui.put(
                name_rect,
                TextEdit::singleline(text)
                    .id(self.id.with(("rename", clip.id)))
                    .desired_width(inner_w),
            );
            self.rename_drawn = true;
            if !edit.has_focus() && !edit.lost_focus() {
                edit.request_focus();
            }
            let (enter, escape) =
                ui.input(|i| (i.key_pressed(Key::Enter), i.key_pressed(Key::Escape)));
            if escape {
                editing = Some(None);
            } else if edit.lost_focus() {
                editing = Some(enter.then(|| text.trim().to_owned()));
            }
        } else {
            let font = TextStyle::Body.resolve(ui.style());
            let galley = painter.layout_job(truncated(name, font, name_color, inner_w));
            painter.galley(
                name_rect.left_center() - Vec2::new(0.0, galley.size().y / 2.0),
                galley,
                name_color,
            );
        }
        match editing {
            Some(Some(new_name)) if !new_name.is_empty() => {
                actions.push(UiAction::Rename {
                    id: clip.id,
                    new_name,
                });
                state.renaming = None;
            }
            Some(_) => state.renaming = None,
            None => {}
        }

        let font = egui::FontId::proportional(META_SIZE);
        let meta = painter.layout_job(truncated(
            meta_line(clip),
            font,
            visuals.weak_text_color(),
            inner_w,
        ));
        painter.galley(
            Pos2::new(name_rect.left(), name_rect.bottom() + 2.0),
            meta,
            visuals.weak_text_color(),
        );
    }
}

/// Content rect of the card for clip `id`, if it is in an expanded group of `view`.
fn find(view: &View, index: &Index, layout: &Layout, id: u32) -> Option<Rect> {
    view.groups.iter().enumerate().find_map(|(g, group)| {
        let pos = group
            .items
            .iter()
            .position(|&p| index.clips.get(p).is_some_and(|c| c.id == id))?;
        layout.item_rect(g, pos)
    })
}

fn truncated(text: String, font: egui::FontId, color: Color32, width: f32) -> LayoutJob {
    let mut job = LayoutJob::simple_singleline(text, font, color);
    job.wrap = TextWrapping::truncate_at_width(width);
    job
}

/// UV rect that crops an image of `image` size to fill `target` without distortion.
pub(super) fn cover_uv(image: Vec2, target: Vec2) -> Rect {
    let (ia, ta) = (image.x / image.y.max(1.0), target.x / target.y.max(1.0));
    if ia > ta {
        let w = ta / ia;
        Rect::from_min_max(
            Pos2::new((1.0 - w) / 2.0, 0.0),
            Pos2::new((1.0 + w) / 2.0, 1.0),
        )
    } else {
        let h = ia / ta;
        Rect::from_min_max(
            Pos2::new(0.0, (1.0 - h) / 2.0),
            Pos2::new(1.0, (1.0 + h) / 2.0),
        )
    }
}

fn play_icon(c: Pos2, r: f32, color: Color32) -> Shape {
    let points = vec![
        Pos2::new(c.x - r * 0.6, c.y - r),
        Pos2::new(c.x + r, c.y),
        Pos2::new(c.x - r * 0.6, c.y + r),
    ];
    Shape::convex_polygon(points, color, Stroke::NONE)
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn meta_line(clip: &Clip) -> String {
    let mut parts = Vec::with_capacity(3);
    if let Some(ms) = clip.duration_ms {
        parts.push(fmt_duration(ms));
    }
    parts.push(fmt_size(clip.size));
    parts.push(fmt_date(clip.mtime));
    parts.join(" · ")
}

pub fn fmt_duration(ms: u32) -> String {
    let s = ms / 1000;
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

pub fn fmt_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    if v < 10.0 {
        format!("{v:.1} {}", UNITS[unit])
    } else {
        format!("{v:.0} {}", UNITS[unit])
    }
}

/// `YYYY-MM-DD` (UTC) for Unix seconds.
pub fn fmt_date(secs: i64) -> String {
    // Civil-from-days, after Howard Hinnant.
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}
struct Decoded {
    id: u32,
    path: PathBuf,
    /// Pixel size the image was scaled to.
    size: [usize; 2],
    image: Option<ColorImage>,
}

struct Texture {
    path: PathBuf,
    handle: TextureHandle,
    size: [usize; 2],
    used: u64,
}

impl Texture {
    fn bytes(&self) -> usize {
        self.size[0] * self.size[1] * 4
    }
}

/// A decode batch: the visible cards still missing a texture, and the pixel size
/// to scale them to.
type Batch = (Vec<(u32, PathBuf)>, [usize; 2]);

/// Thumbnail textures: decoded and scaled to their on-screen pixel size off-thread,
/// uploaded lazily, evicted least recently drawn beyond `MAX_TEXTURE_BYTES`.
struct Thumbs {
    ctx: egui::Context,
    requests: Sender<Batch>,
    results: Receiver<Decoded>,
    /// The decoder's current batch: ids and their size.
    requested: (HashSet<u32>, [usize; 2]),
    decoded: HashMap<u32, Decoded>,
    failed: HashMap<u32, PathBuf>,
    textures: HashMap<u32, Texture>,
    /// Pixel size of a thumbnail this frame.
    size: [usize; 2],
    frame: u64,
    uploads: usize,
}

impl Thumbs {
    fn new(ctx: egui::Context) -> Self {
        let (requests, rx) = crossbeam_channel::unbounded::<Batch>();
        let (tx, results) = crossbeam_channel::unbounded();
        let repaint = ctx.clone();
        std::thread::Builder::new()
            .name("thumb-decode".into())
            .spawn(move || decode_loop(&rx, &tx, &repaint))
            .expect("spawn thumbnail decoder");
        Self {
            ctx,
            requests,
            results,
            requested: (HashSet::new(), [0, 0]),
            decoded: HashMap::new(),
            failed: HashMap::new(),
            textures: HashMap::new(),
            size: [1, 1],
            frame: 0,
            uploads: 0,
        }
    }

    fn begin_frame(&mut self, size: [usize; 2]) {
        self.frame += 1;
        self.uploads = 0;
        self.size = size;
        for d in self.results.try_iter() {
            self.requested.0.remove(&d.id);
            match d.image {
                Some(_) if d.size == size => {
                    self.decoded.insert(d.id, d);
                }
                Some(_) => {}
                None => {
                    self.failed.insert(d.id, d.path);
                }
            }
        }
    }

    /// The texture for `clip` and whether it has this frame's pixel size, uploading a
    /// decoded image if the per-frame budget allows.
    fn texture(&mut self, clip: &Clip) -> Option<(&TextureHandle, bool)> {
        let ThumbState::Ready(path) = &clip.thumb else {
            return None;
        };
        if self.textures.get(&clip.id).is_some_and(|t| &t.path != path) {
            self.textures.remove(&clip.id);
        }
        let current = self
            .textures
            .get(&clip.id)
            .is_some_and(|t| t.size == self.size);
        if !current && self.uploads < UPLOADS_PER_FRAME {
            let size = self.size;
            if let Some(d) = self
                .decoded
                .remove(&clip.id)
                .filter(|d| &d.path == path && d.size == size)
            {
                self.uploads += 1;
                let image = d.image.expect("decoded images are present");
                let handle = self.ctx.load_texture(
                    format!("thumb-{}", clip.id),
                    image,
                    TextureOptions::LINEAR,
                );
                self.textures.insert(
                    clip.id,
                    Texture {
                        path: d.path,
                        handle,
                        size,
                        used: 0,
                    },
                );
            }
        }
        let t = self.textures.get_mut(&clip.id)?;
        t.used = self.frame;
        Some((&t.handle, t.size == self.size))
    }

    /// Requests decodes for visible cards that still need one and evicts old textures.
    fn end_frame(&mut self, index: &Index, visible: &[u32]) {
        let size = self.size;
        let mut wanted = Vec::new();
        for &id in visible {
            let Some(ThumbState::Ready(path)) = index.get(id).map(|c| &c.thumb) else {
                continue;
            };
            let have = self
                .textures
                .get(&id)
                .is_some_and(|t| &t.path == path && t.size == size)
                || self.decoded.get(&id).is_some_and(|d| &d.path == path)
                || self.failed.get(&id) == Some(path);
            if !have {
                wanted.push((id, path.clone()));
            }
        }
        let (ids, requested_size) = &self.requested;
        if *requested_size != size || wanted.iter().any(|(id, _)| !ids.contains(id)) {
            self.requested = (wanted.iter().map(|(id, _)| *id).collect(), size);
            // The decoder only lives as long as `self`; a send can't fail before drop.
            let _ = self.requests.send((wanted, size));
        }

        let on_screen: HashSet<u32> = visible.iter().copied().collect();
        // A card that already has its texture never takes a second decode of the
        // same image (the batch can be re-sent while one is in flight), and keeping
        // it would request a repaint every frame.
        let textures = &self.textures;
        self.decoded.retain(|id, d| {
            on_screen.contains(id)
                && !textures
                    .get(id)
                    .is_some_and(|t| t.path == d.path && t.size == d.size)
        });
        let mut bytes: usize = self.textures.values().map(Texture::bytes).sum();
        if bytes > MAX_TEXTURE_BYTES {
            let mut by_age: Vec<(u64, u32)> = self
                .textures
                .iter()
                .filter(|(_, t)| t.used < self.frame)
                .map(|(&id, t)| (t.used, id))
                .collect();
            by_age.sort_unstable();
            for (_, id) in by_age {
                if bytes <= MAX_TEXTURE_BYTES {
                    break;
                }
                if let Some(t) = self.textures.remove(&id) {
                    bytes -= t.bytes();
                }
            }
        }
        if !self.decoded.is_empty() {
            // The upload budget ran out; continue next frame.
            self.ctx.request_repaint();
        }
    }
}

fn decode_loop(rx: &Receiver<Batch>, tx: &Sender<Decoded>, ctx: &egui::Context) {
    let mut queue = VecDeque::new();
    let mut size = [1, 1];
    loop {
        if queue.is_empty() {
            match rx.recv() {
                Ok((batch, s)) => (queue, size) = (batch.into(), s),
                Err(_) => return,
            }
        }
        // A newer batch replaces the queue: only the current viewport matters.
        while let Ok((batch, s)) = rx.try_recv() {
            (queue, size) = (batch.into(), s);
        }
        let Some((id, path)) = queue.pop_front() else {
            continue;
        };
        let image = decode(&path, size);
        let done = Decoded {
            id,
            path,
            size,
            image,
        };
        if tx.send(done).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

/// Reads a WebP thumbnail and scales it to exactly `size` pixels, cropping to the
/// aspect ratio. Runs on the decoder thread only.
fn decode(path: &Path, [w, h]: [usize; 2]) -> Option<ColorImage> {
    let bytes = std::fs::read(path).ok()?;
    let rgba = image::load_from_memory_with_format(&bytes, image::ImageFormat::WebP)
        .ok()?
        .to_rgba8();
    let rgba = cover(rgba, w.max(1) as u32, h.max(1) as u32);
    let size = [rgba.width() as usize, rgba.height() as usize];
    Some(ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
}

/// Crops `img` to the aspect ratio of `w` x `h` (keeping the centre) and scales it
/// to that size.
fn cover(img: image::RgbaImage, w: u32, h: u32) -> image::RgbaImage {
    use image::imageops::{self, FilterType};
    let (iw, ih) = img.dimensions();
    if (iw, ih) == (w, h) {
        return img;
    }
    let (cw, ch) = if iw as u64 * h as u64 > ih as u64 * w as u64 {
        (((ih as u64 * w as u64) / h as u64).max(1) as u32, ih)
    } else {
        (iw, ((iw as u64 * h as u64) / w as u64).max(1) as u32)
    };
    let cropped = imageops::crop_imm(&img, (iw - cw) / 2, (ih - ch) / 2, cw, ch).to_image();
    imageops::resize(&cropped, w, h, FilterType::Triangle)
}

/// Pixel size of a thumbnail on a card `card_width` points wide: whole pixels, 16:9.
fn thumb_pixels(card_width: f32, ppp: f32) -> [usize; 2] {
    let w = (card_width * ppp).floor().max(1.0);
    [w as usize, (w * 9.0 / 16.0).round().max(1.0) as usize]
}

/// A filled five-pointed star of outer radius `r` at `center`: a pentagon and a
/// triangle per point (egui fills convex shapes only).
fn star(painter: &egui::Painter, center: Pos2, r: f32, color: Color32) {
    let at = |i: usize, radius: f32| {
        let a = std::f32::consts::TAU * i as f32 / 10.0 - std::f32::consts::FRAC_PI_2;
        center + Vec2::new(a.cos(), a.sin()) * radius
    };
    let inner = r * 0.42;
    let pentagon: Vec<Pos2> = (0..5).map(|i| at(2 * i + 1, inner)).collect();
    painter.add(egui::Shape::convex_polygon(
        pentagon,
        color,
        egui::Stroke::NONE,
    ));
    for i in 0..5 {
        let tip = at(2 * i, r);
        let (a, b) = (at((2 * i + 9) % 10, inner), at(2 * i + 1, inner));
        painter.add(egui::Shape::convex_polygon(
            vec![a, tip, b],
            color,
            egui::Stroke::NONE,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::LibEvent;
    use crate::ui::GroupView;
    use std::time::{Duration, Instant};

    fn view(sizes: &[usize]) -> View {
        let mut next = 0;
        View {
            groups: sizes
                .iter()
                .enumerate()
                .map(|(i, &n)| {
                    let items = (next..next + n).collect();
                    next += n;
                    GroupView {
                        name: Arc::from(format!("G{i}")),
                        items,
                    }
                })
                .collect(),
        }
    }

    fn index(n: usize, thumb: ThumbState) -> Index {
        let clips = (0..n)
            .map(|i| Clip {
                id: 0,
                path: PathBuf::from(format!("clips/G/clip {i}.mp4")),
                group: Arc::from("G"),
                size: 50_000_000 + i as u64,
                mtime: 1_700_000_000 + i as i64,
                duration_ms: Some(30_000),
                thumb: thumb.clone(),
                is_new: i % 50 == 0,
            })
            .collect();
        let mut ix = Index::default();
        ix.apply(LibEvent::Scanned(clips));
        ix
    }

    fn collapsed(names: &[&str]) -> HashSet<Arc<str>> {
        names.iter().map(|&n| Arc::from(n)).collect()
    }

    #[test]
    fn columns() {
        assert_eq!(columns_for(0.0), 1);
        assert_eq!(columns_for(240.0), 1);
        assert_eq!(columns_for(491.0), 1);
        assert_eq!(columns_for(492.0), 2);
        assert_eq!(columns_for(1920.0), 7);
    }

    #[test]
    fn row_offsets() {
        let l = Layout::new(&view(&[5, 3]), &HashSet::new(), 492.0);
        assert_eq!(l.columns, 2);
        assert_eq!(l.card, Vec2::new(240.0, 135.0 + TEXT_HEIGHT));
        let ys: Vec<f32> = l.rows.iter().map(|r| r.y).collect();
        assert_eq!(ys, [0.0, 44.0, 239.0, 434.0, 629.0, 673.0, 868.0]);
        assert_eq!(l.headers, [0, 4]);
        assert_eq!(
            l.rows[3].kind,
            RowKind::Cards {
                group: 0,
                start: 4,
                end: 5
            }
        );
        assert_eq!(l.height, 1063.0);
        assert_eq!(
            l.item_rect(0, 3),
            Some(Rect::from_min_size(Pos2::new(252.0, 239.0), l.card))
        );
        assert_eq!(
            l.item_rect(1, 2).map(|r| r.min),
            Some(Pos2::new(0.0, 868.0))
        );
    }

    #[test]
    fn collapsed_groups() {
        let l = Layout::new(&view(&[5, 3, 0]), &collapsed(&["G0"]), 492.0);
        assert_eq!(l.rows[0].kind, RowKind::Header { group: 0 });
        assert_eq!(l.rows[1].kind, RowKind::Header { group: 1 });
        assert_eq!(l.rows[1].y, header::HEIGHT + GROUP_GAP);
        assert_eq!(l.headers, [0, 1, 4]);
        assert_eq!(l.rows.len(), 5);
        assert_eq!(l.item_rect(0, 0), None);
        assert_eq!(l.height, l.rows[4].y + header::HEIGHT + GROUP_GAP);
    }

    #[test]
    fn visible_rows() {
        let l = Layout::new(&view(&[5, 3]), &HashSet::new(), 492.0);
        assert_eq!(l.visible(0.0, 40.0), 0..1);
        assert_eq!(l.visible(0.0, 44.0), 0..1);
        assert_eq!(l.visible(0.0, 45.0), 0..2);
        assert_eq!(l.visible(230.0, 300.0), 2..3);
        assert_eq!(l.visible(620.0, 640.0), 4..5);
        assert_eq!(l.visible(0.0, 10_000.0), 0..7);
        assert_eq!(l.visible(5_000.0, 6_000.0), 7..7);
    }

    #[test]
    fn sticky_header() {
        let l = Layout::new(&view(&[5, 3]), &HashSet::new(), 492.0);
        assert_eq!(l.sticky(0.0), None);
        assert_eq!(l.sticky(100.0), Some((0, 100.0)));
        // Pushed up by the next header.
        assert_eq!(l.sticky(610.0), Some((0, 629.0 - header::HEIGHT)));
        assert_eq!(l.sticky(629.0), None);
        assert_eq!(l.sticky(700.0), Some((1, 700.0)));
        let empty = Layout::new(&View::default(), &HashSet::new(), 492.0);
        assert_eq!(empty.sticky(10.0), None);
    }

    #[test]
    fn formatting() {
        assert_eq!(fmt_duration(65_400), "1:05");
        assert_eq!(fmt_duration(3_723_000), "1:02:03");
        assert_eq!(fmt_size(512), "512 B");
        assert_eq!(fmt_size(1536), "1.5 KB");
        assert_eq!(fmt_size(250 * 1024 * 1024), "250 MB");
        assert_eq!(fmt_date(0), "1970-01-01");
        assert_eq!(fmt_date(951_782_400), "2000-02-29");
        assert_eq!(fmt_date(1_796_428_800), "2026-12-05");
        let full = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        assert_eq!(cover_uv(Vec2::new(16.0, 9.0), Vec2::new(16.0, 9.0)), full);
        let wide = cover_uv(Vec2::new(4.0, 1.0), Vec2::new(2.0, 1.0));
        assert_eq!((wide.left(), wide.right()), (0.25, 0.75));
    }

    fn write_webp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("replayrack-grid-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        let img = image::RgbaImage::from_pixel(320, 180, image::Rgba([200, 30, 30, 255]));
        img.save_with_format(&path, image::ImageFormat::WebP)
            .unwrap();
        path
    }

    #[test]
    fn decodes_webp() {
        let path = write_webp("decode.webp");
        let img = decode(&path, [320, 180]).unwrap();
        assert_eq!(img.resolution(), [320, 180]);
        assert_eq!(img.pixels()[0], Color32::from_rgb(200, 30, 30));
        assert!(decode(&path.with_extension("missing"), [320, 180]).is_none());
        // Scaled to the card's pixel size, cropped to its aspect ratio.
        assert_eq!(decode(&path, [300, 169]).unwrap().resolution(), [300, 169]);
        assert_eq!(decode(&path, [100, 100]).unwrap().resolution(), [100, 100]);
        std::fs::remove_file(path).unwrap();
    }

    const SCREEN: Vec2 = Vec2::new(1920.0, 1080.0);

    fn input(events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, SCREEN)),
            events,
            ..Default::default()
        }
    }

    fn click(pos: Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        }
    }

    #[test]
    fn actions() {
        let ctx = egui::Context::default();
        let mut grid = Grid::new(&ctx);
        let ix = index(100, ThumbState::None);
        let v = view(&[60, 40]);
        let mut state = UiState::default();
        let none = HashSet::new();
        let run = |grid: &mut Grid, state: &mut UiState, events| {
            let mut out = Vec::new();
            ctx.run_ui(input(events), |ui| {
                out = grid.show(ui, &ix, &v, state, &none);
            })
            .drop_without_applying_deltas();
            out
        };

        let first = run(&mut grid, &mut state, vec![]);
        assert_eq!(state.columns, 7);
        let Some(UiAction::Visible(ids)) = first.last() else {
            panic!("expected Visible, got {first:?}");
        };
        assert_eq!(ids[..3], [1, 2, 3]);
        assert!(ids.len() >= 35 && ids.len() < 60, "{}", ids.len());
        assert!(run(&mut grid, &mut state, vec![]).is_empty());

        let card = Pos2::new(100.0, 120.0);
        let press = vec![egui::Event::PointerMoved(card), click(card, true)];
        run(&mut grid, &mut state, press);
        // A click selects; a double click opens the editor.
        let out = run(&mut grid, &mut state, vec![click(card, false)]);
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(state.selected, Some(1));
        run(&mut grid, &mut state, vec![click(card, true)]);
        let out = run(&mut grid, &mut state, vec![click(card, false)]);
        assert_eq!(out, [UiAction::Edit(1)]);

        let head = Pos2::new(400.0, 10.0);
        let press = vec![egui::Event::PointerMoved(head), click(head, true)];
        run(&mut grid, &mut state, press);
        let out = run(&mut grid, &mut state, vec![click(head, false)]);
        assert_eq!(out, [UiAction::ToggleGroup(Arc::from("G0"))]);

        state.renaming = Some((2, "renamed.mp4".into()));
        run(&mut grid, &mut state, vec![]);
        let enter = egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        };
        let out = run(&mut grid, &mut state, vec![enter]);
        assert_eq!(
            out,
            [UiAction::Rename {
                id: 2,
                new_name: "renamed.mp4".into()
            }]
        );
        assert_eq!(state.renaming, None);
    }

    #[test]
    fn hidden_cards() {
        let ctx = egui::Context::default();
        let mut grid = Grid::new(&ctx);
        let ix = index(100, ThumbState::None);
        let v = view(&[60, 40]);
        let mut state = UiState::default();
        let run = |grid: &mut Grid, state: &mut UiState, collapsed: &HashSet<Arc<str>>, events| {
            let mut out = Vec::new();
            ctx.run_ui(input(events), |ui| {
                out = grid.show(ui, &ix, &v, state, collapsed);
            })
            .drop_without_applying_deltas();
            out
        };
        let none = HashSet::new();
        run(&mut grid, &mut state, &none, vec![]);

        // A rename of a card that is not drawn is dropped.
        state.renaming = Some((90, "x.mp4".into()));
        run(&mut grid, &mut state, &none, vec![]);
        assert_eq!(state.renaming, None);

        // Selecting a clip in a collapsed group keeps the scroll pending until it is shown.
        state.selected = Some(90);
        run(&mut grid, &mut state, &collapsed(&["G1"]), vec![]);
        assert_eq!(grid.last_selected, None);
        run(&mut grid, &mut state, &none, vec![]);
        assert_eq!(grid.last_selected, Some(90));

        // Collapsing from the pinned header scrolls to that header.
        grid.scroll_to(0.0);
        run(&mut grid, &mut state, &none, vec![]);
        grid.scroll_to(500.0);
        run(&mut grid, &mut state, &none, vec![]);
        let head = Pos2::new(400.0, 10.0);
        let press = vec![egui::Event::PointerMoved(head), click(head, true)];
        run(&mut grid, &mut state, &none, press);
        let out = run(&mut grid, &mut state, &none, vec![click(head, false)]);
        assert!(
            out.contains(&UiAction::ToggleGroup(Arc::from("G0"))),
            "{out:?}"
        );
        assert_eq!(grid.scroll_to, Some(0.0));
    }

    #[test]
    fn hover_preview() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut grid = Grid::new(&ctx);
        let ix = index(100, ThumbState::None);
        let v = view(&[60, 40]);
        let mut state = UiState::default();
        let none = HashSet::new();
        let c = ix.get(1).unwrap();
        let job = crate::media::preview::StripJob {
            path: c.path.clone(),
            size: c.size,
            mtime: c.mtime,
            duration_ms: c.duration_ms,
        };
        let path = crate::media::preview::strip_path(dir.path(), &job);
        crate::media::thumbs::save_webp(&image::RgbImage::new(2560, 180), &path).unwrap();
        let card = Pos2::new(100.0, 120.0);
        let mut run = |grid: &mut Grid| {
            ctx.run_ui(input(vec![egui::Event::PointerMoved(card)]), |ui| {
                grid.show(ui, &ix, &v, &mut state, &none);
            })
            .drop_without_applying_deltas();
        };

        // Off: nothing is generated.
        run(&mut grid);
        assert!(grid.previews.is_none());

        grid.set_hover_preview(&ctx, Some(dir.path().to_path_buf()));
        let deadline = Instant::now() + Duration::from_secs(20);
        while !grid.previews.as_ref().unwrap().has_strip(1) {
            assert!(Instant::now() < deadline, "strip not loaded");
            std::thread::sleep(Duration::from_millis(5));
            run(&mut grid);
        }
        grid.set_hover_preview(&ctx, None);
        assert!(grid.previews.is_none());
    }

    #[test]
    fn duplicate_decode_is_dropped() {
        let ctx = egui::Context::default();
        let mut thumbs = Thumbs::new(ctx.clone());
        let path = PathBuf::from("thumb.webp");
        let ix = index(3, ThumbState::Ready(path.clone()));
        let size = [2, 2];
        thumbs.begin_frame(size);
        let image = || Some(ColorImage::filled(size, Color32::RED));
        thumbs.textures.insert(
            1,
            Texture {
                path: path.clone(),
                handle: ctx.load_texture("t", image().unwrap(), TextureOptions::LINEAR),
                size,
                used: 0,
            },
        );
        for id in [1, 2] {
            let (path, image) = (path.clone(), image());
            thumbs.decoded.insert(
                id,
                Decoded {
                    id,
                    path,
                    size,
                    image,
                },
            );
        }
        thumbs.end_frame(&ix, &[1, 2]);
        // Card 2 still needs its decode; card 1 has its texture already.
        assert_eq!(thumbs.decoded.keys().collect::<Vec<_>>(), [&2]);
    }

    fn stats(mut t: Vec<Duration>) -> String {
        t.sort_unstable();
        let mean = t.iter().sum::<Duration>() / t.len() as u32;
        let p99 = t[t.len() * 99 / 100];
        format!("mean {mean:?}, p99 {p99:?}, max {:?}", t[t.len() - 1])
    }

    /// `cargo test --release perf_10k -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn perf_10k() {
        let webp = write_webp("perf.webp");
        let cases = [
            ("placeholders", ThumbState::None),
            ("thumbnails", ThumbState::Ready(webp.clone())),
        ];
        for (label, thumb) in cases {
            let ctx = egui::Context::default();
            let mut grid = Grid::new(&ctx);
            let ix = index(10_000, thumb);
            let v = view(&[400; 25]);
            let mut state = UiState::default();
            let none = HashSet::new();
            let (mut show, mut total, mut cards) = (Vec::new(), Vec::new(), 0);
            for frame in 0..2_000 {
                grid.scroll_to(frame as f32 * 23.0);
                let start = Instant::now();
                let mut out = ctx.run_ui(input(vec![]), |ui| {
                    let t = Instant::now();
                    let _ = grid.show(ui, &ix, &v, &mut state, &none);
                    show.push(t.elapsed());
                });
                let shapes = std::mem::take(&mut out.shapes);
                let _ = ctx.tessellate(shapes, out.pixels_per_point);
                out.drop_without_applying_deltas();
                total.push(start.elapsed());
                cards += grid.visible.len();
            }
            // The first frames build the font atlas.
            show.drain(..10);
            total.drain(..10);
            assert!(cards / 2_000 > 30, "{cards}");
            println!("{label}: {} cards/frame", cards / 2_000);
            println!("  show():                    {}", stats(show));
            println!("  run_ui + tessellate:       {}", stats(total));
            if label == "thumbnails" {
                println!("  textures alive: {}", grid.thumbs.textures.len());
                assert!(!grid.thumbs.textures.is_empty());
            }
        }
        std::fs::remove_file(webp).unwrap();
    }
}

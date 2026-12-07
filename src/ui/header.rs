//! Sticky, collapsible group headers. The grid decides where they go; this paints them.

use egui::{
    self, Align2, Color32, CursorIcon, Id, Pos2, Rect, Response, Sense, Shape, Stroke, TextStyle,
};

/// Height of a header row in points.
pub const HEIGHT: f32 = 32.0;

/// Paints a clickable header for a group of `count` clips in `rect` (screen space).
/// `pinned` headers float over the cards, so they get an opaque background and a rule.
pub fn show(
    ui: &egui::Ui,
    rect: Rect,
    id: Id,
    name: &str,
    count: usize,
    collapsed: bool,
    pinned: bool,
) -> Response {
    let response = ui
        .interact(rect, id, Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    let visuals = ui.visuals();
    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, visuals.panel_fill);
    if pinned {
        painter.line_segment(
            [rect.left_bottom(), rect.right_bottom()],
            visuals.widgets.noninteractive.bg_stroke,
        );
    }

    let color = if response.hovered() {
        visuals.strong_text_color()
    } else {
        visuals.text_color()
    };
    let c = Pos2::new(rect.left() + 10.0, rect.center().y);
    painter.add(chevron(c, 5.0, collapsed, color));

    let font = TextStyle::Heading.resolve(ui.style());
    let name_rect = painter.text(
        Pos2::new(rect.left() + 24.0, rect.center().y),
        Align2::LEFT_CENTER,
        name,
        font,
        color,
    );
    painter.text(
        Pos2::new(name_rect.right() + 8.0, rect.center().y),
        Align2::LEFT_CENTER,
        count.to_string(),
        TextStyle::Body.resolve(ui.style()),
        visuals.weak_text_color(),
    );
    response
}

/// A small filled triangle: pointing right when collapsed, down when expanded.
fn chevron(c: Pos2, r: f32, collapsed: bool, color: Color32) -> Shape {
    let points = if collapsed {
        vec![
            Pos2::new(c.x - r * 0.5, c.y - r),
            Pos2::new(c.x + r * 0.7, c.y),
            Pos2::new(c.x - r * 0.5, c.y + r),
        ]
    } else {
        vec![
            Pos2::new(c.x - r, c.y - r * 0.5),
            Pos2::new(c.x + r, c.y - r * 0.5),
            Pos2::new(c.x, c.y + r * 0.7),
        ]
    };
    Shape::convex_polygon(points, color, Stroke::NONE)
}

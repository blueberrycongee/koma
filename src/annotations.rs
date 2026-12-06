//! The annotation model: what the user drew, in selection-local points.
//!
//! Everything a shape needs is a number in this file: the six Apple-style
//! preset colours, the three weight steps (stroke width, mosaic block size,
//! text size), the arrow's head geometry, the pen's smoothing, the mosaic
//! block grid, and the undo/redo stacks.
//!
//! The model is deliberately coordinate-system free beyond "points measured
//! from the selection's top-left, y down". One affine matrix
//! ([`ViewTransform`]) maps it into either the on-screen `CALayer` tree or
//! the exported pixel bitmap, so the preview and the file are the same
//! geometry at two scales (no second implementation to drift).

use std::collections::BTreeSet;

use objc2_core_foundation::{CFRetained, CGAffineTransform, CGPoint, CGRect};
use objc2_core_graphics::{CGColor, CGMutablePath, CGPath};

use crate::geometry::{Point, Rect};

/// The most shapes one screenshot may hold. Undo history is geometry only,
/// so this is a memory ceiling in the low kilobytes.
pub const MAX_SHAPES: usize = 400;
/// Drag samples closer than this (points) are dropped from pen/mosaic
/// strokes: below one pixel at 2× and below what a hand can add.
pub const MIN_STEP: f64 = 1.5;
/// A runaway drag cannot allocate more than this per stroke.
pub const MAX_POINTS: usize = 4000;

/// An sRGB colour with an opaque alpha (annotations are never translucent).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Color {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Color { r, g, b }
    }

    pub fn cg(self) -> CFRetained<CGColor> {
        CGColor::new_generic_rgb(
            self.r as f64 / 255.0,
            self.g as f64 / 255.0,
            self.b as f64 / 255.0,
            1.0,
        )
    }

    pub fn css(self) -> String {
        format!("#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
    }

    pub fn components(self) -> (f64, f64, f64) {
        (
            self.r as f64 / 255.0,
            self.g as f64 / 255.0,
            self.b as f64 / 255.0,
        )
    }
}

/// WeChat's palette: red (the default), amber, green, blue, white, black.
pub const PRESETS: [Color; 6] = [
    Color::rgb(0xF4, 0x43, 0x36),
    Color::rgb(0xFF, 0xC1, 0x07),
    Color::rgb(0x07, 0xC1, 0x60),
    Color::rgb(0x00, 0x7A, 0xFF),
    Color::rgb(0xFF, 0xFF, 0xFF),
    Color::rgb(0x1C, 0x1C, 0x1E),
];

/// The default: WeChat red.
pub const DEFAULT_COLOR: Color = PRESETS[0];

/// The three weight steps of the style bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Weight {
    Thin,
    Medium,
    Thick,
}

impl Weight {
    pub const ALL: [Weight; 3] = [Weight::Thin, Weight::Medium, Weight::Thick];

    pub fn label(self) -> &'static str {
        match self {
            Weight::Thin => "细",
            Weight::Medium => "中",
            Weight::Thick => "粗",
        }
    }

    /// Stroke width in points for rect/ellipse/arrow/pen.
    pub fn stroke(self) -> f64 {
        match self {
            Weight::Thin => 2.0,
            Weight::Medium => 4.0,
            Weight::Thick => 7.0,
        }
    }

    /// Mosaic brush (and block) size in points.
    pub fn mosaic(self) -> f64 {
        match self {
            Weight::Thin => 10.0,
            Weight::Medium => 16.0,
            Weight::Thick => 24.0,
        }
    }

    /// Text point size.
    pub fn text_size(self) -> f64 {
        match self {
            Weight::Thin => 15.0,
            Weight::Medium => 21.0,
            Weight::Thick => 30.0,
        }
    }

    pub fn index(self) -> usize {
        match self {
            Weight::Thin => 0,
            Weight::Medium => 1,
            Weight::Thick => 2,
        }
    }

    pub fn from_index(index: usize) -> Weight {
        Weight::ALL[index.min(Weight::ALL.len() - 1)]
    }
}

/// A colour plus a weight: what the style bar edits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Style {
    pub color: Color,
    pub weight: Weight,
}

impl Default for Style {
    fn default() -> Self {
        Style {
            color: DEFAULT_COLOR,
            weight: Weight::Medium,
        }
    }
}

/// The active annotation tool. `u8`-valued so the toolbar's reactive state
/// can carry it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Tool {
    Rect,
    Ellipse,
    Arrow,
    Pen,
    Mosaic,
    Text,
}

impl Tool {
    pub const ALL: [Tool; 6] = [
        Tool::Rect,
        Tool::Ellipse,
        Tool::Arrow,
        Tool::Pen,
        Tool::Mosaic,
        Tool::Text,
    ];

    /// A short Chinese label for the toolbar.
    pub fn label(self) -> &'static str {
        match self {
            Tool::Rect => "矩形",
            Tool::Ellipse => "椭圆",
            Tool::Arrow => "箭头",
            Tool::Pen => "画笔",
            Tool::Mosaic => "马赛克",
            Tool::Text => "文字",
        }
    }

    /// Freehand tools collect a point list; the others drag a rectangle or
    /// a single line.
    pub fn is_freehand(self) -> bool {
        matches!(self, Tool::Pen | Tool::Mosaic)
    }
}

/// How the mosaic tool paints: a dragged rectangle (the default — the
/// quickest way to hide a whole chat bubble, table row or key) or a
/// freehand brush.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MosaicMode {
    #[default]
    Rect,
    Brush,
}

impl MosaicMode {
    pub fn from_index(index: u8) -> Self {
        match index {
            1 => MosaicMode::Brush,
            _ => MosaicMode::Rect,
        }
    }

    pub fn as_u8(self) -> u8 {
        match self {
            MosaicMode::Rect => 0,
            MosaicMode::Brush => 1,
        }
    }
}

/// One drawn annotation, in selection-local points.
#[derive(Clone, Debug, PartialEq)]
pub enum Shape {
    Rect {
        rect: Rect,
        style: Style,
    },
    Ellipse {
        rect: Rect,
        style: Style,
    },
    Arrow {
        from: Point,
        to: Point,
        style: Style,
    },
    Pen {
        points: Vec<Point>,
        style: Style,
    },
    Mosaic {
        points: Vec<Point>,
        /// Both the brush diameter and the block size, in points.
        brush: f64,
    },
    /// A rectangular region painted with one averaged block per
    /// `block × block` points. The bitmap covers exactly `rect`.
    MosaicRect {
        rect: Rect,
        /// The mosaic block size in points.
        block: f64,
    },
    Text {
        origin: Point,
        text: String,
        color: Color,
        size: f64,
    },
}

impl Shape {
    /// The geometric extent in points, or `None` for text (whose size is
    /// only known once it is laid out).
    pub fn bounds(&self) -> Option<Rect> {
        match self {
            Shape::Rect { rect, .. } | Shape::Ellipse { rect, .. } => Some(*rect),
            Shape::Arrow { from, to, style } => Some(
                Rect::from_points(min_point(*from, *to), max_point(*from, *to))
                    .expanded(style.weight.stroke() * 2.0),
            ),
            Shape::Pen { points, style } => {
                points_bounds(points).map(|r| r.expanded(style.weight.stroke() * 0.5))
            }
            Shape::Mosaic { points, brush } => {
                points_bounds(points).map(|r| r.expanded(*brush * 0.5))
            }
            Shape::MosaicRect { rect, .. } => Some(*rect),
            Shape::Text { .. } => None,
        }
    }
}

fn min_point(a: Point, b: Point) -> Point {
    Point::new(a.x.min(b.x), a.y.min(b.y))
}

fn max_point(a: Point, b: Point) -> Point {
    Point::new(a.x.max(b.x), a.y.max(b.y))
}

fn points_bounds(points: &[Point]) -> Option<Rect> {
    let first = points.first()?;
    let mut min = *first;
    let mut max = *first;
    for p in points {
        min = min_point(min, *p);
        max = max_point(max, *p);
    }
    Some(Rect::new(min.x, min.y, max.x - min.x, max.y - min.y))
}

/// How a shape is painted: a stroked path (rect/ellipse/pen), a filled one
/// (arrow) or a bitmap/layer (text, mosaic).
#[derive(Clone, Copy, Debug)]
pub enum Paint {
    Stroke { width: f64, color: Color },
    Fill { color: Color },
}

impl Shape {
    pub fn paint(&self) -> Option<Paint> {
        match self {
            Shape::Rect { style, .. } | Shape::Ellipse { style, .. } | Shape::Pen { style, .. } => {
                Some(Paint::Stroke {
                    width: style.weight.stroke(),
                    color: style.color,
                })
            }
            Shape::Arrow { style, .. } => Some(Paint::Fill { color: style.color }),
            Shape::Mosaic { .. } | Shape::MosaicRect { .. } | Shape::Text { .. } => None,
        }
    }

    /// The vector path in selection-local points.
    pub fn path(&self) -> Option<CFRetained<CGPath>> {
        match self {
            Shape::Rect { rect, .. } => Some(rect_path(*rect)),
            Shape::Ellipse { rect, .. } => Some(ellipse_path(*rect)),
            Shape::Arrow { from, to, style } => {
                let points = arrow_polygon(*from, *to, style.weight.stroke());
                Some(polygon_path(&points))
            }
            Shape::Pen { points, style } => {
                let _ = style;
                Some(pen_path(points))
            }
            Shape::Mosaic { .. } | Shape::MosaicRect { .. } | Shape::Text { .. } => None,
        }
    }
}

fn rect_path(rect: Rect) -> CFRetained<CGPath> {
    let path = CGMutablePath::new();
    // SAFETY: a mutable path koma owns plus a finite rectangle.
    unsafe {
        CGMutablePath::add_rect(
            Some(&path),
            std::ptr::null(),
            CGRect::new(
                CGPoint::new(rect.x, rect.y),
                objc2_core_foundation::CGSize::new(rect.w, rect.h),
            ),
        );
    }
    // SAFETY: the path is immutable from here on; the cast is the same
    // object with the mutable subclass' type erasure.
    unsafe { objc2_core_foundation::CFRetained::cast_unchecked::<CGPath>(path) }
}

fn ellipse_path(rect: Rect) -> CFRetained<CGPath> {
    let path = CGMutablePath::new();
    // SAFETY: as above.
    unsafe {
        CGMutablePath::add_ellipse_in_rect(
            Some(&path),
            std::ptr::null(),
            CGRect::new(
                CGPoint::new(rect.x, rect.y),
                objc2_core_foundation::CGSize::new(rect.w, rect.h),
            ),
        );
    }
    // SAFETY: as above.
    unsafe { objc2_core_foundation::CFRetained::cast_unchecked::<CGPath>(path) }
}

fn polygon_path(points: &[Point]) -> CFRetained<CGPath> {
    let path = CGMutablePath::new();
    let Some(first) = points.first() else {
        // SAFETY: an empty path is a valid (empty) CGPath.
        return unsafe { objc2_core_foundation::CFRetained::cast_unchecked::<CGPath>(path) };
    };
    // SAFETY: a mutable path koma owns; every point is finite.
    unsafe {
        CGMutablePath::move_to_point(Some(&path), std::ptr::null(), first.x, first.y);
        for p in &points[1..] {
            CGMutablePath::add_line_to_point(Some(&path), std::ptr::null(), p.x, p.y);
        }
        CGMutablePath::close_subpath(Some(&path));
    }
    // SAFETY: as above.
    unsafe { objc2_core_foundation::CFRetained::cast_unchecked::<CGPath>(path) }
}

/// One step of a smoothed pen path.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Segment {
    Move(Point),
    Line(Point),
    /// Quadratic Bézier: control point, end point.
    Quad(Point, Point),
}

/// The pen's centreline as a chain of segments. Successive samples become
/// quadratic curves through their midpoints, which is smooth, follows the
/// hand closely and needs no look-ahead or fitting pass.
pub fn pen_segments(points: &[Point]) -> Vec<Segment> {
    let mut out = Vec::with_capacity(points.len() + 1);
    let Some(first) = points.first().copied() else {
        return out;
    };
    out.push(Segment::Move(first));
    if points.len() == 1 {
        // A click with the pen still leaves a dot: round caps draw a
        // near-zero line, a zero-length line draws nothing.
        out.push(Segment::Line(Point::new(first.x + 0.05, first.y)));
        return out;
    }
    for pair in points
        .windows(2)
        .skip(1)
        .take(points.len().saturating_sub(2))
    {
        let control = pair[0];
        let next = pair[1];
        out.push(Segment::Quad(
            control,
            Point::new((control.x + next.x) / 2.0, (control.y + next.y) / 2.0),
        ));
    }
    out.push(Segment::Line(points[points.len() - 1]));
    out
}

fn pen_path(points: &[Point]) -> CFRetained<CGPath> {
    let path = CGMutablePath::new();
    // SAFETY: a mutable path koma owns; every point is finite.
    unsafe {
        for segment in pen_segments(points) {
            match segment {
                Segment::Move(p) => {
                    CGMutablePath::move_to_point(Some(&path), std::ptr::null(), p.x, p.y)
                }
                Segment::Line(p) => {
                    CGMutablePath::add_line_to_point(Some(&path), std::ptr::null(), p.x, p.y)
                }
                Segment::Quad(c, p) => CGMutablePath::add_quad_curve_to_point(
                    Some(&path),
                    std::ptr::null(),
                    c.x,
                    c.y,
                    p.x,
                    p.y,
                ),
            }
        }
    }
    // SAFETY: as above.
    unsafe { objc2_core_foundation::CFRetained::cast_unchecked::<CGPath>(path) }
}

/// The arrow as one filled polygon: a rectangular shaft and a triangular
/// head whose length and width scale with the stroke width, so a thin
/// arrow looks sharp and a thick one looks like WeChat's.
pub fn arrow_polygon(from: Point, to: Point, width: f64) -> Vec<Point> {
    let dx = to.x - from.x;
    let dy = to.y - from.y;
    let length = (dx * dx + dy * dy).sqrt();
    if length < 0.01 {
        return Vec::new();
    }
    let ux = dx / length;
    let uy = dy / length;
    // Perpendicular unit vector.
    let px = -uy;
    let py = ux;
    let half_shaft = (width * 0.5).max(0.5);
    // The head is 3.6× the shaft wide and 4.2× long, but never longer than
    // most of the arrow (a short arrow still gets a visible head).
    let half_head = (width * 1.8).max(1.5);
    let head_len = (width * 4.2).max(3.0).min(length * 0.85);
    let base = Point::new(to.x - ux * head_len, to.y - uy * head_len);
    vec![
        Point::new(from.x + px * half_shaft, from.y + py * half_shaft),
        Point::new(base.x + px * half_shaft, base.y + py * half_shaft),
        Point::new(base.x + px * half_head, base.y + py * half_head),
        to,
        Point::new(base.x - px * half_head, base.y - py * half_head),
        Point::new(base.x - px * half_shaft, base.y - py * half_shaft),
        Point::new(from.x - px * half_shaft, from.y - py * half_shaft),
    ]
}

/// One mosaic block, indexed from the selection's top-left corner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Block {
    pub col: i32,
    pub row: i32,
}

/// The blocks a mosaic stroke paints: the square blocks whose centre is
/// inside the brush circle (or that the pointer is over), sampled densely
/// enough along the stroke that a fast drag leaves no gap. `bounds` is the
/// selection's size in points: blocks outside it are never painted, so the
/// grid always maps onto real pixels.
pub fn mosaic_blocks(points: &[Point], brush: f64, bounds: (f64, f64)) -> Vec<Block> {
    let mut set = BTreeSet::new();
    mosaic_blocks_into(&mut set, points, brush, bounds);
    set.into_iter().collect()
}

/// Adds the blocks a stroke segment covers to an existing set. The preview's
/// draft uses this to stamp only the newest samples, so a long stroke does
/// not re-walk every earlier point on every mouse event.
pub fn mosaic_blocks_into(
    set: &mut BTreeSet<Block>,
    points: &[Point],
    brush: f64,
    bounds: (f64, f64),
) {
    let brush = brush.max(1.0);
    let radius = brush / 2.0;
    // The block counts the selection actually has.
    let max_col = (bounds.0 / brush).ceil() as i32 - 1;
    let max_row = (bounds.1 / brush).ceil() as i32 - 1;
    let stamp = |p: Point, set: &mut BTreeSet<Block>| {
        let col0 = (((p.x - radius) / brush).floor() as i32 - 1).max(0);
        let col1 = (((p.x + radius) / brush).ceil() as i32 + 1).min(max_col);
        let row0 = (((p.y - radius) / brush).floor() as i32 - 1).max(0);
        let row1 = (((p.y + radius) / brush).ceil() as i32 + 1).min(max_row);
        for row in row0..=row1 {
            for col in col0..=col1 {
                let cx = (col as f64 + 0.5) * brush;
                let cy = (row as f64 + 0.5) * brush;
                let dx = cx - p.x;
                let dy = cy - p.y;
                let under_pointer = p.x >= col as f64 * brush
                    && p.x < (col as f64 + 1.0) * brush
                    && p.y >= row as f64 * brush
                    && p.y < (row as f64 + 1.0) * brush;
                if under_pointer || dx * dx + dy * dy <= radius * radius {
                    set.insert(Block { col, row });
                }
            }
        }
    };
    match points.len() {
        0 => {}
        1 => stamp(points[0], set),
        _ => {
            let step = (brush / 4.0).max(0.75);
            for pair in points.windows(2) {
                let (a, b) = (pair[0], pair[1]);
                let dx = b.x - a.x;
                let dy = b.y - a.y;
                let distance = (dx * dx + dy * dy).sqrt();
                let steps = (distance / step).ceil().max(1.0) as usize;
                for i in 0..=steps {
                    let t = i as f64 / steps as f64;
                    stamp(Point::new(a.x + dx * t, a.y + dy * t), set);
                }
            }
        }
    }
}

/// Adds `p` to a freehand stroke unless it is a duplicate or the stroke is
/// already at its point ceiling.
pub fn push_point(points: &mut Vec<Point>, p: Point) -> bool {
    if points.len() >= MAX_POINTS {
        return false;
    }
    if let Some(last) = points.last()
        && (last.x - p.x).hypot(last.y - p.y) < MIN_STEP
    {
        return false;
    }
    points.push(p);
    true
}

/// What the overlay and the exporter both use to move the model into a
/// canvas: `(x, y)` in points from the selection's top-left, y down, become
/// `(x * scale + tx, -y * scale + ty)` — a y-up bitmap (CoreGraphics) or a
/// y-up layer tree (AppKit), depending on the constructor.
#[derive(Clone, Copy, Debug)]
pub struct ViewTransform {
    pub scale: f64,
    pub tx: f64,
    pub ty: f64,
}

impl ViewTransform {
    /// Selection points → exported bitmap pixels, `height` = bitmap height.
    pub fn pixels(height: f64, scale: f64) -> Self {
        ViewTransform {
            scale,
            tx: 0.0,
            ty: height,
        }
    }

    /// Selection points → a display view's layer coordinates. `origin` is
    /// the selection's top-left in that display's local top-left points.
    pub fn layer(view_height: f64, origin: Point) -> Self {
        ViewTransform {
            scale: 1.0,
            tx: origin.x,
            ty: view_height - origin.y,
        }
    }

    pub fn matrix(&self) -> CGAffineTransform {
        CGAffineTransform {
            a: self.scale,
            b: 0.0,
            c: 0.0,
            d: -self.scale,
            tx: self.tx,
            ty: self.ty,
        }
    }

    pub fn point(&self, p: Point) -> Point {
        Point::new(p.x * self.scale + self.tx, -p.y * self.scale + self.ty)
    }

    pub fn rect(&self, r: Rect) -> Rect {
        let top_left = self.point(Point::new(r.x, r.y));
        Rect::new(
            top_left.x,
            top_left.y - r.h * self.scale,
            r.w * self.scale,
            r.h * self.scale,
        )
    }
}

/// A copy of `path` moved into the canvas of `transform` (the preview's
/// `CAShapeLayer` needs coordinates, the exporter can take the matrix via
/// the context's CTM instead).
pub fn transform_path(path: &CGPath, transform: &ViewTransform) -> Option<CFRetained<CGPath>> {
    // SAFETY: an immutable path and an affine matrix of finite values.
    unsafe { CGPath::new_copy_by_transforming_path(Some(path), &transform.matrix()) }
}

/// The undo/redo stacks. Both hold whole shapes; a shape is geometry, so a
/// full history is kilobytes, not screenshots.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Annotations {
    shapes: Vec<Shape>,
    redo: Vec<Shape>,
}

impl Annotations {
    pub fn new() -> Self {
        Annotations::default()
    }

    pub fn shapes(&self) -> &[Shape] {
        &self.shapes
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.shapes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.shapes.is_empty()
    }

    /// Commits a shape. A new shape invalidates the redo branch, like every
    /// editor. Returns false when the history is full.
    pub fn push(&mut self, shape: Shape) -> bool {
        if self.shapes.len() >= MAX_SHAPES {
            return false;
        }
        self.shapes.push(shape);
        self.redo.clear();
        true
    }

    pub fn can_undo(&self) -> bool {
        !self.shapes.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Moves the last shape to the redo stack. Returns the new shape count.
    pub fn undo(&mut self) -> Option<usize> {
        let shape = self.shapes.pop()?;
        self.redo.push(shape);
        Some(self.shapes.len())
    }

    pub fn redo(&mut self) -> Option<usize> {
        let shape = self.redo.pop()?;
        self.shapes.push(shape);
        Some(self.shapes.len())
    }

    pub fn clear(&mut self) {
        self.shapes.clear();
        self.redo.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(x: f64, y: f64) -> Point {
        Point::new(x, y)
    }

    #[test]
    fn the_preset_palette_is_apple_native() {
        assert_eq!(PRESETS.len(), 6);
        assert_eq!(PRESETS[0].css(), "#F44336");
        assert_eq!(PRESETS[1].css(), "#FFC107");
        assert_eq!(PRESETS[2].css(), "#07C160");
        assert_eq!(PRESETS[3].css(), "#007AFF");
        assert_eq!(PRESETS[4].css(), "#FFFFFF");
        assert_eq!(PRESETS[5].css(), "#1C1C1E");
        assert_eq!(DEFAULT_COLOR, PRESETS[0]);
    }

    #[test]
    fn weights_map_to_stroke_mosaic_and_text_sizes() {
        assert_eq!(Weight::Thin.stroke(), 2.0);
        assert_eq!(Weight::Medium.stroke(), 4.0);
        assert_eq!(Weight::Thick.stroke(), 7.0);
        assert_eq!(Weight::Thin.mosaic(), 10.0);
        assert_eq!(Weight::Medium.mosaic(), 16.0);
        assert_eq!(Weight::Thick.mosaic(), 24.0);
        assert!(Weight::Thin.text_size() < Weight::Thick.text_size());
        assert_eq!(Weight::from_index(0), Weight::Thin);
        assert_eq!(Weight::from_index(9), Weight::Thick);
    }

    #[test]
    fn mosaic_mode_defaults_to_rect_and_round_trips() {
        assert_eq!(MosaicMode::default(), MosaicMode::Rect);
        assert_eq!(MosaicMode::Rect.as_u8(), 0);
        assert_eq!(MosaicMode::Brush.as_u8(), 1);
        assert_eq!(MosaicMode::from_index(0), MosaicMode::Rect);
        assert_eq!(MosaicMode::from_index(1), MosaicMode::Brush);
        assert_eq!(MosaicMode::from_index(u8::MAX), MosaicMode::Rect);
    }

    #[test]
    fn arrow_head_grows_with_the_stroke() {
        let thin = arrow_polygon(p(0.0, 0.0), p(200.0, 0.0), 2.0);
        let thick = arrow_polygon(p(0.0, 0.0), p(200.0, 0.0), 7.0);
        assert_eq!(thin.len(), 7);
        assert_eq!(thick.len(), 7);
        // Head width: points 2 and 4 are the head's two flanks.
        let thin_head = thin[2].y - thin[4].y;
        let thick_head = thick[2].y - thick[4].y;
        assert!((thin_head - 7.2).abs() < 1e-9, "{thin_head}");
        assert!((thick_head - 25.2).abs() < 1e-9, "{thick_head}");
        assert!(thick_head > thin_head * 3.0);
        // The tip is exactly the drag end and the shaft starts at the drag
        // start, symmetric around the line.
        assert_eq!(thick[3], p(200.0, 0.0));
        assert!((thick[0].y - 3.5).abs() < 1e-9);
        assert!((thick[6].y + 3.5).abs() < 1e-9);
        // The head never eats the whole arrow.
        let short = arrow_polygon(p(0.0, 0.0), p(6.0, 0.0), 7.0);
        assert!(short[2].x > 0.0);
    }

    #[test]
    fn arrow_follows_the_drag_direction() {
        // Upward and leftward arrows stay symmetric about their own line.
        let up = arrow_polygon(p(50.0, 100.0), p(50.0, 20.0), 4.0);
        assert!((up[2].x + up[4].x - 100.0).abs() < 1e-9);
        assert!(up[2].x > up[4].x);
        assert_eq!(up[3], p(50.0, 20.0));
        let left = arrow_polygon(p(100.0, 50.0), p(20.0, 50.0), 4.0);
        assert!((left[2].y + left[4].y - 100.0).abs() < 1e-9);
        assert!(left[2].y < left[4].y);
        assert!(arrow_polygon(p(1.0, 1.0), p(1.0, 1.0), 3.0).is_empty());
    }

    #[test]
    fn pen_smoothing_passes_through_the_sample_midpoints() {
        let points = vec![p(0.0, 0.0), p(10.0, 10.0), p(20.0, 0.0), p(30.0, 10.0)];
        let segments = pen_segments(&points);
        assert_eq!(segments[0], Segment::Move(p(0.0, 0.0)));
        assert_eq!(segments[1], Segment::Quad(p(10.0, 10.0), p(15.0, 5.0)));
        assert_eq!(segments[2], Segment::Quad(p(20.0, 0.0), p(25.0, 5.0)));
        assert_eq!(segments[3], Segment::Line(p(30.0, 10.0)));
        // A single click still draws a dot.
        let dot = pen_segments(&[p(4.0, 4.0)]);
        assert_eq!(dot.len(), 2);
        assert!(matches!(dot[1], Segment::Line(_)));
        assert!(pen_segments(&[]).is_empty());
    }

    #[test]
    fn freehand_strokes_drop_duplicate_samples() {
        let mut points = Vec::new();
        assert!(push_point(&mut points, p(0.0, 0.0)));
        assert!(!push_point(&mut points, p(0.5, 0.5)));
        assert!(push_point(&mut points, p(2.0, 0.0)));
        assert_eq!(points.len(), 2);
        points = vec![p(0.0, 0.0); MAX_POINTS];
        assert!(!push_point(&mut points, p(100.0, 100.0)));
        assert_eq!(points.len(), MAX_POINTS);
    }

    #[test]
    fn mosaic_blocks_tile_the_stroke_without_gaps() {
        let blocks = mosaic_blocks(&[p(5.0, 5.0), p(55.0, 5.0)], 10.0, (100.0, 100.0));
        assert!(blocks.iter().all(|b| b.row == 0), "{blocks:?}");
        let cols: Vec<i32> = blocks.iter().map(|b| b.col).collect();
        // Consecutive: no hole a fast drag could leave.
        for pair in cols.windows(2) {
            assert_eq!(pair[1], pair[0] + 1, "{cols:?}");
        }
        assert!(cols.len() >= 5);
        // One tap paints exactly the block under the brush.
        let one = mosaic_blocks(&[p(5.0, 5.0)], 10.0, (100.0, 100.0));
        assert_eq!(one, vec![Block { col: 0, row: 0 }]);
        // A thicker brush covers more area: fewer blocks, but bigger ones.
        let thin = mosaic_blocks(&[p(0.0, 0.0), p(100.0, 0.0)], 10.0, (100.0, 60.0));
        let thick = mosaic_blocks(&[p(0.0, 0.0), p(100.0, 0.0)], 24.0, (100.0, 60.0));
        let thin_area = thin.len() as f64 * 10.0 * 10.0;
        let thick_area = thick.len() as f64 * 24.0 * 24.0;
        assert!(thick_area > thin_area, "{thick_area} <= {thin_area}");
        assert!(mosaic_blocks(&[], 10.0, (100.0, 100.0)).is_empty());
    }

    #[test]
    fn mosaic_blocks_are_sorted_and_unique() {
        let blocks = mosaic_blocks(
            &[p(0.0, 0.0), p(30.0, 30.0), p(0.0, 30.0)],
            12.0,
            (100.0, 100.0),
        );
        let unique: BTreeSet<Block> = blocks.iter().copied().collect();
        assert_eq!(unique.len(), blocks.len());
        let mut sorted = blocks.clone();
        sorted.sort();
        assert_eq!(sorted, blocks);
    }

    #[test]
    fn mosaic_rect_undo_redo_keeps_the_exact_rectangle() {
        let mut annotations = Annotations::new();
        let rect = Shape::MosaicRect {
            rect: Rect::new(12.0, 18.0, 64.0, 32.0),
            block: 16.0,
        };
        assert!(annotations.push(rect.clone()));
        assert_eq!(annotations.shapes(), &[rect.clone()]);
        assert_eq!(annotations.undo(), Some(0));
        assert!(annotations.can_redo());
        assert_eq!(annotations.redo(), Some(1));
        assert_eq!(annotations.shapes(), &[rect]);
        assert!(!annotations.can_redo());
    }

    #[test]
    fn undo_redo_is_a_state_machine() {
        let mut annotations = Annotations::new();
        assert!(!annotations.can_undo() && !annotations.can_redo());
        assert!(annotations.undo().is_none());
        assert!(annotations.redo().is_none());
        let style = Style::default();
        let rect = Shape::Rect {
            rect: Rect::new(0.0, 0.0, 10.0, 10.0),
            style,
        };
        let arrow = Shape::Arrow {
            from: p(0.0, 0.0),
            to: p(10.0, 10.0),
            style,
        };
        annotations.push(rect.clone());
        annotations.push(arrow.clone());
        assert_eq!(annotations.len(), 2);
        assert_eq!(annotations.undo(), Some(1));
        assert!(annotations.can_undo() && annotations.can_redo());
        assert_eq!(annotations.shapes(), &[rect.clone()]);
        // A fresh shape after an undo drops the redo branch.
        annotations.push(arrow.clone());
        assert!(!annotations.can_redo());
        assert_eq!(annotations.shapes(), &[rect, arrow]);
        assert_eq!(annotations.undo(), Some(1));
        assert_eq!(annotations.undo(), Some(0));
        assert!(!annotations.can_undo());
        assert_eq!(annotations.redo(), Some(1));
        assert_eq!(annotations.redo(), Some(2));
        assert!(!annotations.can_redo());
    }

    #[test]
    fn the_history_has_a_ceiling() {
        let mut annotations = Annotations::new();
        for i in 0..MAX_SHAPES {
            assert!(annotations.push(Shape::Rect {
                rect: Rect::new(0.0, 0.0, i as f64 + 1.0, 4.0),
                style: Style::default(),
            }));
        }
        assert!(!annotations.push(Shape::Pen {
            points: vec![p(0.0, 0.0)],
            style: Style::default(),
        }));
        assert_eq!(annotations.len(), MAX_SHAPES);
        annotations.clear();
        assert!(annotations.is_empty());
    }

    #[test]
    fn the_transform_maps_the_selection_onto_a_y_up_canvas() {
        let export = ViewTransform::pixels(400.0, 2.0);
        // Top-left of the selection → top-left of the bitmap (y = height in
        // a y-up context).
        assert_eq!(export.point(p(0.0, 0.0)), p(0.0, 400.0));
        // Bottom-right → the bitmap's origin.
        assert_eq!(export.point(p(100.0, 200.0)), p(200.0, 0.0));
        let rect = export.rect(Rect::new(10.0, 20.0, 30.0, 40.0));
        assert_eq!(rect, Rect::new(20.0, 400.0 - 120.0, 60.0, 80.0));

        // Preview: the selection sits at (100, 50) inside a 600 pt view.
        let layer = ViewTransform::layer(600.0, p(100.0, 50.0));
        assert_eq!(layer.point(p(0.0, 0.0)), p(100.0, 550.0));
        assert_eq!(layer.point(p(10.0, 20.0)), p(110.0, 530.0));
    }

    #[test]
    fn shape_bounds_cover_the_stroke_and_the_arrowhead() {
        let style = Style {
            color: PRESETS[0],
            weight: Weight::Medium,
        };
        let rect = Shape::Rect {
            rect: Rect::new(10.0, 20.0, 30.0, 40.0),
            style,
        };
        assert_eq!(rect.bounds(), Some(Rect::new(10.0, 20.0, 30.0, 40.0)));
        let arrow = Shape::Arrow {
            from: p(0.0, 0.0),
            to: p(100.0, 0.0),
            style,
        };
        let bounds = arrow.bounds().unwrap();
        assert!(bounds.h >= 8.0, "{bounds:?}");
        assert!(bounds.w >= 100.0);
        let pen = Shape::Pen {
            points: vec![p(10.0, 10.0), p(20.0, 30.0)],
            style,
        };
        assert_eq!(pen.bounds(), Some(Rect::new(8.0, 8.0, 14.0, 24.0)));
        let mosaic = Shape::Mosaic {
            points: vec![p(0.0, 0.0), p(10.0, 10.0)],
            brush: 10.0,
        };
        assert_eq!(mosaic.bounds(), Some(Rect::new(-5.0, -5.0, 20.0, 20.0)));
        let mosaic_rect = Shape::MosaicRect {
            rect: Rect::new(8.0, 12.0, 40.0, 24.0),
            block: 16.0,
        };
        assert_eq!(mosaic_rect.bounds(), Some(Rect::new(8.0, 12.0, 40.0, 24.0)));
        assert!(mosaic_rect.paint().is_none());
        assert!(mosaic_rect.path().is_none());
        assert_eq!(
            Shape::Text {
                origin: p(0.0, 0.0),
                text: "hi".into(),
                color: PRESETS[0],
                size: 21.0,
            }
            .bounds(),
            None
        );
    }
}

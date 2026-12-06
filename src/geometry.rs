//! Pure screen geometry and selection logic.
//!
//! Everything the capture overlay decides is a number here: the coordinate
//! conversion between AppKit's bottom-left global points, ScreenCaptureKit's
//! top-left global points and Retina pixel rectangles; selection drags,
//! handles and snapping; and where the magnifier sits near a screen edge.
//!
//! This module has no AppKit types on purpose, so the maths is unit tested
//! without a window server. `docs/architecture.md` §3.3 is the contract.

/// A point in a coordinate space whose origin is the primary display's
/// top-left corner and whose y axis points down (ScreenCaptureKit's
/// `CGWindow`/`SCDisplay` space). All values are points, never pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    pub const fn new(x: f64, y: f64) -> Self {
        Point { x, y }
    }
}

/// A rectangle in the same top-left global space as [`Point`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub const fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Rect { x, y, w, h }
    }

    pub const fn from_points(a: Point, b: Point) -> Self {
        Rect {
            x: if a.x < b.x { a.x } else { b.x },
            y: if a.y < b.y { a.y } else { b.y },
            w: (a.x - b.x).abs(),
            h: (a.y - b.y).abs(),
        }
    }

    pub fn right(&self) -> f64 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f64 {
        self.y + self.h
    }

    pub fn center(&self) -> Point {
        Point::new(self.x + self.w / 2.0, self.y + self.h / 2.0)
    }

    pub fn is_empty(&self) -> bool {
        self.w <= 0.0 || self.h <= 0.0
    }

    pub fn contains(&self, p: Point) -> bool {
        p.x >= self.x && p.x < self.right() && p.y >= self.y && p.y < self.bottom()
    }

    #[allow(dead_code)]
    pub fn intersects(&self, other: &Rect) -> bool {
        self.x < other.right()
            && other.x < self.right()
            && self.y < other.bottom()
            && other.y < self.bottom()
    }

    pub fn intersect(&self, other: &Rect) -> Rect {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let r = self.right().min(other.right());
        let b = self.bottom().min(other.bottom());
        Rect::new(x, y, (r - x).max(0.0), (b - y).max(0.0))
    }

    pub fn union(&self, other: &Rect) -> Rect {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let r = self.right().max(other.right());
        let b = self.bottom().max(other.bottom());
        Rect::new(x, y, r - x, b - y)
    }

    /// Grows the rectangle by `d` points on every side (negative values
    /// shrink it around its centre, never past empty).
    pub fn expanded(&self, d: f64) -> Rect {
        let w = (self.w + d * 2.0).max(0.0);
        let h = (self.h + d * 2.0).max(0.0);
        Rect::new(
            self.x + (self.w - w) / 2.0,
            self.y + (self.h - h) / 2.0,
            w,
            h,
        )
    }

    /// Snaps every outer edge of `self` to the nearest outer edge in
    /// `targets` when it is within `tolerance` points.
    ///
    /// Only the real borders participate: the old centre-line snapping put
    /// an invisible magnet on every window's midline, so a free drag with
    /// several windows open was constantly pulled off target.
    pub fn snap_edges(&self, targets: &[Rect], tolerance: f64) -> Rect {
        let mut out = *self;
        let mut left = self.x;
        let mut right = self.right();
        let mut top = self.y;
        let mut bottom = self.bottom();
        let mut left_d = tolerance;
        let mut right_d = tolerance;
        let mut top_d = tolerance;
        let mut bottom_d = tolerance;
        for t in targets {
            for edge in [t.x, t.right()] {
                let d = (edge - self.x).abs();
                if d < left_d {
                    left_d = d;
                    left = edge;
                }
                let d = (edge - self.right()).abs();
                if d < right_d {
                    right_d = d;
                    right = edge;
                }
            }
            for edge in [t.y, t.bottom()] {
                let d = (edge - self.y).abs();
                if d < top_d {
                    top_d = d;
                    top = edge;
                }
                let d = (edge - self.bottom()).abs();
                if d < bottom_d {
                    bottom_d = d;
                    bottom = edge;
                }
            }
        }
        // Only move an edge when it could keep the rectangle non-empty.
        if right - left >= 1.0 {
            out.x = left;
            out.w = right - left;
        }
        if bottom - top >= 1.0 {
            out.y = top;
            out.h = bottom - top;
        }
        out
    }

    /// Rounds every edge to a whole physical pixel of a `scale` display.
    /// Retina 2× therefore lands on half points, which is what makes a
    /// copied screenshot pixel-exact instead of half a pixel soft.
    pub fn quantized(&self, scale: f64) -> Rect {
        if scale <= 0.0 {
            return *self;
        }
        let step = 1.0 / scale;
        let x = (self.x / step).round() * step;
        let y = (self.y / step).round() * step;
        let r = (self.right() / step).round() * step;
        let b = (self.bottom() / step).round() * step;
        Rect::new(x, y, (r - x).max(step), (b - y).max(step))
    }

    /// The pixel rectangle of this (already display-local) rectangle.
    pub fn to_pixels(&self, scale: f64) -> PixelRect {
        let x = (self.x * scale).round() as i64;
        let y = (self.y * scale).round() as i64;
        let w = (self.w * scale).round().max(1.0) as u32;
        let h = (self.h * scale).round().max(1.0) as u32;
        PixelRect { x, y, w, h }
    }
}

/// A rectangle in device pixels, top-left origin. This is the unit every
/// output path (crop, copy, save, OCR, pin) uses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PixelRect {
    pub x: i64,
    pub y: i64,
    pub w: u32,
    pub h: u32,
}

impl PixelRect {
    pub fn max_x(&self) -> i64 {
        self.x + self.w as i64
    }

    pub fn max_y(&self) -> i64 {
        self.y + self.h as i64
    }

    pub fn clamped(&self, width: u32, height: u32) -> PixelRect {
        let x0 = self.x.clamp(0, width as i64);
        let y0 = self.y.clamp(0, height as i64);
        let x1 = self.max_x().clamp(0, width as i64);
        let y1 = self.max_y().clamp(0, height as i64);
        PixelRect {
            x: x0,
            y: y0,
            w: (x1 - x0).max(1) as u32,
            h: (y1 - y0).max(1) as u32,
        }
    }
}

/// One physical display. `frame` is top-left global points, matching
/// `SCDisplay.frame`; `scale` is `NSScreen.backingScaleFactor`.
#[derive(Clone, Debug, PartialEq)]
pub struct Screen {
    pub id: u32,
    pub frame: Rect,
    pub scale: f64,
}

impl Screen {
    pub fn pixel_width(&self) -> u32 {
        (self.frame.w * self.scale).round().max(1.0) as u32
    }

    pub fn pixel_height(&self) -> u32 {
        (self.frame.h * self.scale).round().max(1.0) as u32
    }

    pub fn contains(&self, p: Point) -> bool {
        self.frame.contains(p)
    }

    /// A global point to this display's local top-left points.
    pub fn to_local(&self, p: Point) -> Point {
        Point::new(p.x - self.frame.x, p.y - self.frame.y)
    }

    pub fn to_global(&self, p: Point) -> Point {
        Point::new(p.x + self.frame.x, p.y + self.frame.y)
    }

    /// A global rectangle's part on this display, as local points.
    pub fn local_part(&self, rect: Rect) -> Option<Rect> {
        let part = rect.intersect(&self.frame);
        (!part.is_empty())
            .then(|| Rect::new(part.x - self.frame.x, part.y - self.frame.y, part.w, part.h))
    }

    /// The pixel rectangle of a local points rectangle, clamped to the
    /// display's pixel grid.
    pub fn local_pixels(&self, local: Rect) -> PixelRect {
        local
            .to_pixels(self.scale)
            .clamped(self.pixel_width(), self.pixel_height())
    }

    /// The global pixel position of a global point, as `(x, y)` in the
    /// display's frozen image.
    pub fn pixel_at(&self, global: Point) -> Option<(u32, u32)> {
        if !self.contains(global) {
            return None;
        }
        let local = self.to_local(global);
        let x = (local.x * self.scale).floor() as i64;
        let y = (local.y * self.scale).floor() as i64;
        Some((
            x.clamp(0, self.pixel_width() as i64 - 1) as u32,
            y.clamp(0, self.pixel_height() as i64 - 1) as u32,
        ))
    }
}

/// All displays, with the primary display's height for AppKit conversion.
#[derive(Clone, Debug, Default)]
pub struct ScreenSet {
    pub screens: Vec<Screen>,
    /// `NSScreen.screens[0].frame.height` in points.
    pub primary_height: f64,
}

impl ScreenSet {
    /// Converts an AppKit global point (primary display's bottom-left
    /// origin, y up) to the top-left space used everywhere else.
    #[allow(dead_code)]
    pub fn from_appkit(&self, p: Point) -> Point {
        Point::new(p.x, self.primary_height - p.y)
    }

    /// The inverse: top-left global to AppKit global.
    #[allow(dead_code)]
    pub fn to_appkit(&self, p: Point) -> Point {
        Point::new(p.x, self.primary_height - p.y)
    }

    pub fn virtual_bounds(&self) -> Rect {
        let mut it = self.screens.iter();
        let Some(first) = it.next() else {
            return Rect::default();
        };
        let mut out = first.frame;
        for s in it {
            out = out.union(&s.frame);
        }
        out
    }

    pub fn screen_at(&self, p: Point) -> Option<&Screen> {
        self.screens.iter().find(|s| s.contains(p))
    }

    /// The display whose frame contains most of `rect` (ties go to the
    /// earlier display, which is the primary one).
    pub fn dominant_screen(&self, rect: Rect) -> Option<&Screen> {
        self.screens
            .iter()
            .map(|s| {
                let part = s.frame.intersect(&rect);
                (s, part.w * part.h)
            })
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(s, _)| s)
    }

    pub fn clamp_to_virtual(&self, rect: Rect) -> Rect {
        let bounds = self.virtual_bounds();
        let x = rect.x.clamp(bounds.x, (bounds.right() - 1.0).max(bounds.x));
        let y = rect
            .y
            .clamp(bounds.y, (bounds.bottom() - 1.0).max(bounds.y));
        let w = rect.w.min(bounds.right() - x).max(1.0);
        let h = rect.h.min(bounds.bottom() - y).max(1.0);
        Rect::new(x, y, w, h)
    }
}

/// One of the eight resize handles around a selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handle {
    North,
    NorthEast,
    East,
    SouthEast,
    South,
    SouthWest,
    West,
    NorthWest,
}

impl Handle {
    pub const ALL: [Handle; 8] = [
        Handle::NorthWest,
        Handle::North,
        Handle::NorthEast,
        Handle::East,
        Handle::SouthEast,
        Handle::South,
        Handle::SouthWest,
        Handle::West,
    ];

    /// The handle's centre in local (view) coordinates.
    pub fn center(&self, rect: Rect) -> Point {
        let (x, y) = match self {
            Handle::NorthWest => (rect.x, rect.y),
            Handle::North => (rect.x + rect.w / 2.0, rect.y),
            Handle::NorthEast => (rect.right(), rect.y),
            Handle::East => (rect.right(), rect.y + rect.h / 2.0),
            Handle::SouthEast => (rect.right(), rect.bottom()),
            Handle::South => (rect.x + rect.w / 2.0, rect.bottom()),
            Handle::SouthWest => (rect.x, rect.bottom()),
            Handle::West => (rect.x, rect.y + rect.h / 2.0),
        };
        Point::new(x, y)
    }

    pub fn moves_left(&self) -> bool {
        matches!(self, Handle::West | Handle::NorthWest | Handle::SouthWest)
    }

    pub fn moves_right(&self) -> bool {
        matches!(self, Handle::East | Handle::NorthEast | Handle::SouthEast)
    }

    pub fn moves_top(&self) -> bool {
        matches!(self, Handle::North | Handle::NorthWest | Handle::NorthEast)
    }

    pub fn moves_bottom(&self) -> bool {
        matches!(self, Handle::South | Handle::SouthWest | Handle::SouthEast)
    }

    /// The cursor AppKit uses for this direction.
    pub fn cursor_kind(&self) -> CursorKind {
        match self {
            Handle::North | Handle::South => CursorKind::ResizeVertical,
            Handle::East | Handle::West => CursorKind::ResizeHorizontal,
            Handle::NorthWest | Handle::SouthEast => CursorKind::ResizeDiagonalDown,
            Handle::NorthEast | Handle::SouthWest => CursorKind::ResizeDiagonalUp,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorKind {
    ResizeVertical,
    ResizeHorizontal,
    ResizeDiagonalDown,
    ResizeDiagonalUp,
}

/// What a press at `point` (local points) starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    /// Start a new selection (or click a window under the pointer).
    Outside,
    Inside,
    Handle(Handle),
}

/// The handle within `radius` points of `point`, if any.
pub fn handle_at(rect: Rect, point: Point, radius: f64) -> Option<Handle> {
    for h in Handle::ALL {
        let c = h.center(rect);
        if (point.x - c.x).abs() <= radius && (point.y - c.y).abs() <= radius {
            return Some(h);
        }
    }
    None
}

pub fn hit_test(rect: Option<Rect>, point: Point, radius: f64) -> Hit {
    let Some(rect) = rect else {
        return Hit::Outside;
    };
    if let Some(h) = handle_at(rect, point, radius) {
        return Hit::Handle(h);
    }
    if rect.contains(point) {
        Hit::Inside
    } else {
        Hit::Outside
    }
}

/// The diameter of the Figma-style corner control, in points.
pub const CORNER_HANDLE_DIAMETER: f64 = 8.0;
/// The corner control's circular hit radius, in points.
pub const CORNER_HIT_RADIUS: f64 = 8.0;
/// Below this size the corner control has no room beside the resize
/// handles, so it is hidden and inert.
pub const CORNER_HANDLE_MIN_SELECTION: f64 = 72.0;
/// The resting inset of the corner control from the selection's top-left.
const CORNER_HANDLE_IDLE_INSET: f64 = 14.0;
/// Once a radius is set the control rides the 45° diagonal at that radius,
/// never closer than this to the corner.
const CORNER_HANDLE_MIN_INSET: f64 = 12.0;

/// The largest radius a selection can take: half its shorter side, capped
/// at 64 pt so a huge selection does not become a stadium.
pub fn max_corner_radius(rect: Rect) -> f64 {
    (rect.w.min(rect.h) / 2.0).min(64.0).max(0.0)
}

/// Whether the selection is large enough to show the corner control.
pub fn corner_handle_enabled(rect: Rect) -> bool {
    rect.w >= CORNER_HANDLE_MIN_SELECTION && rect.h >= CORNER_HANDLE_MIN_SELECTION
}

/// Clamps `radius` to the selection and snaps anything under 2 pt to a
/// square corner: a 1.5 pt radius is invisible but still costs a rounded
/// clip on every exported pixel.
pub fn clamp_corner_radius(radius: f64, rect: Rect) -> f64 {
    if !radius.is_finite() {
        return 0.0;
    }
    let clamped = radius.clamp(0.0, max_corner_radius(rect));
    if clamped < 2.0 { 0.0 } else { clamped }
}

/// The radius a pointer drag asks for: the distance projected onto the
/// corner's 45° diagonal, so pulling `(r, r)` from the corner gives `r`.
pub fn corner_radius_for_drag(rect: Rect, point: Point) -> f64 {
    let dx = (point.x - rect.x).max(0.0);
    let dy = (point.y - rect.y).max(0.0);
    clamp_corner_radius((dx + dy) / 2.0, rect)
}

/// The corner control's inset from the top-left at `radius`: 14 pt while
/// the selection is square, then the radius itself (never under 12 pt) so
/// it slides smoothly inwards as the corners grow. Clamped to the radius
/// the selection can actually take.
pub fn corner_handle_offset(radius: f64, max_radius: f64) -> f64 {
    let max = max_radius.max(CORNER_HANDLE_MIN_INSET);
    if radius <= 0.0 {
        CORNER_HANDLE_IDLE_INSET.min(max)
    } else {
        radius.max(CORNER_HANDLE_MIN_INSET).min(max)
    }
}

/// The corner control's centre in the same space as `rect`.
pub fn corner_handle_center(rect: Rect, radius: f64) -> Point {
    let offset = corner_handle_offset(radius, max_corner_radius(rect));
    Point::new(rect.x + offset, rect.y + offset)
}

/// Whether `point` hits the corner control: a circular target of
/// `hit_radius` points around its centre.
pub fn corner_handle_at(rect: Rect, radius: f64, point: Point, hit_radius: f64) -> bool {
    if !corner_handle_enabled(rect) {
        return false;
    }
    let centre = corner_handle_center(rect, radius);
    (point.x - centre.x).hypot(point.y - centre.y) <= hit_radius
}

/// A free drag from `anchor` to `current`. Shift keeps it square, Option
/// draws from the centre; both honour the quadrant the pointer is in.
pub fn drag_rect(anchor: Point, current: Point, shift: bool, option: bool) -> Rect {
    if !option {
        let mut rect = Rect::from_points(anchor, current);
        if shift {
            let side = rect.w.max(rect.h);
            rect.x = if current.x < anchor.x {
                anchor.x - side
            } else {
                anchor.x
            };
            rect.y = if current.y < anchor.y {
                anchor.y - side
            } else {
                anchor.y
            };
            rect.w = side;
            rect.h = side;
        }
        rect
    } else {
        let dx = (current.x - anchor.x).abs();
        let dy = (current.y - anchor.y).abs();
        let (mut w, mut h) = (dx * 2.0, dy * 2.0);
        if shift {
            w = w.max(h);
            h = w;
        }
        Rect::new(anchor.x - w / 2.0, anchor.y - h / 2.0, w, h)
    }
}

/// Resizes `rect` by dragging `handle` to `point` (local points). Shift
/// keeps the aspect square for corner handles; Option keeps the centre.
pub fn resize_rect(rect: Rect, handle: Handle, point: Point, shift: bool, option: bool) -> Rect {
    let mut left = rect.x;
    let mut right = rect.right();
    let mut top = rect.y;
    let mut bottom = rect.bottom();
    if handle.moves_left() {
        left = point.x.min(right - 1.0);
    }
    if handle.moves_right() {
        right = point.x.max(left + 1.0);
    }
    if handle.moves_top() {
        top = point.y.min(bottom - 1.0);
    }
    if handle.moves_bottom() {
        bottom = point.y.max(top + 1.0);
    }
    let mut out = Rect::new(left, top, right - left, bottom - top);
    if shift
        && matches!(
            handle,
            Handle::NorthEast | Handle::NorthWest | Handle::SouthEast | Handle::SouthWest
        )
    {
        let side = out.w.max(out.h);
        if handle.moves_left() {
            out.x = out.right() - side;
        }
        if handle.moves_top() {
            out.y = out.bottom() - side;
        }
        out.w = side;
        out.h = side;
    }
    if option {
        // Mirror the dragged edges around the original centre. Using the
        // resized rectangle's own centre would drift by the drag distance.
        let center = rect.center();
        let mut half_w = out.w / 2.0;
        let mut half_h = out.h / 2.0;
        if handle.moves_left() || handle.moves_right() {
            half_w = (point.x - center.x).abs().max(0.5);
        }
        if handle.moves_top() || handle.moves_bottom() {
            half_h = (point.y - center.y).abs().max(0.5);
        }
        if shift
            && matches!(
                handle,
                Handle::NorthEast | Handle::NorthWest | Handle::SouthEast | Handle::SouthWest
            )
        {
            let side = half_w.max(half_h);
            half_w = side;
            half_h = side;
        }
        out = Rect::new(
            center.x - half_w,
            center.y - half_h,
            half_w * 2.0,
            half_h * 2.0,
        );
    }
    out
}

/// The top-left of the magnifier: beside the pointer, flipped to the other
/// side (and above) when it would leave `view`.
pub fn magnifier_origin(cursor: Point, view: (f64, f64), magnifier: (f64, f64), gap: f64) -> Point {
    let mut x = cursor.x + gap;
    let mut y = cursor.y + gap;
    if x + magnifier.0 > view.0 - 4.0 {
        x = cursor.x - gap - magnifier.0;
    }
    if y + magnifier.1 > view.1 - 4.0 {
        y = cursor.y - gap - magnifier.1;
    }
    Point::new(
        x.clamp(4.0, (view.0 - magnifier.0 - 4.0).max(4.0)),
        y.clamp(4.0, (view.1 - magnifier.1 - 4.0).max(4.0)),
    )
}

/// Where the toolbar goes for a selection: below it, above it when the
/// screen is too short, and just inside its bottom edge as a last resort.
pub fn toolbar_origin(selection: Rect, screen: Rect, toolbar: (f64, f64), gap: f64) -> Point {
    let below = selection.bottom() + gap;
    if below + toolbar.1 <= screen.bottom() - gap {
        return Point::new(
            (selection.x + selection.w / 2.0 - toolbar.0 / 2.0).clamp(
                screen.x + gap,
                (screen.right() - toolbar.0 - gap).max(screen.x + gap),
            ),
            below,
        );
    }
    let above = selection.y - gap - toolbar.1;
    if above >= screen.y + gap {
        return Point::new(
            (selection.x + selection.w / 2.0 - toolbar.0 / 2.0).clamp(
                screen.x + gap,
                (screen.right() - toolbar.0 - gap).max(screen.x + gap),
            ),
            above,
        );
    }
    // Inside, at the bottom edge: it covers the least useful part of the
    // selection and always fits.
    Point::new(
        (selection.x + selection.w / 2.0 - toolbar.0 / 2.0).clamp(
            screen.x + gap,
            (screen.right() - toolbar.0 - gap).max(screen.x + gap),
        ),
        (selection.bottom() - toolbar.1 - gap).max(screen.y + gap),
    )
}

/// The magnifier's source window in a frozen image: `cols × rows` pixels
/// centred on `center`, clamped to the image.
///
/// `x`/`y`/`w`/`h` are the crop; `ox`/`oy` say where that crop starts
/// inside the full window, so a sample that runs off the screen keeps its
/// pixels in place instead of stretching them over the preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MagnifierSample {
    pub x: i64,
    pub y: i64,
    pub w: u32,
    pub h: u32,
    pub ox: i64,
    pub oy: i64,
}

pub fn magnifier_sample(
    center: (u32, u32),
    window: (u32, u32),
    width: u32,
    height: u32,
) -> MagnifierSample {
    let (cx, cy) = (center.0 as i64, center.1 as i64);
    let (want_x, want_y) = (cx - window.0 as i64 / 2, cy - window.1 as i64 / 2);
    let x = want_x.clamp(0, width as i64 - 1);
    let y = want_y.clamp(0, height as i64 - 1);
    let right = (want_x + window.0 as i64).clamp(x + 1, width as i64);
    let bottom = (want_y + window.1 as i64).clamp(y + 1, height as i64);
    MagnifierSample {
        x,
        y,
        w: (right - x) as u32,
        h: (bottom - y) as u32,
        ox: x - want_x,
        oy: y - want_y,
    }
}

pub fn hex(rgb: (u8, u8, u8)) -> String {
    format!("#{:02X}{:02X}{:02X}", rgb.0, rgb.1, rgb.2)
}

// --- Pin (floating screenshot) geometry -----------------------------------

/// A pin may shrink to a fifth of its natural size…
pub const PIN_MIN_SCALE: f64 = 0.2;
/// …and grow to four times it.
pub const PIN_MAX_SCALE: f64 = 4.0;

/// The zoom factor a scroll event asks for. `delta` is AppKit's scrolling
/// delta (positive = up = zoom in); the exponential keeps every notch the
/// same ratio, so zooming feels linear to the hand. Never无极 beyond the
/// clamp, so holding the wheel cannot run away.
#[allow(dead_code)]
pub fn pin_scale_step(scale: f64, delta: f64) -> f64 {
    pin_scroll_scale(scale, delta, true)
}

/// The same zoom for both input devices. A trackpad reports many small,
/// precise deltas, so the exponential is applied continuously; a classic
/// wheel reports one notch at a time (usually ±1), so each event is one
/// deliberate 12 % step instead of a tiny fractional nudge.
pub fn pin_scroll_scale(scale: f64, delta: f64, precise: bool) -> f64 {
    let factor = if precise {
        (delta * 0.015).exp()
    } else {
        (delta.signum() * 0.12).exp()
    };
    (scale * factor).clamp(PIN_MIN_SCALE, PIN_MAX_SCALE)
}

/// Rescales a pin window from `current` to `scale × natural`, keeping the
/// point under `anchor` (top-left global points) fixed. Zooming around the
/// cursor is what makes a pin feel like a lens instead of a resize.
pub fn pin_zoom(natural: Rect, current: Rect, anchor: Point, scale: f64) -> (Rect, f64) {
    let scale = scale.clamp(PIN_MIN_SCALE, PIN_MAX_SCALE);
    let w = (natural.w * scale).max(1.0);
    let h = (natural.h * scale).max(1.0);
    let rx = if current.w > 0.0 {
        ((anchor.x - current.x) / current.w).clamp(-1.0, 2.0)
    } else {
        0.5
    };
    let ry = if current.h > 0.0 {
        ((anchor.y - current.y) / current.h).clamp(-1.0, 2.0)
    } else {
        0.5
    };
    (Rect::new(anchor.x - rx * w, anchor.y - ry * h, w, h), scale)
}

/// The scale a pin window is showing, given its natural size.
#[allow(dead_code)]
pub fn pin_scale(natural: Rect, frame: Rect) -> f64 {
    if natural.w <= 0.0 {
        return 1.0;
    }
    (frame.w / natural.w).clamp(PIN_MIN_SCALE, PIN_MAX_SCALE)
}

/// The thickness of a pin's resize rim: the outermost points of the image
/// start a window-style resize, the middle drags the pin.
pub const PIN_RESIZE_EDGE: f64 = 8.0;
/// A pin never shrinks below this many points on either side; smaller and
/// the resize rim would swallow the whole image.
pub const PIN_MIN_SIZE: f64 = 24.0;

/// The handle a pointer at `local_top_left` (points from the pin's
/// top-left corner) grabs.
///
/// The rim is `edge` thick, capped at a quarter of the pin's shorter side
/// so even a small pin keeps a middle to drag. Corners win over edges;
/// `None` means the pointer is over the image and a press moves the pin.
/// Points outside the image belong to whatever is under the pin.
pub fn pin_edge_hit(size: (f64, f64), local_top_left: Point, edge: f64) -> Option<Handle> {
    let (w, h) = size;
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let p = local_top_left;
    if p.x < 0.0 || p.x > w || p.y < 0.0 || p.y > h {
        return None;
    }
    let e = edge.max(0.0).min(w.min(h) * 0.25);
    let left = p.x <= e;
    let right = p.x >= w - e;
    let top = p.y <= e;
    let bottom = p.y >= h - e;
    match (left, right, top, bottom) {
        (true, _, true, _) => Some(Handle::NorthWest),
        (_, true, true, _) => Some(Handle::NorthEast),
        (_, true, _, true) => Some(Handle::SouthEast),
        (true, _, _, true) => Some(Handle::SouthWest),
        (true, _, _, _) => Some(Handle::West),
        (_, true, _, _) => Some(Handle::East),
        (_, _, true, _) => Some(Handle::North),
        (_, _, _, true) => Some(Handle::South),
        _ => None,
    }
}

/// Resizes a pin by dragging `handle` to `pointer_global` (top-left global
/// points), the way dragging a window's edge or corner behaves.
///
/// The bitmap's aspect ratio is preserved (a screenshot is never squashed)
/// and the opposite edge or corner is the anchor: it does not move, so the
/// pin grows away from it. Of a corner's two axes the one the hand pulled
/// harder wins, which keeps the grabbed corner under the pointer. The
/// scale is clamped to [`PIN_MIN_SCALE`] ..= [`PIN_MAX_SCALE`] and never
/// makes the frame smaller than [`PIN_MIN_SIZE`] on either side.
pub fn pin_resize_from_handle(
    natural: Rect,
    start_frame: Rect,
    handle: Handle,
    pointer_global: Point,
) -> (Rect, f64) {
    let start_scale = if natural.w > 0.0 {
        start_frame.w / natural.w
    } else {
        1.0
    };
    // The pointer's pull along each axis, in scale units: moving the east
    // edge 60 pt on a 400 pt image is +15 %.
    let dx_scale = if natural.w > 0.0 && (handle.moves_left() || handle.moves_right()) {
        let dx = if handle.moves_right() {
            pointer_global.x - start_frame.right()
        } else {
            start_frame.x - pointer_global.x
        };
        dx / natural.w
    } else {
        0.0
    };
    let dy_scale = if natural.h > 0.0 && (handle.moves_top() || handle.moves_bottom()) {
        let dy = if handle.moves_bottom() {
            pointer_global.y - start_frame.bottom()
        } else {
            start_frame.y - pointer_global.y
        };
        dy / natural.h
    } else {
        0.0
    };
    let delta = if dx_scale.abs() >= dy_scale.abs() {
        dx_scale
    } else {
        dy_scale
    };
    // 20 % is the floor, but a very thin bitmap needs more scale to keep
    // 24 pt on its short side.
    let mut min_scale = PIN_MIN_SCALE;
    if natural.w > 0.0 {
        min_scale = min_scale.max(PIN_MIN_SIZE / natural.w);
    }
    if natural.h > 0.0 {
        min_scale = min_scale.max(PIN_MIN_SIZE / natural.h);
    }
    let scale = (start_scale + delta).clamp(min_scale.min(PIN_MAX_SCALE), PIN_MAX_SCALE);
    let w = natural.w * scale;
    let h = natural.h * scale;
    // The edge or corner opposite the handle is the anchor.
    let (x, y) = match handle {
        Handle::SouthEast => (start_frame.x, start_frame.y),
        Handle::NorthWest => (start_frame.right() - w, start_frame.bottom() - h),
        Handle::NorthEast => (start_frame.x, start_frame.bottom() - h),
        Handle::SouthWest => (start_frame.right() - w, start_frame.y),
        Handle::East => (start_frame.x, start_frame.center().y - h / 2.0),
        Handle::West => (start_frame.right() - w, start_frame.center().y - h / 2.0),
        Handle::South => (start_frame.center().x - w / 2.0, start_frame.y),
        Handle::North => (start_frame.center().x - w / 2.0, start_frame.bottom() - h),
    };
    (Rect::new(x, y, w, h), scale)
}

/// Nudges `frame` so at least `min_visible` points of it stay inside
/// `bounds` (a pin dragged or zoomed off the screen would otherwise be
/// unreachable).
pub fn keep_visible(frame: Rect, bounds: Rect, min_visible: f64) -> Rect {
    let min_x = bounds.x - frame.w + min_visible;
    let max_x = bounds.right() - min_visible;
    let min_y = bounds.y - frame.h + min_visible;
    let max_y = bounds.bottom() - min_visible;
    let x = frame.x.clamp(min_x.min(max_x), max_x.max(min_x));
    let y = frame.y.clamp(min_y.min(max_y), max_y.max(min_y));
    Rect::new(x, y, frame.w, frame.h)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "{a} != {b}");
    }

    #[test]
    fn appkit_and_top_left_points_are_mirrored() {
        let set = ScreenSet {
            screens: vec![Screen {
                id: 1,
                frame: Rect::new(0.0, 0.0, 1800.0, 1169.0),
                scale: 2.0,
            }],
            primary_height: 1169.0,
        };
        let top_left = set.from_appkit(Point::new(100.0, 1000.0));
        approx(top_left.x, 100.0);
        approx(top_left.y, 169.0);
        let back = set.to_appkit(top_left);
        approx(back.y, 1000.0);
    }

    #[test]
    fn a_screen_above_the_primary_has_negative_top_left_y() {
        let primary = Screen {
            id: 1,
            frame: Rect::new(0.0, 0.0, 1800.0, 1169.0),
            scale: 2.0,
        };
        let upper = Screen {
            id: 2,
            // AppKit frame y=1169, h=900 => top-left y = -900.
            frame: Rect::new(0.0, -900.0, 1800.0, 900.0),
            scale: 2.0,
        };
        assert!(upper.contains(Point::new(10.0, -10.0)));
        assert!(!upper.contains(Point::new(10.0, 10.0)));
        assert!(primary.contains(Point::new(10.0, 10.0)));
        approx(
            upper.to_global(upper.to_local(Point::new(0.0, -100.0))).y,
            -100.0,
        );
    }

    #[test]
    fn retina_pixels_are_exact() {
        let screen = Screen {
            id: 1,
            frame: Rect::new(0.0, 0.0, 1800.0, 1169.0),
            scale: 2.0,
        };
        let local = Rect::new(10.0, 20.0, 100.0, 50.0);
        assert_eq!(
            screen.local_pixels(local),
            PixelRect {
                x: 20,
                y: 40,
                w: 200,
                h: 100
            }
        );
        assert_eq!(screen.pixel_at(Point::new(10.0, 20.0)), Some((20, 40)));
        assert_eq!(
            screen.pixel_at(Point::new(1799.9, 1168.9)),
            Some((3599, 2337))
        );
    }

    #[test]
    fn quantization_lands_on_half_points_at_two_x() {
        let r = Rect::new(10.2, 20.3, 100.3, 50.7);
        let q = r.quantized(2.0);
        approx(q.x * 2.0, (r.x * 2.0).round());
        approx((q.x + q.w) * 2.0, (r.right() * 2.0).round());
        let one = r.quantized(1.0);
        approx(one.x, 10.0);
        approx(one.right(), 111.0);
    }

    #[test]
    fn drag_builds_a_normalized_rectangle() {
        let r = drag_rect(
            Point::new(100.0, 100.0),
            Point::new(20.0, 40.0),
            false,
            false,
        );
        assert_eq!(r, Rect::new(20.0, 40.0, 80.0, 60.0));
    }

    #[test]
    fn shift_makes_a_square_toward_the_pointer() {
        let r = drag_rect(
            Point::new(100.0, 100.0),
            Point::new(20.0, 40.0),
            true,
            false,
        );
        approx(r.w, 80.0);
        approx(r.h, 80.0);
        approx(r.right(), 100.0);
        approx(r.bottom(), 100.0);
    }

    #[test]
    fn option_draws_from_the_center() {
        let r = drag_rect(
            Point::new(100.0, 100.0),
            Point::new(120.0, 140.0),
            false,
            true,
        );
        assert_eq!(r, Rect::new(80.0, 60.0, 40.0, 80.0));
        let c = r.center();
        approx(c.x, 100.0);
        approx(c.y, 100.0);
    }

    #[test]
    fn handles_resize_each_edge() {
        let r = Rect::new(10.0, 20.0, 100.0, 50.0);
        assert_eq!(
            resize_rect(r, Handle::East, Point::new(200.0, 0.0), false, false),
            Rect::new(10.0, 20.0, 190.0, 50.0)
        );
        assert_eq!(
            resize_rect(r, Handle::NorthWest, Point::new(0.0, 0.0), false, false),
            Rect::new(0.0, 0.0, 110.0, 70.0)
        );
        let moved = resize_rect(r, Handle::South, Point::new(0.0, 30.0), false, false);
        assert_eq!(moved.h, 10.0);
        // Crossing the opposite edge clamps at one point, never negative.
        let tiny = resize_rect(r, Handle::East, Point::new(-100.0, 0.0), false, false);
        approx(tiny.w, 1.0);
    }

    #[test]
    fn option_resize_keeps_the_center() {
        let r = Rect::new(10.0, 20.0, 100.0, 50.0);
        let out = resize_rect(r, Handle::East, Point::new(120.0, 0.0), false, true);
        let c = out.center();
        approx(c.x, 60.0);
        approx(c.y, 45.0);
        approx(out.w, 120.0);
        approx(out.x, 0.0);
        // A vertical-only drag keeps the original height.
        let out = resize_rect(r, Handle::South, Point::new(0.0, 100.0), false, true);
        approx(out.center().x, 60.0);
        approx(out.center().y, 45.0);
        approx(out.h, 110.0);
    }

    #[test]
    fn corner_control_rides_the_diagonal_and_hits_an_eight_point_circle() {
        let rect = Rect::new(100.0, 200.0, 200.0, 120.0);
        // min(200, 120) / 2 = 60 pt, below the 64 pt cap.
        approx(max_corner_radius(rect), 60.0);
        // Square corners rest at 14 pt inwards.
        assert_eq!(corner_handle_center(rect, 0.0), Point::new(114.0, 214.0));
        // A radius moves the dot along the 45° diagonal by the same amount.
        assert_eq!(corner_handle_center(rect, 24.0), Point::new(124.0, 224.0));
        // …and never past the maximum radius.
        assert_eq!(corner_handle_center(rect, 999.0), Point::new(160.0, 260.0));
        let centre = corner_handle_center(rect, 24.0);
        assert!(corner_handle_at(
            rect,
            24.0,
            Point::new(centre.x + 7.9, centre.y),
            8.0
        ));
        assert!(!corner_handle_at(
            rect,
            24.0,
            Point::new(centre.x + 8.1, centre.y),
            8.0
        ));
        // A 71 pt selection has no corner control; 72 pt starts one.
        assert!(!corner_handle_at(
            Rect::new(0.0, 0.0, 71.0, 100.0),
            0.0,
            Point::new(14.0, 14.0),
            8.0
        ));
        assert!(corner_handle_at(
            Rect::new(0.0, 0.0, 72.0, 72.0),
            0.0,
            Point::new(14.0, 14.0),
            8.0
        ));
    }

    #[test]
    fn corner_radius_clamps_to_the_selection_and_snaps_tiny_values_to_zero() {
        let rect = Rect::new(0.0, 0.0, 100.0, 80.0);
        approx(max_corner_radius(rect), 40.0);
        assert_eq!(clamp_corner_radius(-5.0, rect), 0.0);
        assert_eq!(clamp_corner_radius(1.9, rect), 0.0);
        approx(clamp_corner_radius(2.0, rect), 2.0);
        approx(clamp_corner_radius(100.0, rect), 40.0);
        assert_eq!(clamp_corner_radius(f64::NAN, rect), 0.0);
        // The drag distance is the 45° projection from the top-left.
        approx(corner_radius_for_drag(rect, Point::new(10.0, 10.0)), 10.0);
        approx(
            corner_radius_for_drag(rect, Point::new(1000.0, 1000.0)),
            40.0,
        );
        assert_eq!(corner_radius_for_drag(rect, Point::new(1.0, 1.0)), 0.0);
    }

    #[test]
    fn hit_testing_prefers_handles_then_the_interior() {
        let r = Rect::new(10.0, 10.0, 100.0, 100.0);
        assert_eq!(hit_test(None, Point::new(10.0, 10.0), 5.0), Hit::Outside);
        assert_eq!(
            hit_test(Some(r), Point::new(11.0, 11.0), 5.0),
            Hit::Handle(Handle::NorthWest)
        );
        assert_eq!(hit_test(Some(r), Point::new(60.0, 60.0), 5.0), Hit::Inside);
        assert_eq!(
            hit_test(Some(r), Point::new(200.0, 200.0), 5.0),
            Hit::Outside
        );
    }

    #[test]
    fn edges_snap_only_within_tolerance() {
        let r = Rect::new(100.0, 100.0, 50.0, 50.0);
        let target = Rect::new(96.0, 150.0, 200.0, 100.0);
        let snapped = r.snap_edges(&[target], 8.0);
        approx(snapped.x, 96.0);
        approx(snapped.y, 100.0);
        approx(snapped.bottom(), 150.0);
        let far = Rect::new(0.0, 0.0, 10.0, 10.0);
        assert_eq!(r.snap_edges(&[far], 8.0), r);
    }

    #[test]
    fn centre_lines_are_not_snap_targets() {
        // A target whose midline sits 4 pt from the dragged left edge. The
        // outer edges are far away, so nothing may move.
        let r = Rect::new(100.0, 100.0, 50.0, 50.0);
        let target = Rect::new(89.0, 0.0, 30.0, 300.0);
        let snapped = r.snap_edges(&[target], 5.0);
        approx(snapped.x, 100.0);
        approx(snapped.right(), 150.0);
        approx(snapped.y, 100.0);
        approx(snapped.bottom(), 150.0);
    }

    #[test]
    fn magnifier_flips_at_each_edge() {
        let view = (1000.0, 800.0);
        let mag = (150.0, 150.0);
        let inner = magnifier_origin(Point::new(500.0, 400.0), view, mag, 16.0);
        assert_eq!(inner, Point::new(516.0, 416.0));
        let right = magnifier_origin(Point::new(990.0, 400.0), view, mag, 16.0);
        assert!(right.x + mag.0 <= view.0);
        assert!(right.x < 990.0);
        let corner = magnifier_origin(Point::new(995.0, 795.0), view, mag, 16.0);
        assert!(corner.x >= 4.0 && corner.y >= 4.0);
        assert!(corner.x + mag.0 <= view.0 && corner.y + mag.1 <= view.1);
    }

    #[test]
    fn toolbar_flips_above_and_then_inside() {
        let screen = Rect::new(0.0, 0.0, 1800.0, 1169.0);
        let toolbar = (400.0, 44.0);
        let low = Rect::new(100.0, 100.0, 500.0, 200.0);
        assert_eq!(
            toolbar_origin(low, screen, toolbar, 8.0),
            Point::new(150.0, 308.0)
        );
        let bottom = Rect::new(100.0, 1100.0, 500.0, 60.0);
        let p = toolbar_origin(bottom, screen, toolbar, 8.0);
        assert_eq!(p.y, 1048.0);
        let full = Rect::new(0.0, 0.0, 1800.0, 1169.0);
        let p = toolbar_origin(full, screen, toolbar, 8.0);
        assert_eq!(p.y, 1169.0 - 44.0 - 8.0);
    }

    #[test]
    fn magnifier_sampling_clamps_at_the_image_border() {
        // Away from the edges the window is the full 15×13 and keeps its
        // pixels exactly where they are in the preview.
        assert_eq!(
            magnifier_sample((50, 50), (15, 13), 100, 100),
            MagnifierSample {
                x: 43,
                y: 44,
                w: 15,
                h: 13,
                ox: 0,
                oy: 0
            }
        );
        // At the top-left corner the window shrinks and slides inwards, so
        // the sampled pixel stays at the centre of the preview.
        assert_eq!(
            magnifier_sample((0, 0), (15, 13), 100, 100),
            MagnifierSample {
                x: 0,
                y: 0,
                w: 8,
                h: 7,
                ox: 7,
                oy: 6
            }
        );
        // …and at the bottom-right corner the crop stops at the image.
        assert_eq!(
            magnifier_sample((99, 99), (15, 13), 100, 100),
            MagnifierSample {
                x: 92,
                y: 93,
                w: 8,
                h: 7,
                ox: 0,
                oy: 0
            }
        );
    }

    fn two_screens() -> ScreenSet {
        ScreenSet {
            // AppKit frames: primary (0,0,1800,1169), secondary to its
            // right (1800,0,1920,1080), and one above the primary.
            screens: vec![
                Screen {
                    id: 1,
                    frame: Rect::new(0.0, 0.0, 1800.0, 1169.0),
                    scale: 2.0,
                },
                Screen {
                    id: 2,
                    frame: Rect::new(1800.0, 0.0, 1920.0, 1080.0),
                    scale: 2.0,
                },
                Screen {
                    id: 3,
                    frame: Rect::new(0.0, -900.0, 1800.0, 900.0),
                    scale: 1.0,
                },
            ],
            primary_height: 1169.0,
        }
    }

    #[test]
    fn finds_the_display_under_a_global_point() {
        let set = two_screens();
        assert_eq!(set.screen_at(Point::new(10.0, 10.0)).unwrap().id, 1);
        assert_eq!(set.screen_at(Point::new(2000.0, 10.0)).unwrap().id, 2);
        assert_eq!(set.screen_at(Point::new(10.0, -10.0)).unwrap().id, 3);
        assert!(set.screen_at(Point::new(1900.0, -10.0)).is_none());
    }

    #[test]
    fn a_selection_is_split_into_local_parts() {
        let set = two_screens();
        let selection = Rect::new(1700.0, 100.0, 300.0, 200.0);
        let left = set.screen_at(Point::new(1700.0, 100.0)).unwrap();
        let right = set.screen_at(Point::new(1900.0, 100.0)).unwrap();
        assert_eq!(
            left.local_part(selection),
            Some(Rect::new(1700.0, 100.0, 100.0, 200.0))
        );
        assert_eq!(
            right.local_part(selection),
            Some(Rect::new(0.0, 100.0, 200.0, 200.0))
        );
        assert_eq!(set.dominant_screen(selection).unwrap().id, 2);
        // 2× pixels, local to each display.
        assert_eq!(
            right.local_pixels(Rect::new(0.0, 100.0, 200.0, 200.0)),
            PixelRect {
                x: 0,
                y: 200,
                w: 400,
                h: 400
            }
        );
    }

    #[test]
    fn virtual_bounds_cover_every_display_and_clamp() {
        let set = two_screens();
        assert_eq!(set.virtual_bounds(), Rect::new(0.0, -900.0, 3720.0, 2069.0));
        let clamped = set.clamp_to_virtual(Rect::new(-100.0, -2000.0, 5000.0, 5000.0));
        assert_eq!(clamped, Rect::new(0.0, -900.0, 3720.0, 2069.0));
    }

    #[test]
    fn all_eight_handles_hit_and_resize_their_edge() {
        let r = Rect::new(100.0, 100.0, 200.0, 200.0);
        for handle in Handle::ALL.iter() {
            let c = handle.center(r);
            assert_eq!(
                hit_test(Some(r), c, 5.0),
                Hit::Handle(*handle),
                "handle {handle:?} at {c:?}"
            );
        }
        let cases = [
            (
                Handle::North,
                Point::new(200.0, 50.0),
                Rect::new(100.0, 50.0, 200.0, 250.0),
            ),
            (
                Handle::South,
                Point::new(200.0, 350.0),
                Rect::new(100.0, 100.0, 200.0, 250.0),
            ),
            (
                Handle::East,
                Point::new(350.0, 200.0),
                Rect::new(100.0, 100.0, 250.0, 200.0),
            ),
            (
                Handle::West,
                Point::new(50.0, 200.0),
                Rect::new(50.0, 100.0, 250.0, 200.0),
            ),
        ];
        for (handle, point, expected) in cases {
            assert_eq!(
                resize_rect(r, handle, point, false, false),
                expected,
                "{handle:?}"
            );
        }
    }

    #[test]
    fn resizing_past_the_opposite_edge_keeps_a_pixel() {
        let r = Rect::new(100.0, 100.0, 200.0, 200.0);
        let out = resize_rect(r, Handle::West, Point::new(400.0, 0.0), false, false);
        assert!(out.w >= 1.0);
        assert!(out.x <= out.right());
        let out = resize_rect(r, Handle::North, Point::new(0.0, 500.0), false, false);
        assert!(out.h >= 1.0);
    }

    #[test]
    fn hex_is_uppercase_rrggbb() {
        assert_eq!(hex((0, 127, 255)), "#007FFF");
    }

    #[test]
    fn expanded_grows_every_side_and_never_goes_negative() {
        let r = Rect::new(10.0, 20.0, 30.0, 40.0);
        assert_eq!(r.expanded(5.0), Rect::new(5.0, 15.0, 40.0, 50.0));
        assert_eq!(r.expanded(-100.0), Rect::new(25.0, 40.0, 0.0, 0.0));
    }

    #[test]
    fn pin_zoom_clamps_to_twenty_and_four_hundred_percent() {
        let natural = Rect::new(100.0, 200.0, 400.0, 300.0);
        let (frame, scale) = pin_zoom(natural, natural, natural.center(), 9.0);
        assert_eq!(scale, PIN_MAX_SCALE);
        assert_eq!(frame.w, 1600.0);
        assert_eq!(frame.h, 1200.0);
        let (frame, scale) = pin_zoom(natural, natural, natural.center(), 0.01);
        assert_eq!(scale, PIN_MIN_SCALE);
        assert_eq!(frame.w, 80.0);
        assert!(frame.h > 0.0);
        // Aspect ratio is preserved at every step.
        for step in [0.3, 0.7, 1.0, 2.5, 3.9] {
            let (frame, _) = pin_zoom(natural, natural, natural.center(), step);
            approx(frame.w / frame.h, natural.w / natural.h);
        }
    }

    #[test]
    fn pin_zoom_keeps_the_point_under_the_cursor() {
        let natural = Rect::new(100.0, 200.0, 400.0, 300.0);
        let cursor = Point::new(150.0, 260.0);
        // Zoom in 2×: the cursor stays on the same relative spot.
        let (frame, scale) = pin_zoom(natural, natural, cursor, 2.0);
        assert_eq!(scale, 2.0);
        let rel_x = (cursor.x - frame.x) / frame.w;
        let rel_y = (cursor.y - frame.y) / frame.h;
        approx(rel_x, 0.125);
        approx(rel_y, 0.2);
        // And back out: the frame returns to the natural rectangle.
        let (back, scale) = pin_zoom(natural, frame, cursor, 1.0);
        approx(scale, 1.0);
        approx(back.x, natural.x);
        approx(back.y, natural.y);
        approx(back.w, natural.w);
        approx(back.h, natural.h);
    }

    #[test]
    fn pin_scroll_steps_are_bounded_and_monotonic() {
        let mut scale = 1.0;
        for _ in 0..200 {
            scale = pin_scale_step(scale, 3.0);
        }
        assert_eq!(scale, PIN_MAX_SCALE);
        for _ in 0..200 {
            scale = pin_scale_step(scale, -3.0);
        }
        assert_eq!(scale, PIN_MIN_SCALE);
        assert!(pin_scale_step(1.0, 1.0) > 1.0);
        assert!(pin_scale_step(1.0, -1.0) < 1.0);
        approx(pin_scale_step(1.0, 0.0), 1.0);
        // A classic wheel steps by a fixed ratio; a precise trackpad delta
        // is smooth and smaller.
        approx(pin_scroll_scale(1.0, 1.0, false), 0.12_f64.exp());
        assert!(pin_scroll_scale(1.0, 1.0, false) > pin_scroll_scale(1.0, 1.0, true));
        approx(
            pin_scroll_scale(1.0, 1.0, false) / pin_scroll_scale(1.0, 2.0, false),
            1.0,
        );
        // A 400 pt pin at 125 % reports the same scale.
        approx(
            pin_scale(
                Rect::new(0.0, 0.0, 400.0, 300.0),
                Rect::new(0.0, 0.0, 500.0, 375.0),
            ),
            1.25,
        );
    }

    #[test]
    fn a_pin_never_leaves_the_screen_entirely() {
        let bounds = Rect::new(0.0, 0.0, 1800.0, 1169.0);
        let frame = Rect::new(1700.0, 1100.0, 400.0, 300.0);
        let kept = keep_visible(frame, bounds, 40.0);
        assert!(kept.right() >= 40.0);
        assert!(kept.bottom() >= 40.0);
        assert!(kept.x <= bounds.right() - 40.0);
        assert!(kept.y <= bounds.bottom() - 40.0);
        let inside = Rect::new(100.0, 100.0, 200.0, 200.0);
        assert_eq!(keep_visible(inside, bounds, 40.0), inside);
    }

    #[test]
    fn a_pin_rim_grabs_its_edge_and_its_corners() {
        let size = (400.0, 300.0);
        let edge = PIN_RESIZE_EDGE;
        // Corners win over the two edges they sit on.
        let corners = [
            (Point::new(0.0, 0.0), Handle::NorthWest),
            (Point::new(400.0, 0.0), Handle::NorthEast),
            (Point::new(400.0, 300.0), Handle::SouthEast),
            (Point::new(0.0, 300.0), Handle::SouthWest),
        ];
        for (point, handle) in corners {
            assert_eq!(pin_edge_hit(size, point, edge), Some(handle), "{point:?}");
        }
        let sides = [
            (Point::new(200.0, 0.0), Handle::North),
            (Point::new(200.0, 300.0), Handle::South),
            (Point::new(0.0, 150.0), Handle::West),
            (Point::new(400.0, 150.0), Handle::East),
            (Point::new(200.0, 3.0), Handle::North),
            (Point::new(396.0, 150.0), Handle::East),
        ];
        for (point, handle) in sides {
            assert_eq!(pin_edge_hit(size, point, edge), Some(handle), "{point:?}");
        }
        // The image itself moves the pin.
        assert_eq!(pin_edge_hit(size, Point::new(200.0, 150.0), edge), None);
        assert_eq!(pin_edge_hit(size, Point::new(200.0, 9.0), edge), None);
        assert_eq!(pin_edge_hit(size, Point::new(9.0, 150.0), edge), None);
        // A point outside the image is not ours.
        assert_eq!(pin_edge_hit(size, Point::new(430.0, 150.0), edge), None);
        assert_eq!(pin_edge_hit(size, Point::new(-1.0, 150.0), edge), None);
        assert_eq!(
            pin_edge_hit((0.0, 100.0), Point::new(0.0, 50.0), edge),
            None
        );
    }

    #[test]
    fn a_small_pin_keeps_a_centre_to_drag() {
        // On a 24 pt pin an 8 pt rim would leave nothing; a quarter of the
        // short side each keeps the middle half draggable.
        let size = (24.0, 24.0);
        assert_eq!(
            pin_edge_hit(size, Point::new(1.0, 1.0), PIN_RESIZE_EDGE),
            Some(Handle::NorthWest)
        );
        assert_eq!(
            pin_edge_hit(size, Point::new(23.0, 12.0), PIN_RESIZE_EDGE),
            Some(Handle::East)
        );
        assert_eq!(
            pin_edge_hit(size, Point::new(12.0, 12.0), PIN_RESIZE_EDGE),
            None
        );
        assert_eq!(
            pin_edge_hit(size, Point::new(7.0, 12.0), PIN_RESIZE_EDGE),
            None
        );
    }

    #[test]
    fn every_pin_handle_pins_its_opposite_edge_or_corner() {
        let natural = Rect::new(0.0, 0.0, 400.0, 300.0);
        let start = Rect::new(100.0, 100.0, 400.0, 300.0);
        let opposite = |h: Handle| match h {
            Handle::NorthWest => Handle::SouthEast,
            Handle::SouthEast => Handle::NorthWest,
            Handle::NorthEast => Handle::SouthWest,
            Handle::SouthWest => Handle::NorthEast,
            Handle::North => Handle::South,
            Handle::South => Handle::North,
            Handle::East => Handle::West,
            Handle::West => Handle::East,
        };
        for handle in Handle::ALL {
            // Pull the grabbed edge/corner 60 x 45 pt outward.
            let grabbed = handle.center(start);
            let pointer = Point::new(
                grabbed.x
                    + if handle.moves_left() {
                        -60.0
                    } else if handle.moves_right() {
                        60.0
                    } else {
                        0.0
                    },
                grabbed.y
                    + if handle.moves_top() {
                        -45.0
                    } else if handle.moves_bottom() {
                        45.0
                    } else {
                        0.0
                    },
            );
            let (frame, scale) = pin_resize_from_handle(natural, start, handle, pointer);
            assert!(scale > 1.0, "{handle:?} pulled outward must grow");
            approx(frame.w, natural.w * scale);
            approx(frame.h, natural.h * scale);
            // Never squashed: the bitmap's shape survives every handle.
            approx(frame.w / frame.h, natural.w / natural.h);
            let before = opposite(handle).center(start);
            let after = opposite(handle).center(frame);
            approx(after.x, before.x);
            approx(after.y, before.y);
        }
    }

    #[test]
    fn pin_resize_follows_the_dragged_axis() {
        let natural = Rect::new(0.0, 0.0, 400.0, 300.0);
        let start = Rect::new(100.0, 100.0, 400.0, 300.0);
        // South-east: the north-west corner is the anchor.
        let (frame, scale) =
            pin_resize_from_handle(natural, start, Handle::SouthEast, Point::new(600.0, 450.0));
        approx(scale, 1.25);
        approx(frame.x, 100.0);
        approx(frame.y, 100.0);
        approx(frame.w, 500.0);
        approx(frame.h, 375.0);
        // Edges: the opposite edge stays, the centre line keeps its place.
        let (frame, scale) =
            pin_resize_from_handle(natural, start, Handle::East, Point::new(560.0, 999.0));
        approx(scale, 1.15);
        approx(frame.x, 100.0);
        approx(frame.center().y, start.center().y);
        let (frame, scale) =
            pin_resize_from_handle(natural, start, Handle::West, Point::new(80.0, -50.0));
        approx(scale, 1.05);
        approx(frame.right(), start.right());
        approx(frame.center().y, start.center().y);
        let (frame, scale) =
            pin_resize_from_handle(natural, start, Handle::South, Point::new(-99.0, 430.0));
        approx(scale, 1.1);
        approx(frame.y, start.y);
        approx(frame.center().x, start.center().x);
        let (frame, scale) =
            pin_resize_from_handle(natural, start, Handle::North, Point::new(999.0, 40.0));
        approx(scale, 1.2);
        approx(frame.bottom(), start.bottom());
        approx(frame.center().x, start.center().x);
    }

    #[test]
    fn pin_resize_clamps_scale_and_size() {
        let natural = Rect::new(0.0, 0.0, 400.0, 300.0);
        let start = Rect::new(100.0, 100.0, 400.0, 300.0);
        // A 400 % pull stops at 400 %.
        let (frame, scale) = pin_resize_from_handle(
            natural,
            start,
            Handle::SouthEast,
            Point::new(9000.0, 9000.0),
        );
        assert_eq!(scale, PIN_MAX_SCALE);
        approx(frame.w, 1600.0);
        approx(frame.h, 1200.0);
        approx(frame.x, 100.0);
        approx(frame.y, 100.0);
        // Shrinking past the anchor stops at 20 % (still 80 x 60 pt).
        let (frame, scale) =
            pin_resize_from_handle(natural, start, Handle::SouthEast, Point::new(100.0, 100.0));
        assert_eq!(scale, PIN_MIN_SCALE);
        approx(frame.w, 80.0);
        approx(frame.h, 60.0);
        approx(frame.x, 100.0);
        approx(frame.y, 100.0);
        // A 40 pt tall strip would be 8 pt at 20 %: the 24 pt floor wins.
        let strip = Rect::new(0.0, 0.0, 400.0, 40.0);
        let start = Rect::new(100.0, 100.0, 400.0, 40.0);
        let (frame, scale) =
            pin_resize_from_handle(strip, start, Handle::South, Point::new(300.0, 100.0));
        approx(scale, 0.6);
        approx(frame.h, PIN_MIN_SIZE);
        approx(frame.y, start.y);
    }
}

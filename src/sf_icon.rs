//! The toolbar's sixteen icons: one hand-drawn hairline set, not SF Symbols.
//!
//! Every glyph is a few vector paths (`NSBezierPath`) drawn into the same
//! 30 × 30 template image: a 1.45 pt stroke with round caps and joins
//! (1.65 pt for the checkmark, so it stays crisp at symbol size). A template
//! image is alpha only, so `contentTintColor` paints each glyph in the
//! button's state — one ink for the whole toolbar, and the active tool's
//! blue or the muted grey of a disabled undo costs no second asset.
//!
//! The set is meant to read as one designer's sheet. Each glyph is defined in
//! the same 16 × 16 pt viewport (`x, y ∈ [7, 23]`) on the 30 pt canvas, and
//! each is then nudged by its own measured ink offset: the paths are
//! rasterized once at 8× and their alpha bounding box is centred on
//! `(15, 15)`. A stroke that is geometrically centred can still sit half a
//! pixel high (a downward arrow has more ink above its stem than below), so
//! this is what makes all sixteen share a true optical centre line instead of
//! each landing on its own.
//!
//! The views are transparent to the pointer twice over, because the two
//! picking paths are different: `pointer_events: none` keeps NSH's own
//! picking (which reads layout geometry) from choosing the icon node, and
//! `hitTest:` answering nil keeps AppKit's dispatch from landing on the
//! view. The button around it then owns the press, the hover and the active
//! look. The view still installs its own `NSTrackingArea` (tracking areas do
//! not go through `hitTest:`): that is how the hover capsule in
//! [`crate::tooltip`] learns the pointer is resting on a button, since
//! AppKit's own `setToolTip:` never fires in this non-activating popup.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};

use block2::RcBlock;
use nsh_core::{JsonValue, element::IntoElement, prelude::*};
use nsh_platform_macos::{
    Components, NativeComponent,
    objc2::{
        AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
        rc::Retained,
        runtime::{AnyObject, Bool},
        sel,
    },
    objc2_app_kit::{
        NSBezierPath, NSColor, NSEvent, NSGraphicsContext, NSImage, NSImageAlignment,
        NSImageScaling, NSImageView, NSLineCapStyle, NSLineJoinStyle, NSTrackingArea,
        NSTrackingAreaOptions, NSView,
    },
    objc2_foundation::{NSObjectProtocol, NSPoint, NSRect, NSSize, NSTimer},
};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo,
};

/// The component's registered name.
pub const COMPONENT: &str = "koma-sf-icon";

/// The size a glyph's view fills (the button around it is the hit target).
const VIEW_SIZE: f32 = 30.0;
/// The square every glyph is drawn into: the same 30 pt frame for all of
/// them, so their centres can never drift apart.
const CANVAS: f64 = 30.0;
/// The one stroke weight of the whole set.
const STROKE: f64 = 1.45;
/// The checkmark's weight: a touch more ink so a 16 pt tick reads green.
const CHECK: f64 = 1.65;

/// One glyph of the toolbar set. The names are the component's `glyph`
/// prop, so the Rust table in `session.rs` and the drawing code cannot
/// disagree.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Glyph {
    Rect,
    Ellipse,
    Arrow,
    Pen,
    Text,
    Mosaic,
    Pin,
    Scroll,
    Ocr,
    Temp,
    Undo,
    Redo,
    Save,
    Cancel,
    Copy,
    Beautify,
}

impl Glyph {
    fn from_name(name: &str) -> Option<Glyph> {
        Some(match name {
            "rect" => Glyph::Rect,
            "ellipse" => Glyph::Ellipse,
            "arrow" => Glyph::Arrow,
            "pen" => Glyph::Pen,
            "text" => Glyph::Text,
            "mosaic" => Glyph::Mosaic,
            "pin" => Glyph::Pin,
            "scroll" => Glyph::Scroll,
            "ocr" => Glyph::Ocr,
            "temp" => Glyph::Temp,
            "undo" => Glyph::Undo,
            "redo" => Glyph::Redo,
            "save" => Glyph::Save,
            "cancel" => Glyph::Cancel,
            "copy" => Glyph::Copy,
            "beautify" => Glyph::Beautify,
            _ => return None,
        })
    }
}

/// The glyph's ink offset: the translation that puts its alpha bounding box
/// centre exactly on the canvas centre. Measured once per glyph.
fn centre_offset(glyph: Glyph) -> (f64, f64) {
    thread_local! {
        static OFFSETS: RefCell<HashMap<Glyph, (f64, f64)>> = RefCell::new(HashMap::new());
    }
    if let Some(offset) = OFFSETS.with(|offsets| offsets.borrow().get(&glyph).copied()) {
        return offset;
    }
    let offset = measure_centre(glyph);
    OFFSETS.with(|offsets| {
        offsets.borrow_mut().insert(glyph, offset);
    });
    offset
}

/// The offset that centres `glyph`'s ink, measured from an 8× raster.
///
/// The glyph is drawn into a square RGBA bitmap and the first and last rows
/// and columns with non-transparent pixels give the ink centre as a
/// fraction of the canvas. The probe costs one small bitmap per glyph, once
/// per process.
fn measure_centre(glyph: Glyph) -> (f64, f64) {
    const SCAN: usize = 240;
    let block = RcBlock::new(move |_rect: NSRect| -> Bool {
        draw_glyph(glyph, Frame::at(0.0, 0.0));
        Bool::YES
    });
    let probe =
        NSImage::imageWithSize_flipped_drawingHandler(NSSize::new(CANVAS, CANVAS), true, &block);
    let mut proposed = NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(SCAN as f64, SCAN as f64),
    );
    // SAFETY: `proposed` is a valid rect and the image is a live drawing
    // handler; AppKit rasterizes it into a CGImage we own.
    let Some(image) =
        (unsafe { probe.CGImageForProposedRect_context_hints(&mut proposed, None, None) })
    else {
        return (0.0, 0.0);
    };
    let width = CGImage::width(Some(&image));
    let height = CGImage::height(Some(&image));
    if width == 0 || height == 0 {
        return (0.0, 0.0);
    }
    let Some(space) = CGColorSpace::new_device_rgb() else {
        return (0.0, 0.0);
    };
    let info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
    // SAFETY: our own RGBA bitmap of exactly `width × height` pixels.
    let Some(ctx) = (unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            width,
            height,
            8,
            width * 4,
            Some(&space),
            info,
        )
    }) else {
        return (0.0, 0.0);
    };
    CGContext::draw_image(
        Some(&ctx),
        objc2_core_foundation::CGRect::new(
            objc2_core_foundation::CGPoint::new(0.0, 0.0),
            objc2_core_foundation::CGSize::new(width as f64, height as f64),
        ),
        Some(&image),
    );
    // SAFETY: the context allocated its own buffer with the size above; row
    // 0 is the top of the image.
    let data = objc2_core_graphics::CGBitmapContextGetData(Some(&ctx)) as *const u8;
    let stride = objc2_core_graphics::CGBitmapContextGetBytesPerRow(Some(&ctx)) as usize;
    if data.is_null() {
        return (0.0, 0.0);
    }
    let (mut left, mut right) = (width, 0usize);
    let (mut top, mut bottom) = (height, 0usize);
    for row in 0..height {
        for col in 0..width {
            // Alpha byte of the premultiplied RGBA pixel.
            let alpha = unsafe { *data.add(row * stride + col * 4 + 3) };
            if alpha > 8 {
                top = top.min(row);
                bottom = bottom.max(row);
                left = left.min(col);
                right = right.max(col);
            }
        }
    }
    if right < left || bottom < top {
        return (0.0, 0.0);
    }
    let scale_x = width as f64 / CANVAS;
    let scale_y = height as f64 / CANVAS;
    let centre_x = (left as f64 + right as f64 + 1.0) / 2.0 / scale_x;
    let centre_y = (top as f64 + bottom as f64 + 1.0) / 2.0 / scale_y;
    (CANVAS / 2.0 - centre_x, CANVAS / 2.0 - centre_y)
}

/// The cached template image for one glyph (the canvas is tint-independent,
/// so all buttons share the same sixteen `NSImage`s).
fn glyph_image(glyph: Glyph) -> Retained<NSImage> {
    thread_local! {
        static IMAGES: RefCell<HashMap<Glyph, Retained<NSImage>>> = RefCell::new(HashMap::new());
    }
    if let Some(image) = IMAGES.with(|images| images.borrow().get(&glyph).cloned()) {
        return image;
    }
    let (dx, dy) = centre_offset(glyph);
    let block = RcBlock::new(move |_rect: NSRect| -> Bool {
        draw_glyph(
            glyph,
            Frame {
                dx,
                dy,
                mirror: glyph == Glyph::Redo,
            },
        );
        Bool::YES
    });
    // The drawing handler keeps the vector, so the glyph rasterizes at the
    // display's scale: sharp at 1×, 2× and anywhere in between.
    let image =
        NSImage::imageWithSize_flipped_drawingHandler(NSSize::new(CANVAS, CANVAS), true, &block);
    // A template: `contentTintColor` paints it in the button's state.
    image.setTemplate(true);
    IMAGES.with(|images| {
        images.borrow_mut().insert(glyph, image.clone());
    });
    image
}

/// Registration hook kept in one place: the icon component is native and
/// carries no state of its own beyond the last props.
pub fn register(components: &Components) {
    components.register(
        COMPONENT,
        Rc::new(|_context| Box::new(SymbolIcon::new()) as Box<dyn NativeComponent>),
    );
}

/// A toolbar icon: the glyph `glyph` (one of the names above), tinted
/// `tint` (`0xRRGGBBAA`, NSH's `rgba()` spelling, reactive so the active
/// tool's blue recolours it), with the hover capsule's `title` and `key`.
pub fn icon(
    glyph: &'static str,
    title: &'static str,
    key: &'static str,
    tint: impl IntoReactive<u32>,
) -> AnyElement {
    let tint = tint.into_reactive().map(JsonValue::from);
    native(COMPONENT)
        .w(px(VIEW_SIZE))
        .h(px(VIEW_SIZE))
        // The button around it owns the press and the active look; a native
        // that takes the pointer would swallow both (NSH's picking reads the
        // view's geometry, not `hitTest:`).
        .pointer_events(PointerEvents::None)
        .prop("glyph", JsonValue::from(glyph))
        .prop("tint", tint)
        .prop("title", JsonValue::from(title))
        .prop("key", JsonValue::from(key))
        .into_element()
}

// ---------------------------------------------------------------------------
// The drawing: every glyph in the same 30 pt, y-down canvas
// ---------------------------------------------------------------------------

/// The canvas' coordinate system: the spec's points, the ink centring nudge,
/// and (for redo) the mirror about the canvas' vertical axis.
#[derive(Clone, Copy)]
struct Frame {
    dx: f64,
    dy: f64,
    mirror: bool,
}

impl Frame {
    fn at(dx: f64, dy: f64) -> Frame {
        Frame {
            dx,
            dy,
            mirror: false,
        }
    }

    fn point(&self, x: f64, y: f64) -> NSPoint {
        let x = if self.mirror { CANVAS - x } else { x };
        NSPoint::new(x + self.dx, y + self.dy)
    }

    fn line(&self, from: (f64, f64), to: (f64, f64)) -> Retained<NSBezierPath> {
        self.polyline(&[from, to])
    }

    fn polyline(&self, points: &[(f64, f64)]) -> Retained<NSBezierPath> {
        let path = NSBezierPath::bezierPath();
        for (index, &(x, y)) in points.iter().enumerate() {
            if index == 0 {
                path.moveToPoint(self.point(x, y));
            } else {
                path.lineToPoint(self.point(x, y));
            }
        }
        path
    }

    fn rect(&self, x: f64, y: f64, w: f64, h: f64) -> NSRect {
        // A mirrored rect's origin is its other top corner.
        let x = if self.mirror { CANVAS - x - w } else { x };
        NSRect::new(NSPoint::new(x + self.dx, y + self.dy), NSSize::new(w, h))
    }

    fn rounded(&self, x: f64, y: f64, w: f64, h: f64, radius: f64) -> Retained<NSBezierPath> {
        NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
            self.rect(x, y, w, h),
            radius,
            radius,
        )
    }

    /// A cubic through `control1`, `control2` to `end`, all in spec points.
    fn curve(
        &self,
        path: &NSBezierPath,
        control1: (f64, f64),
        control2: (f64, f64),
        end: (f64, f64),
    ) {
        path.curveToPoint_controlPoint1_controlPoint2(
            self.point(end.0, end.1),
            self.point(control1.0, control1.1),
            self.point(control2.0, control2.1),
        );
    }
}

/// Strokes `path` in the set's one weight, round caps and joins.
fn stroke(path: &NSBezierPath, width: f64) {
    path.setLineWidth(width);
    path.setLineCapStyle(NSLineCapStyle::Round);
    path.setLineJoinStyle(NSLineJoinStyle::Round);
    // Template images carry alpha, not colour: any opaque ink will do.
    NSColor::blackColor().setStroke();
    path.stroke();
}

/// The corner radius' cubic handle: `k * radius` along each tangent.
const K: f64 = 0.552_284_749_830_793_4;
/// A unit step up the pen's 45° shaft, and its perpendicular.
const U: (f64, f64) = (0.707_106_781_186_547_6, -0.707_106_781_186_547_6);
const N: (f64, f64) = (0.707_106_781_186_547_6, 0.707_106_781_186_547_6);

/// Draws one glyph. Coordinates are the spec's, y down, on a 30 pt canvas.
fn draw_glyph(glyph: Glyph, frame: Frame) {
    match glyph {
        // A rounded rectangle, dead centre.
        Glyph::Rect => {
            stroke(&frame.rounded(7.5, 9.0, 15.0, 12.0, 2.0), STROKE);
        }
        // A circle of radius 7.
        Glyph::Ellipse => {
            let path = NSBezierPath::bezierPathWithOvalInRect(frame.rect(8.0, 8.0, 14.0, 14.0));
            stroke(&path, STROKE);
        }
        // The diagonal shaft and a crisp 90° head.
        Glyph::Arrow => {
            stroke(&frame.line((9.0, 21.0), (21.0, 9.0)), STROKE);
            stroke(
                &frame.polyline(&[(14.0, 9.0), (21.0, 9.0), (21.0, 16.0)]),
                STROKE,
            );
        }
        // A 45° pencil: a pointed, rounded-back body over a writing line.
        Glyph::Pen => {
            let tip = (8.5, 20.5);
            let half = 1.45;
            // The shoulders where the point widens into the body.
            let shoulder = (tip.0 + 3.0 * U.0, tip.1 + 3.0 * U.1);
            // The rounded back, on the shaft's centre line.
            let back = (20.2, 8.8);
            let body = NSBezierPath::bezierPath();
            body.moveToPoint(frame.point(tip.0, tip.1));
            body.lineToPoint(frame.point(shoulder.0 + half * N.0, shoulder.1 + half * N.1));
            body.lineToPoint(frame.point(back.0 + half * N.0, back.1 + half * N.1));
            let handle = half * 2.0 * K;
            frame.curve(
                &body,
                (
                    back.0 + half * N.0 + handle * U.0,
                    back.1 + half * N.1 + handle * U.1,
                ),
                (
                    back.0 - half * N.0 + handle * U.0,
                    back.1 - half * N.1 + handle * U.1,
                ),
                (back.0 - half * N.0, back.1 - half * N.1),
            );
            body.lineToPoint(frame.point(shoulder.0 - half * N.0, shoulder.1 - half * N.1));
            body.closePath();
            stroke(&body, STROKE);
            stroke(&frame.line((8.0, 22.0), (22.0, 22.0)), STROKE);
        }
        // A thin capital A: two legs and a crossbar.
        Glyph::Text => {
            stroke(
                &frame.polyline(&[(9.5, 22.0), (15.0, 8.0), (20.5, 22.0)]),
                STROKE,
            );
            stroke(&frame.line((11.3, 17.5), (18.7, 17.5)), STROKE);
        }
        // The 2 × 2 checkerboard: two filled quadrants inside one rounded
        // frame, the fills clipped by the frame's own corners.
        Glyph::Mosaic => {
            let outline = frame.rounded(8.0, 8.0, 14.0, 14.0, 2.5);
            NSGraphicsContext::saveGraphicsState_class();
            outline.addClip();
            NSColor::blackColor().setFill();
            for (x, y) in [(8.0, 8.0), (15.0, 15.0)] {
                NSBezierPath::bezierPathWithRect(frame.rect(x, y, 7.0, 7.0)).fill();
            }
            NSGraphicsContext::restoreGraphicsState_class();
            stroke(&outline, STROKE);
        }
        // The pushpin: a trapezoid cap, wide at its base, over one needle.
        Glyph::Pin => {
            stroke(
                &frame.polyline(&[
                    (11.0, 8.0),
                    (19.0, 8.0),
                    (20.5, 16.5),
                    (9.5, 16.5),
                    (11.0, 8.0),
                ]),
                STROKE,
            );
            stroke(&frame.line((15.0, 16.5), (15.0, 22.5)), STROKE);
        }
        // A long page with a scroll arrow and its first line.
        Glyph::Scroll => {
            stroke(&frame.rounded(9.5, 7.5, 11.0, 15.0, 2.0), STROKE);
            stroke(&frame.line((12.0, 10.5), (18.0, 10.5)), STROKE);
            stroke(&frame.line((15.0, 10.5), (15.0, 19.5)), STROKE);
            stroke(
                &frame.polyline(&[(12.5, 17.0), (15.0, 19.5), (17.5, 17.0)]),
                STROKE,
            );
        }
        // Four viewfinder corners around a small A. Each arm is 3.5 pt,
        // with a 1.5 pt rounded corner on the 8 × 22 viewport.
        Glyph::Ocr => {
            let k = 1.5 * K;
            let arms = [
                // (start, curve controls, corner, end) — each runs down or
                // along one edge into the rounded elbow and out the other.
                (
                    (8.0, 11.5),
                    ((8.0, 9.5 - k), (9.5 - k, 8.0), (9.5, 8.0)),
                    (11.5, 8.0),
                ),
                (
                    (18.5, 8.0),
                    ((20.5 + k, 8.0), (22.0, 9.5 - k), (22.0, 9.5)),
                    (22.0, 11.5),
                ),
                (
                    (8.0, 18.5),
                    ((8.0, 20.5 + k), (9.5 - k, 22.0), (9.5, 22.0)),
                    (11.5, 22.0),
                ),
                (
                    (18.5, 22.0),
                    ((20.5 + k, 22.0), (22.0, 20.5 + k), (22.0, 20.5)),
                    (22.0, 18.5),
                ),
            ];
            for (start, (c1, c2, corner), end) in arms {
                let path = frame.line(start, c1);
                frame.curve(&path, c1, c2, corner);
                path.lineToPoint(frame.point(end.0, end.1));
                stroke(&path, STROKE);
            }
            stroke(
                &frame.polyline(&[(12.2, 18.8), (15.0, 11.2), (17.8, 18.8)]),
                1.3,
            );
            stroke(&frame.line((13.1, 16.4), (16.9, 16.4)), 1.3);
        }
        // A terminal window with `>_`: copy the path for the CLI.
        Glyph::Temp => {
            stroke(&frame.rounded(7.5, 9.0, 15.0, 12.0, 2.2), STROKE);
            stroke(
                &frame.polyline(&[(10.5, 12.5), (13.2, 15.0), (10.5, 17.5)]),
                STROKE,
            );
            stroke(&frame.line((14.8, 17.5), (18.8, 17.5)), STROKE);
        }
        // Undo: a left arrow, a stem, then a clockwise hook down and back.
        Glyph::Undo | Glyph::Redo => {
            let f = Frame {
                mirror: glyph == Glyph::Redo,
                ..frame
            };
            stroke(
                &f.polyline(&[(12.5, 8.8), (9.5, 11.5), (12.5, 14.2)]),
                STROKE,
            );
            stroke(&f.line((9.5, 11.5), (17.0, 11.5)), STROKE);
            let path = NSBezierPath::bezierPath();
            path.moveToPoint(f.point(17.0, 11.5));
            let radius = 4.5;
            let k = radius * K;
            // The right half of a circle centred on (17, 16).
            f.curve(&path, (17.0 + k, 11.5), (21.5, 16.0 - k), (21.5, 16.0));
            f.curve(&path, (21.5, 16.0 + k), (17.0 + k, 20.5), (17.0, 20.5));
            path.lineToPoint(f.point(11.5, 20.5));
            stroke(&path, STROKE);
        }
        // Save: an arrow into a shallow, open tray.
        Glyph::Save => {
            stroke(&frame.line((15.0, 8.0), (15.0, 17.2)), STROKE);
            stroke(
                &frame.polyline(&[(11.8, 14.0), (15.0, 17.2), (18.2, 14.0)]),
                STROKE,
            );
            let k = 1.5 * K;
            let tray = NSBezierPath::bezierPath();
            tray.moveToPoint(frame.point(8.5, 16.5));
            tray.lineToPoint(frame.point(8.5, 19.0));
            frame.curve(&tray, (8.5, 19.0 + k), (10.0 - k, 20.5), (10.0, 20.5));
            tray.lineToPoint(frame.point(20.0, 20.5));
            frame.curve(&tray, (20.0 + k, 20.5), (21.5, 19.0 + k), (21.5, 19.0));
            tray.lineToPoint(frame.point(21.5, 16.5));
            stroke(&tray, STROKE);
        }
        // Cancel: the symmetric ×.
        Glyph::Cancel => {
            stroke(&frame.line((10.0, 10.0), (20.0, 20.0)), STROKE);
            stroke(&frame.line((20.0, 10.0), (10.0, 20.0)), STROKE);
        }
        // Copy: the crisp tick.
        Glyph::Copy => {
            stroke(
                &frame.polyline(&[(8.8, 15.5), (13.2, 20.0), (21.5, 10.5)]),
                CHECK,
            );
        }
        // Beautify: a picture frame with a small landscape inside and a
        // four-point sparkle at its top-right corner.
        Glyph::Beautify => {
            stroke(&frame.rounded(7.8, 10.2, 13.8, 11.2, 2.2), STROKE);
            // The sun.
            let sun = NSBezierPath::bezierPathWithOvalInRect(frame.rect(10.2, 13.5, 2.6, 2.6));
            stroke(&sun, STROKE);
            // The two hills.
            stroke(
                &frame.polyline(&[
                    (9.6, 19.4),
                    (12.4, 16.3),
                    (14.2, 18.2),
                    (16.6, 15.3),
                    (18.9, 18.0),
                ]),
                STROKE,
            );
            // The sparkle, a soft four-point star.
            let (cx, cy, r) = (21.0, 9.0, 2.0);
            let star = NSBezierPath::bezierPath();
            star.moveToPoint(frame.point(cx, cy - r));
            frame.curve(
                &star,
                (cx + 0.35, cy - 0.55),
                (cx + 0.55, cy - 0.35),
                (cx + r, cy),
            );
            frame.curve(
                &star,
                (cx + 0.55, cy + 0.35),
                (cx + 0.35, cy + 0.55),
                (cx, cy + r),
            );
            frame.curve(
                &star,
                (cx - 0.35, cy + 0.55),
                (cx - 0.55, cy + 0.35),
                (cx - r, cy),
            );
            frame.curve(
                &star,
                (cx - 0.55, cy - 0.35),
                (cx - 0.35, cy - 0.55),
                (cx, cy - r),
            );
            stroke(&star, STROKE);
        }
    }
}

// ---------------------------------------------------------------------------
// The view: a template image plus the pointer tracking for the hover capsule
// ---------------------------------------------------------------------------

/// What the view keeps between prop updates and pointer events.
#[derive(Default)]
struct Ivars {
    /// The pointer is inside the 30 pt frame (the tooltip's precondition:
    /// a moved-away pointer must never leave a scheduled capsule behind).
    hovered: Cell<bool>,
    /// The hover capsule's two strings, as the component's props last set
    /// them.
    title: RefCell<String>,
    key: RefCell<String>,
    /// The pending 150 ms show. Invalidated the moment the pointer leaves.
    timer: RefCell<Option<Retained<NSTimer>>>,
    /// The capsule's transition counter when the timer was scheduled: if the
    /// toolbar was hidden or a drag started in the meantime, the show is
    /// stale and must not resurrect the capsule.
    epoch: Cell<u64>,
    /// The QA hook (`KOMA_ICON_FRAMES=1`) dumps each icon's screen frame
    /// once, so the ink-alignment measurement compares the pixels against
    /// the frames the toolbar really drew.
    dumped: Cell<bool>,
}

define_class!(
    /// A transparent-to-the-pointer `NSImageView` for one glyph, which still
    /// hears the pointer through its own tracking area.
    #[unsafe(super(NSImageView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Ivars]
    #[name = "KomaSymbolView"]
    struct SymbolView;

    unsafe impl NSObjectProtocol for SymbolView {}

    impl SymbolView {
        /// The press belongs to the button around it: NSH's root pick must
        /// never land on this view.
        #[unsafe(method_id(hitTest:))]
        fn hit_test(&self, _point: NSPoint) -> Option<Retained<NSView>> {
            None
        }

        /// One tracking area over the whole frame. `InVisibleRect` keeps it
        /// correct when the toolbar moves; `ActiveAlways` is what makes it
        /// fire in the capture helper's non-activating popup window.
        #[unsafe(method(updateTrackingAreas))]
        fn update_tracking_areas(&self) {
            // SAFETY: NSView's implementation, on the main thread.
            let _: () = unsafe { msg_send![super(self), updateTrackingAreas] };
            for area in self.trackingAreas().iter() {
                self.removeTrackingArea(&area);
            }
            let options = NSTrackingAreaOptions::MouseEnteredAndExited
                | NSTrackingAreaOptions::ActiveAlways
                | NSTrackingAreaOptions::InVisibleRect;
            dump_frame(self);
            // SAFETY: every object is valid as `AnyObject`; the view is the
            // area's owner and outlives it.
            let owner: &AnyObject = unsafe { &*(self as *const Self).cast() };
            let area = unsafe {
                NSTrackingArea::initWithRect_options_owner_userInfo(
                    NSTrackingArea::alloc(),
                    NSRect::new(
                        NSPoint::new(0.0, 0.0),
                        NSSize::new(VIEW_SIZE as f64, VIEW_SIZE as f64),
                    ),
                    options,
                    Some(owner),
                    None,
                )
            };
            self.addTrackingArea(&area);
        }

        /// The pointer is on this button: show its capsule now if one is
        /// already up (a neighbour switch must not blink), else start the
        /// 150 ms rest timer.
        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, _event: &NSEvent) {
            let ivars = self.ivars();
            ivars.hovered.set(true);
            if crate::tooltip::is_shown() {
                crate::tooltip::show(
                    self,
                    &ivars.title.borrow(),
                    &ivars.key.borrow(),
                );
                return;
            }
            if let Some(timer) = ivars.timer.borrow_mut().take() {
                timer.invalidate();
            }
            ivars.epoch.set(crate::tooltip::epoch());
            // SAFETY: the view answers `showTooltip:`; the run loop retains
            // the timer and the view outlives it.
            let timer = unsafe {
                NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                    0.150,
                    self,
                    sel!(showTooltip:),
                    None,
                    false,
                )
            };
            ivars.timer.replace(Some(timer));
        }

        /// The 150 ms rest elapsed with the pointer still on the button.
        #[unsafe(method(showTooltip:))]
        fn show_tooltip(&self, _timer: Option<&NSTimer>) {
            let ivars = self.ivars();
            ivars.timer.borrow_mut().take();
            if !ivars.hovered.get() || crate::tooltip::epoch() != ivars.epoch.get() {
                return;
            }
            crate::tooltip::show(self, &ivars.title.borrow(), &ivars.key.borrow());
        }

        /// The pointer left: cancel a pending show and take the capsule
        /// down. Moving straight onto the neighbour shows it again in the
        /// same run-loop pass, so the switch is invisible.
        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            let ivars = self.ivars();
            ivars.hovered.set(false);
            if let Some(timer) = ivars.timer.borrow_mut().take() {
                timer.invalidate();
            }
            crate::tooltip::leave(self);
        }
    }
);

/// `KOMA_ICON_FRAMES=1`: one line per icon with its screen frame, in points,
/// origin bottom-left (Cocoa's screen space). The QA script subtracts it
/// from the screenshot's ink boxes, so the alignment check compares pixels
/// against the frames the toolbar really drew.
fn dump_frame(view: &SymbolView) {
    let ivars = view.ivars();
    if ivars.dumped.get() || std::env::var_os("KOMA_ICON_FRAMES").is_none() {
        return;
    }
    let Some(window) = view.window() else {
        return;
    };
    let rect = window.convertRectToScreen(view.convertRect_toView(view.bounds(), None));
    if rect.size.width <= 0.0 || rect.size.height <= 0.0 {
        return;
    }
    ivars.dumped.set(true);
    log::info!(
        "icon: {} at {:.1},{:.1} {:.1}x{:.1}",
        ivars.title.borrow(),
        rect.origin.x,
        rect.origin.y,
        rect.size.width,
        rect.size.height
    );
}

/// The component: the view plus the props last handed to it.
struct SymbolIcon {
    view: Retained<SymbolView>,
    glyph: Glyph,
    tint: u32,
}

impl SymbolIcon {
    fn new() -> SymbolIcon {
        let mtm = MainThreadMarker::new().expect("a native icon is made on the main thread");
        let frame = NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(VIEW_SIZE as f64, VIEW_SIZE as f64),
        );
        let view = SymbolView::alloc(mtm).set_ivars(Ivars::default());
        // SAFETY: NSView's designated initializer, on the main thread.
        let view: Retained<SymbolView> = unsafe { msg_send![super(view), initWithFrame: frame] };
        view.setEditable(false);
        // Every glyph sits dead centre of its identical frame, and a glyph
        // smaller than it is never blown up.
        view.setImageAlignment(NSImageAlignment::AlignCenter);
        view.setImageScaling(NSImageScaling::ScaleProportionallyDown);
        let mut icon = SymbolIcon {
            view,
            glyph: Glyph::Rect,
            tint: 0x2C2E33FF,
        };
        icon.draw();
        icon
    }

    /// Resolves the glyph into the view.
    fn draw(&mut self) {
        self.view.setImage(Some(&glyph_image(self.glyph)));
        self.tint_view();
    }

    fn tint_view(&self) {
        // The prop is NSH's `#RRGGBBAA` (the spelling `.bg(rgba(..))` takes).
        let channel = |shift: u32| ((self.tint >> shift) & 0xFF) as f64 / 255.0;
        let color = NSColor::colorWithSRGBRed_green_blue_alpha(
            channel(24),
            channel(16),
            channel(8),
            channel(0),
        );
        self.view.setContentTintColor(Some(&color));
    }
}

impl NativeComponent for SymbolIcon {
    fn view(&self) -> Retained<NSView> {
        // SymbolView → NSImageView → NSControl → NSView.
        Retained::into_super(Retained::into_super(Retained::into_super(
            self.view.clone(),
        )))
    }

    fn set_prop(&mut self, name: &str, value: Option<&JsonValue>) {
        match name {
            "glyph" => {
                let Some(glyph) = value.and_then(JsonValue::as_str).and_then(Glyph::from_name)
                else {
                    return;
                };
                if glyph != self.glyph {
                    self.glyph = glyph;
                    self.draw();
                }
            }
            "tint" => {
                let Some(tint) = value.and_then(JsonValue::as_u64) else {
                    return;
                };
                self.tint = tint as u32;
                self.tint_view();
            }
            "title" => {
                let Some(title) = value.and_then(JsonValue::as_str) else {
                    return;
                };
                self.view.ivars().title.replace(title.to_owned());
            }
            "key" => {
                let Some(key) = value.and_then(JsonValue::as_str) else {
                    return;
                };
                self.view.ivars().key.replace(key.to_owned());
            }
            _ => {}
        }
    }
}

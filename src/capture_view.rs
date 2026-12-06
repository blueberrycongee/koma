//! The native overlay view: one per display, a `CALayer` tree over the
//! frozen frame.
//!
//! Layers, not a redrawn bitmap: the full-screen freeze is a single
//! `CALayer.contents`, the dimming is four rectangles around a square hole
//! (or one cached even-odd path while the corners are rounded), the
//! selection/handles/labels are vector layers, and the magnifier is one
//! 15×13 px context. Mouse moves change layer geometry only, so nothing
//! re-rasterizes the screen.
//
//! The look is deliberately the native one: a soft 36 % scrim, a crisp
//! 1.5 pt system-blue outline, round white handles, a frosted `W × H`
//! pill and a pale floating magnifier card.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
    rc::Rc,
    time::{Duration, Instant},
};

use nsh_platform_macos::{
    objc2::{
        AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
        rc::{Retained, Weak},
        runtime::AnyObject,
    },
    objc2_app_kit::{
        NSCursor, NSEvent, NSEventModifierFlags, NSTrackingArea, NSTrackingAreaOptions, NSView,
    },
    objc2_foundation::{NSObjectProtocol, NSPoint, NSRect, NSSize, NSString},
};
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFType, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGBitmapContextGetData, CGColor,
    CGColorSpace, CGContext, CGImage, CGMutablePath, CGPath,
};
use objc2_core_text::{
    CTFont, CTFontDescriptor, CTFontUIFontType, kCTFontTraitsAttribute, kCTFontWeightTrait,
};
use objc2_quartz_core::{
    CALayer, CAShapeLayer, CATextLayer, kCAAlignmentCenter, kCAAlignmentLeft, kCAFillRuleEvenOdd,
    kCAFilterNearest, kCAGravityResize, kCALineCapRound, kCALineJoinRound, kCATruncationEnd,
};

use crate::{
    annotations::{Block, Paint, Shape, Tool, ViewTransform},
    ca::{NoAnimations, disable_implicit_actions, set_layer_image},
    geometry::{
        CORNER_HANDLE_DIAMETER, CORNER_HIT_RADIUS, CursorKind, Handle, Hit, MagnifierSample, Point,
        Rect, Screen, corner_handle_at, corner_handle_center, corner_handle_enabled, hex, hit_test,
        magnifier_origin, magnifier_sample, max_corner_radius,
    },
    render,
    session::{Drag, Session},
};

/// The number of source pixels the magnifier samples horizontally.
const SAMPLE_W: u32 = 15;
/// …and vertically. Thirteen rows keep the sample square: 15×8 = 120 wide,
/// 13×8 = 104 tall, the whole preview area.
const SAMPLE_H: u32 = 13;
/// The zoom factor: one source pixel becomes eight points.
const ZOOM: f64 = 8.0;
const MAG_PREVIEW: (f64, f64) = (SAMPLE_W as f64 * ZOOM, SAMPLE_H as f64 * ZOOM);
/// The three-line readout under the preview.
const MAG_INFO_H: f64 = 56.0;
const MAG_SIZE: (f64, f64) = (MAG_PREVIEW.0, MAG_PREVIEW.1 + MAG_INFO_H);
const MAG_PAD_X: f64 = 10.0;
const MAG_LINE_H: f64 = 14.0;
/// The three rows sit 8 pt above the card's bottom edge, 14 pt apart.
const MAG_ROW_BOTTOM: f64 = 8.0;
const MAG_ROW_MIDDLE: f64 = MAG_ROW_BOTTOM + MAG_LINE_H;
const MAG_ROW_TOP: f64 = MAG_ROW_BOTTOM + MAG_LINE_H * 2.0;
const MAG_SWATCH: f64 = 8.0;
const MAG_FONT: f64 = 10.5;
const HANDLE_SIZE: f64 = 8.0;
/// How long the size pill announces a keyboard corner-radius change.
const CORNER_FEEDBACK_MS: u64 = 900;
const LABEL_H: f64 = 22.0;
const LABEL_PAD: f64 = 8.0;
const LABEL_FONT: f64 = 11.5;
/// Where the pill's text layer starts inside the pill (layer coordinates,
/// y-up): the line is top-aligned in its own box, so the box is raised to
/// put the digits' optical centre on the pill's centre line.
const LABEL_TEXT_DY: f64 = 2.2;

/// The system blue every outline and handle is drawn in (#2985FF).
const BLUE: (f64, f64, f64) = (0.16, 0.52, 1.0);
/// The scrim: dark enough to lift the selection, light enough to keep the
/// desktop readable underneath.
const SHADE_ALPHA: f64 = 0.36;

pub struct Ivars {
    session: Rc<Session>,
    display: Screen,
    root: Retained<CALayer>,
    /// Four plain rectangles around the selection. Updating four frames is
    /// far cheaper than rebuilding a full-screen even-odd path every drag
    /// frame, which Core Animation re-tessellates synchronously.
    shade: [Retained<CALayer>; 4],
    /// The hovered window's outline: a plain bordered layer over the hole
    /// the scrim leaves, so the window reads as already lifted out.
    hover: Retained<CALayer>,
    /// A path-stroked outline: the selection's exact square or rounded
    /// rectangle, rebuilt only when the geometry or radius changes.
    border: Retained<CAShapeLayer>,
    /// The five-layer scrim becomes one even-odd path only while the
    /// selection has rounded corners; square selections keep the faster
    /// four-rectangle mask.
    shade_rounded: Retained<CAShapeLayer>,
    shade_rounded_visible: Cell<bool>,
    handles: Vec<Retained<CALayer>>,
    /// The Figma-style corner control: a white dot with a blue rim and a
    /// tiny blue centre, distinct from the hollow resize handles.
    corner_dot: Retained<CALayer>,
    corner_visible: Cell<bool>,
    /// Masks the annotation roots to the rounded selection, so a shape near
    /// a corner is clipped on screen exactly as it is in the exported PNG.
    anno_mask: Retained<CALayer>,
    anno_masked: Cell<bool>,
    sel_bg: Retained<CALayer>,
    sel_text: Retained<CATextLayer>,
    hover_bg: Retained<CALayer>,
    hover_text: Retained<CATextLayer>,
    /// The magnifier's outer shell: pale card, hairline border and shadow.
    /// Its clipped preview and crosshair are built once in
    /// [`magnifier_layers`] and owned by the tree, so only the layers the
    /// hot path writes are kept here.
    mag: Retained<CALayer>,
    mag_image: Retained<CALayer>,
    mag_swatch: Retained<CALayer>,
    mag_coord: Retained<CATextLayer>,
    mag_color: Retained<CATextLayer>,
    mag_hint: Retained<CATextLayer>,
    tracking: RefCell<Option<Retained<NSTrackingArea>>>,
    mag_ctx: RefCell<Option<CFRetained<CGContext>>>,
    did_appear: Cell<bool>,
    mag_visible: Cell<bool>,
    /// The frozen full-screen bitmap is set once: at 120 Hz a move must not
    /// submit the same 3600×2338 `CGImage` to the compositor again.
    base_image: Cell<usize>,
    root_size: Cell<(f64, f64)>,
    /// Last inputs whose vector layers were built, so unchanged paths,
    /// labels and handles are skipped.
    shade_key: Cell<Option<(Option<Rect>, u64, u64, u64)>>,
    hover_key: Cell<Option<Option<Rect>>>,
    border_key: Cell<Option<(Option<Rect>, bool, u64, bool, bool)>>,
    /// Visibility flags: calling `setHidden(false)` on a layer that is
    /// already visible still dirties it, and a selection drag changes
    /// enough layers per frame already. Only toggle on real transitions.
    shade_hole: Cell<bool>,
    border_visible: Cell<bool>,
    handles_visible: Cell<bool>,
    sel_label_visible: Cell<bool>,
    sel_text_cache: RefCell<String>,
    sel_text_updated: Cell<Option<Instant>>,
    sel_text_pending: Cell<bool>,
    /// Which pixel the magnifier bitmap holds, so a refresh triggered by
    /// something else does not rebuild it.
    mag_pixel: Cell<Option<(usize, u32, u32)>>,
    /// The three readout lines and the swatch colour last committed: the
    /// card follows the pointer every frame, the CoreText strings and the
    /// swatch only when a value really changed (and at most every 33 ms).
    mag_coord_cache: RefCell<String>,
    mag_color_cache: RefCell<String>,
    mag_hint_cache: RefCell<String>,
    mag_swatch_cache: Cell<u32>,
    /// CoreText layout through `CATextLayer.setString` costs milliseconds;
    /// the 120 Hz magnifier image can update every move while the numeric
    /// readout is throttled to ~30 Hz. A pending refresh lands the last
    /// value when the pointer stops.
    mag_text_updated: Cell<Option<Instant>>,
    mag_text_pending: Cell<bool>,
    // --- M2: annotation layers -----------------------------------------
    /// Container for the committed shapes and the live draft. Previews are
    /// `CAShapeLayer`s over the frozen frame plus, for text and mosaic, one
    /// small bitmap layer — never a re-rasterized screen.
    anno_root: Retained<CALayer>,
    /// The committed shapes and the draft live in separate roots so the
    /// draft can stay above them while both follow the selection origin
    /// without rebuilding a single layer.
    committed_root: Retained<CALayer>,
    draft_root: Retained<CALayer>,
    anno_layers: RefCell<Vec<Retained<CALayer>>>,
    /// Reused for every vector draft: dragging a pen/rect/arrow updates one
    /// path instead of destroying and recreating layers per mouse event.
    draft_vector: Retained<CAShapeLayer>,
    /// Reused for every mosaic draft; its `contents` changes only when the
    /// stroke actually enters a new block.
    draft_mosaic: Retained<CALayer>,
    /// The committed-shape revision and selection size the layers were
    /// built for; the draft version the draft layers were built for.
    anno_key: Cell<Option<(u64, Option<(f64, f64)>)>>,
    draft_built: Cell<u64>,
    mosaic_blocks: RefCell<BTreeSet<Block>>,
    mosaic_points: Cell<usize>,
    mosaic_brush_bits: Cell<u64>,
    mosaic_bounds: Cell<(f64, f64)>,
    /// The rectangle grid (`origin`, `block`, `cols × rows`) whose averaged
    /// bitmap is in `draft_mosaic`; between block boundaries a drag reuses
    /// it and only stretches the layer frame.
    mosaic_rect_key: Cell<Option<(u64, u64, u64, u32, u32)>>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Ivars]
    #[name = "KomaCaptureView"]
    pub struct CaptureView;

    unsafe impl NSObjectProtocol for CaptureView {}

    impl CaptureView {
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        /// The frozen frame covers every pixel: let AppKit skip blending the
        /// layer-backed view against what is behind it.
        #[unsafe(method(isOpaque))]
        fn is_opaque(&self) -> bool {
            true
        }

        /// koma draws exclusively through layers; asking AppKit to call
        /// `updateLayer` keeps a stray `needsDisplay` from scheduling a
        /// `drawRect:` on the main thread.
        #[unsafe(method(wantsUpdateLayer))]
        fn wants_update_layer(&self) -> bool {
            true
        }

        #[unsafe(method(becomeFirstResponder))]
        fn become_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(viewDidMoveToWindow))]
        fn view_did_move_to_window(&self) {
            if let Some(window) = self.window() {
                window.setAcceptsMouseMovedEvents(true);
            }
            self.ivars().session.focus_overlay(self);
            if !self.ivars().did_appear.replace(true) {
                self.ivars().session.overlay_ready();
            }
        }

        #[unsafe(method(setFrameSize:))]
        fn set_frame_size(&self, size: NSSize) {
            // SAFETY: NSView's own implementation, called on the main thread.
            let _: () = unsafe { msg_send![super(self), setFrameSize: size] };
            // The first layout arrives after `viewDidMoveToWindow`; without
            // this the base image would be set on a zero-sized layer and
            // the overlay would look empty.
            self.refresh();
        }

        #[unsafe(method(updateTrackingAreas))]
        fn update_tracking_areas(&self) {
            if let Some(old) = self.ivars().tracking.borrow_mut().take() {
                self.removeTrackingArea(&old);
            }
            let options = NSTrackingAreaOptions::MouseMoved
                | NSTrackingAreaOptions::ActiveAlways
                | NSTrackingAreaOptions::InVisibleRect
                | NSTrackingAreaOptions::EnabledDuringMouseDrag;
            let area = unsafe {
                NSTrackingArea::initWithRect_options_owner_userInfo(
                    NSTrackingArea::alloc(),
                    self.bounds(),
                    options,
                    Some(AsRef::<AnyObject>::as_ref(self)),
                    None,
                )
            };
            self.addTrackingArea(&area);
            *self.ivars().tracking.borrow_mut() = Some(area);
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            let global = self.global_point(event);
            let flags = event.modifierFlags();
            let shift = flags.contains(NSEventModifierFlags::Shift);
            let option = flags.contains(NSEventModifierFlags::Option);
            self.ivars().session.mouse_moved(global, shift, option);
            self.update_cursor(global);
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, _event: &NSEvent) {}

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            self.ivars().session.state.borrow_mut().magnifier = false;
            self.ivars().session.refresh();
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let global = self.global_point(event);
            let flags = event.modifierFlags();
            self.ivars().session.mouse_down(
                global,
                event.clickCount().max(1) as usize,
                flags.contains(NSEventModifierFlags::Shift),
                flags.contains(NSEventModifierFlags::Option),
                self,
            );
            self.update_cursor(global);
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            let global = self.global_point(event);
            let flags = event.modifierFlags();
            self.ivars().session.mouse_dragged(
                global,
                flags.contains(NSEventModifierFlags::Shift),
                flags.contains(NSEventModifierFlags::Option),
                flags.contains(NSEventModifierFlags::Command),
            );
            self.update_cursor(global);
        }

        /// Trackpad two-finger scroll and mouse wheels step the automatic
        /// selection outward (up) or inward (down) while no selection is
        /// fixed. The session accumulates precise deltas itself.
        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            self.ivars()
                .session
                .scroll_wheel(event.scrollingDeltaY(), event.hasPreciseScrollingDeltas());
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            let global = self.global_point(event);
            let flags = event.modifierFlags();
            self.ivars().session.mouse_up(
                global,
                flags.contains(NSEventModifierFlags::Shift),
                flags.contains(NSEventModifierFlags::Option),
            );
            self.update_cursor(global);
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, _event: &NSEvent) {
            self.ivars().session.right_mouse_down();
        }

        #[unsafe(method(flagsChanged:))]
        fn flags_changed(&self, event: &NSEvent) {
            let down = event
                .modifierFlags()
                .contains(NSEventModifierFlags::Option);
            self.ivars().session.option_changed(down);
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let session = self.ivars().session.clone();
            let flags = event.modifierFlags();
            let chars = event
                .charactersIgnoringModifiers()
                .map(|s| s.to_string().to_lowercase())
                .unwrap_or_default();
            session.handle_key(
                event.keyCode(),
                &chars,
                flags.contains(NSEventModifierFlags::Command),
                flags.contains(NSEventModifierFlags::Shift),
                flags.contains(NSEventModifierFlags::Option),
            );
        }
    }
);

impl CaptureView {
    fn new(session: Rc<Session>, display: Screen) -> Retained<CaptureView> {
        let mtm = MainThreadMarker::new().expect("capture views are made on the main thread");
        let frame = NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(display.frame.w, display.frame.h),
        );
        let root = CALayer::new();
        let blue = CGColor::new_generic_rgb(BLUE.0, BLUE.1, BLUE.2, 1.0);
        let white = CGColor::new_generic_rgb(1.0, 1.0, 1.0, 1.0);
        let shade_color = CGColor::new_generic_rgb(0.0, 0.0, 0.0, SHADE_ALPHA);
        let shade: [Retained<CALayer>; 4] = std::array::from_fn(|index| {
            let layer = CALayer::new();
            layer.setBackgroundColor(Some(&shade_color));
            // Without a hole one full-screen rectangle is enough; the other
            // three only appear around a selection or a hovered window.
            layer.setHidden(index != 0);
            layer
        });
        // A rounded selection needs one even-odd path (screen minus a
        // rounded hole). It stays hidden for square selections, where the
        // four plain rectangles are cheaper to move.
        let shade_rounded = CAShapeLayer::new();
        shade_rounded.setFillColor(Some(&shade_color));
        shade_rounded.setFillRule(unsafe { kCAFillRuleEvenOdd });
        shade_rounded.setHidden(true);
        // The hovered window is lifted out of the scrim by the hole, so its
        // outline is a crisp, slightly glowing system-blue frame: the
        // automatic target must read differently at a glance from the
        // 1.5 pt confirmed-selection outline.
        let hover = CALayer::new();
        hover.setBackgroundColor(None);
        let hover_blue = CGColor::new_generic_rgb(0.0, 122.0 / 255.0, 1.0, 0.96);
        hover.setBorderColor(Some(&hover_blue));
        hover.setBorderWidth(2.5);
        hover.setShadowColor(Some(&hover_blue));
        hover.setShadowOpacity(0.35);
        hover.setShadowRadius(4.0);
        hover.setShadowOffset(CGSize::new(0.0, 0.0));
        hover.setHidden(true);
        // A shape layer: the outline is always one exact path, square or
        // rounded, so a full-frame CAShapeLayer border can never leak onto
        // the screen edge while the corner radius is being dragged.
        let border = CAShapeLayer::new();
        border.setFillColor(None);
        border.setStrokeColor(Some(&blue));
        border.setLineWidth(1.5);
        border.setHidden(true);
        let handles: Vec<Retained<CALayer>> = (0..8)
            .map(|_| {
                // A crisp white dot with a system-blue rim: the shadow path
                // is a circle in the layer's own 8×8 box, so Core Animation
                // never derives it from the alpha channel per frame.
                let h = CALayer::new();
                h.setBackgroundColor(Some(&white));
                h.setBorderColor(Some(&blue));
                h.setBorderWidth(1.5);
                h.setCornerRadius(HANDLE_SIZE / 2.0);
                h.setShadowColor(Some(&CGColor::new_generic_rgb(0.0, 0.0, 0.0, 0.28)));
                h.setShadowOpacity(1.0);
                h.setShadowRadius(2.0);
                h.setShadowOffset(CGSize::new(0.0, -0.5));
                // SAFETY: a small immutable rounded-rect path; the
                // transform pointer is null (identity).
                let circle = unsafe {
                    CGPath::with_rounded_rect(
                        CGRect::new(
                            CGPoint::new(0.0, 0.0),
                            CGSize::new(HANDLE_SIZE, HANDLE_SIZE),
                        ),
                        HANDLE_SIZE / 2.0,
                        HANDLE_SIZE / 2.0,
                        std::ptr::null(),
                    )
                };
                h.setShadowPath(Some(&circle));
                h.setMasksToBounds(false);
                h.setHidden(true);
                h
            })
            .collect();
        let corner_dot = corner_handle_layer(&blue, display.scale);
        let sel_bg = label_background();
        let sel_text = label_text(display.scale);
        let hover_bg = label_background();
        let hover_text = label_text(display.scale);

        let Magnifier {
            shell: mag,
            clip: mag_clip,
            image: mag_image,
            cross: mag_cross,
            centre: mag_centre,
            swatch: mag_swatch,
            coord: mag_coord,
            color: mag_color,
            hint: mag_hint,
        } = magnifier_layers(display.scale);

        let anno_root = CALayer::new();
        let committed_root = CALayer::new();
        let draft_root = CALayer::new();
        let anno_mask = CALayer::new();
        anno_mask.setBackgroundColor(Some(&white));
        anno_mask.setContentsScale(display.scale);
        anno_mask.setHidden(false);
        let draft_vector = CAShapeLayer::new();
        draft_vector.setFillColor(None);
        draft_vector.setHidden(true);
        let draft_mosaic = CALayer::new();
        draft_mosaic.setContentsGravity(unsafe { kCAGravityResize });
        draft_mosaic.setMagnificationFilter(unsafe { kCAFilterNearest });
        draft_mosaic.setMinificationFilter(unsafe { kCAFilterNearest });
        draft_mosaic.setHidden(true);
        // The mosaic bitmap goes below the vector layer: a dragged
        // `MosaicRect` draws its 1 pt reference frame on `draft_vector`,
        // which must stay visible above the live pixel preview.
        draft_root.addSublayer(&draft_mosaic);
        draft_root.addSublayer(&draft_vector);
        anno_root.addSublayer(&committed_root);
        anno_root.addSublayer(&draft_root);
        root.addSublayer(&anno_root);
        for layer in &shade {
            root.addSublayer(layer);
        }
        root.addSublayer(&shade_rounded);
        root.addSublayer(&hover);
        root.addSublayer(&border);
        for h in &handles {
            root.addSublayer(h);
        }
        root.addSublayer(&corner_dot);
        root.addSublayer(&hover_bg);
        root.addSublayer(&hover_text);
        root.addSublayer(&sel_bg);
        root.addSublayer(&sel_text);
        root.addSublayer(&mag);

        // No implicit 0.25 s animations on anything the pointer moves.
        let animated: [&CALayer; 17] = [
            &root,
            &shade[0],
            &shade[1],
            &shade[2],
            &shade[3],
            &shade_rounded,
            &hover,
            &border,
            &corner_dot,
            &sel_bg,
            &hover_bg,
            &mag,
            &mag_clip,
            &mag_image,
            &anno_root,
            &committed_root,
            &anno_mask,
        ];
        for layer in animated {
            disable_implicit_actions(layer);
        }
        for layer in &handles {
            disable_implicit_actions(layer);
        }
        for layer in [&draft_root, &draft_mosaic] {
            disable_implicit_actions(layer);
        }
        for text in [&sel_text, &hover_text, &mag_coord, &mag_color, &mag_hint] {
            disable_implicit_actions(text);
        }
        for layer in [&mag_cross as &CALayer, &mag_centre, &mag_swatch] {
            disable_implicit_actions(layer);
        }
        disable_implicit_actions(&draft_vector);

        let ivars = Ivars {
            session,
            display,
            root,
            shade,
            shade_rounded,
            shade_rounded_visible: Cell::new(false),
            hover,
            border,
            handles,
            corner_dot,
            corner_visible: Cell::new(false),
            anno_mask,
            anno_masked: Cell::new(false),
            sel_bg,
            sel_text,
            hover_bg,
            hover_text,
            mag,
            mag_image,
            mag_swatch,
            mag_coord,
            mag_color,
            mag_hint,
            tracking: RefCell::new(None),
            mag_ctx: RefCell::new(None),
            did_appear: Cell::new(false),
            mag_visible: Cell::new(false),
            base_image: Cell::new(0),
            root_size: Cell::new((0.0, 0.0)),
            shade_key: Cell::new(None),
            hover_key: Cell::new(None),
            border_key: Cell::new(None),
            shade_hole: Cell::new(false),
            border_visible: Cell::new(false),
            handles_visible: Cell::new(false),
            sel_label_visible: Cell::new(false),
            sel_text_cache: RefCell::new(String::new()),
            sel_text_updated: Cell::new(None),
            sel_text_pending: Cell::new(false),
            mag_pixel: Cell::new(None),
            mag_coord_cache: RefCell::new(String::new()),
            mag_color_cache: RefCell::new(String::new()),
            mag_hint_cache: RefCell::new(String::new()),
            mag_swatch_cache: Cell::new(u32::MAX),
            mag_text_updated: Cell::new(None),
            mag_text_pending: Cell::new(false),
            anno_root,
            committed_root,
            draft_root,
            anno_layers: RefCell::new(Vec::new()),
            draft_vector,
            draft_mosaic,
            anno_key: Cell::new(None),
            draft_built: Cell::new(u64::MAX),
            mosaic_blocks: RefCell::new(BTreeSet::new()),
            mosaic_points: Cell::new(0),
            mosaic_brush_bits: Cell::new(0),
            mosaic_bounds: Cell::new((0.0, 0.0)),
            mosaic_rect_key: Cell::new(None),
        };
        let view = Self::alloc(mtm).set_ivars(ivars);
        // SAFETY: NSView's designated initializer, on the main thread.
        let view: Retained<CaptureView> = unsafe { msg_send![super(view), initWithFrame: frame] };
        // A layer-hosting view: koma owns the root layer and its sublayers,
        // so no AppKit view drawing or NSH canvas is involved.
        view.setLayer(Some(&view.ivars().root));
        view.setWantsLayer(true);
        view.updateTrackingAreas();
        view
    }

    fn global_point(&self, event: &NSEvent) -> Point {
        let p = self.convertPoint_fromView(event.locationInWindow(), None);
        let h = self.bounds().size.height;
        let local = Point::new(p.x, h - p.y);
        self.ivars().display.to_global(local)
    }

    #[allow(deprecated)]
    fn update_cursor(&self, global: Point) {
        let state = self.ivars().session.state.borrow();
        let display = &self.ivars().display;
        let local = display.to_local(global);
        let local_selection = state
            .selection
            .map(|r| Rect::new(r.x - display.frame.x, r.y - display.frame.y, r.w, r.h));
        let cursor = match cursor_style(
            state.drag,
            state.tool,
            local_selection,
            local,
            state.corner_radius,
        ) {
            CursorStyle::Crosshair => NSCursor::crosshairCursor(),
            CursorStyle::OpenHand => NSCursor::openHandCursor(),
            CursorStyle::ClosedHand => NSCursor::closedHandCursor(),
            CursorStyle::IBeam => NSCursor::IBeamCursor(),
            CursorStyle::PointingHand => NSCursor::pointingHandCursor(),
            CursorStyle::Resize(CursorKind::ResizeVertical) => NSCursor::resizeUpDownCursor(),
            CursorStyle::Resize(CursorKind::ResizeHorizontal) => NSCursor::resizeLeftRightCursor(),
            CursorStyle::Resize(CursorKind::ResizeDiagonalDown | CursorKind::ResizeDiagonalUp) => {
                NSCursor::crosshairCursor()
            }
        };
        cursor.set();
    }

    // --- Drawing ---------------------------------------------------------

    pub fn refresh(&self) {
        let ivars = self.ivars();
        let size = self.bounds().size;
        let (vw, vh) = (size.width, size.height);
        if vw <= 0.0 || vh <= 0.0 {
            return;
        }
        let _no_animations = NoAnimations::new();
        let state = ivars.session.state.borrow();
        let scale = ivars.display.scale;
        // A window resize moves the root; a mouse move does not. Setting
        // the same frame at 120 Hz makes Core Animation re-evaluate layout
        // for nothing.
        if ivars.root_size.get() != (vw, vh) {
            ivars
                .root
                .setFrame(CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(vw, vh)));
            ivars.root.setContentsScale(scale);
            ivars.root_size.set((vw, vh));
        }
        let image = state.images.get(&ivars.display.id);
        if let Some(image) = image {
            // The whole-screen freeze is submitted to the compositor once.
            // Re-setting `contents` per mouse move was a 33 MB texture
            // upload per frame on this 3600×2338 panel.
            let pointer = CFRetained::as_ptr(image).as_ptr() as usize;
            if ivars.base_image.get() != pointer {
                set_layer_image(&ivars.root, image);
                ivars.root.setContentsGravity(unsafe { kCAGravityResize });
                ivars.root.setContentsScale(scale);
                ivars.base_image.set(pointer);
            }
        }

        self.sync_annotations(&state, image.map(|image| &**image));

        let selection = state.selection;
        let sel_local = selection.and_then(|s| ivars.display.local_part(s));
        let full = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(vw, vh));
        // The hovered window is only a highlight while no selection is
        // fixed; once one exists the pointer describes the selection.
        let hover_key = if selection.is_none() {
            state.hover
        } else {
            None
        };
        let hover_local = hover_key.and_then(|s| ivars.display.local_part(s));
        // The scrim's hole: `sel_local.or(hover_local)`. Two rectangles can
        // never both apply (session clears the hover once a selection
        // exists), so this is exactly one even-odd hole — expressed as four
        // plain frame changes instead of a re-tessellated full-screen path.
        let hole = sel_local.or(hover_local);

        // Dimming: four rectangles around a square hole; one even-odd path
        // when the selection has rounded corners. The path is rebuilt only
        // when the hole or the radius changed, never per pointer move.
        let corner_radius = state
            .corner_radius
            .max(0.0)
            .min(sel_local.map(max_corner_radius).unwrap_or(0.0));
        let use_rounded = sel_local.is_some() && corner_radius > 0.0;
        let shade_key = (
            hole,
            if use_rounded {
                corner_radius.to_bits()
            } else {
                0
            },
            vw.to_bits(),
            vh.to_bits(),
        );
        if ivars.shade_key.get() != Some(shade_key) {
            if let (true, Some(local)) = (use_rounded, sel_local) {
                if !ivars.shade_rounded_visible.replace(true) {
                    ivars.shade_rounded.setHidden(false);
                }
                for layer in &ivars.shade {
                    layer.setHidden(true);
                }
                ivars.shade_hole.set(false);
                let path = rounded_even_odd_path(full, flip(local, vh), corner_radius);
                ivars.shade_rounded.setFrame(full);
                ivars.shade_rounded.setPath(Some(&path));
            } else {
                if ivars.shade_rounded_visible.replace(false) {
                    ivars.shade_rounded.setHidden(true);
                }
                ivars.shade[0].setHidden(false);
                if let Some(local) = hole {
                    if !ivars.shade_hole.replace(true) {
                        for layer in &ivars.shade[1..] {
                            layer.setHidden(false);
                        }
                    }
                    let rects = [
                        Rect::new(0.0, 0.0, vw, local.y),
                        Rect::new(0.0, local.bottom(), vw, (vh - local.bottom()).max(0.0)),
                        Rect::new(0.0, local.y, local.x, local.h),
                        Rect::new(
                            local.right(),
                            local.y,
                            (vw - local.right()).max(0.0),
                            local.h,
                        ),
                    ];
                    for (layer, rect) in ivars.shade.iter().zip(rects) {
                        layer.setFrame(flip(rect, vh));
                    }
                } else {
                    if ivars.shade_hole.replace(false) {
                        for layer in &ivars.shade[1..] {
                            layer.setHidden(true);
                        }
                    }
                    ivars.shade[0].setFrame(full);
                }
            }
            ivars.shade_key.set(Some(shade_key));
        }

        // Window hover outline over the hole: an unchanged hover window is
        // left alone entirely.
        if ivars.hover_key.get() != Some(hover_key) {
            if let Some(local) = hover_local {
                ivars.hover.setFrame(flip(local, vh));
                ivars.hover.setHidden(false);
                // Only the size: the owner/title lives in the window list,
                // not in a pill over the shot.
                let label = size_label(local, scale);
                place_label(
                    &ivars.hover_bg,
                    &ivars.hover_text,
                    local,
                    vh,
                    vw,
                    scale,
                    &label,
                    true,
                );
            } else {
                ivars.hover.setHidden(true);
                ivars.hover_bg.setHidden(true);
                ivars.hover_text.setHidden(true);
            }
            ivars.hover_key.set(Some(hover_key));
        }

        // Selection border and handles: rebuilt only when the rectangle,
        // radius, tool or corner announcement changed. The handles are
        // hidden while a fresh selection is still being dragged, so the
        // release has to run this block even though the rect is identical.
        let dragging = matches!(state.drag, Drag::New { .. });
        let corner_mode = matches!(state.drag, Drag::CornerRadius)
            || state
                .corner_feedback
                .is_some_and(|when| when.elapsed() < Duration::from_millis(CORNER_FEEDBACK_MS));
        let tool_none = state.tool.is_none();
        let border_key = (
            selection,
            dragging,
            corner_radius.to_bits(),
            tool_none,
            corner_mode,
        );
        if ivars.border_key.get() != Some(border_key) {
            if let Some(local) = sel_local {
                if !ivars.border_visible.replace(true) {
                    ivars.border.setHidden(false);
                }
                // One exact outline for square and rounded selections: a
                // path over the full layer, so no full-frame CAShapeLayer
                // border can leak onto the screen edge.
                ivars.border.setFrame(full);
                let path = rounded_path(flip(local, vh), corner_radius);
                ivars.border.setPath(Some(&path));
                let owns = selection
                    .map(|s| ivars.display.contains(s.center()))
                    .unwrap_or(false);
                // Handles are only interactive after the mouse is released;
                // during a fresh selection drag they would double the layer
                // count committed per frame for no visible benefit.
                let show_handles = owns && !dragging;
                if show_handles {
                    if !ivars.handles_visible.replace(true) {
                        for h in &ivars.handles {
                            h.setHidden(false);
                        }
                    }
                    for (i, h) in ivars.handles.iter().enumerate() {
                        let handle = Handle::ALL[i];
                        let c = handle.center(local);
                        let top_left = Rect::new(
                            c.x - HANDLE_SIZE / 2.0,
                            c.y - HANDLE_SIZE / 2.0,
                            HANDLE_SIZE,
                            HANDLE_SIZE,
                        );
                        h.setFrame(flip(top_left, vh));
                    }
                } else if ivars.handles_visible.replace(false) {
                    for h in &ivars.handles {
                        h.setHidden(true);
                    }
                }
                // The corner control exists only for a fixed selection with
                // no drawing tool: with a brush active the whole interior
                // is a canvas, so a resize dot there would be a lie.
                let show_corner = owns && tool_none && !dragging && corner_handle_enabled(local);
                if show_corner {
                    if !ivars.corner_visible.replace(true) {
                        ivars.corner_dot.setHidden(false);
                    }
                    let c = corner_handle_center(local, corner_radius);
                    let top_left = Rect::new(
                        c.x - CORNER_HANDLE_DIAMETER / 2.0,
                        c.y - CORNER_HANDLE_DIAMETER / 2.0,
                        CORNER_HANDLE_DIAMETER,
                        CORNER_HANDLE_DIAMETER,
                    );
                    ivars.corner_dot.setFrame(flip(top_left, vh));
                } else if ivars.corner_visible.replace(false) {
                    ivars.corner_dot.setHidden(true);
                }
                // Clip the annotation roots to the same rounded rectangle,
                // so text, mosaic and vector strokes near a corner vanish
                // exactly where the exported PNG clips them.
                if corner_radius > 0.0 {
                    ivars.anno_mask.setFrame(flip(local, vh));
                    ivars.anno_mask.setCornerRadius(corner_radius);
                    if !ivars.anno_masked.replace(true) {
                        // SAFETY: a plain white layer sized to the selection;
                        // AppKit retains it for the life of the mask.
                        unsafe { ivars.anno_root.setMask(Some(&ivars.anno_mask)) };
                    }
                } else if ivars.anno_masked.replace(false) {
                    // SAFETY: removing the mask koma itself installed.
                    unsafe { ivars.anno_root.setMask(None) };
                }
                if owns {
                    if !ivars.sel_label_visible.replace(true) {
                        ivars.sel_bg.setHidden(false);
                        ivars.sel_text.setHidden(false);
                    }
                    let label = if corner_mode {
                        corner_label(corner_radius)
                    } else {
                        size_label(local, scale)
                    };
                    // Same 30 Hz throttle as the magnifier readout: the
                    // pill follows the pointer every frame, the CoreText
                    // string only when its window elapsed.
                    let changed = *ivars.sel_text_cache.borrow() != label;
                    let now = Instant::now();
                    let due = ivars.sel_text_updated.get().map_or(true, |last| {
                        now.duration_since(last) >= Duration::from_millis(33)
                    });
                    let apply = changed && due;
                    place_label(
                        &ivars.sel_bg,
                        &ivars.sel_text,
                        local,
                        vh,
                        vw,
                        scale,
                        &label,
                        apply,
                    );
                    if apply {
                        *ivars.sel_text_cache.borrow_mut() = label;
                        ivars.sel_text_updated.set(Some(now));
                        ivars.sel_text_pending.set(false);
                    } else if changed && !ivars.sel_text_pending.replace(true) {
                        ivars.session.refresh_later(40);
                    }
                } else if ivars.sel_label_visible.replace(false) {
                    ivars.sel_bg.setHidden(true);
                    ivars.sel_text.setHidden(true);
                }
            } else {
                if ivars.border_visible.replace(false) {
                    ivars.border.setHidden(true);
                }
                if ivars.handles_visible.replace(false) {
                    for h in &ivars.handles {
                        h.setHidden(true);
                    }
                }
                if ivars.corner_visible.replace(false) {
                    ivars.corner_dot.setHidden(true);
                }
                if ivars.anno_masked.replace(false) {
                    // SAFETY: removing the mask koma itself installed.
                    unsafe { ivars.anno_root.setMask(None) };
                }
                if ivars.sel_label_visible.replace(false) {
                    ivars.sel_bg.setHidden(true);
                    ivars.sel_text.setHidden(true);
                }
            }
            ivars.border_key.set(Some(border_key));
        }

        // No crosshair: the frozen frame stays completely clean. The
        // hovered window's hole, the selection outline and the magnifier
        // carry all the position feedback the pointer needs.
        let pointer_local = ivars.display.to_local(state.last_pointer);
        let pointer_here = ivars.display.contains(state.last_pointer);
        self.refresh_magnifier(&state, pointer_local, pointer_here);
    }

    fn refresh_magnifier(
        &self,
        state: &crate::session::State,
        pointer_local: Point,
        pointer_here: bool,
    ) {
        let ivars = self.ivars();
        let size = self.bounds().size;
        let show = state.magnifier
            && pointer_here
            && !state.toolbar_open
            && state.images.contains_key(&ivars.display.id);
        if !show {
            if ivars.mag_visible.replace(false) {
                ivars.mag.setHidden(true);
                log::debug!("view: magnifier hidden");
            }
            return;
        }
        let Some(image) = state.images.get(&ivars.display.id) else {
            ivars.mag.setHidden(true);
            return;
        };
        let Some((px, py)) = ivars.display.pixel_at(state.last_pointer) else {
            ivars.mag.setHidden(true);
            return;
        };
        let _no_animations = NoAnimations::new();
        if !ivars.mag_visible.replace(true) {
            ivars.mag.setHidden(false);
            log::debug!("view: magnifier shown");
        }
        let image_w = CGImage::width(Some(image)) as u32;
        let image_h = CGImage::height(Some(image)) as u32;
        let scale = ivars.display.scale;
        let origin = magnifier_origin(pointer_local, (size.width, size.height), MAG_SIZE, 18.0);
        // The card's contents never move: only the shell's position is
        // written per pointer move, so a 120 Hz drag touches one frame.
        ivars.mag.setFrame(CGRect::new(
            CGPoint::new(origin.x, size.height - origin.y - MAG_SIZE.1),
            CGSize::new(MAG_SIZE.0, MAG_SIZE.1),
        ));
        ivars.mag.setContentsScale(scale);

        // The bitmap is 15×13 pixels drawn at 1:1; the GPU enlarges it to
        // 120×104 points with nearest-neighbour filtering. The crosshair and
        // the centre box are static layers above it, so no CPU path work
        // happens per pointer move.
        let Some(ctx) = self.magnifier_context() else {
            ivars.mag.setHidden(true);
            return;
        };
        let crop = magnifier_sample((px, py), (SAMPLE_W, SAMPLE_H), image_w, image_h);
        let key = (CFRetained::as_ptr(image).as_ptr() as usize, px, py);
        if ivars.mag_pixel.get() != Some(key) {
            draw_magnifier(&ctx, image, &crop);
            if let Some(img) = CGBitmapContextCreateImage(Some(&ctx)) {
                set_layer_image(&ivars.mag_image, &img);
            }
            ivars.mag_pixel.set(Some(key));
        }

        // The colour under the pointer comes from the same 15×13 buffer: no
        // new colour space, no 1×1 context and no allocation per move.
        let (r, g, b) = {
            let data = CGBitmapContextGetData(Some(&ctx)) as *const u8;
            if data.is_null() {
                (0, 0, 0)
            } else {
                let stride = objc2_core_graphics::CGBitmapContextGetBytesPerRow(Some(&ctx));
                let col = (px as i64 - crop.x).clamp(0, crop.w as i64 - 1) as usize;
                let row = (py as i64 - crop.y).clamp(0, crop.h as i64 - 1) as usize;
                let offset = row * stride + col * 4;
                // SAFETY: our context's backing memory holds `SAMPLE_W ×
                // SAMPLE_H × 4` bytes and the sampled cell is inside it.
                unsafe {
                    (
                        *data.add(offset),
                        *data.add(offset + 1),
                        *data.add(offset + 2),
                    )
                }
            }
        };
        let colour = hex((r, g, b));
        let coord = format!("坐标: ({px}, {py})");
        let color_line = format!("色值: {colour}");
        let copied = state
            .copied_hex
            .as_ref()
            .filter(|(_, when)| when.elapsed() < Duration::from_millis(900));
        let (hint, hint_green) = match copied {
            Some((value, _)) => (format!("已复制 {value}"), true),
            None => ("按C复制色号".to_owned(), false),
        };
        let swatch = (r as u32) << 16 | (g as u32) << 8 | b as u32;
        // CoreText relayout is not free; only touch the layers when a value
        // really changed, and at most every 33 ms while the pointer moves.
        let changed = *ivars.mag_coord_cache.borrow() != coord
            || *ivars.mag_color_cache.borrow() != color_line
            || *ivars.mag_hint_cache.borrow() != hint
            || ivars.mag_swatch_cache.get() != swatch;
        if changed {
            let now = Instant::now();
            let due = ivars.mag_text_updated.get().map_or(true, |last| {
                now.duration_since(last) >= Duration::from_millis(33)
            });
            if due {
                if *ivars.mag_coord_cache.borrow() != coord {
                    ivars.mag_coord.set_text(&coord);
                    *ivars.mag_coord_cache.borrow_mut() = coord;
                }
                if *ivars.mag_color_cache.borrow() != color_line {
                    ivars.mag_color.set_text(&color_line);
                    *ivars.mag_color_cache.borrow_mut() = color_line;
                }
                if *ivars.mag_hint_cache.borrow() != hint {
                    ivars.mag_hint.set_text(&hint);
                    *ivars.mag_hint_cache.borrow_mut() = hint;
                }
                let tint = if hint_green {
                    CGColor::new_generic_rgb(7.0 / 255.0, 193.0 / 255.0, 96.0 / 255.0, 1.0)
                } else {
                    CGColor::new_generic_rgb(0.549, 0.573, 0.616, 1.0)
                };
                ivars.mag_hint.setForegroundColor(Some(&tint));
                if ivars.mag_swatch_cache.get() != swatch {
                    let fill = CGColor::new_generic_rgb(
                        r as f64 / 255.0,
                        g as f64 / 255.0,
                        b as f64 / 255.0,
                        1.0,
                    );
                    ivars.mag_swatch.setBackgroundColor(Some(&fill));
                    ivars.mag_swatch_cache.set(swatch);
                }
                ivars.mag_text_updated.set(Some(now));
                ivars.mag_text_pending.set(false);
            } else if !ivars.mag_text_pending.replace(true) {
                // One deferred refresh per skipped window. It re-enters
                // here, sees the elapsed threshold and lands the value.
                ivars.session.refresh_later(40);
            }
        }
    }

    /// Rebuilds only what changed: committed shapes when the history moved,
    /// the draft while a drag is in flight. The frozen frame is never
    /// redrawn, and a text/mosaic preview is one small bitmap.
    fn sync_annotations(&self, state: &crate::session::State, image: Option<&CGImage>) {
        let ivars = self.ivars();
        let size = self.bounds().size;
        if size.width <= 0.0 || size.height <= 0.0 {
            return;
        }
        let selection = state.selection;
        let empty = state.annotations.shapes().is_empty() && state.draft.is_none();
        let key = if selection.is_none() || empty {
            (state.revision, None)
        } else {
            (state.revision, selection.map(|s| (s.w, s.h)))
        };
        // Nothing to move: no selection, or a selection being dragged with
        // no shapes in it yet. The layers were already cleared for this
        // revision; do not walk (or move) the tree on every drag frame.
        if ivars.anno_key.get() == Some(key) && (selection.is_none() || empty) {
            return;
        }
        let _no_animations = NoAnimations::new();
        ivars.anno_root.setFrame(CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(size.width, size.height),
        ));
        let origin = selection
            .map(|s| Point::new(s.x - ivars.display.frame.x, s.y - ivars.display.frame.y))
            .unwrap_or_default();
        // Child shapes are stored in selection-local points. Moving the
        // two roots is enough to follow a dragged selection; no shape has
        // to be destroyed and rebuilt.
        let root_frame = CGRect::new(
            CGPoint::new(origin.x, -origin.y),
            CGSize::new(size.width, size.height),
        );
        ivars.committed_root.setFrame(root_frame);
        ivars.draft_root.setFrame(root_frame);

        if ivars.anno_key.get() != Some(key) {
            for layer in ivars.anno_layers.borrow_mut().drain(..) {
                layer.removeFromSuperlayer();
            }
            let mut built = Vec::new();
            if let Some(selection) = selection {
                let transform = ViewTransform::layer(size.height, Point::default());
                for shape in state.annotations.shapes() {
                    built.extend(shape_layers(
                        shape,
                        &transform,
                        selection,
                        &ivars.display,
                        image,
                        (size.width, size.height),
                    ));
                }
            }
            for layer in &built {
                ivars.committed_root.addSublayer(layer);
            }
            *ivars.anno_layers.borrow_mut() = built;
            ivars.anno_key.set(Some(key));
            ivars.draft_built.set(u64::MAX);
        }
        if ivars.draft_built.get() != state.draft_version {
            // A mosaic draft must keep the bitmap it already shows: a pointer
            // move that stays inside painted blocks changes `draft_version`
            // without producing a new bitmap, and hiding/clearing the layer
            // here made the whole preview blink off and on at the drag rate.
            // Only a draft that is not a mosaic clears the mosaic layer.
            let keep_mosaic = matches!(
                state.draft,
                Some(Shape::Mosaic { .. } | Shape::MosaicRect { .. })
            );
            reset_draft_layers(&ivars.draft_vector, &ivars.draft_mosaic, keep_mosaic);
            match (selection, state.draft.as_ref()) {
                (Some(selection), Some(Shape::Mosaic { points, brush })) => {
                    let transform = ViewTransform::layer(size.height, Point::default());
                    self.sync_draft_mosaic(points, *brush, &transform, selection, image);
                }
                (Some(selection), Some(Shape::MosaicRect { rect, block })) => {
                    let transform = ViewTransform::layer(size.height, Point::default());
                    self.sync_draft_mosaic_rect(*rect, *block, &transform, selection, image);
                    // The thin reference frame is only a drag aid; the
                    // committed shape is the clean pixel mosaic alone.
                    show_mosaic_reference_frame(
                        &ivars.draft_vector,
                        *rect,
                        &transform,
                        ivars.display.scale,
                    );
                }
                (Some(_selection), Some(draft)) => {
                    if let (Some(path), Some(paint)) = (
                        render::layer_path(
                            draft,
                            &ViewTransform::layer(size.height, Point::default()),
                        ),
                        draft.paint(),
                    ) {
                        ivars.draft_vector.setFrame(CGRect::new(
                            CGPoint::new(0.0, 0.0),
                            CGSize::new(size.width, size.height),
                        ));
                        ivars.draft_vector.setPath(Some(&path));
                        apply_paint(&ivars.draft_vector, paint);
                        ivars.draft_vector.setContentsScale(ivars.display.scale);
                        ivars.draft_vector.setHidden(false);
                    }
                }
                _ => {
                    // Defensive: a mosaic with no selection cannot be kept.
                    ivars.draft_mosaic.setHidden(true);
                    unsafe { ivars.draft_mosaic.setContents(None) };
                }
            }
            // A new stroke always starts from an empty mosaic block cache;
            // two consecutive mosaic strokes would otherwise share state.
            if !keep_mosaic {
                ivars.mosaic_blocks.borrow_mut().clear();
                ivars.mosaic_points.set(0);
                ivars.mosaic_brush_bits.set(0);
                ivars.mosaic_bounds.set((0.0, 0.0));
                ivars.mosaic_rect_key.set(None);
            }
            ivars.draft_built.set(state.draft_version);
        }
    }

    /// Updates the single reusable mosaic preview layer. The block set only
    /// grows along a stroke, so appending one sample touches at most a few
    /// blocks; the bitmap is regenerated only when a block was actually
    /// entered. Moving inside the same block leaves the layer untouched.
    fn sync_draft_mosaic(
        &self,
        points: &[Point],
        brush: f64,
        transform: &ViewTransform,
        selection: Rect,
        image: Option<&CGImage>,
    ) {
        let ivars = self.ivars();
        let bounds = (selection.w, selection.h);
        let brush_bits = brush.to_bits();
        let cached = ivars.mosaic_points.get();
        let same_stroke =
            ivars.mosaic_brush_bits.get() == brush_bits && ivars.mosaic_bounds.get() == bounds;
        if same_stroke && points.len() <= cached {
            return;
        }
        let force = !same_stroke;
        let start = if force { 0 } else { cached.saturating_sub(1) };
        let mut blocks = ivars.mosaic_blocks.borrow_mut();
        if force {
            blocks.clear();
        }
        let before = blocks.len();
        crate::annotations::mosaic_blocks_into(&mut blocks, &points[start..], brush, bounds);
        let grew = blocks.len() > before;
        ivars.mosaic_points.set(points.len());
        ivars.mosaic_brush_bits.set(brush_bits);
        ivars.mosaic_bounds.set(bounds);
        if !grew && !force {
            return;
        }
        let Some(image) = image else {
            ivars.draft_mosaic.setHidden(true);
            return;
        };
        let source = render::Source {
            image,
            screen: &ivars.display,
            selection,
        };
        let list: Vec<Block> = blocks.iter().copied().collect();
        drop(blocks);
        let Some(mosaic) =
            render::mosaic_image_from_blocks(&list, brush, &source, ivars.display.scale)
        else {
            ivars.draft_mosaic.setHidden(true);
            return;
        };
        let frame = transform.rect(mosaic.rect);
        ivars.draft_mosaic.setFrame(CGRect::new(
            CGPoint::new(frame.x, frame.y),
            CGSize::new(frame.w, frame.h),
        ));
        set_layer_image(&ivars.draft_mosaic, &mosaic.image);
        ivars.draft_mosaic.setContentsScale(ivars.display.scale);
        ivars.draft_mosaic.setHidden(false);
    }

    /// Updates the live `draft_mosaic` bitmap for a dragged rectangle. The
    /// layer is reused and never hidden/cleared first: every mouse move
    /// swaps only its contents and frame, so the 120 Hz drag never blinks.
    fn sync_draft_mosaic_rect(
        &self,
        rect: Rect,
        block: f64,
        transform: &ViewTransform,
        selection: Rect,
        image: Option<&CGImage>,
    ) {
        let ivars = self.ivars();
        // A missing source or a zero-sized drag keeps the last bitmap on
        // screen; hiding it here would flash the frozen frame through.
        let Some(image) = image else { return };
        let source = render::Source {
            image,
            screen: &ivars.display,
            selection,
        };
        // The frame always follows the pointer; the averaged bitmap only has
        // to be re-rasterized when the block grid changes (or the drag origin
        // moves). Between block boundaries the existing bitmap is stretched
        // with nearest-neighbour, which is both crisp and flicker-free.
        let frame = transform.rect(rect);
        ivars.draft_mosaic.setFrame(CGRect::new(
            CGPoint::new(frame.x, frame.y),
            CGSize::new(frame.w, frame.h),
        ));
        let (cols, rows) = render::mosaic_rect_grid(rect, block, ivars.display.scale);
        if cols == 0 || rows == 0 {
            return;
        }
        let key = (
            rect.x.to_bits(),
            rect.y.to_bits(),
            block.to_bits(),
            cols,
            rows,
        );
        if ivars.mosaic_rect_key.get() != Some(key) {
            let Some(mosaic) = render::mosaic_rect_image(rect, block, &source, ivars.display.scale)
            else {
                return;
            };
            set_layer_image(&ivars.draft_mosaic, &mosaic.image);
            ivars.mosaic_rect_key.set(Some(key));
        }
        ivars.draft_mosaic.setContentsScale(ivars.display.scale);
        ivars.draft_mosaic.setHidden(false);
    }

    fn magnifier_context(&self) -> Option<CFRetained<CGContext>> {
        if let Some(ctx) = self.ivars().mag_ctx.borrow().as_ref() {
            return Some(CFRetained::clone(ctx));
        }
        let ctx = magnifier_bitmap()?;
        *self.ivars().mag_ctx.borrow_mut() = Some(ctx.clone());
        Some(ctx)
    }
}

/// What the pointer should look like, independent of AppKit so the rule is
/// unit tested without a window server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CursorStyle {
    Crosshair,
    OpenHand,
    ClosedHand,
    IBeam,
    PointingHand,
    Resize(CursorKind),
}

/// The cursor for the gesture in flight, or else the pixel under the
/// pointer. A drawing tool owns the whole selection interior: text is an
/// I-beam, every other tool a crosshair. With no tool the square
/// selection behaves as before (hand inside, resize on the handles).
fn cursor_style(
    drag: Drag,
    tool: Option<Tool>,
    selection: Option<Rect>,
    point: Point,
    corner_radius: f64,
) -> CursorStyle {
    match drag {
        Drag::None => {}
        Drag::New { .. } | Drag::Draw { .. } => return CursorStyle::Crosshair,
        Drag::Move { .. } => return CursorStyle::ClosedHand,
        Drag::Resize { handle, .. } => return CursorStyle::Resize(handle.cursor_kind()),
        Drag::CornerRadius => return CursorStyle::PointingHand,
    }
    let Some(rect) = selection else {
        return CursorStyle::Crosshair;
    };
    if tool.is_none() && corner_handle_at(rect, corner_radius, point, CORNER_HIT_RADIUS) {
        return CursorStyle::PointingHand;
    }
    let hit = hit_test(Some(rect), point, 7.0);
    if let Some(tool) = tool {
        return if hit == Hit::Outside {
            CursorStyle::Crosshair
        } else if tool == Tool::Text {
            CursorStyle::IBeam
        } else {
            CursorStyle::Crosshair
        };
    }
    match hit {
        Hit::Handle(handle) => CursorStyle::Resize(handle.cursor_kind()),
        Hit::Inside => CursorStyle::OpenHand,
        Hit::Outside => CursorStyle::Crosshair,
    }
}

/// The corner control: a crisp 8 pt white circle with a blue rim, a tiny
/// blue centre and a soft shadow — visually unlike the hollow resize
/// handles on the selection's edges.
fn corner_handle_layer(blue: &CGColor, scale: f64) -> Retained<CALayer> {
    let dot = CALayer::new();
    dot.setBackgroundColor(Some(&CGColor::new_generic_rgb(1.0, 1.0, 1.0, 1.0)));
    dot.setBorderColor(Some(blue));
    dot.setBorderWidth(1.5);
    dot.setCornerRadius(CORNER_HANDLE_DIAMETER / 2.0);
    dot.setShadowColor(Some(&CGColor::new_generic_rgb(0.0, 0.0, 0.0, 0.22)));
    dot.setShadowOpacity(1.0);
    dot.setShadowRadius(2.5);
    dot.setShadowOffset(CGSize::new(0.0, -1.0));
    // SAFETY: one small immutable rounded-rect path; null is the identity
    // transform, exactly as for the resize handles.
    let circle = unsafe {
        CGPath::with_rounded_rect(
            CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(CORNER_HANDLE_DIAMETER, CORNER_HANDLE_DIAMETER),
            ),
            CORNER_HANDLE_DIAMETER / 2.0,
            CORNER_HANDLE_DIAMETER / 2.0,
            std::ptr::null(),
        )
    };
    dot.setShadowPath(Some(&circle));
    dot.setMasksToBounds(false);
    dot.setContentsScale(scale);
    dot.setHidden(true);

    let centre = CALayer::new();
    centre.setBackgroundColor(Some(blue));
    centre.setCornerRadius(1.25);
    centre.setFrame(CGRect::new(
        CGPoint::new(
            (CORNER_HANDLE_DIAMETER - 2.5) / 2.0,
            (CORNER_HANDLE_DIAMETER - 2.5) / 2.0,
        ),
        CGSize::new(2.5, 2.5),
    ));
    disable_implicit_actions(&centre);
    dot.addSublayer(&centre);
    dot
}

fn corner_label(radius: f64) -> String {
    format!("圆角 {} pt", radius.round() as i64)
}

/// One exact rounded rectangle for the selection outline.
fn rounded_path(rect: CGRect, radius: f64) -> CFRetained<CGPath> {
    let radius = radius.clamp(0.0, rect.size.width.min(rect.size.height) / 2.0);
    // SAFETY: finite geometry from the selection; null is the identity
    // transform.
    unsafe { CGPath::with_rounded_rect(rect, radius, radius, std::ptr::null()) }
}

/// Full-screen rectangle plus a rounded hole, filled with the even-odd
/// rule: the one path the scrim uses while corners are rounded.
fn rounded_even_odd_path(full: CGRect, hole: CGRect, radius: f64) -> CFRetained<CGPath> {
    let rounded = rounded_path(hole, radius);
    let path = CGMutablePath::new();
    // SAFETY: our own mutable path; both subpaths are finite.
    unsafe {
        CGMutablePath::add_rect(Some(&path), std::ptr::null(), full);
        CGMutablePath::add_path(Some(&path), std::ptr::null(), Some(&*rounded));
    }
    // SAFETY: a mutable path is a `CGPath`; the caller only reads it.
    unsafe { CFRetained::cast_unchecked::<CGPath>(path) }
}

pub struct CaptureViewComponent {
    view: Retained<CaptureView>,
    _display: Screen,
}

impl CaptureViewComponent {
    pub fn new(session: Rc<Session>, display: Screen) -> Self {
        let view = CaptureView::new(session.clone(), display.clone());
        let weak = Weak::new(&*view);
        session.add_view(Rc::new(move || {
            if let Some(view) = weak.load() {
                view.refresh();
            }
        }));
        // Tool switches repaint the cursor immediately from the last
        // pointer position; only the display under the pointer may do it.
        let cursor_weak = Weak::new(&*view);
        let cursor_display = display.clone();
        session.add_cursor_view(Rc::new(move || {
            let Some(view) = cursor_weak.load() else {
                return;
            };
            let pointer = view.ivars().session.state.borrow().last_pointer;
            if cursor_display.contains(pointer) {
                view.update_cursor(pointer);
            }
        }));
        CaptureViewComponent {
            view,
            _display: display,
        }
    }
}

impl nsh_platform_macos::NativeComponent for CaptureViewComponent {
    fn view(&self) -> Retained<NSView> {
        Retained::into_super(self.view.clone())
    }

    fn set_prop(&mut self, _name: &str, _value: Option<&nsh_core::JsonValue>) {}
}

/// The non-drawing half of a draft update: the vector layer is always reset
/// (it is re-shown below when the draft is one), and the mosaic layer is
/// reset **only** when the draft is not a mosaic.
///
/// A mosaic keeps its last block bitmap on screen while the pointer stays
/// inside painted blocks: `sync_draft_mosaic` may legitimately have nothing
/// new to rasterize, and clearing the layer here made the whole preview
/// blink off and on at the pointer's rate.
fn reset_draft_layers(vector: &CAShapeLayer, mosaic: &CALayer, mosaic_draft: bool) {
    vector.setHidden(true);
    // The mosaic drag's guide is a plain 1 pt border on this reusable layer;
    // a vector draft must not inherit it.
    vector.setBorderWidth(0.0);
    vector.setBorderColor(None);
    if !mosaic_draft {
        mosaic.setHidden(true);
        // SAFETY: `contents` is the CGImage the layer was given; clearing
        // it is the documented way to drop that reference.
        unsafe { mosaic.setContents(None) };
    }
}

/// The restrained 1 pt `rgba(41, 133, 255, 0.75)` frame that accompanies a
/// rectangle-mosaic drag. It lives on the reusable vector draft layer and is
/// gone as soon as the drag commits — the saved pixels carry no outline.
fn show_mosaic_reference_frame(
    vector: &CAShapeLayer,
    rect: Rect,
    transform: &ViewTransform,
    scale: f64,
) {
    let frame = transform.rect(rect);
    let stroke = CGColor::new_generic_rgb(41.0 / 255.0, 133.0 / 255.0, 255.0 / 255.0, 0.75);
    // A layer border (not a path) keeps a 120 Hz drag from re-tessellating a
    // shape every event while it still follows the exact rectangle.
    vector.setFrame(CGRect::new(
        CGPoint::new(frame.x, frame.y),
        CGSize::new(frame.w, frame.h),
    ));
    vector.setPath(None);
    vector.setBackgroundColor(None);
    vector.setFillColor(None);
    vector.setStrokeColor(None);
    vector.setBorderColor(Some(&stroke));
    vector.setBorderWidth(1.0);
    vector.setContentsScale(scale);
    vector.setHidden(false);
}

/// The preview layers for one shape on one display: vector shapes become a
/// `CAShapeLayer` with the same `CGPath` the exporter draws, text becomes a
/// `CALayer` holding the CoreText bitmap at the display's scale, and a mosaic
/// stroke becomes a `CALayer` holding one pixel per block (nearest-neighbour
/// when enlarged, so the squares stay crisp).
fn shape_layers(
    shape: &Shape,
    transform: &ViewTransform,
    selection: Rect,
    display: &Screen,
    image: Option<&CGImage>,
    view: (f64, f64),
) -> Vec<Retained<CALayer>> {
    let mut out = Vec::new();
    let Some(part) = display.local_part(selection) else {
        return out;
    };
    let selection_origin = Point::new(selection.x - display.frame.x, selection.y - display.frame.y);
    // The display's part of the selection, in selection-local points: shapes
    // outside it are culled (a cross-screen selection only shows each shape
    // on the display it belongs to).
    let local_part = Rect::new(
        part.x - selection_origin.x,
        part.y - selection_origin.y,
        part.w,
        part.h,
    );
    match shape {
        Shape::Text {
            origin,
            text,
            color,
            size,
        } => {
            let Some(text_image) = render::text_image(text, *size, *color, display.scale) else {
                return out;
            };
            let rect = Rect::new(origin.x, origin.y, text_image.width, text_image.height);
            if !rect.intersects(&local_part) {
                return out;
            }
            let layer = CALayer::new();
            disable_implicit_actions(&layer);
            let frame = transform.rect(rect);
            layer.setFrame(CGRect::new(
                CGPoint::new(frame.x, frame.y),
                CGSize::new(frame.w, frame.h),
            ));
            set_layer_image(&layer, &text_image.image);
            layer.setContentsGravity(unsafe { kCAGravityResize });
            layer.setContentsScale(display.scale);
            out.push(layer);
        }
        Shape::Mosaic { points, brush } => {
            let Some(image) = image else { return out };
            let source = render::Source {
                image,
                screen: display,
                selection,
            };
            let Some(mosaic) = render::mosaic_image(points, *brush, &source, display.scale) else {
                return out;
            };
            log::debug!(
                "view: mosaic {}x{} block(s) at ({:.0}, {:.0})",
                mosaic.cols,
                mosaic.rows,
                mosaic.rect.x,
                mosaic.rect.y
            );
            if !mosaic.rect.intersects(&local_part) {
                return out;
            }
            let layer = CALayer::new();
            disable_implicit_actions(&layer);
            let frame = transform.rect(mosaic.rect);
            layer.setFrame(CGRect::new(
                CGPoint::new(frame.x, frame.y),
                CGSize::new(frame.w, frame.h),
            ));
            set_layer_image(&layer, &mosaic.image);
            layer.setContentsGravity(unsafe { kCAGravityResize });
            layer.setMagnificationFilter(unsafe { kCAFilterNearest });
            layer.setMinificationFilter(unsafe { kCAFilterNearest });
            layer.setContentsScale(display.scale);
            out.push(layer);
        }
        Shape::MosaicRect { rect, block } => {
            let Some(image) = image else { return out };
            let source = render::Source {
                image,
                screen: display,
                selection,
            };
            let Some(mosaic) = render::mosaic_rect_image(*rect, *block, &source, display.scale)
            else {
                return out;
            };
            log::debug!(
                "view: mosaic rect {}x{} block(s) at ({:.0}, {:.0})",
                mosaic.cols,
                mosaic.rows,
                rect.x,
                rect.y
            );
            if !rect.intersects(&local_part) {
                return out;
            }
            let layer = CALayer::new();
            disable_implicit_actions(&layer);
            let frame = transform.rect(mosaic.rect);
            layer.setFrame(CGRect::new(
                CGPoint::new(frame.x, frame.y),
                CGSize::new(frame.w, frame.h),
            ));
            set_layer_image(&layer, &mosaic.image);
            layer.setContentsGravity(unsafe { kCAGravityResize });
            layer.setMagnificationFilter(unsafe { kCAFilterNearest });
            layer.setMinificationFilter(unsafe { kCAFilterNearest });
            layer.setContentsScale(display.scale);
            out.push(layer);
        }
        vector => {
            if let Some(bounds) = vector.bounds()
                && !bounds.intersects(&local_part)
            {
                return out;
            }
            let Some(path) = render::layer_path(vector, transform) else {
                return out;
            };
            let Some(paint) = vector.paint() else {
                return out;
            };
            let shape_layer = CAShapeLayer::new();
            disable_implicit_actions(&shape_layer);
            shape_layer.setFrame(CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(view.0, view.1),
            ));
            shape_layer.setPath(Some(&path));
            shape_layer.setContentsScale(display.scale);
            apply_paint(&shape_layer, paint);
            out.push(Retained::into_super(shape_layer));
        }
    }
    out
}

fn apply_paint(layer: &CAShapeLayer, paint: Paint) {
    match paint {
        Paint::Stroke { width, color } => {
            let cg = color.cg();
            layer.setFillColor(None);
            layer.setStrokeColor(Some(&cg));
            layer.setLineWidth(width);
            layer.setLineCap(unsafe { kCALineCapRound });
            layer.setLineJoin(unsafe { kCALineJoinRound });
        }
        Paint::Fill { color } => {
            let cg = color.cg();
            layer.setFillColor(Some(&cg));
            layer.setStrokeColor(None);
        }
    }
}

/// The magnifier card: a pale floating shell with a hairline rim and a
/// soft native shadow, a clipped preview with a static crosshair, and the
/// three-line readout underneath.
struct Magnifier {
    shell: Retained<CALayer>,
    clip: Retained<CALayer>,
    image: Retained<CALayer>,
    cross: Retained<CAShapeLayer>,
    centre: Retained<CAShapeLayer>,
    swatch: Retained<CALayer>,
    coord: Retained<CATextLayer>,
    color: Retained<CATextLayer>,
    hint: Retained<CATextLayer>,
}

fn magnifier_layers(scale: f64) -> Magnifier {
    let blue = CGColor::new_generic_rgb(BLUE.0, BLUE.1, BLUE.2, 1.0);
    // The shell carries the pale fill, the hairline rim and the shadow; the
    // clip rounds the preview's top corners. Nothing in the card is a grid.
    let shell = CALayer::new();
    shell.setBackgroundColor(Some(&CGColor::new_generic_rgb(
        248.0 / 255.0,
        249.0 / 255.0,
        251.0 / 255.0,
        0.95,
    )));
    shell.setBorderColor(Some(&CGColor::new_generic_rgb(0.0, 0.0, 0.0, 0.10)));
    shell.setBorderWidth(0.5);
    shell.setCornerRadius(10.0);
    shell.setMasksToBounds(false);
    shell.setShadowColor(Some(&CGColor::new_generic_rgb(0.0, 0.0, 0.0, 0.20)));
    shell.setShadowOpacity(1.0);
    shell.setShadowRadius(16.0);
    shell.setShadowOffset(CGSize::new(0.0, -6.0));
    shell.setHidden(true);

    let clip = CALayer::new();
    clip.setCornerRadius(10.0);
    clip.setMasksToBounds(true);
    clip.setContentsScale(scale);
    clip.setFrame(CGRect::new(
        CGPoint::new(0.0, 0.0),
        CGSize::new(MAG_SIZE.0, MAG_SIZE.1),
    ));

    let image = CALayer::new();
    image.setContentsGravity(unsafe { kCAGravityResize });
    image.setMagnificationFilter(unsafe { kCAFilterNearest });
    image.setMinificationFilter(unsafe { kCAFilterNearest });
    image.setMasksToBounds(true);
    image.setFrame(CGRect::new(
        CGPoint::new(0.0, MAG_INFO_H),
        CGSize::new(MAG_PREVIEW.0, MAG_PREVIEW.1),
    ));
    image.setContentsScale(scale);

    // The crosshair and the centre pixel box never move with the pointer:
    // one static path above the 15×13 bitmap.
    let cross = CAShapeLayer::new();
    let cross_path = CGMutablePath::new();
    let mid_x = MAG_PREVIEW.0 / 2.0;
    let mid_y = MAG_PREVIEW.1 / 2.0;
    // SAFETY: our own path, finite coordinates.
    unsafe {
        CGMutablePath::move_to_point(Some(&cross_path), std::ptr::null(), mid_x, 0.0);
        CGMutablePath::add_line_to_point(Some(&cross_path), std::ptr::null(), mid_x, MAG_PREVIEW.1);
        CGMutablePath::move_to_point(Some(&cross_path), std::ptr::null(), 0.0, mid_y);
        CGMutablePath::add_line_to_point(Some(&cross_path), std::ptr::null(), MAG_PREVIEW.0, mid_y);
    }
    let cross_path = unsafe { CFRetained::cast_unchecked::<CGPath>(cross_path) };
    cross.setFrame(CGRect::new(
        CGPoint::new(0.0, MAG_INFO_H),
        CGSize::new(MAG_PREVIEW.0, MAG_PREVIEW.1),
    ));
    cross.setPath(Some(&cross_path));
    cross.setContentsScale(scale);
    cross.setFillColor(None);
    cross.setStrokeColor(Some(&CGColor::new_generic_rgb(
        BLUE.0, BLUE.1, BLUE.2, 0.45,
    )));
    cross.setLineWidth(1.0);

    // The centre pixel: a tiny box on its own layer, solid where the
    // crosshair is translucent.
    let centre = CAShapeLayer::new();
    let centre_box = CGMutablePath::new();
    // SAFETY: our own path; the box is exactly one source pixel.
    unsafe {
        CGMutablePath::add_rect(
            Some(&centre_box),
            std::ptr::null(),
            CGRect::new(
                CGPoint::new(mid_x - ZOOM / 2.0, mid_y - ZOOM / 2.0),
                CGSize::new(ZOOM, ZOOM),
            ),
        );
    }
    let centre_box = unsafe { CFRetained::cast_unchecked::<CGPath>(centre_box) };
    centre.setFrame(CGRect::new(
        CGPoint::new(0.0, MAG_INFO_H),
        CGSize::new(MAG_PREVIEW.0, MAG_PREVIEW.1),
    ));
    centre.setPath(Some(&centre_box));
    centre.setContentsScale(scale);
    centre.setFillColor(None);
    centre.setStrokeColor(Some(&blue));
    centre.setLineWidth(1.5);

    // The swatch sits on the colour line, inside a hairline rim.
    let swatch = CALayer::new();
    swatch.setCornerRadius(2.0);
    swatch.setBorderColor(Some(&CGColor::new_generic_rgb(0.0, 0.0, 0.0, 0.18)));
    swatch.setBorderWidth(0.5);
    swatch.setContentsScale(scale);
    swatch.setFrame(CGRect::new(
        CGPoint::new(MAG_PAD_X, MAG_ROW_MIDDLE + (MAG_LINE_H - MAG_SWATCH) / 2.0),
        CGSize::new(MAG_SWATCH, MAG_SWATCH),
    ));

    let row = |y: f64, x: f64, width: f64, tint: (f64, f64, f64)| {
        let line = label_text(scale);
        line.setFontSize(MAG_FONT);
        line.setAlignmentMode(unsafe { kCAAlignmentLeft });
        line.setForegroundColor(Some(&CGColor::new_generic_rgb(tint.0, tint.1, tint.2, 1.0)));
        set_ui_font(&line, MAG_FONT, 0.0);
        line.setFrame(CGRect::new(
            CGPoint::new(x, y),
            CGSize::new(width, MAG_LINE_H),
        ));
        // The shell's own `hidden` flag covers the whole card; the rows
        // themselves stay visible so showing the card is one layer write.
        line.setHidden(false);
        line
    };
    let ink = (0.227, 0.239, 0.271);
    let coord = row(MAG_ROW_TOP, MAG_PAD_X, MAG_PREVIEW.0 - MAG_PAD_X * 2.0, ink);
    let color = row(
        MAG_ROW_MIDDLE,
        MAG_PAD_X + MAG_SWATCH + 6.0,
        MAG_PREVIEW.0 - MAG_PAD_X * 2.0 - MAG_SWATCH - 6.0,
        ink,
    );
    let hint = row(
        MAG_ROW_BOTTOM,
        MAG_PAD_X,
        MAG_PREVIEW.0 - MAG_PAD_X * 2.0,
        (0.549, 0.573, 0.616),
    );

    clip.addSublayer(&image);
    clip.addSublayer(&cross);
    clip.addSublayer(&centre);
    shell.addSublayer(&clip);
    shell.addSublayer(&coord);
    shell.addSublayer(&color);
    shell.addSublayer(&hint);
    shell.addSublayer(&swatch);

    Magnifier {
        shell,
        clip,
        image,
        cross,
        centre,
        swatch,
        coord,
        color,
        hint,
    }
}

/// The magnifier's 15×13 pixel bitmap: one pixel per source pixel, enlarged
/// by the GPU. Reused for the life of the view (and by the tests).
fn magnifier_bitmap() -> Option<CFRetained<CGContext>> {
    let (cols, rows) = (SAMPLE_W as usize, SAMPLE_H as usize);
    let space = CGColorSpace::new_device_rgb()?;
    let bitmap_info = objc2_core_graphics::CGImageAlphaInfo::PremultipliedLast.0
        | objc2_core_graphics::CGImageByteOrderInfo::Order32Big.0;
    // SAFETY: a fresh malloc-backed RGBA bitmap koma owns.
    unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            cols,
            rows,
            8,
            cols * 4,
            Some(&space),
            bitmap_info,
        )
    }
}

/// Draws one magnifier window into the 15×13 bitmap: a pale gutter for the
/// part of the window that fell off the screen, then the sampled pixels at
/// 1:1. Every rectangle here is in *bitmap pixels*, not in the preview's
/// points — the GPU does the 8× enlargement.
fn draw_magnifier(ctx: &CGContext, image: &CGImage, crop: &MagnifierSample) {
    let (w, h) = (SAMPLE_W as f64, SAMPLE_H as f64);
    let full = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w, h));
    CGContext::clear_rect(Some(ctx), full);
    let gutter = CGColor::new_generic_rgb(0.87, 0.88, 0.91, 1.0);
    CGContext::set_fill_color_with_color(Some(ctx), Some(&gutter));
    CGContext::fill_rect(Some(ctx), full);
    let rect = CGRect::new(
        CGPoint::new(crop.x as f64, crop.y as f64),
        CGSize::new(crop.w as f64, crop.h as f64),
    );
    // SAFETY: reading a region of the frozen frame does not mutate it.
    if let Some(cropped) = CGImage::with_image_in_rect(Some(image), rect) {
        // y is flipped once: the crop's top row lands on the bitmap's top
        // row, so the sampled pixel stays at the centre cell.
        let dest = CGRect::new(
            CGPoint::new(crop.ox as f64, h - (crop.oy as f64 + crop.h as f64)),
            CGSize::new(crop.w as f64, crop.h as f64),
        );
        CGContext::set_interpolation_quality(
            Some(ctx),
            objc2_core_graphics::CGInterpolationQuality::None,
        );
        CGContext::draw_image(Some(ctx), dest, Some(&cropped));
    }
}

/// The frosted `W × H` pill: a pale translucent card with a hairline rim
/// and a soft native shadow.
fn label_background() -> Retained<CALayer> {
    let layer = CALayer::new();
    layer.setCornerRadius(6.0);
    layer.setBackgroundColor(Some(&CGColor::new_generic_rgb(
        248.0 / 255.0,
        249.0 / 255.0,
        251.0 / 255.0,
        0.92,
    )));
    layer.setBorderColor(Some(&CGColor::new_generic_rgb(0.0, 0.0, 0.0, 0.09)));
    layer.setBorderWidth(0.5);
    layer.setShadowColor(Some(&CGColor::new_generic_rgb(0.0, 0.0, 0.0, 0.14)));
    layer.setShadowOpacity(1.0);
    layer.setShadowRadius(6.0);
    layer.setShadowOffset(CGSize::new(0.0, -2.0));
    layer.setHidden(true);
    layer
}

fn label_text(scale: f64) -> Retained<CATextLayer> {
    let layer = CATextLayer::new();
    layer.setContentsScale(scale);
    layer.setFontSize(LABEL_FONT);
    layer.setForegroundColor(Some(&CGColor::new_generic_rgb(
        38.0 / 255.0,
        40.0 / 255.0,
        46.0 / 255.0,
        1.0,
    )));
    layer.setAlignmentMode(unsafe { kCAAlignmentCenter });
    layer.setTruncationMode(unsafe { kCATruncationEnd });
    layer.setWrapped(false);
    set_ui_font(&layer, LABEL_FONT, 0.23);
    layer.setHidden(true);
    layer
}

/// `1112 × 969` in the display's pixel space: the only thing the pill says.
fn size_label(rect: Rect, scale: f64) -> String {
    format!(
        "{} × {}",
        (rect.w * scale).round() as i64,
        (rect.h * scale).round() as i64
    )
}

/// The system UI font at `size`, at `weight` when one is asked for (0.23 is
/// medium on the system scale). A failure keeps Core Animation's default
/// font — only the weight is lost, the pill still reads.
fn set_ui_font(layer: &CATextLayer, size: f64, weight: f64) {
    // SAFETY: CoreText's system UI font for the requested size.
    let Some(base) =
        (unsafe { CTFont::new_ui_font_for_language(CTFontUIFontType::System, size, None) })
    else {
        return;
    };
    let font = if weight <= 0.0 {
        base
    } else {
        let weight = CFNumber::new_f64(weight);
        // SAFETY: the trait and descriptor keys are CoreText's own constant
        // strings; both dictionaries hold exactly the value types they
        // document, and the untyped read below is the same object.
        let traits =
            unsafe { CFDictionary::from_slices(&[kCTFontWeightTrait], &[&*weight as &CFType]) };
        let attributes =
            unsafe { CFDictionary::from_slices(&[kCTFontTraitsAttribute], &[&*traits as &CFType]) };
        let attributes = unsafe { CFRetained::cast_unchecked::<CFDictionary>(attributes) };
        let descriptor = unsafe { CTFontDescriptor::with_attributes(&attributes) };
        unsafe { base.copy_with_attributes(size, std::ptr::null(), Some(&descriptor)) }
    };
    let font_ref: &CFType = &font;
    // SAFETY: CATextLayer documents CTFont as one of the accepted font
    // values and retains it.
    unsafe { layer.setFont(Some(font_ref)) };
}

/// Places a pill label just above a local rectangle (inside it when the
/// top edge is at the screen's top), clamped horizontally.
fn place_label(
    bg: &CALayer,
    text: &CATextLayer,
    rect: Rect,
    view_h: f64,
    view_w: f64,
    scale: f64,
    value: &str,
    apply_text: bool,
) {
    let width = (value.chars().count() as f64 * 6.4 + LABEL_PAD * 2.0).clamp(52.0, view_w - 8.0);
    let mut y = rect.y - LABEL_H - 5.0;
    if y < 4.0 {
        y = rect.y + 5.0;
    }
    let x = rect.x.clamp(4.0, (view_w - width - 4.0).max(4.0));
    let top_left = Rect::new(x, y, width, LABEL_H);
    let frame = flip(top_left, view_h);
    bg.setFrame(frame);
    bg.setHidden(false);
    bg.setContentsScale(scale);
    // CATextLayer lays its line out from the top of its bounds: the layer
    // height and the offset below centre the ink of an 11.5 pt line in the
    // 22 pt pill.
    text.setFrame(CGRect::new(
        CGPoint::new(frame.origin.x, frame.origin.y + LABEL_TEXT_DY),
        CGSize::new(width, LABEL_H - LABEL_TEXT_DY - 4.0),
    ));
    text.setHidden(false);
    text.setContentsScale(scale);
    if apply_text {
        text.set_text(value);
    }
}

fn flip(rect: Rect, view_h: f64) -> CGRect {
    CGRect::new(
        CGPoint::new(rect.x, view_h - rect.y - rect.h),
        CGSize::new(rect.w, rect.h),
    )
}

/// Sets a `CATextLayer`'s string without exposing `AnyObject` casts to
/// every caller.
trait SetText {
    fn set_text(&self, value: &str);
}

impl SetText for CATextLayer {
    fn set_text(&self, value: &str) {
        let string = NSString::from_str(value);
        // SAFETY: CATextLayer accepts an NSString here and retains it.
        unsafe { self.setString(Some(AsRef::<AnyObject>::as_ref(&*string))) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_magnifier_is_fifteen_by_thirteen_square_pixels() {
        // One source pixel is exactly eight points on both axes, so the
        // preview has no aspect distortion.
        assert_eq!(SAMPLE_W as f64 * ZOOM, MAG_PREVIEW.0);
        assert_eq!(SAMPLE_H as f64 * ZOOM, MAG_PREVIEW.1);
        assert_eq!(MAG_PREVIEW, (120.0, 104.0));
        // Preview on top, three readout rows below, nothing else.
        assert_eq!(MAG_SIZE, (MAG_PREVIEW.0, MAG_PREVIEW.1 + MAG_INFO_H));
    }

    #[test]
    fn the_readout_rows_fit_the_info_area() {
        assert!(MAG_ROW_BOTTOM >= 8.0);
        assert_eq!(MAG_ROW_MIDDLE, MAG_ROW_BOTTOM + MAG_LINE_H);
        assert_eq!(MAG_ROW_TOP, MAG_ROW_MIDDLE + MAG_LINE_H);
        // The top row leaves at least the 6 pt top padding.
        assert!(MAG_ROW_TOP + MAG_LINE_H <= MAG_INFO_H - 6.0);
        // The swatch is centred on its own row and stays inside the card.
        let swatch_y = MAG_ROW_MIDDLE + (MAG_LINE_H - MAG_SWATCH) / 2.0;
        assert!(swatch_y > MAG_ROW_MIDDLE && swatch_y + MAG_SWATCH < MAG_ROW_TOP);
        assert!(MAG_PAD_X + MAG_SWATCH + 6.0 < MAG_PREVIEW.0 - MAG_PAD_X);
    }

    #[test]
    fn the_pill_text_stays_inside_the_pill() {
        // The text box is raised to centre the ink; it must still have a
        // positive height and stay below the capsule's top edge.
        let height = LABEL_H - LABEL_TEXT_DY - 4.0;
        assert!(height > 0.0);
        assert!(LABEL_TEXT_DY + height <= LABEL_H);
        // An 11.5 pt line is ~13.7 pt tall: the box has room for it.
        assert!(height >= LABEL_FONT);
    }

    #[test]
    fn the_magnifier_bitmap_keeps_the_pixel_under_the_pointer() {
        // A 40×40 source with exactly one red pixel at (21, 18); everything
        // else is blue. The window centred on it must put red in the middle
        // cell of the bitmap, i.e. the sample is neither flipped nor drawn
        // at preview coordinates.
        let space = CGColorSpace::new_device_rgb().unwrap();
        let info = objc2_core_graphics::CGImageAlphaInfo::PremultipliedLast.0
            | objc2_core_graphics::CGImageByteOrderInfo::Order32Big.0;
        // SAFETY: our own 40×40 RGBA bitmap context.
        let source = unsafe {
            CGBitmapContextCreate(std::ptr::null_mut(), 40, 40, 8, 40 * 4, Some(&space), info)
        }
        .unwrap();
        let full = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(40.0, 40.0));
        let blue = CGColor::new_generic_rgb(0.0, 0.0, 1.0, 1.0);
        CGContext::set_fill_color_with_color(Some(&source), Some(&blue));
        CGContext::fill_rect(Some(&source), full);
        let red = CGColor::new_generic_rgb(1.0, 0.0, 0.0, 1.0);
        CGContext::set_fill_color_with_color(Some(&source), Some(&red));
        // The context is y-up: row 18 from the top is y = 40 - 1 - 18.
        CGContext::fill_rect(
            Some(&source),
            CGRect::new(CGPoint::new(21.0, 40.0 - 1.0 - 18.0), CGSize::new(1.0, 1.0)),
        );
        let image = CGBitmapContextCreateImage(Some(&source)).unwrap();

        let crop = magnifier_sample((21, 18), (SAMPLE_W, SAMPLE_H), 40, 40);
        assert_eq!((crop.ox, crop.oy), (0, 0));
        let bitmap = magnifier_bitmap().unwrap();
        draw_magnifier(&bitmap, &image, &crop);

        let data = CGBitmapContextGetData(Some(&bitmap)) as *const u8;
        let stride = objc2_core_graphics::CGBitmapContextGetBytesPerRow(Some(&bitmap));
        // SAFETY: the bitmap holds SAMPLE_W × SAMPLE_H × 4 bytes.
        let cell = |col: usize, row: usize| unsafe {
            let px = std::slice::from_raw_parts(data.add(row * stride + col * 4), 4);
            (px[0], px[1], px[2])
        };
        let (col, row) = (SAMPLE_W as usize / 2, SAMPLE_H as usize / 2);
        // Core Graphics converts the *source*'s colour space into the
        // bitmap's, so compare dominance rather than exact bytes.
        let (r, g, b) = cell(col, row);
        assert!(
            r > 200 && g < 100 && b < 100,
            "the pointer pixel must be the red one, got {:?}",
            (r, g, b)
        );
        let (r, g, b) = cell(0, 0);
        assert!(
            b > 200 && r < 100,
            "the rest of the window must stay blue, got {:?}",
            (r, g, b)
        );
    }

    #[test]
    fn the_size_pill_says_only_the_pixel_size() {
        assert_eq!(
            size_label(Rect::new(10.0, 20.0, 556.0, 380.0), 2.0),
            "1112 × 760"
        );
        assert_eq!(size_label(Rect::new(0.0, 0.0, 12.4, 7.6), 1.0), "12 × 8");
    }

    #[test]
    fn a_drawing_tool_owns_the_selection_cursor() {
        let selection = Rect::new(0.0, 0.0, 200.0, 100.0);
        let inside = Point::new(80.0, 40.0);
        // Text is an I-beam; brush/rect/ellipse/arrow/mosaic are crosshairs.
        for tool in Tool::ALL {
            let expected = if tool == Tool::Text {
                CursorStyle::IBeam
            } else {
                CursorStyle::Crosshair
            };
            assert_eq!(
                cursor_style(Drag::None, Some(tool), Some(selection), inside, 0.0),
                expected,
                "{tool:?} has the wrong cursor inside the selection"
            );
        }
        // With no tool the old hand/handle behaviour survives.
        assert_eq!(
            cursor_style(Drag::None, None, Some(selection), inside, 0.0),
            CursorStyle::OpenHand
        );
        // The corner dot reports itself before the hand rule.
        assert_eq!(
            cursor_style(
                Drag::None,
                None,
                Some(selection),
                Point::new(14.0, 14.0),
                0.0
            ),
            CursorStyle::PointingHand
        );
        assert_eq!(
            cursor_style(Drag::None, None, Some(selection), Point::new(0.0, 0.0), 0.0),
            CursorStyle::Resize(CursorKind::ResizeDiagonalDown)
        );
        assert_eq!(
            cursor_style(
                Drag::None,
                None,
                Some(selection),
                Point::new(500.0, 500.0),
                0.0
            ),
            CursorStyle::Crosshair
        );
    }

    #[test]
    fn every_gesture_keeps_its_own_cursor() {
        let selection = Some(Rect::new(0.0, 0.0, 200.0, 100.0));
        let inside = Point::new(80.0, 40.0);
        assert_eq!(
            cursor_style(
                Drag::New {
                    anchor: inside,
                    window: None,
                },
                None,
                selection,
                inside,
                0.0
            ),
            CursorStyle::Crosshair
        );
        assert_eq!(
            cursor_style(
                Drag::Draw { anchor: inside },
                Some(Tool::Pen),
                selection,
                inside,
                0.0
            ),
            CursorStyle::Crosshair
        );
        assert_eq!(
            cursor_style(
                Drag::Move {
                    start: selection.unwrap(),
                    anchor: inside,
                },
                None,
                selection,
                inside,
                0.0
            ),
            CursorStyle::ClosedHand
        );
        assert_eq!(
            cursor_style(
                Drag::Resize {
                    start: selection.unwrap(),
                    handle: Handle::North,
                },
                None,
                selection,
                inside,
                0.0
            ),
            CursorStyle::Resize(CursorKind::ResizeVertical)
        );
        assert_eq!(
            cursor_style(Drag::CornerRadius, None, selection, inside, 0.0),
            CursorStyle::PointingHand
        );
    }

    /// A regression guard for the mosaic flicker: consecutive frames of one
    /// stroke — moves inside a painted block and moves that enter a new one —
    /// must leave the live `draft_mosaic` layer visible and keep its bitmap.
    /// Only a draft that is no longer a mosaic may clear it.
    #[test]
    fn a_mosaic_draft_never_clears_its_live_layer() {
        let space = CGColorSpace::new_device_rgb().unwrap();
        let info = objc2_core_graphics::CGImageAlphaInfo::PremultipliedLast.0
            | objc2_core_graphics::CGImageByteOrderInfo::Order32Big.0;
        // SAFETY: our own 2×2 RGBA bitmap, used as the layer's first preview.
        let source =
            unsafe { CGBitmapContextCreate(std::ptr::null_mut(), 2, 2, 8, 8, Some(&space), info) }
                .unwrap();
        let image = CGBitmapContextCreateImage(Some(&source)).unwrap();

        let vector = CAShapeLayer::new();
        let mosaic = CALayer::new();
        set_layer_image(&mosaic, &image);
        mosaic.setHidden(false);

        // Same block ((6, 6)…(9, 9) with a 12 pt brush), then a cross into
        // the next block, then another same-block move.
        let frames: [&[(f64, f64)]; 3] = [
            &[(6.0, 6.0), (7.5, 7.0), (9.0, 8.5)],
            &[(6.0, 6.0), (13.0, 13.0)],
            &[(6.0, 6.0), (13.0, 13.0), (14.0, 14.5)],
        ];
        for (index, points) in frames.iter().enumerate() {
            let draft = Shape::Mosaic {
                points: points.iter().map(|(x, y)| Point::new(*x, *y)).collect(),
                brush: 12.0,
            };
            let keep_mosaic = matches!(Some(&draft), Some(Shape::Mosaic { .. }));
            reset_draft_layers(&vector, &mosaic, keep_mosaic);
            assert!(
                !mosaic.isHidden(),
                "frame {index}: the mosaic layer was hidden mid-stroke"
            );
            // SAFETY: reading the layer's own contents property.
            assert!(
                unsafe { mosaic.contents() }.is_some(),
                "frame {index}: the mosaic bitmap was cleared mid-stroke"
            );
        }

        // Committing the stroke (draft becomes None) must clear it, so the
        // next stroke does not start with this bitmap.
        reset_draft_layers(&vector, &mosaic, false);
        assert!(mosaic.isHidden());
        // SAFETY: as above.
        assert!(unsafe { mosaic.contents() }.is_none());
    }

    /// The rectangle mode reuses the same live mosaic layer and adds only a
    /// 1 pt reference frame on the vector layer; neither layer may blink or
    /// carry the outline into the committed shape.
    #[test]
    fn a_mosaic_rect_draft_keeps_its_live_layer_and_reference_frame() {
        let space = CGColorSpace::new_device_rgb().unwrap();
        let info = objc2_core_graphics::CGImageAlphaInfo::PremultipliedLast.0
            | objc2_core_graphics::CGImageByteOrderInfo::Order32Big.0;
        // SAFETY: our own 2×2 RGBA bitmap, used as the layer's preview.
        let source =
            unsafe { CGBitmapContextCreate(std::ptr::null_mut(), 2, 2, 8, 8, Some(&space), info) }
                .unwrap();
        let image = CGBitmapContextCreateImage(Some(&source)).unwrap();
        let vector = CAShapeLayer::new();
        let mosaic = CALayer::new();
        set_layer_image(&mosaic, &image);
        mosaic.setHidden(false);

        let transform = ViewTransform::layer(800.0, Point::new(40.0, 30.0));
        let rect = Rect::new(10.0, 12.0, 120.0, 48.0);
        for _frame in 0..3 {
            let keep_mosaic = matches!(
                Some(&Shape::MosaicRect { rect, block: 16.0 }),
                Some(Shape::MosaicRect { .. })
            );
            reset_draft_layers(&vector, &mosaic, keep_mosaic);
            show_mosaic_reference_frame(&vector, rect, &transform, 2.0);
            assert!(!mosaic.isHidden(), "the live mosaic layer was hidden");
            // SAFETY: reading the layer's own contents property.
            assert!(
                unsafe { mosaic.contents() }.is_some(),
                "the live mosaic bitmap was cleared"
            );
            assert!(!vector.isHidden(), "the reference frame is not visible");
            assert_eq!(vector.borderWidth(), 1.0);
            assert!(vector.borderColor().is_some());
        }
        // The drag commit drops the frame and the live bitmap together.
        reset_draft_layers(&vector, &mosaic, false);
        assert!(vector.isHidden());
        assert!(mosaic.isHidden());
        // SAFETY: as above.
        assert!(unsafe { mosaic.contents() }.is_none());
    }
}

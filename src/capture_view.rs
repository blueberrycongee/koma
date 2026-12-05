//! The native overlay view: one per display, a `CALayer` tree over the
//! frozen frame.
//!
//! Layers, not a redrawn bitmap: the full-screen freeze is a single
//! `CALayer.contents`, the dimming is a `CAShapeLayer` with an even-odd
//! hole, the selection/handles/labels are vector layers, and the magnifier
//! is one ~240×240 px context. Mouse moves change layer geometry only, so
//! nothing re-rasterizes the screen.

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
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGBitmapContextGetData, CGColor,
    CGColorSpace, CGContext, CGImage, CGMutablePath, CGPath,
};
use objc2_quartz_core::{
    CALayer, CAShapeLayer, CATextLayer, kCAAlignmentLeft, kCAFilterNearest, kCAGravityResize,
    kCALineCapRound, kCALineJoinRound, kCATruncationEnd,
};

use crate::{
    annotations::{Block, Paint, Shape, ViewTransform},
    ca::{NoAnimations, disable_implicit_actions, set_layer_image},
    geometry::{
        Handle, Hit, Point, Rect, Screen, hex, hit_test, magnifier_origin, magnifier_sample,
    },
    render,
    session::{Drag, Session},
};

/// The number of source pixels the magnifier samples.
const SAMPLE: u32 = 15;
/// The zoom factor: one source pixel becomes eight points.
const ZOOM: f64 = 8.0;
const MAG_IMAGE: f64 = SAMPLE as f64 * ZOOM;
const MAG_PADDING: f64 = 10.0;
const MAG_TEXT_H: f64 = 64.0;
const MAG_SIZE: (f64, f64) = (
    MAG_IMAGE + MAG_PADDING * 2.0,
    MAG_IMAGE + MAG_TEXT_H + MAG_PADDING * 2.0,
);
const HANDLE_SIZE: f64 = 8.0;
const LABEL_H: f64 = 21.0;

pub struct Ivars {
    session: Rc<Session>,
    display: Screen,
    root: Retained<CALayer>,
    /// Four plain rectangles around the selection. Updating four frames is
    /// far cheaper than rebuilding a full-screen even-odd path every drag
    /// frame, which Core Animation re-tessellates synchronously.
    shade: [Retained<CALayer>; 4],
    hover: Retained<CAShapeLayer>,
    /// A plain bordered layer: like the mask, a frame change instead of a
    /// re-tessellated path on every selection drag frame.
    border: Retained<CALayer>,
    handles: Vec<Retained<CALayer>>,
    sel_bg: Retained<CALayer>,
    sel_text: Retained<CATextLayer>,
    hover_bg: Retained<CALayer>,
    hover_text: Retained<CATextLayer>,
    cross_h: Retained<CALayer>,
    cross_v: Retained<CALayer>,
    mag: Retained<CALayer>,
    mag_image: Retained<CALayer>,
    mag_text: Retained<CATextLayer>,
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
    shade_key: Cell<Option<Option<Rect>>>,
    hover_key: Cell<Option<Option<Rect>>>,
    border_key: Cell<Option<Option<Rect>>>,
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
    cross_visible: Cell<bool>,
    /// Which pixel the magnifier bitmap holds, so a refresh triggered by
    /// something else does not rebuild it.
    mag_pixel: Cell<Option<(usize, u32, u32)>>,
    mag_text_cache: RefCell<String>,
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
            );
            self.update_cursor(global);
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
        let blue = CGColor::new_generic_rgb(0.04, 0.52, 1.0, 1.0);
        let white = CGColor::new_generic_rgb(1.0, 1.0, 1.0, 1.0);
        let dim = CGColor::new_generic_rgb(1.0, 1.0, 1.0, 0.5);
        let shade_color = CGColor::new_generic_rgb(0.0, 0.0, 0.0, 0.62);
        let shade: [Retained<CALayer>; 4] = std::array::from_fn(|index| {
            let layer = CALayer::new();
            layer.setBackgroundColor(Some(&shade_color));
            // Without a selection one full-screen rectangle is enough; the
            // other three only appear around a hole.
            layer.setHidden(index != 0);
            layer
        });
        let hover = CAShapeLayer::new();
        hover.setFillColor(None);
        hover.setStrokeColor(Some(&blue));
        hover.setLineWidth(1.5);
        hover.setHidden(true);
        let border = CALayer::new();
        border.setBackgroundColor(None);
        border.setBorderColor(Some(&blue));
        border.setBorderWidth(1.0);
        border.setHidden(true);
        let handles: Vec<Retained<CALayer>> = (0..8)
            .map(|_| {
                let h = CALayer::new();
                h.setBackgroundColor(Some(&white));
                h.setBorderColor(Some(&blue));
                h.setBorderWidth(1.0);
                h.setCornerRadius(1.0);
                h.setHidden(true);
                h
            })
            .collect();
        let sel_bg = label_background();
        let sel_text = label_text(display.scale);
        let hover_bg = label_background();
        let hover_text = label_text(display.scale);
        let cross_h = CALayer::new();
        cross_h.setBackgroundColor(Some(&dim));
        cross_h.setHidden(true);
        let cross_v = CALayer::new();
        cross_v.setBackgroundColor(Some(&dim));
        cross_v.setHidden(true);
        let mag = CALayer::new();
        mag.setBackgroundColor(Some(&shade_color));
        mag.setBorderColor(Some(&white));
        mag.setBorderWidth(1.0);
        mag.setCornerRadius(10.0);
        mag.setMasksToBounds(true);
        mag.setShadowColor(Some(&shade_color));
        mag.setShadowOpacity(0.35);
        mag.setShadowRadius(14.0);
        mag.setShadowOffset(CGSize::new(0.0, -4.0));
        mag.setHidden(true);
        let mag_image = CALayer::new();
        mag_image.setContentsGravity(unsafe { kCAGravityResize });
        mag_image.setMagnificationFilter(unsafe { kCAFilterNearest });
        mag_image.setMinificationFilter(unsafe { kCAFilterNearest });
        mag_image.setMasksToBounds(true);
        let mag_text = label_text(display.scale);
        mag_text.setFontSize(10.0);
        mag_text.setWrapped(true);

        // The grid and centre marker never move with the pointer: build
        // their paths once, then the per-move bitmap is only 15×15 pixels.
        let mag_grid = CAShapeLayer::new();
        let grid_path = CGMutablePath::new();
        let cell = MAG_IMAGE / SAMPLE as f64;
        for i in 0..=SAMPLE {
            let p = i as f64 * cell;
            // SAFETY: a mutable path koma owns; every coordinate is finite.
            unsafe {
                CGMutablePath::move_to_point(Some(&grid_path), std::ptr::null(), p, 0.0);
                CGMutablePath::add_line_to_point(Some(&grid_path), std::ptr::null(), p, MAG_IMAGE);
                CGMutablePath::move_to_point(Some(&grid_path), std::ptr::null(), 0.0, p);
                CGMutablePath::add_line_to_point(Some(&grid_path), std::ptr::null(), MAG_IMAGE, p);
            }
        }
        let grid_path = unsafe { CFRetained::cast_unchecked::<CGPath>(grid_path) };
        mag_grid.setFrame(CGRect::new(
            CGPoint::new(MAG_PADDING, MAG_TEXT_H + MAG_PADDING),
            CGSize::new(MAG_IMAGE, MAG_IMAGE),
        ));
        mag_grid.setPath(Some(&grid_path));
        mag_grid.setFillColor(None);
        mag_grid.setStrokeColor(Some(&CGColor::new_generic_rgb(1.0, 1.0, 1.0, 0.13)));
        mag_grid.setLineWidth(1.0 / display.scale);
        mag_grid.setContentsScale(display.scale);
        mag_grid.setShouldRasterize(false);

        let mag_cross = CAShapeLayer::new();
        let cross_path = CGMutablePath::new();
        let centre = (SAMPLE / 2) as f64 * cell;
        // SAFETY: our own path, finite coordinates.
        unsafe {
            CGMutablePath::add_rect(
                Some(&cross_path),
                std::ptr::null(),
                CGRect::new(CGPoint::new(centre, centre), CGSize::new(cell, cell)),
            );
            let mid = centre + cell / 2.0;
            CGMutablePath::move_to_point(Some(&cross_path), std::ptr::null(), centre, mid);
            CGMutablePath::add_line_to_point(
                Some(&cross_path),
                std::ptr::null(),
                centre + cell,
                mid,
            );
            CGMutablePath::move_to_point(Some(&cross_path), std::ptr::null(), mid, centre);
            CGMutablePath::add_line_to_point(
                Some(&cross_path),
                std::ptr::null(),
                mid,
                centre + cell,
            );
        }
        let cross_path = unsafe { CFRetained::cast_unchecked::<CGPath>(cross_path) };
        mag_cross.setFrame(CGRect::new(
            CGPoint::new(MAG_PADDING, MAG_TEXT_H + MAG_PADDING),
            CGSize::new(MAG_IMAGE, MAG_IMAGE),
        ));
        mag_cross.setPath(Some(&cross_path));
        mag_cross.setFillColor(None);
        mag_cross.setStrokeColor(Some(&CGColor::new_generic_rgb(0.16, 0.62, 1.0, 1.0)));
        mag_cross.setLineWidth(1.5 / display.scale);
        mag_cross.setContentsScale(display.scale);

        let anno_root = CALayer::new();
        let committed_root = CALayer::new();
        let draft_root = CALayer::new();
        let draft_vector = CAShapeLayer::new();
        draft_vector.setFillColor(None);
        draft_vector.setHidden(true);
        let draft_mosaic = CALayer::new();
        draft_mosaic.setContentsGravity(unsafe { kCAGravityResize });
        draft_mosaic.setMagnificationFilter(unsafe { kCAFilterNearest });
        draft_mosaic.setMinificationFilter(unsafe { kCAFilterNearest });
        draft_mosaic.setHidden(true);
        draft_root.addSublayer(&draft_vector);
        draft_root.addSublayer(&draft_mosaic);
        anno_root.addSublayer(&committed_root);
        anno_root.addSublayer(&draft_root);
        root.addSublayer(&anno_root);
        for layer in &shade {
            root.addSublayer(layer);
        }
        root.addSublayer(&hover);
        root.addSublayer(&border);
        for h in &handles {
            root.addSublayer(h);
        }
        root.addSublayer(&hover_bg);
        root.addSublayer(&hover_text);
        root.addSublayer(&sel_bg);
        root.addSublayer(&sel_text);
        root.addSublayer(&cross_h);
        root.addSublayer(&cross_v);
        root.addSublayer(&mag);
        mag.addSublayer(&mag_image);
        mag.addSublayer(&mag_grid);
        mag.addSublayer(&mag_cross);
        mag.addSublayer(&mag_text);

        // No implicit 0.25 s animations on anything the pointer moves.
        let animated: [&CALayer; 17] = [
            &root,
            &shade[0],
            &shade[1],
            &shade[2],
            &shade[3],
            &hover,
            &border,
            &sel_bg,
            &hover_bg,
            &cross_h,
            &cross_v,
            &mag,
            &mag_image,
            &anno_root,
            &committed_root,
            &draft_root,
            &draft_mosaic,
        ];
        for layer in animated {
            disable_implicit_actions(layer);
        }
        for layer in &handles {
            disable_implicit_actions(layer);
        }
        disable_implicit_actions(&sel_text);
        disable_implicit_actions(&hover_text);
        disable_implicit_actions(&mag_text);
        disable_implicit_actions(&mag_grid);
        disable_implicit_actions(&mag_cross);
        disable_implicit_actions(&draft_vector);

        let ivars = Ivars {
            session,
            display,
            root,
            shade,
            hover,
            border,
            handles,
            sel_bg,
            sel_text,
            hover_bg,
            hover_text,
            cross_h,
            cross_v,
            mag,
            mag_image,
            mag_text,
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
            cross_visible: Cell::new(false),
            mag_pixel: Cell::new(None),
            mag_text_cache: RefCell::new(String::new()),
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
        // While dragging, the cursor must describe the gesture, not the
        // pixel under the pointer: moving a selection uses the closed hand,
        // resizing keeps the handle's resize cursor, and drawing a new
        // selection/annotation stays a crosshair.
        let cursor = match state.drag {
            Drag::Move { .. } => Some(NSCursor::closedHandCursor()),
            Drag::Resize { handle, .. } => Some(match handle.cursor_kind() {
                crate::geometry::CursorKind::ResizeVertical => NSCursor::resizeUpDownCursor(),
                crate::geometry::CursorKind::ResizeHorizontal => NSCursor::resizeLeftRightCursor(),
                crate::geometry::CursorKind::ResizeDiagonalDown
                | crate::geometry::CursorKind::ResizeDiagonalUp => NSCursor::crosshairCursor(),
            }),
            Drag::New { .. } | Drag::Draw { .. } => Some(NSCursor::crosshairCursor()),
            Drag::None => None,
        };
        if let Some(cursor) = cursor {
            cursor.set();
            return;
        }
        let display = &self.ivars().display;
        let local = display.to_local(global);
        let local_selection = state
            .selection
            .map(|r| Rect::new(r.x - display.frame.x, r.y - display.frame.y, r.w, r.h));
        let cursor = match local_selection {
            Some(rect) => match hit_test(Some(rect), local, 7.0) {
                Hit::Handle(h) => match h.cursor_kind() {
                    crate::geometry::CursorKind::ResizeVertical => NSCursor::resizeUpDownCursor(),
                    crate::geometry::CursorKind::ResizeHorizontal => {
                        NSCursor::resizeLeftRightCursor()
                    }
                    crate::geometry::CursorKind::ResizeDiagonalDown
                    | crate::geometry::CursorKind::ResizeDiagonalUp => NSCursor::crosshairCursor(),
                },
                Hit::Inside => match state.drag {
                    Drag::Move { .. } => NSCursor::closedHandCursor(),
                    _ => NSCursor::openHandCursor(),
                },
                Hit::Outside => NSCursor::crosshairCursor(),
            },
            None => NSCursor::crosshairCursor(),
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

        // Dimming: four rectangles around the selection. Plain frame
        // changes, no per-frame path tessellation.
        if ivars.shade_key.get() != Some(selection) {
            if let Some(local) = sel_local {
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
            ivars.shade_key.set(Some(selection));
        }

        // Window hover outline: an unchanged hover window is left alone.
        let hover_key = if selection.is_none() {
            state.hover
        } else {
            None
        };
        if ivars.hover_key.get() != Some(hover_key) {
            if let Some(local) = hover_key.and_then(|s| ivars.display.local_part(s)) {
                let path = CGMutablePath::new();
                unsafe {
                    CGMutablePath::add_rect(Some(&path), std::ptr::null(), flip(local, vh));
                }
                let path = unsafe { CFRetained::cast_unchecked::<CGPath>(path) };
                ivars.hover.setPath(Some(&path));
                ivars.hover.setFrame(full);
                ivars.hover.setHidden(false);
                let label = if state.hover_label.is_empty() {
                    format!(
                        "{} × {}",
                        (local.w * scale).round() as i64,
                        (local.h * scale).round() as i64
                    )
                } else {
                    state.hover_label.clone()
                };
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

        // Selection border and handles: rebuilt only when the rectangle
        // changed, not on every mouse move.
        if ivars.border_key.get() != Some(selection) {
            if let Some(local) = sel_local {
                if !ivars.border_visible.replace(true) {
                    ivars.border.setHidden(false);
                }
                ivars.border.setFrame(flip(local, vh));
                let owns = selection
                    .map(|s| ivars.display.contains(s.center()))
                    .unwrap_or(false);
                // Handles are only interactive after the mouse is released;
                // during a fresh selection drag they would double the layer
                // count committed per frame for no visible benefit.
                let show_handles = owns && !matches!(state.drag, Drag::New { .. });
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
                if owns {
                    if !ivars.sel_label_visible.replace(true) {
                        ivars.sel_bg.setHidden(false);
                        ivars.sel_text.setHidden(false);
                    }
                    let label = format!(
                        "{} × {}",
                        (local.w * scale).round() as i64,
                        (local.h * scale).round() as i64
                    );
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
                if ivars.sel_label_visible.replace(false) {
                    ivars.sel_bg.setHidden(true);
                    ivars.sel_text.setHidden(true);
                }
            }
            ivars.border_key.set(Some(selection));
        }

        // Crosshair while choosing.
        let pointer_local = ivars.display.to_local(state.last_pointer);
        let pointer_here = ivars.display.contains(state.last_pointer);
        if selection.is_none() && pointer_here && !state.toolbar_open {
            if !ivars.cross_visible.replace(true) {
                ivars.cross_v.setHidden(false);
                ivars.cross_h.setHidden(false);
            }
            let x = pointer_local.x.round();
            let y = pointer_local.y.round();
            ivars
                .cross_v
                .setFrame(CGRect::new(CGPoint::new(x, 0.0), CGSize::new(1.0, vh)));
            ivars
                .cross_h
                .setFrame(CGRect::new(CGPoint::new(0.0, vh - y), CGSize::new(vw, 1.0)));
        } else if ivars.cross_visible.replace(false) {
            ivars.cross_v.setHidden(true);
            ivars.cross_h.setHidden(true);
        }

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
            ivars.mag_text.setHidden(false);
            log::debug!("view: magnifier shown");
        }
        let image_w = CGImage::width(Some(image)) as u32;
        let image_h = CGImage::height(Some(image)) as u32;
        let scale = ivars.display.scale;
        let origin = magnifier_origin(pointer_local, (size.width, size.height), MAG_SIZE, 18.0);
        ivars.mag.setFrame(CGRect::new(
            CGPoint::new(origin.x, size.height - origin.y - MAG_SIZE.1),
            CGSize::new(MAG_SIZE.0, MAG_SIZE.1),
        ));
        ivars.mag.setContentsScale(scale);
        ivars.mag_image.setFrame(CGRect::new(
            CGPoint::new(MAG_PADDING, MAG_TEXT_H + MAG_PADDING),
            CGSize::new(MAG_IMAGE, MAG_IMAGE),
        ));
        ivars.mag_image.setContentsScale(scale);
        ivars.mag_text.setFrame(CGRect::new(
            CGPoint::new(MAG_PADDING, 2.0),
            CGSize::new(MAG_IMAGE, MAG_TEXT_H - 2.0),
        ));
        ivars.mag_text.setContentsScale(scale);

        // The bitmap is 15×15 pixels, drawn at 1:1; the GPU enlarges it to
        // 120×120 points with nearest-neighbour filtering. The grid and the
        // centre marker are static layers above it, so no CPU path work
        // happens per pointer move.
        let Some(ctx) = self.magnifier_context() else {
            ivars.mag.setHidden(true);
            return;
        };
        let key = (CFRetained::as_ptr(image).as_ptr() as usize, px, py);
        if ivars.mag_pixel.get() != Some(key) {
            let side = SAMPLE as f64;
            let full = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(side, side));
            // SAFETY: our own 15×15 bitmap context; drawing a crop of the
            // frozen frame does not mutate the frame.
            {
                CGContext::clear_rect(Some(&ctx), full);
                let dark = CGColor::new_generic_rgb(0.06, 0.07, 0.09, 1.0);
                CGContext::set_fill_color_with_color(Some(&ctx), Some(&dark));
                CGContext::fill_rect(Some(&ctx), full);
                let (sx, sy, sw, sh) = magnifier_sample((px, py), SAMPLE, image_w, image_h);
                let centre = (SAMPLE / 2) as i64;
                let ox = sx as i64 - (px as i64 - centre);
                let oy = sy as i64 - (py as i64 - centre);
                let rect = CGRect::new(
                    CGPoint::new(sx as f64, sy as f64),
                    CGSize::new(sw as f64, sh as f64),
                );
                if let Some(cropped) = CGImage::with_image_in_rect(Some(image), rect) {
                    let dest = CGRect::new(
                        CGPoint::new(ox as f64, side - (oy as f64 + sh as f64)),
                        CGSize::new(sw as f64, sh as f64),
                    );
                    CGContext::set_interpolation_quality(
                        Some(&ctx),
                        objc2_core_graphics::CGInterpolationQuality::None,
                    );
                    CGContext::draw_image(Some(&ctx), dest, Some(&cropped));
                }
            }
            if let Some(img) = CGBitmapContextCreateImage(Some(&ctx)) {
                set_layer_image(&ivars.mag_image, &img);
            }
            ivars.mag_pixel.set(Some(key));
        }

        // The centre pixel comes from the same 15×15 buffer: no new colour
        // space, no 1×1 context and no allocation per mouse move.
        let (r, g, b) = {
            let data = CGBitmapContextGetData(Some(&ctx)) as *const u8;
            if data.is_null() {
                (0, 0, 0)
            } else {
                let row = objc2_core_graphics::CGBitmapContextGetBytesPerRow(Some(&ctx));
                let centre = (SAMPLE / 2) as usize;
                let offset = centre * row + centre * 4;
                // SAFETY: our context's backing memory is `SAMPLE × SAMPLE ×
                // 4` bytes and the centre cell is always inside it.
                unsafe {
                    (
                        *data.add(offset),
                        *data.add(offset + 1),
                        *data.add(offset + 2),
                    )
                }
            }
        };
        let size_text = state
            .selection
            .map(|s| ((s.w * scale).round() as i64, (s.h * scale).round() as i64))
            .map(|(w, h)| format!("{w} × {h}"))
            .unwrap_or_else(|| "—".to_owned());
        let colour = hex((r, g, b));
        let copied = state
            .copied_hex
            .as_ref()
            .filter(|(_, when)| when.elapsed() < Duration::from_millis(900))
            .map(|(value, _)| format!("\nCopied {value}"))
            .unwrap_or_default();
        let text = format!(
            "x {}   y {}   {}\nRGB {r}, {g}, {b}   {colour}{copied}",
            px, py, size_text
        );
        // CoreText relayout is not free; only touch the layer when the
        // string really changed.
        if *ivars.mag_text_cache.borrow() != text {
            let now = Instant::now();
            let due = ivars.mag_text_updated.get().map_or(true, |last| {
                now.duration_since(last) >= Duration::from_millis(33)
            });
            if due {
                ivars.mag_text.set_text(&text);
                *ivars.mag_text_cache.borrow_mut() = text;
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
            ivars.draft_vector.setHidden(true);
            ivars.draft_mosaic.setHidden(true);
            unsafe { ivars.draft_mosaic.setContents(None) };
            match (selection, state.draft.as_ref()) {
                (Some(selection), Some(Shape::Mosaic { points, brush })) => {
                    let transform = ViewTransform::layer(size.height, Point::default());
                    self.sync_draft_mosaic(points, *brush, &transform, selection, image);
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
                _ => {}
            }
            // A new stroke always starts from an empty mosaic block cache;
            // two consecutive mosaic strokes would otherwise share state.
            if !matches!(state.draft, Some(Shape::Mosaic { .. })) {
                ivars.mosaic_blocks.borrow_mut().clear();
                ivars.mosaic_points.set(0);
                ivars.mosaic_brush_bits.set(0);
                ivars.mosaic_bounds.set((0.0, 0.0));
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

    fn magnifier_context(&self) -> Option<CFRetained<CGContext>> {
        let side = SAMPLE as usize;
        if let Some(ctx) = self.ivars().mag_ctx.borrow().as_ref() {
            return Some(CFRetained::clone(ctx));
        }
        let space = CGColorSpace::new_device_rgb()?;
        let bitmap_info = objc2_core_graphics::CGImageAlphaInfo::PremultipliedLast.0
            | objc2_core_graphics::CGImageByteOrderInfo::Order32Big.0;
        let ctx = unsafe {
            CGBitmapContextCreate(
                std::ptr::null_mut(),
                side,
                side,
                8,
                side * 4,
                Some(&space),
                bitmap_info,
            )
        }?;
        *self.ivars().mag_ctx.borrow_mut() = Some(ctx.clone());
        Some(ctx)
    }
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

fn label_background() -> Retained<CALayer> {
    let layer = CALayer::new();
    layer.setCornerRadius(4.0);
    layer.setBackgroundColor(Some(&CGColor::new_generic_rgb(0.08, 0.09, 0.11, 0.92)));
    layer.setHidden(true);
    layer
}

fn label_text(scale: f64) -> Retained<CATextLayer> {
    let layer = CATextLayer::new();
    layer.setContentsScale(scale);
    layer.setFontSize(11.0);
    layer.setForegroundColor(Some(&CGColor::new_generic_rgb(1.0, 1.0, 1.0, 0.96)));
    layer.setAlignmentMode(unsafe { kCAAlignmentLeft });
    layer.setTruncationMode(unsafe { kCATruncationEnd });
    layer.setWrapped(false);
    layer.setHidden(true);
    layer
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
    let width = (value.chars().count() as f64 * 7.0 + 14.0).min(view_w - 16.0);
    let mut y = rect.y - LABEL_H - 4.0;
    if y < 4.0 {
        y = rect.y + 4.0;
    }
    let x = rect.x.clamp(4.0, (view_w - width - 4.0).max(4.0));
    let top_left = Rect::new(x, y, width, LABEL_H);
    bg.setFrame(flip(top_left, view_h));
    bg.setHidden(false);
    bg.setContentsScale(scale);
    text.setFrame(CGRect::new(
        CGPoint::new(x + 7.0, view_h - y - LABEL_H + 4.0),
        CGSize::new(width - 14.0, LABEL_H - 6.0),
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

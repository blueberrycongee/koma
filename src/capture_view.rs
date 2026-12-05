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
    rc::Rc,
    time::Duration,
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
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColor, CGColorSpace, CGContext, CGImage,
    CGMutablePath, CGPath,
};
use objc2_quartz_core::{
    CALayer, CAShapeLayer, CATextLayer, kCAAlignmentLeft, kCAFillRuleEvenOdd, kCAFilterNearest,
    kCAGravityResize, kCALineCapRound, kCALineJoinRound, kCATruncationEnd,
};

use crate::{
    annotations::{Shape, ViewTransform},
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
    shade: Retained<CAShapeLayer>,
    hover: Retained<CAShapeLayer>,
    border: Retained<CAShapeLayer>,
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
    // --- M2: annotation layers -----------------------------------------
    /// Container for the committed shapes and the live draft. Previews are
    /// `CAShapeLayer`s over the frozen frame plus, for text and mosaic, one
    /// small bitmap layer — never a re-rasterized screen.
    anno_root: Retained<CALayer>,
    anno_layers: RefCell<Vec<Retained<CALayer>>>,
    draft_layers: RefCell<Vec<Retained<CALayer>>>,
    /// The committed-shape revision and selection the layers were built
    /// for; the draft version the draft layers were built for.
    anno_revision: Cell<u64>,
    anno_selection: Cell<Option<Rect>>,
    draft_built: Cell<u64>,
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
            log::debug!("view: mouseMoved ({:.0}, {:.0})", global.x, global.y);
            self.ivars().session.mouse_moved(global, shift, option);
            self.update_cursor(global);
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, _event: &NSEvent) {}

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            log::debug!("view: mouseExited");
            self.ivars().session.state.borrow_mut().magnifier = false;
            self.ivars().session.refresh();
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let global = self.global_point(event);
            log::debug!("view: mouseDown at ({:.0}, {:.0}) clicks {}", global.x, global.y, event.clickCount());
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
            log::debug!("view: mouseDragged to ({:.0}, {:.0})", global.x, global.y);
            let flags = event.modifierFlags();
            self.ivars().session.mouse_dragged(
                global,
                flags.contains(NSEventModifierFlags::Shift),
                flags.contains(NSEventModifierFlags::Option),
            );
            let dragging = !matches!(self.ivars().session.state.borrow().drag, Drag::None);
            if dragging {
                NSCursor::closedHandCursor().set();
            }
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            let global = self.global_point(event);
            log::debug!("view: mouseUp at ({:.0}, {:.0})", global.x, global.y);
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
        let shade = CAShapeLayer::new();
        shade.setFillColor(Some(&shade_color));
        shade.setFillRule(unsafe { kCAFillRuleEvenOdd });
        let hover = CAShapeLayer::new();
        hover.setFillColor(None);
        hover.setStrokeColor(Some(&blue));
        hover.setLineWidth(1.5);
        hover.setHidden(true);
        let border = CAShapeLayer::new();
        border.setFillColor(None);
        border.setStrokeColor(Some(&blue));
        border.setLineWidth(1.0);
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

        let anno_root = CALayer::new();
        root.addSublayer(&anno_root);
        root.addSublayer(&shade);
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
        mag.addSublayer(&mag_text);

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
            anno_root,
            anno_layers: RefCell::new(Vec::new()),
            draft_layers: RefCell::new(Vec::new()),
            anno_revision: Cell::new(u64::MAX),
            anno_selection: Cell::new(None),
            draft_built: Cell::new(u64::MAX),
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
        let state = ivars.session.state.borrow();
        let size = self.bounds().size;
        let (vw, vh) = (size.width, size.height);
        if vw <= 0.0 || vh <= 0.0 {
            return;
        }
        let scale = ivars.display.scale;
        ivars
            .root
            .setFrame(CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(vw, vh)));
        ivars.root.setContentsScale(scale);
        let image = state.images.get(&ivars.display.id);
        if let Some(image) = image {
            // SAFETY: CGImage is a CF object and CALayer.contents accepts
            // one; the layer retains it after this call.
            let raw = CFRetained::as_ptr(image).as_ptr();
            let object: &AnyObject = unsafe { &*(raw as *const AnyObject) };
            unsafe {
                ivars.root.setContents(Some(object));
            }
            ivars.root.setContentsGravity(unsafe { kCAGravityResize });
            ivars.root.setContentsScale(scale);
        }

        self.sync_annotations(&state, image.map(|image| &**image));

        let selection = state.selection;
        let sel_local = selection.and_then(|s| ivars.display.local_part(s));
        let hover_local = state.hover.and_then(|s| ivars.display.local_part(s));

        // Dimming: the whole screen minus the selection.
        let shade_path = CGMutablePath::new();
        let full = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(vw, vh));
        unsafe {
            CGMutablePath::add_rect(Some(&shade_path), std::ptr::null(), full);
        }
        if let Some(local) = sel_local {
            unsafe {
                CGMutablePath::add_rect(Some(&shade_path), std::ptr::null(), flip(local, vh));
            }
        }
        let shade_path = unsafe { CFRetained::cast_unchecked::<CGPath>(shade_path) };
        ivars.shade.setPath(Some(&shade_path));
        ivars.shade.setFrame(full);

        // Window hover outline.
        if let Some(local) = hover_local.filter(|_| selection.is_none()) {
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
            );
        } else {
            ivars.hover.setHidden(true);
            ivars.hover_bg.setHidden(true);
            ivars.hover_text.setHidden(true);
        }

        // Selection border and handles.
        if let Some(local) = sel_local {
            let path = CGMutablePath::new();
            unsafe {
                CGMutablePath::add_rect(Some(&path), std::ptr::null(), flip(local, vh));
            }
            let path = unsafe { CFRetained::cast_unchecked::<CGPath>(path) };
            ivars.border.setPath(Some(&path));
            ivars.border.setFrame(full);
            ivars.border.setHidden(false);
            let owns = selection
                .map(|s| ivars.display.contains(s.center()))
                .unwrap_or(false);
            for (i, h) in ivars.handles.iter().enumerate() {
                if owns {
                    let handle = Handle::ALL[i];
                    let c = handle.center(local);
                    let top_left = Rect::new(
                        c.x - HANDLE_SIZE / 2.0,
                        c.y - HANDLE_SIZE / 2.0,
                        HANDLE_SIZE,
                        HANDLE_SIZE,
                    );
                    h.setFrame(flip(top_left, vh));
                    h.setHidden(false);
                } else {
                    h.setHidden(true);
                }
            }
            if owns {
                let label = format!(
                    "{} × {}",
                    (local.w * scale).round() as i64,
                    (local.h * scale).round() as i64
                );
                place_label(&ivars.sel_bg, &ivars.sel_text, local, vh, vw, scale, &label);
            } else {
                ivars.sel_bg.setHidden(true);
                ivars.sel_text.setHidden(true);
            }
        } else {
            ivars.border.setHidden(true);
            for h in &ivars.handles {
                h.setHidden(true);
            }
            ivars.sel_bg.setHidden(true);
            ivars.sel_text.setHidden(true);
        }

        // Crosshair while choosing.
        let pointer_local = ivars.display.to_local(state.last_pointer);
        let pointer_here = ivars.display.contains(state.last_pointer);
        if selection.is_none() && pointer_here && !state.toolbar_open {
            let x = pointer_local.x.round();
            let y = pointer_local.y.round();
            ivars
                .cross_v
                .setFrame(CGRect::new(CGPoint::new(x, 0.0), CGSize::new(1.0, vh)));
            ivars
                .cross_h
                .setFrame(CGRect::new(CGPoint::new(0.0, vh - y), CGSize::new(vw, 1.0)));
            ivars.cross_v.setHidden(false);
            ivars.cross_h.setHidden(false);
        } else {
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
                log::debug!("view: magnifier hidden");
            }
            ivars.mag.setHidden(true);
            return;
        }
        if !ivars.mag_visible.replace(true) {
            log::debug!("view: magnifier shown");
        }
        let Some(image) = state.images.get(&ivars.display.id) else {
            ivars.mag.setHidden(true);
            return;
        };
        let Some((px, py)) = ivars.display.pixel_at(state.last_pointer) else {
            ivars.mag.setHidden(true);
            return;
        };
        let image_w = CGImage::width(Some(image)) as u32;
        let image_h = CGImage::height(Some(image)) as u32;
        let scale = ivars.display.scale;
        let pixel = (ZOOM * scale).round().max(1.0);
        let grid = SAMPLE as f64 * pixel;
        let origin = magnifier_origin(pointer_local, (size.width, size.height), MAG_SIZE, 18.0);
        ivars.mag.setFrame(CGRect::new(
            CGPoint::new(origin.x, size.height - origin.y - MAG_SIZE.1),
            CGSize::new(MAG_SIZE.0, MAG_SIZE.1),
        ));
        ivars.mag.setHidden(false);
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

        let ctx = self.magnifier_context(grid as usize);
        let Some(ctx) = ctx else {
            ivars.mag.setHidden(true);
            return;
        };
        let (sx, sy, sw, sh) = magnifier_sample((px, py), SAMPLE, image_w, image_h);
        let center_offset = (SAMPLE / 2) as i64;
        let ox = sx as i64 - (px as i64 - center_offset);
        let oy = sy as i64 - (py as i64 - center_offset);
        let full = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(grid, grid));
        // SAFETY: the context is our own bitmap context; drawing a crop of
        // the frozen frame and then grid lines does not mutate the frame.
        {
            CGContext::clear_rect(Some(&ctx), full);
            let dark = CGColor::new_generic_rgb(0.06, 0.07, 0.09, 1.0);
            CGContext::set_fill_color_with_color(Some(&ctx), Some(&dark));
            CGContext::fill_rect(Some(&ctx), full);
            let rect = CGRect::new(
                CGPoint::new(sx as f64, sy as f64),
                CGSize::new(sw as f64, sh as f64),
            );
            if let Some(cropped) = CGImage::with_image_in_rect(Some(image), rect) {
                let dest = CGRect::new(
                    CGPoint::new(ox as f64 * pixel, grid - (oy as f64 + sh as f64) * pixel),
                    CGSize::new(sw as f64 * pixel, sh as f64 * pixel),
                );
                CGContext::set_interpolation_quality(
                    Some(&ctx),
                    objc2_core_graphics::CGInterpolationQuality::None,
                );
                CGContext::draw_image(Some(&ctx), dest, Some(&cropped));
            }
            CGContext::set_should_antialias(Some(&ctx), false);
            CGContext::set_line_width(Some(&ctx), 1.0);
            let grid_color = CGColor::new_generic_rgb(1.0, 1.0, 1.0, 0.13);
            CGContext::set_stroke_color_with_color(Some(&ctx), Some(&grid_color));
            for i in 0..=SAMPLE {
                let p = i as f64 * pixel;
                CGContext::move_to_point(Some(&ctx), p, 0.0);
                CGContext::add_line_to_point(Some(&ctx), p, grid);
                CGContext::stroke_path(Some(&ctx));
                CGContext::move_to_point(Some(&ctx), 0.0, p);
                CGContext::add_line_to_point(Some(&ctx), grid, p);
                CGContext::stroke_path(Some(&ctx));
            }
            // Center pixel: a blue outline and crosshair.
            let (cx, cy) = (center_offset as f64, center_offset as f64);
            let cell = CGRect::new(
                CGPoint::new(cx * pixel, grid - (cy + 1.0) * pixel),
                CGSize::new(pixel, pixel),
            );
            let blue = CGColor::new_generic_rgb(0.16, 0.62, 1.0, 1.0);
            CGContext::set_stroke_color_with_color(Some(&ctx), Some(&blue));
            CGContext::stroke_rect_with_width(Some(&ctx), cell, 1.5);
            CGContext::move_to_point(Some(&ctx), cell.origin.x, cell.origin.y + pixel / 2.0);
            CGContext::add_line_to_point(
                Some(&ctx),
                cell.origin.x + pixel,
                cell.origin.y + pixel / 2.0,
            );
            CGContext::move_to_point(Some(&ctx), cell.origin.x + pixel / 2.0, cell.origin.y);
            CGContext::add_line_to_point(
                Some(&ctx),
                cell.origin.x + pixel / 2.0,
                cell.origin.y + pixel,
            );
            CGContext::stroke_path(Some(&ctx));
        }
        if let Some(img) = CGBitmapContextCreateImage(Some(&ctx)) {
            let raw = CFRetained::as_ptr(&img).as_ptr();
            let object: &AnyObject = unsafe { &*(raw as *const AnyObject) };
            unsafe {
                ivars.mag_image.setContents(Some(object));
            }
            ivars
                .mag_image
                .setContentsGravity(unsafe { kCAGravityResize });
            ivars
                .mag_image
                .setMagnificationFilter(unsafe { kCAFilterNearest });
            ivars
                .mag_image
                .setMinificationFilter(unsafe { kCAFilterNearest });
        }
        let (r, g, b) = crate::sc::sample_pixel(image, px, py);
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
        ivars.mag_text.set_text(&text);
        ivars.mag_text.setWrapped(true);
        ivars.mag_text.setHidden(false);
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
        ivars.anno_root.setFrame(CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(size.width, size.height),
        ));
        let selection = state.selection;
        let changed =
            ivars.anno_revision.get() != state.revision || ivars.anno_selection.get() != selection;
        if changed {
            for layer in ivars.anno_layers.borrow_mut().drain(..) {
                layer.removeFromSuperlayer();
            }
            let mut built = Vec::new();
            if let Some(selection) = selection {
                let origin = Point::new(
                    selection.x - ivars.display.frame.x,
                    selection.y - ivars.display.frame.y,
                );
                let transform = ViewTransform::layer(size.height, origin);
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
                ivars.anno_root.addSublayer(layer);
            }
            *ivars.anno_layers.borrow_mut() = built;
            ivars.anno_revision.set(state.revision);
            ivars.anno_selection.set(selection);
            ivars.draft_built.set(u64::MAX);
        }
        if ivars.draft_built.get() != state.draft_version {
            for layer in ivars.draft_layers.borrow_mut().drain(..) {
                layer.removeFromSuperlayer();
            }
            let mut built = Vec::new();
            if let (Some(selection), Some(draft)) = (selection, state.draft.as_ref()) {
                let origin = Point::new(
                    selection.x - ivars.display.frame.x,
                    selection.y - ivars.display.frame.y,
                );
                let transform = ViewTransform::layer(size.height, origin);
                built.extend(shape_layers(
                    draft,
                    &transform,
                    selection,
                    &ivars.display,
                    image,
                    (size.width, size.height),
                ));
            }
            for layer in &built {
                ivars.anno_root.addSublayer(layer);
            }
            *ivars.draft_layers.borrow_mut() = built;
            ivars.draft_built.set(state.draft_version);
        }
    }

    fn magnifier_context(&self, side: usize) -> Option<CFRetained<CGContext>> {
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
            let frame = transform.rect(rect);
            layer.setFrame(CGRect::new(
                CGPoint::new(frame.x, frame.y),
                CGSize::new(frame.w, frame.h),
            ));
            // SAFETY: the layer retains its contents; the bitmap is alive.
            let raw = CFRetained::as_ptr(&text_image.image).as_ptr();
            let object: &AnyObject = unsafe { &*(raw as *const AnyObject) };
            unsafe { layer.setContents(Some(object)) };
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
            let frame = transform.rect(mosaic.rect);
            layer.setFrame(CGRect::new(
                CGPoint::new(frame.x, frame.y),
                CGSize::new(frame.w, frame.h),
            ));
            // SAFETY: the layer retains its contents; the bitmap is alive.
            let raw = CFRetained::as_ptr(&mosaic.image).as_ptr();
            let object: &AnyObject = unsafe { &*(raw as *const AnyObject) };
            unsafe { layer.setContents(Some(object)) };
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
            shape_layer.setFrame(CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(view.0, view.1),
            ));
            shape_layer.setPath(Some(&path));
            shape_layer.setContentsScale(display.scale);
            match paint {
                crate::annotations::Paint::Stroke { width, color } => {
                    let cg = color.cg();
                    shape_layer.setFillColor(None);
                    shape_layer.setStrokeColor(Some(&cg));
                    shape_layer.setLineWidth(width);
                    shape_layer.setLineCap(unsafe { kCALineCapRound });
                    shape_layer.setLineJoin(unsafe { kCALineJoinRound });
                }
                crate::annotations::Paint::Fill { color } => {
                    let cg = color.cg();
                    shape_layer.setFillColor(Some(&cg));
                    shape_layer.setStrokeColor(None);
                }
            }
            out.push(Retained::into_super(shape_layer));
        }
    }
    out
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
    text.set_text(value);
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

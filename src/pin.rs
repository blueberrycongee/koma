//! `koma --pin <png> --x <x> --y <y> --w <w> --h <h>`: one floating
//! screenshot, pinned where the selection was.
//!
//! A pin is its **own** short-lived process (the M1 plan had all pins share
//! one `--pins` helper; M2 supersedes that, see `docs/architecture.md` §9):
//!
//! - the capture helper writes the composed selection to a temp PNG, spawns
//!   `koma --pin …` and exits, so the frozen full-screen frame, the overlay
//!   and the NSH engine are gone the moment the pin appears;
//! - the pin process is plain AppKit — no NSH engine, no JS, no overlay —
//!   just one `NSPanel`, one `CGImage` and a `CALayer` tree, so several
//!   pins cost a few MiB each instead of a whole capture helper each;
//! - the temp PNG is deleted as soon as the bitmap is decoded, and closing
//!   the panel terminates the process: zero residue.
//!
//! Interaction is WeChat's: drag anywhere, scroll/pinch to zoom around the
//! cursor (20 %–400 %), a short-lived percentage badge, `⌘C`/`⌘S`/`⌘0`/`Esc`
//! and a native context menu with copy, save, temp-path, local OCR,
//! opacity and close.

use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
};

use nsh_platform_macos::objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, ProtocolObject, Sel},
    sel,
};
use nsh_platform_macos::objc2_app_kit::{
    NSAutoresizingMaskOptions, NSBackingStoreType, NSColor, NSCursor, NSEvent,
    NSEventModifierFlags, NSMenu, NSMenuItem, NSPanel, NSStatusWindowLevel, NSView,
    NSWindowCollectionBehavior, NSWindowDelegate, NSWindowStyleMask,
};
use nsh_platform_macos::objc2_foundation::{
    NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSTimer,
};
use objc2_core_foundation::{CFRetained, CFURL, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGColor, CGImage};
use objc2_image_io::CGImageSource;
use objc2_quartz_core::{
    CALayer, CATextLayer, kCAAlignmentCenter, kCAFilterLinear, kCAFilterNearest, kCAGravityResize,
};

use crate::ca::{NoAnimations, disable_implicit_actions, set_layer_image};
use crate::geometry::{
    PIN_MAX_SCALE, PIN_MIN_SCALE, Point, Rect, keep_visible, pin_scroll_scale, pin_zoom,
};
use crate::{ocr_app, output, screens};

/// How long the zoom/action badge stays visible.
const BADGE_SECONDS: f64 = 0.9;
const BADGE_HEIGHT: f64 = 22.0;
/// Narrow badges ("125%", "已复制") share the compact zoom pill's width;
/// a longer confirmation grows it instead of clipping ("已复制路径").
const BADGE_MIN_WIDTH: f64 = 62.0;
/// The hairline rim on the pin's rounded corner: a pale line that separates
/// the bitmap from whatever is behind it without boxing it in.
const BORDER_ALPHA: f64 = 0.14;
/// 50 % is translucent enough to see through, still readable.
const TRANSLUCENT_ALPHA: f64 = 0.55;

thread_local! {
    /// The one pin of this process.
    static PIN: RefCell<Option<Rc<Pin>>> = const { RefCell::new(None) };
}

fn with_pin(f: impl FnOnce(&Rc<Pin>)) {
    let pin = PIN.with(|slot| slot.borrow().clone());
    if let Some(pin) = pin {
        f(&pin);
    }
}

/// Everything one pin owns. Dropped when the process exits.
struct Pin {
    panel: Retained<NSPanel>,
    view: Retained<PinView>,
    image: CFRetained<CGImage>,
    /// The 100 % frame in top-left global points.
    natural: Rect,
    /// The current frame in top-left global points.
    frame: Cell<Rect>,
    /// `frame.w / natural.w`, clamped to [0.2, 4.0].
    scale: Cell<f64>,
    /// AppKit flips y around the primary display's height.
    primary_height: f64,
    /// The screen bounds visible_bounds() returns. `NSScreen`/CoreGraphics
    /// enumeration is not free, so a drag/zoom does not repeat it; a click
    /// refreshes it in case the user moved the pin to another display.
    visible: Cell<Rect>,
    /// Where the image came from, for the log line.
    source: PathBuf,
}

impl Pin {
    fn appkit_frame(&self, frame: Rect) -> NSRect {
        NSRect::new(
            NSPoint::new(frame.x, self.primary_height - frame.y - frame.h),
            NSSize::new(frame.w, frame.h),
        )
    }

    /// Moves/resizes the panel; `frame` is top-left global points.
    fn apply_frame(&self, frame: Rect) {
        // Re-enumerate only when the pin actually crosses a display; the
        // common drag/zoom path uses the cached bounds.
        if !self.visible_bounds().contains(frame.center()) {
            self.visible.set(screen_bounds_at(frame.center()));
        }
        let frame = keep_visible(frame, self.visible_bounds(), 60.0);
        self.frame.set(frame);
        // A layer-backed window does not need AppKit's synchronous display
        // pass: the layer commit that follows is the frame the user sees.
        self.panel.setFrame_display(self.appkit_frame(frame), false);
        self.view.refresh();
    }

    /// The screen the pin is on (its centre), in top-left global points.
    fn visible_bounds(&self) -> Rect {
        self.visible.get()
    }

    /// Re-enumerates the displays; called when a gesture starts and when a
    /// zoom anchor leaves the cached screen.
    fn refresh_bounds(&self) {
        self.visible
            .set(screen_bounds_at(self.frame.get().center()));
    }

    /// Zooms to `scale` keeping `anchor` (top-left global points) fixed.
    fn zoom_to(&self, scale: f64, anchor: Point) {
        if !self.visible_bounds().contains(anchor) {
            // The cursor is the zoom anchor; follow it to its display.
            self.visible.set(screen_bounds_at(anchor));
        }
        let (frame, scale) = pin_zoom(self.natural, self.frame.get(), anchor, scale);
        self.scale.set(scale);
        self.apply_frame(frame);
        self.view.show_badge(&format!("{:.0}%", scale * 100.0));
        log::debug!("pin: zoom {:.0}%", scale * 100.0);
    }

    fn reset_zoom(&self) {
        let (frame, scale) = pin_zoom(
            self.natural,
            self.frame.get(),
            self.frame.get().center(),
            1.0,
        );
        self.scale.set(scale);
        self.apply_frame(frame);
        self.view.show_badge("100%");
        log::info!("pin: reset to 100%");
    }

    fn copy(&self) {
        match output::copy_image(&self.image) {
            Ok(()) => {
                self.view.show_badge("已复制");
                log::info!("pin: copied to the clipboard");
            }
            Err(e) => log::warn!("pin: copy failed: {e}"),
        }
    }

    fn save(&self) {
        // `output::present_panel` puts the save dialog at
        // `NSStatusWindowLevel + 4`, above this pin's status level. Keep the
        // invariant explicit: should a future change ever raise the pin,
        // step it below the dialog for the duration of the modal instead
        // of letting it bury the save box.
        let save_level = NSStatusWindowLevel + 4;
        let previous_level = self.panel.level();
        if previous_level >= save_level {
            self.panel.setLevel(save_level - 1);
        }
        let name = output::default_name();
        let saved = output::save_panel(&self.image, &name);
        if previous_level >= save_level {
            self.panel.setLevel(previous_level);
        }
        // The modal dialog took key status; give the pin its keyboard
        // shortcuts (⌘C/⌘S/⌘0/Esc) back without a second click.
        self.panel.makeKeyWindow();
        self.panel.makeFirstResponder(Some(&*self.view));
        match saved {
            Some(path) => log::info!("pin: saved to {}", path.display()),
            None => log::info!("pin: save cancelled"),
        }
    }

    fn temp_path(&self) {
        match output::temp_png(&self.image) {
            Ok(path) => {
                self.view.show_badge("已复制路径");
                log::info!("pin: wrote {} and copied its path", path.display());
            }
            Err(e) => log::warn!("pin: temp file failed: {e}"),
        }
    }

    /// Hands the bitmap to a short-lived OCR helper and keeps the pin.
    fn ocr(&self) {
        match ocr_app::spawn_for_image(&self.image, "pin") {
            Ok(child) => log::info!("pin: spawned OCR helper (pid {})", child.id()),
            Err(e) => log::warn!("pin: cannot spawn the OCR helper: {e}"),
        }
    }

    fn toggle_opacity(&self) {
        let alpha = self.panel.alphaValue();
        let next = if alpha < 0.99 { 1.0 } else { TRANSLUCENT_ALPHA };
        self.panel.setAlphaValue(next);
        self.view.show_badge(&format!("{:.0}%", next * 100.0));
        log::info!("pin: opacity {:.0}%", next * 100.0);
    }

    fn close(&self) {
        log::info!("pin: closing; the process exits");
        self.panel.close();
    }
}

struct PinViewIvars {
    root: Retained<CALayer>,
    badge: Retained<CATextLayer>,
    badge_bg: Retained<CALayer>,
    badge_timer: RefCell<Option<Retained<NSTimer>>>,
    badge_text: RefCell<String>,
    /// The badge's current width; grows for longer confirmations.
    badge_width: Cell<f64>,
    drag: Cell<Option<(Rect, Point)>>,
    primary_height: Cell<f64>,
    /// The image pointed at by `root.contents` and the last laid-out size:
    /// dragging the panel must not re-submit the bitmap or the badge frames.
    image: Cell<usize>,
    root_size: Cell<(f64, f64)>,
    scale_cached: Cell<f64>,
    nearest: Cell<Option<bool>>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = PinViewIvars]
    #[name = "KomaPinView"]
    struct PinView;

    unsafe impl NSObjectProtocol for PinView {}

    impl PinView {
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(becomeFirstResponder))]
        fn become_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(setFrameSize:))]
        fn set_frame_size(&self, size: NSSize) {
            // SAFETY: NSView's own implementation, on the main thread.
            let _: () = unsafe { msg_send![super(self), setFrameSize: size] };
            self.refresh();
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, _event: &NSEvent) {
            let pin = self.pin();
            // A gesture starts here: refresh the cached screen so a pin
            // dragged to another display is kept visible on the right one.
            pin.refresh_bounds();
            self.ivars()
                .drag
                .set(Some((pin.frame.get(), self.screen_point())));
            // A non-activating panel becomes key on click without stealing
            // the user's frontmost app; then ⌘C/⌘S/⌘0/Esc work here.
            if let Some(window) = self.window() {
                window.makeKeyWindow();
                window.makeFirstResponder(Some(self));
            }
            NSCursor::closedHandCursor().set();
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, _event: &NSEvent) {
            let Some((start, anchor)) = self.ivars().drag.get() else {
                return;
            };
            let now = self.screen_point();
            let frame = Rect::new(
                start.x + (now.x - anchor.x),
                start.y + (now.y - anchor.y),
                start.w,
                start.h,
            );
            self.pin().apply_frame(frame);
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, _event: &NSEvent) {
            self.ivars().drag.set(None);
            NSCursor::openHandCursor().set();
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            let delta = event.scrollingDeltaY();
            if delta == 0.0 {
                return;
            }
            let pin = self.pin();
            let scale = pin_scroll_scale(
                pin.scale.get(),
                delta as f64,
                event.hasPreciseScrollingDeltas(),
            );
            pin.zoom_to(scale, self.screen_point());
        }

        #[unsafe(method(magnifyWithEvent:))]
        fn magnify_with_event(&self, event: &NSEvent) {
            let pin = self.pin();
            let factor = 1.0 + event.magnification() as f64;
            pin.zoom_to(pin.scale.get() * factor, self.screen_point());
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, event: &NSEvent) {
            self.show_menu(event);
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let cmd = event
                .modifierFlags()
                .contains(NSEventModifierFlags::Command);
            let pin = self.pin();
            // Esc anywhere; the rest with Command held (`keyCode` 53 is Esc,
            // 8 = C, 1 = S, 29 = 0, 13 = W).
            match event.keyCode() {
                53 => pin.close(),
                8 if cmd => pin.copy(),
                1 if cmd => pin.save(),
                29 if cmd => pin.reset_zoom(),
                13 if cmd => pin.close(),
                _ => {}
            }
        }

        #[unsafe(method(hideBadge:))]
        fn hide_badge(&self, _timer: Option<&NSTimer>) {
            let _no_animations = NoAnimations::new();
            self.ivars().badge.setHidden(true);
            self.ivars().badge_bg.setHidden(true);
            self.ivars().badge_timer.replace(None);
        }

        #[unsafe(method(autoClose:))]
        fn auto_close(&self, _timer: Option<&NSTimer>) {
            self.pin().close();
        }
    }
);

impl PinView {
    fn new(size: (f64, f64), scale: f64, primary_height: f64) -> Retained<PinView> {
        let mtm = MainThreadMarker::new().expect("the pin view is made on the main thread");
        let root = CALayer::new();
        root.setContentsScale(scale);
        // A restrained 6 pt corner and a half-point rim, like a floating
        // macOS card: the native panel shadow does the lifting.
        root.setCornerRadius(6.0);
        root.setBorderWidth(0.5);
        let border = CGColor::new_generic_rgb(0.0, 0.0, 0.0, BORDER_ALPHA);
        root.setBorderColor(Some(&border));
        root.setMasksToBounds(true);
        root.setContentsGravity(unsafe { kCAGravityResize });
        // The zoom readout is the same frosted capsule as the capture
        // overlay's size pill, so the two surfaces read as one product.
        let badge_bg = CALayer::new();
        badge_bg.setBackgroundColor(Some(&CGColor::new_generic_rgb(
            248.0 / 255.0,
            249.0 / 255.0,
            251.0 / 255.0,
            0.92,
        )));
        badge_bg.setBorderColor(Some(&CGColor::new_generic_rgb(0.0, 0.0, 0.0, 0.09)));
        badge_bg.setBorderWidth(0.5);
        badge_bg.setCornerRadius(BADGE_HEIGHT / 2.0);
        badge_bg.setHidden(true);
        let badge = CATextLayer::new();
        badge.setFontSize(11.0);
        badge.setForegroundColor(Some(&CGColor::new_generic_rgb(
            38.0 / 255.0,
            40.0 / 255.0,
            46.0 / 255.0,
            1.0,
        )));
        badge.setAlignmentMode(unsafe { kCAAlignmentCenter });
        badge.setContentsScale(scale);
        badge.setHidden(true);
        root.addSublayer(&badge_bg);
        root.addSublayer(&badge);
        disable_implicit_actions(&root);
        disable_implicit_actions(&badge_bg);
        disable_implicit_actions(&badge);

        let ivars = PinViewIvars {
            root,
            badge,
            badge_bg,
            badge_timer: RefCell::new(None),
            badge_text: RefCell::new(String::new()),
            badge_width: Cell::new(0.0),
            drag: Cell::new(None),
            primary_height: Cell::new(primary_height),
            image: Cell::new(0),
            root_size: Cell::new((0.0, 0.0)),
            scale_cached: Cell::new(0.0),
            nearest: Cell::new(None),
        };
        let view = Self::alloc(mtm).set_ivars(ivars);
        // SAFETY: NSView's designated initializer on the main thread.
        let view: Retained<PinView> = unsafe {
            msg_send![
                super(view),
                initWithFrame: NSRect::new(
                    NSPoint::new(0.0, 0.0),
                    NSSize::new(size.0.max(1.0), size.1.max(1.0)),
                )
            ]
        };
        view.setLayer(Some(&view.ivars().root));
        view.setWantsLayer(true);
        view.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        view
    }

    fn pin(&self) -> Rc<Pin> {
        PIN.with(|slot| slot.borrow().clone())
            .expect("a pin view only exists inside a pin")
    }

    /// The pointer in top-left global points (`NSEvent.mouseLocation` is
    /// AppKit global, bottom-left origin).
    fn screen_point(&self) -> Point {
        let p = NSEvent::mouseLocation();
        Point::new(p.x, self.ivars().primary_height.get() - p.y)
    }

    /// Points the layer tree at the pin's bitmap and lays the badge out.
    fn refresh(&self) {
        let Some(pin) = PIN.with(|slot| slot.borrow().clone()) else {
            return;
        };
        let ivars = self.ivars();
        let _no_animations = NoAnimations::new();
        let bounds = self.bounds().size;
        let size = (bounds.width, bounds.height);
        let scale = pin.panel.backingScaleFactor();
        let resized = ivars.root_size.get() != size;
        if resized {
            ivars.root.setFrame(CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(size.0, size.1),
            ));
            ivars.root_size.set(size);
        }
        if ivars.scale_cached.get() != scale {
            ivars.root.setContentsScale(scale);
            ivars.badge.setContentsScale(scale);
            ivars.scale_cached.set(scale);
        }
        let pointer = CFRetained::as_ptr(&pin.image).as_ptr() as usize;
        if ivars.image.get() != pointer {
            // The pin's bitmap is submitted once; dragging or zooming the
            // same image must not re-upload it every frame.
            set_layer_image(&ivars.root, &pin.image);
            ivars.image.set(pointer);
        }
        let nearest = (pin.scale.get() - 1.0).abs() < 0.001;
        if ivars.nearest.get() != Some(nearest) {
            let filter = if nearest {
                unsafe { kCAFilterNearest }
            } else {
                unsafe { kCAFilterLinear }
            };
            ivars.root.setMagnificationFilter(filter);
            ivars.nearest.set(Some(nearest));
        }
        // The badge sits in the top-right corner, inside the image. Its
        // width follows the text ("已复制路径" is wider than a zoom
        // percentage), so it is laid out both on resize and on every new
        // message.
        if resized || ivars.badge_width.get() == 0.0 {
            self.layout_badge(ivars.badge_width.get().max(BADGE_MIN_WIDTH));
        }
    }

    /// Places the badge capsule in the view's top-right corner, `width`
    /// wide, clamped so it never leaves the image.
    fn layout_badge(&self, width: f64) {
        let ivars = self.ivars();
        let bounds = self.bounds().size;
        let width = width.min((bounds.width - 16.0).max(BADGE_MIN_WIDTH));
        let _no_animations = NoAnimations::new();
        let x = (bounds.width - width - 8.0).max(0.0);
        let y = (bounds.height - BADGE_HEIGHT - 8.0).max(0.0);
        ivars.badge_bg.setFrame(CGRect::new(
            CGPoint::new(x, y),
            CGSize::new(width, BADGE_HEIGHT),
        ));
        ivars.badge.setFrame(CGRect::new(
            CGPoint::new(x, y + 4.0),
            CGSize::new(width, 14.0),
        ));
        ivars.badge_width.set(width);
    }

    /// Shows "125%" (or "已复制") for a moment, then hides it.
    fn show_badge(&self, text: &str) {
        let ivars = self.ivars();
        let _no_animations = NoAnimations::new();
        self.layout_badge(badge_width(text));
        ivars.badge_bg.setHidden(false);
        ivars.badge.setHidden(false);
        // Re-setting the same percentage restarts CoreText for nothing;
        // trackpad zoom sends dozens of events per gesture.
        if *ivars.badge_text.borrow() != text {
            let string = NSString::from_str(text);
            // SAFETY: CATextLayer accepts an NSString and retains it.
            unsafe {
                ivars
                    .badge
                    .setString(Some(AsRef::<AnyObject>::as_ref(&*string)))
            };
            *ivars.badge_text.borrow_mut() = text.to_owned();
        }
        if let Some(timer) = ivars.badge_timer.borrow_mut().take() {
            timer.invalidate();
        }
        // SAFETY: the view answers `hideBadge:`; the run loop retains the
        // timer and the view outlives it.
        let timer = unsafe {
            NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                BADGE_SECONDS,
                self,
                sel!(hideBadge:),
                None,
                false,
            )
        };
        ivars.badge_timer.replace(Some(timer));
    }

    fn show_menu(&self, event: &NSEvent) {
        let Some(pin) = PIN.with(|slot| slot.borrow().clone()) else {
            return;
        };
        let mtm = MainThreadMarker::new().expect("main thread");
        let target = MenuTarget::new(mtm);
        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("koma pin"));
        menu.setAutoenablesItems(false);
        let opacity = if pin.panel.alphaValue() < 0.99 {
            "恢复不透明"
        } else {
            "半透明显示"
        };
        // Three groups, in the order the user reaches for them: what the
        // picture goes into, how it is shown, and the way out.
        let items: [(&str, &str, Sel); 7] = [
            ("复制图片", "c", sel!(copyPin:)),
            ("存储为…", "s", sel!(savePin:)),
            ("复制文件路径", "", sel!(tempPin:)),
            ("识别文字", "", sel!(ocrPin:)),
            ("实际大小", "0", sel!(resetPin:)),
            (opacity, "", sel!(opacityPin:)),
            ("关闭贴图", "\u{1b}", sel!(closePin:)),
        ];
        for (title, key, action) in items {
            // SAFETY: AppKit's item initializer; the target answers every
            // action and outlives the menu (this function returns after the
            // menu has been dismissed).
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &NSString::from_str(title),
                    Some(action),
                    &NSString::from_str(key),
                )
            };
            item.setEnabled(true);
            // Key equivalents default to Command; Esc is the exception, so
            // the menu shows a plain "esc" next to 关闭贴图.
            if key == "\u{1b}" {
                item.setKeyEquivalentModifierMask(NSEventModifierFlags::empty());
            }
            // SAFETY: as above.
            unsafe { item.setTarget(Some(&*target as &AnyObject)) };
            menu.addItem(&item);
            if action == sel!(ocrPin:) || action == sel!(opacityPin:) {
                menu.addItem(&NSMenuItem::separatorItem(mtm));
            }
        }
        let location = self.convertPoint_fromView(event.locationInWindow(), None);
        menu.popUpMenuPositioningItem_atLocation_inView(None, location, Some(self));
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ()]
    #[name = "KomaPinMenuTarget"]
    struct MenuTarget;

    unsafe impl NSObjectProtocol for MenuTarget {}

    impl MenuTarget {
        #[unsafe(method(copyPin:))]
        fn copy_pin(&self, _sender: Option<&NSMenuItem>) {
            with_pin(|pin| pin.copy());
        }

        #[unsafe(method(savePin:))]
        fn save_pin(&self, _sender: Option<&NSMenuItem>) {
            with_pin(|pin| pin.save());
        }

        #[unsafe(method(tempPin:))]
        fn temp_pin(&self, _sender: Option<&NSMenuItem>) {
            with_pin(|pin| pin.temp_path());
        }

        #[unsafe(method(ocrPin:))]
        fn ocr_pin(&self, _sender: Option<&NSMenuItem>) {
            with_pin(|pin| pin.ocr());
        }

        #[unsafe(method(resetPin:))]
        fn reset_pin(&self, _sender: Option<&NSMenuItem>) {
            with_pin(|pin| pin.reset_zoom());
        }

        #[unsafe(method(opacityPin:))]
        fn opacity_pin(&self, _sender: Option<&NSMenuItem>) {
            with_pin(|pin| pin.toggle_opacity());
        }

        #[unsafe(method(closePin:))]
        fn close_pin(&self, _sender: Option<&NSMenuItem>) {
            with_pin(|pin| pin.close());
        }
    }
);

impl MenuTarget {
    fn new(mtm: MainThreadMarker) -> Retained<MenuTarget> {
        // SAFETY: NSObject's initializer, on the main thread.
        unsafe { msg_send![super(MenuTarget::alloc(mtm).set_ivars(())), init] }
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ()]
    #[name = "KomaPinWindowDelegate"]
    struct WindowDelegate;

    unsafe impl NSObjectProtocol for WindowDelegate {}

    unsafe impl NSWindowDelegate for WindowDelegate {
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            log::info!("pin: window closed; quitting");
            let mtm = MainThreadMarker::new().expect("main thread");
            nsh_platform_macos::objc2_app_kit::NSApplication::sharedApplication(mtm)
                .terminate(None);
        }
    }
);

/// The parsed command line.
struct Args {
    path: PathBuf,
    frame: Rect,
    auto_close_ms: Option<u64>,
}

fn parse(argv: &[String]) -> Result<Args, String> {
    let mut path: Option<PathBuf> = None;
    let mut frame = Rect::new(0.0, 0.0, 0.0, 0.0);
    let mut auto_close_ms = None;
    let mut i = 0;
    while i < argv.len() {
        let name = argv[i].clone();
        let take = |i: &mut usize| -> Result<String, String> {
            *i += 1;
            argv.get(*i)
                .cloned()
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match argv[i].as_str() {
            "--pin" => path = Some(PathBuf::from(take(&mut i)?)),
            "--x" => frame.x = take(&mut i)?.parse().map_err(|_| "bad --x")?,
            "--y" => frame.y = take(&mut i)?.parse().map_err(|_| "bad --y")?,
            "--w" => frame.w = take(&mut i)?.parse().map_err(|_| "bad --w")?,
            "--h" => frame.h = take(&mut i)?.parse().map_err(|_| "bad --h")?,
            "--autoclose" => {
                auto_close_ms = Some(take(&mut i)?.parse().map_err(|_| "bad --autoclose")?)
            }
            _ => {}
        }
        i += 1;
    }
    let path = path.ok_or_else(|| "--pin needs an image path".to_owned())?;
    if frame.w < 1.0 || frame.h < 1.0 {
        return Err("--pin needs a positive --w/--h".to_owned());
    }
    Ok(Args {
        path,
        frame,
        auto_close_ms,
    })
}

/// Loads a PNG and immediately removes the hand-off file: the pin owns the
/// decoded bitmap, so nothing is left in the temp directory.
fn load_image(path: &std::path::Path) -> Result<CFRetained<CGImage>, String> {
    use objc2_core_foundation::{CFBoolean, CFDictionary, CFString};
    use objc2_image_io::kCGImageSourceShouldCacheImmediately;
    let url = CFURL::from_file_path(path).ok_or_else(|| format!("bad path {}", path.display()))?;
    // Force the decode *while the file exists*: ImageIO otherwise keeps a
    // lazy provider on the file, and the pin deletes that file so the layer
    // would draw nothing. `ShouldCacheImmediately` gives a fully decoded
    // image we own, so no second rasterization copy is needed.
    let options: CFRetained<CFDictionary<CFString, CFBoolean>> = CFDictionary::from_slices(
        &[unsafe { kCGImageSourceShouldCacheImmediately }],
        &[unsafe { objc2_core_foundation::kCFBooleanTrue }.expect("kCFBooleanTrue")],
    );
    // SAFETY: ImageIO's documented one-shot decode of a file URL with a
    // boolean option; the source is dropped at the end of this function.
    let image = unsafe {
        let source = CGImageSource::with_url(&url, None)
            .ok_or_else(|| format!("cannot read {}", path.display()))?;
        source
            .image_at_index(0, Some(options.as_ref()))
            .ok_or_else(|| format!("cannot decode {}", path.display()))?
    };
    let _ = std::fs::remove_file(path);
    Ok(image)
}

/// The panel's badge width for `text`: CJK glyphs are about 11 pt and
/// Latin ones 7 pt at this size, with a margin each side.
fn badge_width(text: &str) -> f64 {
    let content: f64 = text
        .chars()
        .map(|c| if c.is_ascii() { 7.0 } else { 11.0 })
        .sum();
    (content + 18.0).max(BADGE_MIN_WIDTH)
}

fn screen_bounds_at(point: Point) -> Rect {
    let set = screens::screen_set();
    set.screen_at(point)
        .map(|s| s.frame)
        .or_else(|| set.screens.first().map(|s| s.frame))
        .unwrap_or(Rect::new(0.0, 0.0, 1800.0, 1200.0))
}

/// Measures the live pin's drag and zoom paths: 200 real `apply_frame`
/// calls each (window frame + cached layer refresh), no synthetic layer
/// tree. Enabled with `KOMA_PIN_PERF=1`; used by the performance gate.
fn run_pin_perf(pin: &Pin) {
    let base = pin.frame.get();
    let mut drag = Vec::with_capacity(200);
    for i in 0..200 {
        let offset = i as f64 * 0.6;
        let frame = Rect::new(base.x + offset, base.y + offset * 0.5, base.w, base.h);
        let started = std::time::Instant::now();
        pin.apply_frame(frame);
        drag.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    pin.apply_frame(base);
    let original = pin.scale.get();
    let mut zoom = Vec::with_capacity(200);
    for i in 0..200 {
        let target = 0.6 + (i as f64 / 199.0) * 1.8;
        let started = std::time::Instant::now();
        let (frame, scale) = pin_zoom(
            pin.natural,
            pin.frame.get(),
            pin.frame.get().center(),
            target,
        );
        pin.scale.set(scale);
        pin.apply_frame(frame);
        zoom.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    pin.scale.set(original);
    pin.apply_frame(base);
    let (drag_median, drag_p99) = stats_ms(&mut drag);
    let (zoom_median, zoom_p99) = stats_ms(&mut zoom);
    log::info!("pin perf: drag median {drag_median:.3} ms   p99 {drag_p99:.3} ms");
    log::info!("pin perf: zoom median {zoom_median:.3} ms   p99 {zoom_p99:.3} ms");
    let ok = drag_median < 1.0 && zoom_median < 1.0 && drag_p99 < 8.3 && zoom_p99 < 8.3;
    if ok {
        log::info!(
            "pin perf: PASS (drag {drag_median:.3}/{drag_p99:.3} ms, zoom {zoom_median:.3}/{zoom_p99:.3} ms)"
        );
    } else {
        log::error!(
            "pin perf: FAIL (drag {drag_median:.3}/{drag_p99:.3} ms, zoom {zoom_median:.3}/{zoom_p99:.3} ms; budget 1.0 / 8.3 ms)"
        );
    }
    if !ok {
        std::process::exit(3);
    }
}

fn stats_ms(samples: &mut [f64]) -> (f64, f64) {
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median = samples[samples.len() / 2];
    let p99 = samples[((samples.len() as f64 * 0.99) as usize).min(samples.len() - 1)];
    (median, p99)
}

/// Runs the pin helper. Must be called on the main thread.
pub fn run_pin(argv: &[String]) -> std::process::ExitCode {
    let args = match parse(argv) {
        Ok(args) => args,
        Err(e) => {
            log::error!("pin: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let started = std::time::Instant::now();
    let mtm = MainThreadMarker::new().expect("the pin runs on the main thread");
    let image = match load_image(&args.path) {
        Ok(image) => image,
        Err(e) => {
            log::error!("pin: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let app = nsh_platform_macos::objc2_app_kit::NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(
        nsh_platform_macos::objc2_app_kit::NSApplicationActivationPolicy::Accessory,
    );

    let screen_set = screens::screen_set();
    let primary_height = screen_set.primary_height;
    // The capture helper sends logical points; the backing scale follows the
    // display the selection was on.
    let scale = screen_set
        .screen_at(args.frame.center())
        .map(|s| s.scale)
        .unwrap_or(1.0);

    let view = PinView::new((args.frame.w, args.frame.h), scale, primary_height);
    // SAFETY: NSPanel's designated initializer, on the main thread.
    #[allow(unused_unsafe)]
    // A *titled* panel with a hidden, transparent title bar: AppKit refuses
    // to make a borderless window key (`canBecomeKeyWindow` is false), and
    // without key status ⌘C/⌘S/⌘0/Esc would never reach the pin. With the
    // title bar hidden and the content full-size it looks borderless.
    // SAFETY: NSPanel's designated initializer, on the main thread.
    let panel = unsafe {
        NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            NSRect::new(
                NSPoint::new(args.frame.x, primary_height - args.frame.y - args.frame.h),
                NSSize::new(args.frame.w, args.frame.h),
            ),
            NSWindowStyleMask::Titled
                | NSWindowStyleMask::FullSizeContentView
                | NSWindowStyleMask::NonactivatingPanel,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    panel.setTitlebarAppearsTransparent(true);
    panel.setTitleVisibility(nsh_platform_macos::objc2_app_kit::NSWindowTitleVisibility::Hidden);
    for button in [
        nsh_platform_macos::objc2_app_kit::NSWindowButton::CloseButton,
        nsh_platform_macos::objc2_app_kit::NSWindowButton::MiniaturizeButton,
        nsh_platform_macos::objc2_app_kit::NSWindowButton::ZoomButton,
    ] {
        if let Some(button) = panel.standardWindowButton(button) {
            button.setHidden(true);
        }
    }
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setHasShadow(true);
    // SAFETY: AppKit's window-level constant.
    #[allow(unused_unsafe)]
    panel.setFloatingPanel(true);
    // `setFloatingPanel` resets the level: raise it afterwards.
    panel.setLevel(NSStatusWindowLevel);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    panel.setBecomesKeyOnlyIfNeeded(false);
    panel.setHidesOnDeactivate(false);
    // SAFETY: koma keeps the panel alive for the process' lifetime.
    unsafe { panel.setReleasedWhenClosed(false) };
    panel.setMovable(false);
    panel.setMovableByWindowBackground(false);
    panel.setContentView(Some(&view));
    view.setFrame(NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(args.frame.w, args.frame.h),
    ));
    // SAFETY: NSObject's initializer, on the main thread.
    let delegate: Retained<WindowDelegate> =
        unsafe { msg_send![super(WindowDelegate::alloc(mtm).set_ivars(())), init] };
    panel.setDelegate(Some(&ProtocolObject::from_ref(&*delegate)));

    let visible = screen_set
        .screen_at(args.frame.center())
        .map(|s| s.frame)
        .or_else(|| screen_set.screens.first().map(|s| s.frame))
        .unwrap_or(Rect::new(0.0, 0.0, 1800.0, 1200.0));
    let pin = Rc::new(Pin {
        panel: panel.clone(),
        view: view.clone(),
        image,
        natural: args.frame,
        frame: Cell::new(args.frame),
        scale: Cell::new(1.0),
        primary_height,
        visible: Cell::new(visible),
        source: args.path.clone(),
    });
    PIN.with(|slot| *slot.borrow_mut() = Some(pin.clone()));
    view.refresh();
    panel.makeFirstResponder(Some(&view));
    panel.orderFrontRegardless();
    log::debug!(
        "pin: window #{} at {:?}, level {}, visible {}",
        panel.windowNumber(),
        panel.frame(),
        panel.level(),
        panel.isVisible()
    );
    log::info!(
        "pin: {}x{} pt at ({:.0}, {:.0}) ready in {:.0} ms, image {}x{} px, zoom {}%-{}%",
        args.frame.w,
        args.frame.h,
        args.frame.x,
        args.frame.y,
        started.elapsed().as_secs_f64() * 1000.0,
        CGImage::width(Some(&pin.image)),
        CGImage::height(Some(&pin.image)),
        (PIN_MIN_SCALE * 100.0) as i64,
        (PIN_MAX_SCALE * 100.0) as i64
    );
    log::info!("pin: decoded and deleted {}", pin.source.display());
    if std::env::var_os("KOMA_PIN_PERF").is_some() {
        run_pin_perf(&pin);
        std::process::exit(0);
    }
    if let Some(ms) = args.auto_close_ms {
        // The memory script's handle: it measures, then the pin closes
        // itself exactly as Esc would.
        // SAFETY: the view answers `autoClose:`; the run loop retains the
        // timer.
        let _ = unsafe {
            NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                ms as f64 / 1000.0,
                &*view,
                sel!(autoClose:),
                None,
                false,
            )
        };
    }
    let status = app.run();
    let _ = status;
    log::info!("pin: process exiting");
    std::process::ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::Rect;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn the_pin_command_line_is_parsed() {
        let parsed = parse(&args(&[
            "--pin",
            "/tmp/a.png",
            "--x",
            "100",
            "--y",
            "200",
            "--w",
            "300",
            "--h",
            "150",
        ]))
        .expect("valid args");
        assert_eq!(parsed.path, PathBuf::from("/tmp/a.png"));
        assert_eq!(parsed.frame, Rect::new(100.0, 200.0, 300.0, 150.0));
        assert!(parsed.auto_close_ms.is_none());
        let parsed = parse(&args(&[
            "--pin",
            "/tmp/a.png",
            "--x",
            "0",
            "--y",
            "0",
            "--w",
            "10",
            "--h",
            "10",
            "--autoclose",
            "500",
        ]))
        .expect("autoclose");
        assert_eq!(parsed.auto_close_ms, Some(500));
    }

    #[test]
    fn a_pin_needs_a_path_and_a_positive_size() {
        assert!(parse(&args(&["--pin"])).is_err());
        assert!(parse(&args(&["--x", "1", "--y", "2", "--w", "3", "--h", "4"])).is_err());
        assert!(parse(&args(&["--pin", "a.png", "--w", "0", "--h", "10"])).is_err());
        assert!(parse(&args(&["--pin", "a.png", "--x", "nope"])).is_err());
    }

    #[test]
    fn a_png_round_trips_through_the_pin_decoder() {
        let image = crate::sc::synthetic_frame(80, 40).expect("synthetic frame");
        let path = std::env::temp_dir().join(format!("koma-pin-test-{}.png", std::process::id()));
        crate::output::write_png(&image, &path).expect("write png");
        let loaded = load_image(&path).expect("decode png");
        // The hand-off file is gone as soon as the bitmap is decoded.
        assert!(!path.exists(), "the pin must delete its hand-off file");
        assert_eq!(CGImage::width(Some(&loaded)), 80);
        assert_eq!(CGImage::height(Some(&loaded)), 40);
        // The pixels survive the round trip (a lazily decoded image whose
        // file was unlinked would read back as black).
        let (r, g, b) = crate::sc::sample_pixel(&loaded, 40, 20);
        assert!(r as u32 + g as u32 + b as u32 > 6, "decoded image is black");
    }

    #[test]
    fn a_long_confirmation_widens_the_badge() {
        // Zoom readouts and the short "已复制" keep the compact pill.
        assert_eq!(badge_width("100%"), BADGE_MIN_WIDTH);
        assert_eq!(badge_width("55%"), BADGE_MIN_WIDTH);
        assert_eq!(badge_width("已复制"), BADGE_MIN_WIDTH);
        // "已复制路径" is longer: the capsule grows instead of clipping.
        assert!(badge_width("已复制路径") > BADGE_MIN_WIDTH);
    }

    #[test]
    fn a_missing_file_fails_without_a_panic() {
        let err = load_image(std::path::Path::new("/nonexistent/koma-pin.png")).unwrap_err();
        assert!(err.contains("cannot read"), "{err}");
    }
}

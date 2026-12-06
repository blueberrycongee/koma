//! The toolbar's hover capsule: a borderless, focusless, mouse-transparent
//! panel that names a button and its key.
//!
//! AppKit's own `setToolTip:` never fires here. The toolbar lives in a
//! non-activating popup window above the overlay, and the icon views answer
//! `hitTest:` with nil (they are decoration over NSH's button), so neither
//! the tooltip manager nor a normal tooltip view can own the pointer. The
//! icons therefore track the pointer themselves with an `NSTrackingArea`,
//! and this module owns the one capsule every icon shares.
//!
//! The capsule appears 150 ms after the pointer rests on a button — a
//! deliberate, native-feeling delay, not AppKit's 1 s. Once it is up,
//! moving to the neighbouring button swaps the text and position in the same
//! run-loop pass, so it reads as one bubble following the Dock. Leaving the
//! toolbar, pressing on the overlay, closing the toolbar or the save panel
//! takes it down at once.
//!
//! The panel is made on the first hover and reused for the life of the
//! helper: no capsule, no cost. It never becomes key, never takes a mouse
//! event and never joins the window cycle, so it cannot alter the overlay's
//! focus or the user's clicks.

use std::{
    cell::{Cell, RefCell},
    time::Duration,
};

use dispatch2::{DispatchQueue, DispatchTime};
use nsh_platform_macos::objc2::{
    MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained,
};
use nsh_platform_macos::objc2_app_kit::{
    NSBackingStoreType, NSBezierPath, NSColor, NSEvent, NSFont, NSFontWeightMedium,
    NSFontWeightRegular, NSPanel, NSScreen, NSStatusWindowLevel, NSTextAlignment, NSTextField,
    NSView, NSWindowAnimationBehavior, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use nsh_platform_macos::objc2_foundation::{NSObjectProtocol, NSPoint, NSRect, NSSize, NSString};

/// Padding before the title and after the key.
const PAD_X: f64 = 8.0;
/// The gap between the title and the dimmed key.
const GAP: f64 = 7.0;
/// The capsule's height: 11.5 pt text with 4 pt above and below.
const HEIGHT: f64 = 20.0;
/// The air between the button's top (or bottom) and the capsule.
const OFFSET_Y: f64 = 6.0;
/// The capsule's corner radius.
const RADIUS: f64 = 6.0;

thread_local! {
    /// The panel and its labels, made on the first hover.
    static TIP: RefCell<Option<Tip>> = const { RefCell::new(None) };
    /// Whether the capsule is on screen right now: the flag that turns a
    /// neighbour switch into an instant move instead of another 150 ms wait.
    static SHOWN: Cell<bool> = const { Cell::new(false) };
    /// The icon the capsule belongs to, as a pointer-sized id. `0` = none.
    static OWNER: Cell<usize> = const { Cell::new(0) };
    /// Bumped on every show, hide and pointer transition: a scheduled show
    /// or grace-period hide that finds a newer epoch is stale and stays
    /// quiet.
    static EPOCH: Cell<u64> = const { Cell::new(0) };
}

/// How long the capsule survives a step off one button while the pointer is
/// still inside the toolbar. Long enough that the neighbouring button's
/// `mouseEntered:` lands first (it is dispatched in the same run-loop pass),
/// short enough that resting in a gap takes it down at once.
const GRACE_MS: u64 = 120;

/// Whether a capsule is on screen (used by the icons' hover switch).
pub fn is_shown() -> bool {
    SHOWN.with(Cell::get)
}

/// The transition counter behind a pending 150 ms show: an icon captures it
/// when it schedules, and drops the show if anything hid the capsule in the
/// meantime (a drag, the toolbar closing, the save panel, a neighbour).
pub fn epoch() -> u64 {
    EPOCH.with(Cell::get)
}

/// Shows (or moves) the capsule for `view`, naming `title` and its `key`.
pub fn show(view: &NSView, title: &str, key: &str) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Some(anchor) = screen_rect(view) else {
        return;
    };
    // An exit whose event was lost (the window was ordered out under the
    // pointer) must not resurrect a capsule over a toolbar that is gone.
    if !pointer_over(anchor) {
        return;
    }
    let visible = visible_frame(view, mtm);
    TIP.with(|slot| {
        let mut slot = slot.borrow_mut();
        let tip = slot.get_or_insert_with(|| Tip::new(mtm));
        tip.show(anchor, visible, title, key);
    });
    EPOCH.with(|epoch| epoch.set(epoch.get() + 1));
    SHOWN.with(|shown| shown.set(true));
    OWNER.with(|owner| owner.set(id(view)));
}

/// The pointer left `view`. If it stepped onto the neighbouring button — the
/// pointer is still inside the toolbar window — the capsule stays up for a
/// short grace so `show` can move it in place: that is the Dock's continuous
/// switch instead of a blink. A real exit takes it down in the same turn.
pub fn leave(view: &NSView) {
    if OWNER.with(Cell::get) != id(view) {
        return;
    }
    EPOCH.with(|epoch| epoch.set(epoch.get() + 1));
    if pointer_inside_toolbar(view) {
        let epoch = EPOCH.with(Cell::get);
        let when =
            DispatchTime::try_from(Duration::from_millis(GRACE_MS)).unwrap_or(DispatchTime::NOW);
        let _ = DispatchQueue::main().after(when, move || {
            if EPOCH.with(Cell::get) == epoch {
                hide();
            }
        });
    } else {
        hide();
    }
}

/// Whether the pointer is still anywhere over the toolbar window.
fn pointer_inside_toolbar(view: &NSView) -> bool {
    match view.window() {
        Some(window) => pointer_over(window.frame()),
        None => false,
    }
}

/// Orders the capsule out now. Safe to call from any main-thread path, and
/// from paths that were never hovered (the panel is simply not built yet).
pub fn hide() {
    EPOCH.with(|epoch| epoch.set(epoch.get() + 1));
    SHOWN.with(|shown| shown.set(false));
    OWNER.with(|owner| owner.set(0));
    TIP.with(|slot| {
        if let Some(tip) = slot.borrow().as_ref() {
            tip.panel.orderOut(None);
        }
    });
}

/// Whether the pointer is over `anchor` (a screen-space rect).
fn pointer_over(anchor: NSRect) -> bool {
    let point = NSEvent::mouseLocation();
    point.x >= anchor.origin.x
        && point.x <= anchor.origin.x + anchor.size.width
        && point.y >= anchor.origin.y
        && point.y <= anchor.origin.y + anchor.size.height
}

fn id(view: &NSView) -> usize {
    view as *const NSView as usize
}

/// The view's frame in screen coordinates (Cocoa's: origin bottom-left).
fn screen_rect(view: &NSView) -> Option<NSRect> {
    let window = view.window()?;
    let bounds = view.bounds();
    let in_window = view.convertRect_toView(bounds, None);
    Some(window.convertRectToScreen(in_window))
}

/// The usable area of the screen the toolbar is on, for keeping the capsule
/// inside it.
fn visible_frame(view: &NSView, mtm: MainThreadMarker) -> Option<NSRect> {
    let screen = view
        .window()
        .and_then(|window| window.screen())
        .or_else(|| NSScreen::mainScreen(mtm))?;
    Some(screen.visibleFrame())
}

/// The one capsule: a rounded backdrop with a white title and a dimmed key.
struct Tip {
    panel: Retained<NSPanel>,
    backdrop: Retained<Backdrop>,
    title: Retained<NSTextField>,
    key: Retained<NSTextField>,
}

impl Tip {
    fn new(mtm: MainThreadMarker) -> Tip {
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(120.0, HEIGHT));
        let backdrop = Backdrop::new(frame);
        // SAFETY: NSPanel's designated initializer, on the main thread. The
        // panel is borderless and non-activating: it can never take focus.
        #[allow(unused_unsafe)]
        let panel = unsafe {
            NSPanel::initWithContentRect_styleMask_backing_defer(
                NSPanel::alloc(mtm),
                frame,
                NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(true);
        panel.setLevel(NSStatusWindowLevel + 4);
        panel.setIgnoresMouseEvents(true);
        panel.setHidesOnDeactivate(false);
        // No fade: the capsule is there on the frame the delay ends.
        panel.setAnimationBehavior(NSWindowAnimationBehavior::None);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::IgnoresCycle
                | NSWindowCollectionBehavior::Stationary,
        );
        // SAFETY: the capsule lives for the process' lifetime; closing it
        // must not release it.
        unsafe { panel.setReleasedWhenClosed(false) };
        panel.setContentView(Some(&backdrop));

        let title = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        title.setFont(Some(&NSFont::systemFontOfSize_weight(
            11.5,
            // SAFETY: AppKit's exported font-weight constants, read only.
            unsafe { NSFontWeightMedium },
        )));
        title.setTextColor(Some(&NSColor::whiteColor()));
        title.setAlignment(NSTextAlignment::Left);
        backdrop.addSubview(&title);

        let key = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        key.setFont(Some(&NSFont::systemFontOfSize_weight(
            11.5,
            // SAFETY: AppKit's exported font-weight constants, read only.
            unsafe { NSFontWeightRegular },
        )));
        key.setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
            1.0, 1.0, 1.0, 0.55,
        )));
        key.setAlignment(NSTextAlignment::Left);
        backdrop.addSubview(&key);

        Tip {
            panel,
            backdrop,
            title,
            key,
        }
    }

    /// Sets the two strings, sizes the capsule to the text and places it
    /// above the button (below, when the screen has no room up there).
    fn show(&mut self, anchor: NSRect, visible: Option<NSRect>, title: &str, key: &str) {
        self.title.setStringValue(&NSString::from_str(title));
        self.key.setStringValue(&NSString::from_str(key));
        let title_size = self.title.sizeThatFits(NSSize::new(600.0, 40.0));
        let key_size = if key.is_empty() {
            NSSize::new(0.0, 0.0)
        } else {
            self.key.sizeThatFits(NSSize::new(600.0, 40.0))
        };
        let gap = if key.is_empty() { 0.0 } else { GAP };
        let width = PAD_X + title_size.width + gap + key_size.width + PAD_X;

        let origin = place_capsule(anchor, visible, width);
        let frame = NSRect::new(origin, NSSize::new(width, HEIGHT));
        self.panel.setFrame_display(frame, false);
        self.backdrop.setFrame(NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(width, HEIGHT),
        ));
        self.title.setFrame(NSRect::new(
            NSPoint::new(PAD_X, (HEIGHT - title_size.height) / 2.0),
            title_size,
        ));
        self.key.setFrame(NSRect::new(
            NSPoint::new(
                PAD_X + title_size.width + gap,
                (HEIGHT - key_size.height) / 2.0,
            ),
            key_size,
        ));
        self.backdrop.setNeedsDisplay(true);
        self.panel.orderFrontRegardless();
    }
}

/// Where a `width`-wide, [`HEIGHT`]-tall capsule goes for an anchor button:
/// centred over it, its bottom 6 pt above the button's top. When the screen
/// has no room up there (a toolbar at the very top) it flips under the
/// button, and it is always kept 2 pt inside `visible`'s edges.
fn place_capsule(anchor: NSRect, visible: Option<NSRect>, width: f64) -> NSPoint {
    let mut x = anchor.origin.x + (anchor.size.width - width) / 2.0;
    let mut y = anchor.origin.y + anchor.size.height + OFFSET_Y;
    if let Some(area) = visible {
        let top = area.origin.y + area.size.height;
        if y + HEIGHT > top - 2.0 {
            y = anchor.origin.y - OFFSET_Y - HEIGHT;
        }
        let min_x = area.origin.x + 2.0;
        let max_x = area.origin.x + area.size.width - width - 2.0;
        x = x.max(min_x).min(max_x.max(min_x));
        y = y.max(area.origin.y + 2.0);
    }
    NSPoint::new(x, y)
}

define_class!(
    /// The capsule's background: one rounded rectangle of near-black, drawn
    /// at the panel's own size.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ()]
    #[name = "KomaTooltipBackdrop"]
    struct Backdrop;

    unsafe impl NSObjectProtocol for Backdrop {}

    impl Backdrop {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            let bounds = self.bounds();
            let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                bounds, RADIUS, RADIUS,
            );
            NSColor::colorWithSRGBRed_green_blue_alpha(28.0 / 255.0, 30.0 / 255.0, 34.0 / 255.0, 0.90)
                .setFill();
            path.fill();
        }
    }
);

impl Backdrop {
    fn new(frame: NSRect) -> Retained<Backdrop> {
        let mtm = MainThreadMarker::new().expect("the capsule is made on the main thread");
        let view = Backdrop::alloc(mtm).set_ivars(());
        // SAFETY: NSView's designated initializer, on the main thread.
        unsafe { msg_send![super(view), initWithFrame: frame] }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
        NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
    }

    #[test]
    fn the_capsule_sits_six_points_over_the_button() {
        let button = rect(500.0, 700.0, 30.0, 30.0);
        let screen = rect(0.0, 0.0, 1800.0, 1169.0);
        let at = place_capsule(button, Some(screen), 60.0);
        assert_eq!(at.x, 485.0, "centred on the button");
        assert_eq!(at.y, 736.0, "6 pt of air above the button");
    }

    #[test]
    fn the_capsule_flips_under_a_toolbar_hugging_the_menu_bar() {
        let button = rect(500.0, 1130.0, 30.0, 30.0);
        let screen = rect(0.0, 0.0, 1800.0, 1169.0);
        let at = place_capsule(button, Some(screen), 60.0);
        // Above would end at 1186, past the screen's 1169: flip below.
        assert_eq!(at.y, 1130.0 - 6.0 - 20.0);
    }

    #[test]
    fn a_capsule_at_the_left_edge_stays_on_screen() {
        let button = rect(2.0, 700.0, 30.0, 30.0);
        let screen = rect(0.0, 0.0, 1800.0, 1169.0);
        let at = place_capsule(button, Some(screen), 120.0);
        assert_eq!(at.x, 2.0, "clamped to the visible frame's edge");
    }
}

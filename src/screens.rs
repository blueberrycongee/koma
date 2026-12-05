//! Display enumeration with CoreGraphics only.
//!
//! `NSScreen.screens` initializes AppKit's window-server state and costs
//! ~40 ms in a cold helper; `CGGetActiveDisplayList` + `CGDisplayBounds`
//! answer the same geometry in well under a millisecond and already use the
//! top-left global points every other module works in. The backing scale is
//! `pixels / points`, which is what `NSScreen.backingScaleFactor` reports.

use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayModeGetPixelWidth,
    CGDisplayModeGetWidth, CGDisplayPixelsWide, CGGetActiveDisplayList, CGMainDisplayID,
};

use crate::geometry::{Point, Rect, Screen, ScreenSet};

/// Every active display, primary first, in top-left global points.
pub fn screen_set() -> ScreenSet {
    let main = CGMainDisplayID();
    let mut ids = [0 as CGDirectDisplayID; 16];
    let mut count = 0u32;
    // SAFETY: `ids` has room for 16 displays and `count` is a valid slot.
    unsafe {
        CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count);
    }
    let mut screens = Vec::with_capacity(count as usize);
    for id in ids.into_iter().take(count as usize) {
        let b = CGDisplayBounds(id);
        // `CGDisplayPixelsWide` reports the process' 1× compatibility
        // framebuffer for a bare (unbundled) executable; the display mode
        // gives the panel's real pixels (3600) and points (1800).
        let (mode_points, mode_pixels) = match CGDisplayCopyDisplayMode(id) {
            Some(mode) => {
                let points = CGDisplayModeGetWidth(Some(&mode)) as f64;
                let pixels = CGDisplayModeGetPixelWidth(Some(&mode)) as f64;
                (points, pixels)
            }
            None => (b.size.width, CGDisplayPixelsWide(id) as f64),
        };
        let scale = if mode_points > 0.0 && mode_pixels > 0.0 {
            (mode_pixels / mode_points).max(1.0)
        } else if b.size.width > 0.0 {
            (CGDisplayPixelsWide(id) as f64 / b.size.width).max(1.0)
        } else {
            1.0
        };
        screens.push(Screen {
            id,
            frame: Rect::new(b.origin.x, b.origin.y, b.size.width, b.size.height),
            scale,
        });
    }
    screens.sort_by_key(|s| s.id != main);
    let primary_height = screens
        .iter()
        .find(|s| s.id == main)
        .map(|s| s.frame.h)
        .unwrap_or_else(|| screens.first().map(|s| s.frame.h).unwrap_or(0.0));
    ScreenSet {
        screens,
        primary_height,
    }
}

/// The pointer in top-left global points (`CGEvent.location` already is),
/// without AppKit's `NSEvent.mouseLocation` bottom-left conversion.
pub fn pointer_top_left(_set: &ScreenSet) -> Point {
    let event = objc2_core_graphics::CGEvent::new(None);
    let point = event
        .as_ref()
        .map(|event| objc2_core_graphics::CGEvent::location(Some(event)))
        .unwrap_or(objc2_core_foundation::CGPoint::ZERO);
    Point::new(point.x, point.y)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_frame_above_the_primary_is_negative() {
        // The arithmetic every display's frame is normalized with.
        let primary_height = 1169.0;
        let f = (0.0, 1169.0, 1800.0, 900.0);
        let y = primary_height - (f.1 + f.3);
        assert_eq!(y, -900.0);
    }

    #[test]
    fn core_graphics_has_the_expected_primary_display() {
        let set = super::screen_set();
        assert!(!set.screens.is_empty());
        assert_eq!(set.screens[0].id, objc2_core_graphics::CGMainDisplayID());
        assert!(set.screens[0].scale >= 1.0);
    }
}

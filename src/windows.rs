//! Window enumeration and hit testing for automatic window snapping.
//!
//! `CGWindowListCopyWindowInfo` gives every on-screen window in front-to-back
//! order, which is exactly what "click the window under the pointer" and
//! "Option cycles overlapping windows" need. The list is filtered once per
//! capture and kept as plain Rust data; no window image is ever fetched.
//!
//! Koma v0.5.0 widens the list from "normal layer-0 app windows" to every
//! selectable surface a screenshot user expects: floating panels, modal
//! sheets, utility windows and popovers/menus (`layer 0…101`). The extra
//! layers are then cleaned of the system's invisible full-screen shells,
//! clipped to the visible displays and de-duplicated front-to-back.

use std::ffi::c_void;

use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFNumberType, CFString, CFType};
use objc2_core_graphics::{
    CGRectMakeWithDictionaryRepresentation, CGWindowListCopyWindowInfo, CGWindowListOption,
    kCGWindowAlpha, kCGWindowBounds, kCGWindowIsOnscreen, kCGWindowLayer, kCGWindowName,
    kCGWindowNumber, kCGWindowOwnerName, kCGWindowOwnerPID,
};

use crate::geometry::{Point, Rect};

/// The highest window level a screenshot may pick: `kCGPopUpMenuWindowLevel`
/// is 101 (right-click menus, menus and popovers). Above it live the screen
/// shot dimming overlay, the screen saver and the cursor, which must never
/// become the target.
const MAX_LAYER: i64 = 101;
/// The smallest selectable window: below this a "window" is a stray status
/// item, a tooltip or a shadow-only server surface.
const MIN_WINDOW_PT: f64 = 16.0;

#[derive(Clone, Debug, PartialEq)]
pub struct WindowInfo {
    pub id: u32,
    pub bounds: Rect,
    pub layer: i64,
    pub alpha: f64,
    pub owner_pid: i32,
    pub owner: String,
    pub title: String,
}

impl WindowInfo {
    pub fn label(&self) -> String {
        if self.title.is_empty() {
            self.owner.clone()
        } else if self.owner.is_empty() {
            self.title.clone()
        } else {
            format!("{} · {}", self.owner, self.title)
        }
    }
}

/// Every selectable window on screen, front to back.
///
/// `own_pid` is filtered here; `koma-helper` is deliberately *not* filtered
/// by name, so a floating pin window from another helper process can be
/// picked like any other window.
pub fn window_list(own_pid: i32) -> Vec<WindowInfo> {
    let Some(array) = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        0,
    ) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let count = array.count();
    for i in 0..count {
        // SAFETY: i is in the array's bounds and every value is a
        // CFDictionary made by CoreGraphics.
        let ptr = unsafe { array.value_at_index(i) };
        if ptr.is_null() {
            continue;
        }
        let dict = unsafe { &*(ptr as *const CFDictionary) };
        if let Some(window) = parse_window(dict, own_pid) {
            out.push(window);
        }
    }
    out
}

fn parse_window(dict: &CFDictionary, own_pid: i32) -> Option<WindowInfo> {
    let number = |key: &CFString| -> Option<&CFNumber> {
        let value = dict_value(dict, key)?;
        value.downcast_ref::<CFNumber>()
    };
    let string = |key: &CFString| -> String {
        dict_value(dict, key)
            .and_then(|v| v.downcast_ref::<CFString>())
            .map(|s| s.to_string())
            .unwrap_or_default()
    };
    // `kCGWindowIsOnscreen` is absent on some older systems; when it is
    // present, `false` means the window server still knows the window (a
    // minimised or off-space window) but it must not be selectable.
    if let Some(value) = dict_value(dict, unsafe { kCGWindowIsOnscreen })
        && let Some(onscreen) = value.downcast_ref::<CFBoolean>()
        && !onscreen.value()
    {
        return None;
    }
    let alpha = {
        let n = number(unsafe { kCGWindowAlpha })?;
        let mut v = 1.0f64;
        // SAFETY: v is the right size for a double.
        unsafe {
            n.value(
                CFNumberType::Float64Type,
                (&mut v as *mut f64).cast::<c_void>(),
            )
        };
        v
    };
    let layer = number(unsafe { kCGWindowLayer })?;
    let mut layer_value = 0i64;
    // SAFETY: layer_value is an i64 and we ask for one.
    unsafe {
        layer.value(
            CFNumberType::SInt64Type,
            (&mut layer_value as *mut i64).cast::<c_void>(),
        )
    };
    if !(0..=MAX_LAYER).contains(&layer_value) {
        return None;
    }
    let mut owner_pid_value = 0i32;
    if let Some(n) = number(unsafe { kCGWindowOwnerPID }) {
        // SAFETY: the slot is an i32 and we ask for a 32-bit integer.
        unsafe {
            n.value(
                CFNumberType::SInt32Type,
                (&mut owner_pid_value as *mut i32).cast::<c_void>(),
            )
        };
    }
    if owner_pid_value == own_pid {
        return None;
    }
    if alpha < 0.05 {
        return None;
    }
    let bounds = {
        let value = dict_value(dict, unsafe { kCGWindowBounds })?;
        let bounds_dict = value.downcast_ref::<CFDictionary>()?;
        let mut rect = objc2_core_foundation::CGRect::ZERO;
        // SAFETY: the dictionary is CoreGraphics' own bounds representation
        // and rect is a valid output slot.
        let ok = unsafe { CGRectMakeWithDictionaryRepresentation(Some(bounds_dict), &mut rect) };
        if !ok {
            return None;
        }
        Rect::new(
            rect.origin.x,
            rect.origin.y,
            rect.size.width,
            rect.size.height,
        )
    };
    if bounds.w < MIN_WINDOW_PT || bounds.h < MIN_WINDOW_PT {
        return None;
    }
    let mut id = 0u32;
    if let Some(n) = number(unsafe { kCGWindowNumber }) {
        let mut v = 0i64;
        // SAFETY: v is an i64 and we ask for one.
        unsafe {
            n.value(
                CFNumberType::SInt64Type,
                (&mut v as *mut i64).cast::<c_void>(),
            )
        };
        id = v.max(0) as u32;
    }
    let owner = string(unsafe { kCGWindowOwnerName });
    // The window server's invisible helpers: they own full-screen shells
    // that are not drawn but sit above real windows in the list. `koma` is
    // this capture's own overlay; `koma-helper` is intentionally kept so a
    // floating pin can be selected.
    if is_system_overlay_owner(&owner) {
        return None;
    }
    let title = string(unsafe { kCGWindowName });
    Some(WindowInfo {
        id,
        bounds,
        layer: layer_value,
        alpha,
        owner_pid: owner_pid_value,
        owner,
        title,
    })
}

fn is_system_overlay_owner(owner: &str) -> bool {
    const IGNORED: &[&str] = &[
        "Window Server",
        "WindowManager",
        "Dock",
        "Wallpaper",
        "Control Center",
        "SystemUIServer",
        "TextInputMenuAgent",
        "TextInputSwitcher",
        "AutoFill",
        "universalAccessAuthWarn",
        "koma",
    ];
    IGNORED
        .iter()
        .any(|ignored| owner.eq_ignore_ascii_case(ignored))
}

fn dict_value<'a>(dict: &'a CFDictionary, key: &CFString) -> Option<&'a CFType> {
    // SAFETY: CFDictionary keys are CFTypes and the returned pointer is
    // valid while the dictionary is.
    let raw = unsafe { dict.value(key as *const CFString as *const c_void) };
    if raw.is_null() {
        None
    } else {
        Some(unsafe { &*(raw as *const CFType) })
    }
}

/// Legacy filter, kept for the layer-0-only callers (and its original
/// tests). New capture code uses [`selectable_for_screens`], which also
/// accepts panels, sheets and popovers.
#[allow(dead_code)]
pub fn selectable(mut windows: Vec<WindowInfo>) -> Vec<WindowInfo> {
    windows.retain(|w| w.layer == 0 && !w.owner.is_empty() && !is_system_overlay_owner(&w.owner));
    windows
}

/// The v0.5.0 selectable list: system UI removed, ghost full-screen shells
/// dropped, every window clipped to the display it overlaps most, and
/// exact front-to-back duplicates removed.
pub fn selectable_for_screens(mut windows: Vec<WindowInfo>, screens: &[Rect]) -> Vec<WindowInfo> {
    windows.retain(|w| {
        (0..=MAX_LAYER).contains(&w.layer)
            && w.alpha >= 0.05
            && !w.owner.is_empty()
            && !is_system_overlay_owner(&w.owner)
    });

    // Ghost shells: desktop / notification-centre / transparent full-screen
    // windows are ordered above real app windows by macOS, and choosing one
    // would highlight the entire display and hide everything below it.
    windows.retain(|w| !is_ghost_shell(w, screens));

    // A window that hangs half off a display gets a clean on-screen rect.
    // Clipping also removes shadow-only slivers that would otherwise match
    // a tiny strip along a display edge.
    let mut clipped = Vec::with_capacity(windows.len());
    for mut w in windows {
        if !screens.is_empty() {
            let Some(screen) = best_screen(&w.bounds, screens) else {
                continue;
            };
            w.bounds = w.bounds.intersect(&screen);
        }
        if w.bounds.w < MIN_WINDOW_PT || w.bounds.h < MIN_WINDOW_PT {
            continue;
        }
        clipped.push(w);
    }

    // Exact duplicates: a panel often has a shadow/backdrop window with the
    // same rect. The one earlier in the list is in front, so keep it.
    let mut out: Vec<WindowInfo> = Vec::with_capacity(clipped.len());
    'next: for w in clipped {
        for front in &out {
            if same_rect(front.bounds, w.bounds, 1.5) {
                continue 'next;
            }
        }
        out.push(w);
    }
    out
}

fn is_ghost_shell(w: &WindowInfo, screens: &[Rect]) -> bool {
    if screens.is_empty() || !w.title.is_empty() {
        return false;
    }
    let finder = w.owner.eq_ignore_ascii_case("Finder");
    let notification = w.owner.eq_ignore_ascii_case("Notification Center");
    let coverage = screens
        .iter()
        .map(|screen| coverage(&w.bounds, screen))
        .fold(0.0f64, f64::max);
    if finder && coverage >= 0.90 {
        return true;
    }
    if notification && coverage >= 0.85 {
        return true;
    }
    w.alpha < 0.25 && coverage >= 0.90
}

/// The fraction of `screen` covered by `window` (0…1).
fn coverage(window: &Rect, screen: &Rect) -> f64 {
    if screen.w <= 0.0 || screen.h <= 0.0 {
        return 0.0;
    }
    let hit = window.intersect(screen);
    (hit.w * hit.h) / (screen.w * screen.h)
}

/// The display a window belongs to: the one it covers most, falling back to
/// the nearest display when it only grazes one.
fn best_screen(window: &Rect, screens: &[Rect]) -> Option<Rect> {
    screens
        .iter()
        .max_by(|a, b| {
            let ca = coverage(window, a);
            let cb = coverage(window, b);
            ca.partial_cmp(&cb).unwrap_or(std::cmp::Ordering::Equal)
        })
        .copied()
        .filter(|screen| window.intersects(screen))
}

fn same_rect(a: Rect, b: Rect, tolerance: f64) -> bool {
    (a.x - b.x).abs() <= tolerance
        && (a.y - b.y).abs() <= tolerance
        && (a.right() - b.right()).abs() <= tolerance
        && (a.bottom() - b.bottom()).abs() <= tolerance
}

/// The windows under `point`, front to back.
pub fn windows_at<'a>(windows: &'a [WindowInfo], point: Point) -> Vec<&'a WindowInfo> {
    windows
        .iter()
        .filter(|w| w.bounds.contains(point))
        .collect()
}

/// The frontmost window under `point`, optionally the `cycle`-th one among
/// the overlapping windows (Option's cycling).
///
/// The v0.5.0 overlay resolves targets through
/// [`AutoSelectIndex`](crate::autoselect::AutoSelectIndex)
/// instead; this helper remains for the window list's own unit tests.
#[allow(dead_code)]
pub fn window_at(
    windows: &[WindowInfo],
    point: Point,
    cycle: Option<usize>,
) -> Option<&WindowInfo> {
    // The pointer-move path asks with `cycle: None`: return the first hit
    // without allocating the `Vec` `windows_at` would build.
    if cycle.is_none() {
        return windows.iter().find(|w| w.bounds.contains(point));
    }
    let hits = windows_at(windows, point);
    if hits.is_empty() {
        return None;
    }
    let index = cycle.unwrap_or(0) % hits.len();
    Some(hits[index])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(id: u32, x: f64, y: f64, w: f64, h: f64, owner: &str, layer: i64) -> WindowInfo {
        WindowInfo {
            id,
            bounds: Rect::new(x, y, w, h),
            layer,
            alpha: 1.0,
            owner_pid: 100,
            owner: owner.into(),
            title: String::new(),
        }
    }

    fn named(id: u32, x: f64, y: f64, w: f64, h: f64, owner: &str, title: &str) -> WindowInfo {
        let mut w = win(id, x, y, w, h, owner, 0);
        w.title = title.into();
        w
    }

    fn screen() -> Rect {
        Rect::new(0.0, 0.0, 1000.0, 800.0)
    }

    #[test]
    fn filters_layers_own_windows_and_system_ui() {
        let windows = vec![
            win(1, 0.0, 0.0, 100.0, 100.0, "Safari", 0),
            win(2, 0.0, 0.0, 100.0, 100.0, "koma", 0),
            win(3, 0.0, 0.0, 100.0, 100.0, "Dock", 0),
            win(4, 0.0, 0.0, 100.0, 100.0, "Safari", 3),
            win(5, 0.0, 0.0, 100.0, 100.0, "Window Server", 0),
        ];
        let out = selectable(windows);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, 1);
    }

    #[test]
    fn panels_sheets_and_popovers_are_selectable() {
        let windows = vec![
            win(1, 100.0, 100.0, 300.0, 200.0, "Xcode", 0),
            win(2, 200.0, 150.0, 240.0, 180.0, "Spotlight", 3),
            win(3, 300.0, 200.0, 400.0, 300.0, "Preview", 8),
            win(4, 500.0, 250.0, 300.0, 220.0, "Finder", 19),
            win(5, 600.0, 300.0, 180.0, 120.0, "Safari", 101),
            win(6, 0.0, 0.0, 1000.0, 800.0, "Wallpaper", -1),
            win(7, 0.0, 0.0, 1000.0, 800.0, "Cursor", 102),
        ];
        let out = selectable_for_screens(windows, &[screen()]);
        let ids: Vec<u32> = out.iter().map(|w| w.id).collect();
        assert_eq!(ids, vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn a_ghost_finder_shell_over_the_desktop_is_dropped() {
        let windows = vec![
            named(1, 0.0, 0.0, 1000.0, 800.0, "Finder", ""),
            named(2, 100.0, 100.0, 500.0, 400.0, "Finder", "Documents"),
        ];
        let out = selectable_for_screens(windows, &[screen()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, 2);
    }

    #[test]
    fn notification_centre_and_transparent_shells_are_dropped() {
        let mut clear = named(2, 0.0, 0.0, 999.0, 799.0, "Some Agent", "");
        clear.alpha = 0.10;
        let windows = vec![
            named(1, 0.0, 0.0, 1000.0, 800.0, "Notification Center", ""),
            clear,
            named(3, 100.0, 100.0, 500.0, 400.0, "Notes", "Note"),
        ];
        let out = selectable_for_screens(windows, &[screen()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, 3);
    }

    #[test]
    fn a_half_offscreen_window_is_clipped_to_the_display() {
        let windows = vec![named(1, -200.0, 100.0, 600.0, 400.0, "Safari", "Example")];
        let out = selectable_for_screens(windows, &[screen()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].bounds, Rect::new(0.0, 100.0, 400.0, 400.0));
    }

    #[test]
    fn a_window_entirely_off_screen_is_dropped() {
        let windows = vec![named(1, 1200.0, 100.0, 600.0, 400.0, "Safari", "Example")];
        assert!(selectable_for_screens(windows, &[screen()]).is_empty());
    }

    #[test]
    fn exact_duplicate_windows_keep_the_frontmost_one() {
        let windows = vec![
            named(1, 100.0, 100.0, 400.0, 300.0, "Front", "A"),
            named(2, 100.4, 99.6, 400.0, 300.4, "Back", "B"),
            named(3, 300.0, 200.0, 200.0, 150.0, "Other", "C"),
        ];
        let out = selectable_for_screens(windows, &[screen()]);
        let ids: Vec<u32> = out.iter().map(|w| w.id).collect();
        assert_eq!(ids, vec![1, 3]);
    }

    #[test]
    fn a_pin_helper_window_is_kept_but_koma_itself_is_not() {
        let mut pin = named(1, 100.0, 100.0, 300.0, 200.0, "koma-helper", "Pin");
        pin.owner_pid = 200;
        let own = named(2, 0.0, 0.0, 500.0, 400.0, "koma", "Capture");
        let out = selectable_for_screens(vec![pin, own], &[screen()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].owner, "koma-helper");
    }

    #[test]
    fn the_frontmost_window_wins() {
        let windows = vec![
            win(1, 0.0, 0.0, 500.0, 500.0, "Front", 0),
            win(2, 100.0, 100.0, 500.0, 500.0, "Back", 0),
        ];
        let hit = window_at(&windows, Point::new(200.0, 200.0), None).unwrap();
        assert_eq!(hit.id, 1);
    }

    #[test]
    fn option_cycles_overlapping_windows() {
        let windows = vec![
            win(1, 0.0, 0.0, 500.0, 500.0, "Front", 0),
            win(2, 100.0, 100.0, 500.0, 500.0, "Back", 0),
            win(3, 50.0, 50.0, 100.0, 100.0, "Middle", 0),
        ];
        let hits: Vec<u32> = (0..4)
            .map(|i| {
                window_at(&windows, Point::new(120.0, 120.0), Some(i))
                    .unwrap()
                    .id
            })
            .collect();
        assert_eq!(hits, vec![1, 2, 3, 1]);
    }

    #[test]
    fn a_point_outside_all_windows_hits_nothing() {
        let windows = vec![win(1, 0.0, 0.0, 10.0, 10.0, "A", 0)];
        assert!(window_at(&windows, Point::new(20.0, 20.0), None).is_none());
    }
}

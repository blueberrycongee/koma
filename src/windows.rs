//! Window enumeration and hit testing for automatic window snapping.
//!
//! `CGWindowListCopyWindowInfo` gives every on-screen window in front-to-back
//! order, which is exactly what "click the window under the pointer" and
//! "Option cycles overlapping windows" need. The list is filtered once per
//! capture and kept as plain Rust data; no window image is ever fetched.

use std::ffi::c_void;

use objc2_core_foundation::{CFDictionary, CFNumber, CFNumberType, CFString, CFType};
use objc2_core_graphics::{
    CGRectMakeWithDictionaryRepresentation, CGWindowListCopyWindowInfo, CGWindowListOption,
    kCGWindowAlpha, kCGWindowBounds, kCGWindowLayer, kCGWindowName, kCGWindowNumber,
    kCGWindowOwnerName, kCGWindowOwnerPID,
};

use crate::geometry::{Point, Rect};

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

/// Every window on screen, front to back, filtered to normal app windows:
/// layer 0, visible, non-empty, not koma's own window, and not one of the
/// system's desktop/Dock/menu-bar layers.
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
    if layer_value != 0 {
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
    if alpha < 0.01 {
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
    if bounds.w < 2.0 || bounds.h < 2.0 {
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

/// Drops windows that cannot be selected: koma's own, the system UI, and
/// windows on other spaces that only the window server knows about.
pub fn selectable(mut windows: Vec<WindowInfo>) -> Vec<WindowInfo> {
    windows.retain(|w| {
        w.layer == 0
            && !w.owner.is_empty()
            && !w.owner.eq_ignore_ascii_case("Window Server")
            && !w.owner.eq_ignore_ascii_case("Dock")
            && !w.owner.eq_ignore_ascii_case("Control Center")
            && !w.owner.eq_ignore_ascii_case("SystemUIServer")
            && !w.owner.eq_ignore_ascii_case("koma")
    });
    windows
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

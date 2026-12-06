//! Window enumeration and hit testing for automatic window snapping.
//!
//! `CGWindowListCopyWindowInfo` gives every on-screen window in front-to-back
//! order, which is exactly what "click the window under the pointer" and
//! "Option cycles overlapping windows" need. The list is filtered once per
//! capture and kept as plain Rust data; no window image is ever fetched.
//!
//! Koma v0.5.1 selects only the four window layers a screenshot user
//! expects: normal windows, floating panels, modal panels and pop-ups
//! (`layer 0`, `3`, `8`, `101`). The system's dock, menu bar, status items,
//! notch shells and desktop layers are rejected by layer *and* by a
//! language-independent bundle identifier/activation-policy check, so the
//! filter behaves the same on a Chinese macOS (`程序坞`, `访达`) as on an
//! English one. The surviving windows are cleaned of invisible full-screen
//! shells, clipped to the visible displays and de-duplicated front-to-back.

use std::collections::HashMap;
use std::ffi::c_void;

use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFNumberType, CFString, CFType};
use objc2_core_graphics::{
    CGRectMakeWithDictionaryRepresentation, CGWindowListCopyWindowInfo, CGWindowListOption,
    kCGWindowAlpha, kCGWindowBounds, kCGWindowIsOnscreen, kCGWindowLayer, kCGWindowName,
    kCGWindowNumber, kCGWindowOwnerName, kCGWindowOwnerPID,
};

use crate::geometry::{Point, Rect};

/// The smallest selectable window: below this a "window" is a stray status
/// item, a tooltip or a shadow-only server surface.
const MIN_WINDOW_PT: f64 = 16.0;

/// `NSApplicationActivationPolicyRegular`.
const POLICY_REGULAR: i32 = 0;
/// `NSApplicationActivationPolicyAccessory`.
const POLICY_ACCESSORY: i32 = 1;
/// `NSApplicationActivationPolicyProhibited`.
const POLICY_PROHIBITED: i32 = 2;

/// Only these `CGWindowLevel`s can become a screenshot target:
/// `kCGNormalWindowLevel` (0), `kCGFloatingWindowLevel` (3),
/// `kCGModalPanelWindowLevel` (8) and `kCGPopUpMenuWindowLevel` (101).
/// Everything else — the Dock (20), the menu bar (24), status items, the
/// notch (25…29), desktop widgets/wallpaper (< 0) and the screenshot
/// overlay itself (> 101) — is system chrome, never a window.
pub fn is_selectable_layer(layer: i64) -> bool {
    matches!(layer, 0 | 3 | 8 | 101)
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowInfo {
    pub id: u32,
    pub bounds: Rect,
    pub layer: i64,
    pub alpha: f64,
    pub owner_pid: i32,
    pub owner: String,
    pub title: String,
    /// `CFBundleIdentifier` of the owning process (`""` when it has none).
    pub bundle_id: String,
    /// `NSApplicationActivationPolicy` mapped to `0 = Regular`,
    /// `1 = Accessory`, `2 = Prohibited`, `-1 = Unknown`.
    pub activation_policy: i32,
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
    // One process can own many windows (a browser, an IDE); resolving its
    // bundle id and activation policy once per capture is enough.
    let mut process_cache: HashMap<i32, (String, i32)> = HashMap::new();
    let count = array.count();
    for i in 0..count {
        // SAFETY: i is in the array's bounds and every value is a
        // CFDictionary made by CoreGraphics.
        let ptr = unsafe { array.value_at_index(i) };
        if ptr.is_null() {
            continue;
        }
        let dict = unsafe { &*(ptr as *const CFDictionary) };
        if let Some(window) = parse_window(dict, own_pid, &mut process_cache) {
            out.push(window);
        }
    }
    out
}

/// The language-independent identity of the process that owns a window.
/// Window titles and owner names are localized (`程序坞`, `访达`), so the
/// bundle identifier and activation policy are what the filters trust.
fn process_metadata(pid: i32, cache: &mut HashMap<i32, (String, i32)>) -> (String, i32) {
    if let Some(metadata) = cache.get(&pid) {
        return metadata.clone();
    }
    let metadata = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
        .map(|app| {
            let bundle_id = app
                .bundleIdentifier()
                .map(|bundle| bundle.to_string())
                .unwrap_or_default();
            let policy = match app.activationPolicy() {
                NSApplicationActivationPolicy::Regular => POLICY_REGULAR,
                NSApplicationActivationPolicy::Accessory => POLICY_ACCESSORY,
                NSApplicationActivationPolicy::Prohibited => POLICY_PROHIBITED,
                _ => -1,
            };
            (bundle_id, policy)
        })
        .unwrap_or_else(|| (String::new(), -1));
    cache.insert(pid, metadata.clone());
    metadata
}

fn parse_window(
    dict: &CFDictionary,
    own_pid: i32,
    process_cache: &mut HashMap<i32, (String, i32)>,
) -> Option<WindowInfo> {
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
    if !is_selectable_layer(layer_value) {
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
    // `koma` is this capture's own overlay; `koma-helper` is intentionally
    // kept so a floating pin can be selected.
    if is_system_overlay_owner(&owner) {
        return None;
    }
    let (bundle_id, activation_policy) = process_metadata(owner_pid_value, process_cache);
    if activation_policy == POLICY_PROHIBITED || is_system_bundle_id(&bundle_id) {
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
        bundle_id,
        activation_policy,
    })
}

/// System processes whose windows are chrome, not content. Owner names are
/// localized by macOS (`Dock`/`程序坞`, `Control Center`/`控制中心`), so both
/// the English and Chinese spellings are listed and the bundle-id check
/// below is authoritative.
fn is_system_overlay_owner(owner: &str) -> bool {
    const IGNORED: &[&str] = &[
        "Window Server",
        "WindowManager",
        "Dock",
        "程序坞",
        "Wallpaper",
        "Control Center",
        "控制中心",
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

/// Bundle identifiers of the system's window chrome. Unlike owner names
/// these never change with the UI language, so a Chinese `程序坞`/`控制中心`
/// is removed exactly like its English counterpart.
fn is_system_bundle_id(bundle_id: &str) -> bool {
    if bundle_id.is_empty() {
        return false;
    }
    const IGNORED: &[&str] = &[
        "com.apple.dock",
        "com.apple.controlcenter",
        "com.apple.systemuiserver",
        "com.apple.wallpaper.agent",
        "com.apple.windowmanager",
        "com.apple.textinputmenuagent",
        "com.apple.textinputswitcher",
        "com.apple.autofill",
        "com.apple.universalaccessauthwarn",
    ];
    let lower = bundle_id.to_ascii_lowercase();
    IGNORED.iter().any(|ignored| lower == *ignored) || lower.starts_with("com.apple.screensaver")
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

/// Legacy filter, kept for the layer-only callers (and its original tests).
/// New capture code uses [`selectable_for_screens`], which also clips to
/// screens and removes ghost shells.
#[allow(dead_code)]
pub fn selectable(mut windows: Vec<WindowInfo>) -> Vec<WindowInfo> {
    windows.retain(|w| is_window_candidate(w));
    windows
}

/// The v0.5.1 selectable list: system UI and prohibited background apps
/// removed, ghost full-screen shells dropped, every window clipped to the
/// display it overlaps most, and exact front-to-back duplicates removed.
pub fn selectable_for_screens(mut windows: Vec<WindowInfo>, screens: &[Rect]) -> Vec<WindowInfo> {
    windows.retain(is_window_candidate);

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

/// Everything that disqualifies a window before geometry is considered.
fn is_window_candidate(w: &WindowInfo) -> bool {
    is_selectable_layer(w.layer)
        && w.activation_policy != POLICY_PROHIBITED
        && w.alpha >= 0.05
        && !w.owner.is_empty()
        && !is_system_overlay_owner(&w.owner)
        && !is_system_bundle_id(&w.bundle_id)
}

/// Ghost shells are transparent or chrome-only windows sized like a display.
/// They are ordered above real app windows and would otherwise become the
/// selected target and hide everything underneath.
fn is_ghost_shell(w: &WindowInfo, screens: &[Rect]) -> bool {
    let coverage = max_coverage(&w.bounds, screens);
    // Accessory apps have no menu bar and may legitimately own a full-screen
    // background shell (a launcher, a notch, a screen recorder). Their real
    // floating panels are small, so size separates them cleanly.
    if w.activation_policy == POLICY_ACCESSORY {
        return w.alpha < 0.25 || coverage >= 0.85;
    }
    // Pop-up/menu level must stay small too: some frameworks put a
    // transparent full-screen click catcher on layer 101.
    if w.layer == 101 && coverage >= 0.85 {
        return true;
    }
    if !w.title.is_empty() || screens.is_empty() {
        return false;
    }
    let finder = is_finder(w);
    let notification = is_notification_centre(w);
    if finder && coverage >= 0.90 {
        return true;
    }
    if notification && coverage >= 0.85 {
        return true;
    }
    w.alpha < 0.25 && coverage >= 0.90
}

fn max_coverage(window: &Rect, screens: &[Rect]) -> f64 {
    screens
        .iter()
        .map(|screen| coverage(window, screen))
        .fold(0.0f64, f64::max)
}

fn is_finder(w: &WindowInfo) -> bool {
    w.bundle_id.eq_ignore_ascii_case("com.apple.finder")
        || w.owner.eq_ignore_ascii_case("Finder")
        || w.owner == "访达"
}

fn is_notification_centre(w: &WindowInfo) -> bool {
    w.bundle_id
        .eq_ignore_ascii_case("com.apple.notificationcenterui")
        || w.owner.eq_ignore_ascii_case("Notification Center")
        || w.owner == "通知中心"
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
            bundle_id: String::new(),
            activation_policy: POLICY_REGULAR,
        }
    }

    fn named(id: u32, x: f64, y: f64, w: f64, h: f64, owner: &str, title: &str) -> WindowInfo {
        let mut w = win(id, x, y, w, h, owner, 0);
        w.title = title.into();
        w
    }

    fn with_bundle(mut w: WindowInfo, bundle_id: &str, policy: i32) -> WindowInfo {
        w.bundle_id = bundle_id.into();
        w.activation_policy = policy;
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
        let ids: Vec<u32> = out.iter().map(|w| w.id).collect();
        assert_eq!(ids, vec![1, 4]);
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
        assert_eq!(ids, vec![1, 2, 3, 5]);
    }

    #[test]
    fn dock_menubar_and_notch_layers_are_never_selectable() {
        let windows = vec![
            named(1, 100.0, 100.0, 600.0, 400.0, "Safari", "Example"),
            // Not blacklisted by owner or bundle: only the layer filter can
            // remove these, so the whitelist itself is what is tested.
            with_bundle(
                win(2, 0.0, 0.0, 1000.0, 800.0, "Some Dock", 20),
                "com.example.dock",
                POLICY_ACCESSORY,
            ),
            win(3, 0.0, 0.0, 1000.0, 39.0, "Menubar", 24),
            with_bundle(
                win(4, 580.0, 0.0, 640.0, 210.0, "TheBoringNotch", 27),
                "theboringteam.boringnotch",
                POLICY_ACCESSORY,
            ),
            // The real Chinese Dock, caught by owner/bundle as well.
            with_bundle(
                win(5, 0.0, 0.0, 1000.0, 800.0, "程序坞", 20),
                "com.apple.dock",
                POLICY_REGULAR,
            ),
        ];
        let out = selectable_for_screens(windows, &[screen()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, 1);
    }

    #[test]
    fn a_prohibited_full_screen_background_app_is_dropped() {
        let windows = vec![
            with_bundle(
                win(1, 0.0, 0.0, 1000.0, 800.0, "Cua Driver", 0),
                "com.trycua.driver",
                POLICY_PROHIBITED,
            ),
            named(2, 100.0, 100.0, 500.0, 400.0, "pipi", "pipi"),
        ];
        let out = selectable_for_screens(windows, &[screen()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, 2);
    }

    #[test]
    fn localized_finder_desktop_shells_are_dropped_but_real_windows_stay() {
        let desktop_shell = with_bundle(
            win(1, 0.0, 0.0, 1000.0, 800.0, "访达", 0),
            "com.apple.finder",
            POLICY_REGULAR,
        );
        let english_shell = with_bundle(
            win(2, 0.0, 0.0, 1000.0, 800.0, "Finder", 0),
            "com.apple.finder",
            POLICY_REGULAR,
        );
        let real_window = with_bundle(
            named(3, 100.0, 100.0, 500.0, 400.0, "访达", "Documents"),
            "com.apple.finder",
            POLICY_REGULAR,
        );
        let out =
            selectable_for_screens(vec![desktop_shell, english_shell, real_window], &[screen()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, 3);
    }

    #[test]
    fn real_accessory_panels_and_pins_are_kept() {
        let windows = vec![
            win(1, 100.0, 100.0, 500.0, 400.0, "App", 0),
            with_bundle(
                win(2, 650.0, 100.0, 300.0, 200.0, "koma-helper", 3),
                "dev.pipi.koma.helper",
                POLICY_ACCESSORY,
            ),
            with_bundle(
                win(3, 200.0, 200.0, 280.0, 180.0, "Spotlight", 8),
                "com.apple.Spotlight",
                POLICY_ACCESSORY,
            ),
            with_bundle(
                win(4, 500.0, 300.0, 180.0, 120.0, "Safari", 101),
                "com.apple.Safari",
                POLICY_REGULAR,
            ),
        ];
        let out = selectable_for_screens(windows, &[screen()]);
        let ids: Vec<u32> = out.iter().map(|w| w.id).collect();
        assert_eq!(ids, vec![1, 2, 3, 4]);
    }

    #[test]
    fn an_accessory_full_screen_shell_is_dropped_but_its_small_panel_stays() {
        let shell = with_bundle(
            win(1, 0.0, 0.0, 1000.0, 800.0, "Launcher", 0),
            "com.example.launcher",
            POLICY_ACCESSORY,
        );
        let panel = with_bundle(
            named(2, 200.0, 200.0, 300.0, 200.0, "Launcher", "Palette"),
            "com.example.launcher",
            POLICY_ACCESSORY,
        );
        let out = selectable_for_screens(vec![shell, panel], &[screen()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, 2);
    }

    #[test]
    fn system_bundle_ids_are_dropped_in_any_language() {
        let windows = vec![
            with_bundle(
                win(1, 0.0, 0.0, 1000.0, 24.0, "控制中心", 3),
                "com.apple.ControlCenter",
                POLICY_ACCESSORY,
            ),
            with_bundle(
                win(2, 0.0, 0.0, 400.0, 300.0, "ScreenSaver", 0),
                "com.apple.ScreenSaver.Engine.legacyScreenSaver",
                POLICY_REGULAR,
            ),
            named(3, 100.0, 100.0, 500.0, 400.0, "Notes", "Note"),
        ];
        let out = selectable_for_screens(windows, &[screen()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, 3);
    }

    #[test]
    fn a_full_screen_popup_click_catcher_is_dropped() {
        let windows = vec![
            win(1, 0.0, 0.0, 1000.0, 800.0, "Framework", 101),
            named(2, 300.0, 300.0, 200.0, 100.0, "Framework", "Menu"),
        ];
        let out = selectable_for_screens(windows, &[screen()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, 2);
    }

    #[test]
    fn the_layer_whitelist_is_exactly_normal_floating_modal_and_popup() {
        for layer in [0, 3, 8, 101] {
            assert!(is_selectable_layer(layer), "layer {layer} must be kept");
        }
        for layer in [-1, 1, 2, 4, 7, 9, 19, 20, 24, 25, 26, 27, 28, 29, 100, 102] {
            assert!(!is_selectable_layer(layer), "layer {layer} must be dropped");
        }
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

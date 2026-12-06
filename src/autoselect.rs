//! The smart automatic-selection engine.
//!
//! The capture overlay asks this module one question at 120 Hz: *what is under
//! the pointer?* That path is pure Rust over immutable data: a front-to-back
//! window list, a map of already harvested sub-rectangles and the displays.
//! No AppKit, no `AXUIElement` IPC and no image analysis runs on it.
//!
//! The expensive half runs once per capture on a background thread
//! ([`spawn_harvest`]):
//!
//! - **Engine A** walks the Accessibility tree of the frontmost windows
//!   (`AXUIElement`) and records meaningful groups, panes, toolbars, rows and
//!   large controls. It is skipped entirely when the process is not trusted,
//!   and `AXIsProcessTrustedWithOptions(prompt: true)` is never called.
//! - **Engine B** analyses the frozen frame in pure Rust when Engine A found
//!   nothing for a window (no permission, Electron/Canvas/games): it detects
//!   the dominant column and row separators of a window and splits it into
//!   the familiar sidebar / top bar / main content panes.
//!
//! Both engines return plain `Rect`s, which is why this module (and the hot
//! path) has no dependency on a window server.

use std::{
    collections::{HashMap, VecDeque},
    ffi::c_void,
    ptr::NonNull,
    time::{Duration, Instant},
};

use objc2_core_foundation::{CFArray, CFRetained, CFString, CFType, CGPoint, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextGetBytesPerRow, CGBitmapContextGetData, CGColorSpace,
    CGContext, CGImage, CGImageAlphaInfo,
};

use crate::{
    geometry::{Point, Rect, Screen},
    windows::WindowInfo,
};

/// What a [`Candidate`] is: a UI block inside a window, a whole window, or
/// the display itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionKind {
    /// An `AXUIElement` group/row/control or a frozen-frame visual pane.
    SubElement,
    /// A top-level or lower overlapping window.
    Window,
    /// The whole display, used when the pointer is over the desktop.
    Screen,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Candidate {
    pub rect: Rect,
    pub window_id: Option<u32>,
    pub kind: RegionKind,
}

/// The immutable snapshot the pointer path reads.
///
/// `windows` is front-to-back (the order `CGWindowListCopyWindowInfo`
/// returns and [`crate::windows::selectable_for_screens`] preserves).
pub struct AutoSelectIndex {
    windows: Vec<WindowInfo>,
    sub_regions: HashMap<u32, Vec<Rect>>,
    screens: Vec<Rect>,
}

impl AutoSelectIndex {
    pub fn new(windows: Vec<WindowInfo>, screens: Vec<Rect>) -> Self {
        AutoSelectIndex {
            windows,
            sub_regions: HashMap::new(),
            screens,
        }
    }

    /// Replaces the window/screen snapshot and drops stale harvested
    /// rectangles (a new capture may have a different window list).
    pub fn reset(&mut self, windows: Vec<WindowInfo>, screens: Vec<Rect>) {
        self.windows = windows;
        self.sub_regions.clear();
        self.screens = screens;
    }

    /// Replaces only the display list (used while keeping a harvest).
    #[allow(dead_code)]
    pub fn set_screens(&mut self, screens: Vec<Rect>) {
        self.screens = screens;
    }

    #[allow(dead_code)]
    pub fn set_sub_regions(&mut self, sub_regions: HashMap<u32, Vec<Rect>>) {
        self.sub_regions = sub_regions;
    }

    /// Folds a late harvest into the index: windows that disappeared since
    /// the harvest started keep no regions.
    pub fn merge_sub_regions(&mut self, sub_regions: HashMap<u32, Vec<Rect>>) {
        self.sub_regions = sub_regions;
        self.sub_regions
            .retain(|id, _| self.windows.iter().any(|w| w.id == *id));
    }

    #[allow(dead_code)]
    pub fn windows(&self) -> &[WindowInfo] {
        &self.windows
    }

    #[allow(dead_code)]
    pub fn screens(&self) -> &[Rect] {
        &self.screens
    }

    pub fn sub_region_count(&self) -> usize {
        self.sub_regions.values().map(Vec::len).sum()
    }

    /// Every distinct selection under `point`, most precise first:
    ///
    /// 1. sub-regions of the frontmost window (smallest area first),
    /// 2. that window itself,
    /// 3. lower overlapping windows, front to back,
    /// 4. the display as the final fallback.
    ///
    /// Sub-regions of windows hidden below the frontmost one never leak
    /// through: the user is looking at the front window, not through it.
    pub fn candidates_at(&self, point: Point) -> Vec<Candidate> {
        let mut out: Vec<Candidate> = Vec::new();
        let front = self
            .windows
            .iter()
            .enumerate()
            .find(|(_, window)| window.bounds.contains(point));
        if let Some((index, window)) = front {
            if let Some(regions) = self.sub_regions.get(&window.id) {
                let mut hits: Vec<Rect> = regions
                    .iter()
                    .copied()
                    .filter(|rect| rect.contains(point))
                    .collect();
                hits.sort_by(|a, b| {
                    area(a)
                        .partial_cmp(&area(b))
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                for rect in hits {
                    if edge_diff(rect, window.bounds) < 8.0 {
                        continue;
                    }
                    if out
                        .last()
                        .is_some_and(|candidate: &Candidate| edge_diff(candidate.rect, rect) < 8.0)
                    {
                        continue;
                    }
                    out.push(Candidate {
                        rect,
                        window_id: Some(window.id),
                        kind: RegionKind::SubElement,
                    });
                }
            }
            out.push(Candidate {
                rect: window.bounds,
                window_id: Some(window.id),
                kind: RegionKind::Window,
            });
            for lower in self.windows.iter().skip(index + 1) {
                if !lower.bounds.contains(point) {
                    continue;
                }
                if out
                    .iter()
                    .any(|candidate| edge_diff(candidate.rect, lower.bounds) < 4.0)
                {
                    continue;
                }
                out.push(Candidate {
                    rect: lower.bounds,
                    window_id: Some(lower.id),
                    kind: RegionKind::Window,
                });
            }
        }
        if let Some(screen) = self.screens.iter().find(|screen| screen.contains(point)) {
            if !out
                .iter()
                .any(|candidate| edge_diff(candidate.rect, *screen) < 4.0)
            {
                out.push(Candidate {
                    rect: *screen,
                    window_id: None,
                    kind: RegionKind::Screen,
                });
            }
        }
        out
    }

    /// The candidate at `depth` (clamped to the last one) and the number of
    /// candidates under the pointer. This is the whole pointer hot path: no
    /// IPC, no image work, only rectangle containment.
    #[allow(dead_code)]
    pub fn pick(&self, point: Point, depth: usize) -> Option<(Candidate, usize)> {
        let candidates = self.candidates_at(point);
        if candidates.is_empty() {
            return None;
        }
        let total = candidates.len();
        let index = depth.min(total - 1);
        Some((candidates[index], total))
    }
}

fn area(rect: &Rect) -> f64 {
    (rect.w.max(0.0)) * (rect.h.max(0.0))
}

fn edge_diff(a: Rect, b: Rect) -> f64 {
    (a.x - b.x)
        .abs()
        .max((a.y - b.y).abs())
        .max((a.right() - b.right()).abs())
        .max((a.bottom() - b.bottom()).abs())
}

// --- Frozen-frame visual panes ---------------------------------------------

/// A separator found in a downscaled luma image. `pos` is a pixel row or
/// column; `strength` combines how much of the span it crosses with the mean
/// absolute gradient, so a high-contrast split beats a faint one.
#[derive(Clone, Copy, Debug)]
struct Line {
    pos: usize,
    strength: f64,
}

/// Detects up to three panes (sidebar + top bar + main content, or a list +
/// detail split) from an 8-bit grayscale rendering of a window.
///
/// This is the AppKit-free half of Engine B: deterministic, allocation
/// bounded by the input, and unit tested in both light and dark palettes.
pub fn detect_visual_subregions_from_luma(
    luma: &[u8],
    width: usize,
    height: usize,
    window_bounds: Rect,
) -> Vec<Rect> {
    if width < 8 || height < 8 || luma.len() < width * height {
        return Vec::new();
    }
    if window_bounds.w < 64.0 || window_bounds.h < 48.0 {
        return Vec::new();
    }
    let sx = window_bounds.w / width as f64;
    let sy = window_bounds.h / height as f64;
    let horizontal = detect_horizontal_lines(luma, width, height, sy);
    let vertical = detect_vertical_lines(luma, width, height, sx);

    let full = Panel {
        x0: 0,
        y0: 0,
        x1: width,
        y1: height,
    };
    let mut leaves = Vec::new();
    if let Some((a, b)) = split_once(full, &horizontal, &vertical) {
        // The second pass refines the larger half: a sidebar split first,
        // then a toolbar/main split inside the content (or the other way
        // around), which covers the classic three-pane layouts.
        let (large, small) = if panel_area(a) >= panel_area(b) {
            (a, b)
        } else {
            (b, a)
        };
        leaves.push(small);
        if let Some((c, d)) = split_once(large, &horizontal, &vertical) {
            leaves.push(c);
            leaves.push(d);
        } else {
            leaves.push(large);
        }
    } else {
        leaves.push(full);
    }

    let mut out = Vec::new();
    for panel in leaves {
        let rect = Rect::new(
            window_bounds.x + panel.x0 as f64 / width as f64 * window_bounds.w,
            window_bounds.y + panel.y0 as f64 / height as f64 * window_bounds.h,
            (panel.x1 - panel.x0) as f64 / width as f64 * window_bounds.w,
            (panel.y1 - panel.y0) as f64 / height as f64 * window_bounds.h,
        );
        if rect.w < 64.0 || rect.h < 48.0 {
            continue;
        }
        // At least one edge must be visibly inside the window: a full-window
        // rectangle would just duplicate the window candidate.
        let inset = [
            (rect.x - window_bounds.x).abs(),
            (window_bounds.right() - rect.right()).abs(),
            (rect.y - window_bounds.y).abs(),
            (window_bounds.bottom() - rect.bottom()).abs(),
        ];
        if !inset.iter().any(|d| *d >= 10.0) {
            continue;
        }
        if out.iter().any(|kept: &Rect| edge_diff(*kept, rect) < 4.0) {
            continue;
        }
        out.push(rect);
    }
    out.sort_by(|a, b| {
        area(a)
            .partial_cmp(&area(b))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out.truncate(16);
    out
}

/// A rectangle in downscaled-image pixels; `x1`/`y1` are exclusive.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Panel {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

fn panel_area(panel: Panel) -> usize {
    panel.x1.saturating_sub(panel.x0) * panel.y1.saturating_sub(panel.y0)
}

// Modern macOS palettes separate a sidebar from its content with a very
// slight fill difference instead of a dark hairline: light mode is often
// `#F5F5F7` (246) next to `#FFFFFF` (255), dark mode `#1E1E1E` (30) next to
// `#262626` (38). After the 320 px downscale that is a step of 6–9, which the
// old `first >= 10 || second >= 12` threshold missed. A line now counts when
// it is either a strong edge across most of the span, or a soft two-tone
// step between the 3 px means on each side of the cut.
const STRONG_FIRST: i32 = 8;
const STRONG_SECOND: i32 = 10;
const SOFT_FIRST: i32 = 4;
const SOFT_SECOND: i32 = 5;
const SOFT_MEAN_STEP: f64 = 6.0;
const STRONG_COVERAGE: f64 = 0.55;
const SOFT_COVERAGE: f64 = 0.65;

fn detect_horizontal_lines(luma: &[u8], width: usize, height: usize, sy: f64) -> Vec<Line> {
    let inset = ((28.0 / sy.max(0.001)).ceil() as usize).max(2);
    let nms = ((24.0 / sy.max(0.001)).round() as usize).max(1);
    let mut found = Vec::new();
    if height <= inset * 2 + 1 || width == 0 {
        return found;
    }
    for y in inset..height - inset {
        let mut strong_hits = 0usize;
        let mut soft_hits = 0usize;
        let mut sum = 0i64;
        for x in 0..width {
            let row = y * width + x;
            let current = luma[row] as i32;
            let up = luma[row - width] as i32;
            let down = luma[row + width] as i32;
            let first = (current - up).abs();
            let second = (down - up).abs();
            if first >= STRONG_FIRST || second >= STRONG_SECOND {
                strong_hits += 1;
            }
            if (first >= SOFT_FIRST || second >= SOFT_SECOND)
                && soft_step_horizontal(luma, width, height, y, x)
            {
                soft_hits += 1;
            }
            sum += first.max(second) as i64;
        }
        let strong = strong_hits as f64 / width as f64;
        let soft = soft_hits as f64 / width as f64;
        if strong >= STRONG_COVERAGE || soft >= SOFT_COVERAGE {
            found.push(Line {
                pos: y,
                strength: strong.max(soft) * 1000.0 + sum as f64 / width as f64,
            });
        }
    }
    suppress(found, nms)
}

fn detect_vertical_lines(luma: &[u8], width: usize, height: usize, sx: f64) -> Vec<Line> {
    let inset = ((40.0 / sx.max(0.001)).ceil() as usize).max(2);
    let nms = ((36.0 / sx.max(0.001)).round() as usize).max(1);
    let mut found = Vec::new();
    if width <= inset * 2 + 1 || height == 0 {
        return found;
    }
    for x in inset..width - inset {
        let mut strong_hits = 0usize;
        let mut soft_hits = 0usize;
        let mut sum = 0i64;
        for y in 0..height {
            let row = y * width + x;
            let current = luma[row] as i32;
            let left = luma[row - 1] as i32;
            let right = luma[row + 1] as i32;
            let first = (current - left).abs();
            let second = (right - left).abs();
            if first >= STRONG_FIRST || second >= STRONG_SECOND {
                strong_hits += 1;
            }
            if (first >= SOFT_FIRST || second >= SOFT_SECOND)
                && soft_step_vertical(luma, width, x, y)
            {
                soft_hits += 1;
            }
            sum += first.max(second) as i64;
        }
        let strong = strong_hits as f64 / height as f64;
        let soft = soft_hits as f64 / height as f64;
        if strong >= STRONG_COVERAGE || soft >= SOFT_COVERAGE {
            found.push(Line {
                pos: x,
                strength: strong.max(soft) * 1000.0 + sum as f64 / height as f64,
            });
        }
    }
    suppress(found, nms)
}

/// The mean of rows `y0..y1` at column `x`, or `None` for an empty range.
fn mean_rows(luma: &[u8], width: usize, y0: usize, y1: usize, x: usize) -> Option<f64> {
    if y1 <= y0 {
        return None;
    }
    let mut sum = 0u32;
    for y in y0..y1 {
        sum += luma[y * width + x] as u32;
    }
    Some(sum as f64 / (y1 - y0) as f64)
}

/// The mean of columns `x0..x1` at row `y`, or `None` for an empty range.
fn mean_columns(luma: &[u8], width: usize, x0: usize, x1: usize, y: usize) -> Option<f64> {
    if x1 <= x0 {
        return None;
    }
    let mut sum = 0u32;
    for x in x0..x1 {
        sum += luma[y * width + x] as u32;
    }
    Some(sum as f64 / (x1 - x0) as f64)
}

/// Whether the cut *after* row `y` separates two 3 px bands by at least
/// [`SOFT_MEAN_STEP`] grey levels. Two or three pixels each side is enough
/// to ignore text and anti-aliasing while still resolving a one-pixel
/// separator.
fn soft_step_horizontal(luma: &[u8], width: usize, height: usize, y: usize, x: usize) -> bool {
    let before = mean_rows(luma, width, y.saturating_sub(2), y + 1, x);
    let after = mean_rows(luma, width, y + 1, (y + 4).min(height), x);
    match (before, after) {
        (Some(before), Some(after)) => (before - after).abs() >= SOFT_MEAN_STEP,
        _ => false,
    }
}

fn soft_step_vertical(luma: &[u8], width: usize, x: usize, y: usize) -> bool {
    let before = mean_columns(luma, width, x.saturating_sub(2), x + 1, y);
    let after = mean_columns(luma, width, x + 1, (x + 4).min(width), y);
    match (before, after) {
        (Some(before), Some(after)) => (before - after).abs() >= SOFT_MEAN_STEP,
        _ => false,
    }
}

/// Non-maximum suppression by position, strongest first, at most two lines.
fn suppress(mut lines: Vec<Line>, min_distance: usize) -> Vec<Line> {
    lines.sort_by(|a, b| {
        b.strength
            .partial_cmp(&a.strength)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.pos.cmp(&b.pos))
    });
    let mut out: Vec<Line> = Vec::new();
    for line in lines {
        if out
            .iter()
            .any(|kept| kept.pos.abs_diff(line.pos) < min_distance)
        {
            continue;
        }
        out.push(line);
        if out.len() == 2 {
            break;
        }
    }
    out
}

/// Splits `region` at the strongest line inside it, if any. The strongest
/// vertical or horizontal separator wins; lines that would only shave a
/// couple of pixels off an edge are ignored.
fn split_once(region: Panel, horizontal: &[Line], vertical: &[Line]) -> Option<(Panel, Panel)> {
    let mut best: Option<(f64, Line, bool)> = None;
    for line in horizontal {
        if line.pos <= region.y0 + 2 || line.pos >= region.y1.saturating_sub(2) {
            continue;
        }
        if best.is_none_or(|(strength, _, _)| line.strength > strength) {
            best = Some((line.strength, *line, true));
        }
    }
    for line in vertical {
        if line.pos <= region.x0 + 2 || line.pos >= region.x1.saturating_sub(2) {
            continue;
        }
        if best.is_none_or(|(strength, _, _)| line.strength > strength) {
            best = Some((line.strength, *line, false));
        }
    }
    let (_, line, is_horizontal) = best?;
    // `line.pos` is the last row/column *before* the transition (the
    // detector fires on the row whose neighbour already changed), so the
    // cut belongs on its far side.
    let cut = line.pos + 1;
    if is_horizontal {
        let top = Panel { y1: cut, ..region };
        let bottom = Panel { y0: cut, ..region };
        if panel_area(top) == 0 || panel_area(bottom) == 0 {
            return None;
        }
        Some((top, bottom))
    } else {
        let left = Panel { x1: cut, ..region };
        let right = Panel { x0: cut, ..region };
        if panel_area(left) == 0 || panel_area(right) == 0 {
            return None;
        }
        Some((left, right))
    }
}

/// Renders the part of a frozen frame occupied by `window` into a downscaled
/// 8-bit grayscale buffer (longest side ≤ 320 px, ~100 KB) and detects its
/// panes. The buffer is dropped when this function returns.
pub fn detect_visual_subregions(
    image: &CGImage,
    screen: &Screen,
    window: &WindowInfo,
) -> Vec<Rect> {
    let bounds = window.bounds.intersect(&screen.frame);
    if bounds.w < 64.0 || bounds.h < 48.0 {
        return Vec::new();
    }
    let Some((luma, width, height)) = luma_for_window(image, screen, bounds) else {
        return Vec::new();
    };
    detect_visual_subregions_from_luma(&luma, width, height, bounds)
}

fn luma_for_window(
    image: &CGImage,
    screen: &Screen,
    bounds: Rect,
) -> Option<(Vec<u8>, usize, usize)> {
    let local_x = (bounds.x - screen.frame.x) * screen.scale;
    let local_y = (bounds.y - screen.frame.y) * screen.scale;
    let pixel_w = (bounds.w * screen.scale).round().max(1.0) as usize;
    let pixel_h = (bounds.h * screen.scale).round().max(1.0) as usize;
    let image_w = CGImage::width(Some(image));
    let image_h = CGImage::height(Some(image));
    if image_w == 0 || image_h == 0 {
        return None;
    }
    let crop = Rect::new(
        local_x.round().clamp(0.0, image_w as f64) as f64,
        local_y.round().clamp(0.0, image_h as f64) as f64,
        pixel_w as f64,
        pixel_h as f64,
    );
    let crop = crop.intersect(&Rect::new(0.0, 0.0, image_w as f64, image_h as f64));
    if crop.w < 1.0 || crop.h < 1.0 {
        return None;
    }
    let factor = (320.0 / crop.w.max(crop.h)).min(1.0);
    let width = ((crop.w * factor).round() as usize).max(1);
    let height = ((crop.h * factor).round() as usize).max(1);

    let space = CGColorSpace::new_device_gray()?;
    // Row bytes are 16-aligned as CoreGraphics prefers; the copy below
    // reads at most `width` bytes from each row and ignores the padding.
    let bytes_per_row = (width + 15) & !15;
    // SAFETY: a fresh malloc-backed 8-bit gray bitmap owned by this call.
    let ctx = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            width,
            height,
            8,
            bytes_per_row,
            Some(&space),
            CGImageAlphaInfo::None.0,
        )
    }?;
    let crop_rect = objc2_core_foundation::CGRect::new(
        CGPoint::new(crop.x, crop.y),
        CGSize::new(crop.w, crop.h),
    );
    // SAFETY: reading a region of the frozen frame does not mutate it.
    let cropped = CGImage::with_image_in_rect(Some(image), crop_rect)?;
    let dest = objc2_core_foundation::CGRect::new(
        CGPoint::new(0.0, 0.0),
        CGSize::new(width as f64, height as f64),
    );
    CGContext::draw_image(Some(&ctx), dest, Some(&cropped));

    let data = CGBitmapContextGetData(Some(&ctx)) as *const u8;
    if data.is_null() {
        return None;
    }
    let stride = CGBitmapContextGetBytesPerRow(Some(&ctx));
    let mut luma = vec![0u8; width * height];
    for row in 0..height {
        // SAFETY: `ctx` owns `height` rows of `stride` bytes and each row has
        // at least `width` gray pixels.
        unsafe {
            std::ptr::copy_nonoverlapping(
                data.add(row * stride),
                luma[row * width..].as_mut_ptr(),
                width,
            );
        }
    }
    Some((luma, width, height))
}

// --- Engine A: AXUIElement -------------------------------------------------

/// One 90 ms budget for the whole harvest, so a hung app cannot delay the
/// first paint or the helper's eventual exit.
const AX_BUDGET: Duration = Duration::from_millis(90);
/// The per-application messaging timeout: an unresponsive app blocks at
/// most 30 ms instead of the framework default (multiple seconds).
const AX_APP_TIMEOUT_SECONDS: f32 = 0.03;
const AX_MAX_DEPTH: usize = 7;
const AX_MAX_NODES: usize = 320;
const AX_MAX_REGIONS: usize = 48;

const AX_ERROR_SUCCESS: i32 = 0;
const AX_VALUE_CGPOINT: u32 = 1;
const AX_VALUE_CGSIZE: u32 = 2;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXUIElementCreateApplication(pid: i32) -> *const c_void;
    fn AXUIElementCopyAttributeValue(
        element: *const c_void,
        attribute: *const c_void,
        value: *mut *const c_void,
    ) -> i32;
    fn AXUIElementSetMessagingTimeout(element: *const c_void, seconds: f32) -> i32;
    fn AXValueGetValue(value: *const c_void, kind: u32, out: *mut c_void) -> u8;
}

struct AxAttrs {
    windows: CFRetained<CFString>,
    children: CFRetained<CFString>,
    role: CFRetained<CFString>,
    position: CFRetained<CFString>,
    size: CFRetained<CFString>,
}

impl AxAttrs {
    fn new() -> Self {
        AxAttrs {
            windows: CFString::from_static_str("AXWindows"),
            children: CFString::from_static_str("AXChildren"),
            role: CFString::from_static_str("AXRole"),
            position: CFString::from_static_str("AXPosition"),
            size: CFString::from_static_str("AXSize"),
        }
    }
}

fn cf_ptr(value: &CFRetained<CFType>) -> *const c_void {
    CFRetained::as_ptr(value).as_ptr() as *const c_void
}

fn attr_ptr(attr: &CFString) -> *const c_void {
    attr as *const CFString as *const c_void
}

fn owned(pointer: *const c_void) -> Option<CFRetained<CFType>> {
    NonNull::new(pointer as *mut CFType).map(|pointer| {
        // SAFETY: every AX `Copy` attribute/creation returns a +1
        // CoreFoundation object; taking ownership releases it exactly once.
        unsafe { CFRetained::from_raw(pointer) }
    })
}

fn copy_attribute(element: *const c_void, attribute: &CFString) -> Option<CFRetained<CFType>> {
    let mut value: *const c_void = std::ptr::null();
    // SAFETY: `element` is a live AXUIElement, `attribute` a CFString and
    // `value` a valid out-slot.
    let error = unsafe {
        AXUIElementCopyAttributeValue(
            element,
            attr_ptr(attribute),
            &mut value as *mut *const c_void,
        )
    };
    if error != AX_ERROR_SUCCESS {
        None
    } else {
        owned(value)
    }
}

fn attribute_string(element: *const c_void, attribute: &CFString) -> Option<String> {
    let value = copy_attribute(element, attribute)?;
    value
        .downcast_ref::<CFString>()
        .map(|string| string.to_string())
}

fn attribute_rect(element: *const c_void, attrs: &AxAttrs) -> Option<Rect> {
    let position = copy_attribute(element, &attrs.position)?;
    let size = copy_attribute(element, &attrs.size)?;
    let mut point = CGPoint::new(0.0, 0.0);
    let mut extent = CGSize::new(0.0, 0.0);
    // SAFETY: the AXValue carry CGPoint/CGSize payloads and the out-slots
    // match those layouts.
    let has_position = unsafe {
        AXValueGetValue(
            cf_ptr(&position),
            AX_VALUE_CGPOINT,
            (&mut point as *mut CGPoint).cast::<c_void>(),
        )
    };
    let has_size = unsafe {
        AXValueGetValue(
            cf_ptr(&size),
            AX_VALUE_CGSIZE,
            (&mut extent as *mut CGSize).cast::<c_void>(),
        )
    };
    if has_position == 0 || has_size == 0 {
        return None;
    }
    Some(Rect::new(point.x, point.y, extent.width, extent.height))
}

fn is_container(role: &str) -> bool {
    matches!(
        role,
        "AXGroup"
            | "AXScrollArea"
            | "AXSplitGroup"
            | "AXTabGroup"
            | "AXToolbar"
            | "AXSheet"
            | "AXDrawer"
            | "AXPopover"
            | "AXWebArea"
            | "AXList"
            | "AXOutline"
            | "AXTable"
            | "AXBrowser"
            | "AXLayoutArea"
            | "AXSection"
            | "AXArticle"
            | "AXNavigation"
            | "AXMain"
            | "AXComplementary"
            | "AXRow"
            | "AXCell"
            | "AXImage"
            | "AXTextArea"
            | "AXBox"
    )
}

fn is_large_control(role: &str) -> bool {
    matches!(role, "AXButton" | "AXTextField" | "AXPopUpButton")
}

fn role_minimum(role: &str) -> Option<(f64, f64)> {
    if is_container(role) {
        Some((44.0, 32.0))
    } else if is_large_control(role) {
        Some((64.0, 32.0))
    } else {
        None
    }
}

fn collect_ax_subregions(windows: &[WindowInfo]) -> HashMap<u32, Vec<Rect>> {
    let mut out: HashMap<u32, Vec<Rect>> = HashMap::new();
    // Read-only trust check: this never shows the system permission prompt.
    // SAFETY: AXIsProcessTrusted has no arguments and no side effects.
    if unsafe { AXIsProcessTrusted() } == 0 {
        log::info!("autoselect: accessibility not granted; visual engine only");
        return out;
    }
    let deadline = Instant::now() + AX_BUDGET;
    let attrs = AxAttrs::new();

    let mut by_pid: HashMap<i32, Vec<&WindowInfo>> = HashMap::new();
    for window in windows.iter().take(4) {
        by_pid.entry(window.owner_pid).or_default().push(window);
    }

    for (pid, app_windows) in by_pid {
        if Instant::now() >= deadline {
            break;
        }
        // SAFETY: creates a +1 AXUIElement for a live process id.
        let Some(app) = owned(unsafe { AXUIElementCreateApplication(pid) }) else {
            continue;
        };
        // SAFETY: `app` is a live AXUIElement; a short timeout only affects
        // this harvest thread.
        unsafe {
            AXUIElementSetMessagingTimeout(cf_ptr(&app), AX_APP_TIMEOUT_SECONDS);
        }
        let Some(array) = copy_attribute(cf_ptr(&app), &attrs.windows) else {
            continue;
        };
        // SAFETY: `AXWindows` is a CFArray of AXUIElement (CFType) objects;
        // the borrow lives only as long as the retained array.
        let array = unsafe { &*(CFRetained::as_ptr(&array).as_ptr() as *const CFArray<CFType>) };
        let ax_windows: Vec<CFRetained<CFType>> = (0..array.len())
            .filter_map(|index| array.get(index))
            .collect();
        if ax_windows.is_empty() {
            continue;
        }
        let ax_rects: Vec<Option<Rect>> = ax_windows
            .iter()
            .map(|window| attribute_rect(cf_ptr(window), &attrs))
            .collect();
        for window in &app_windows {
            if Instant::now() >= deadline {
                break;
            }
            let matched = ax_rects
                .iter()
                .position(|rect| rect.is_some_and(|rect| edge_diff(rect, window.bounds) <= 16.0));
            // Some apps expose no `AXWindow` frame. When this app has exactly
            // one candidate in the visible list, the first AX window is
            // unambiguous and a good fallback.
            let index = matched.or_else(|| (app_windows.len() == 1).then_some(0));
            let Some(index) = index else {
                continue;
            };
            let Some(ax_window) = ax_windows.get(index) else {
                continue;
            };
            let regions =
                collect_window_regions(ax_window.clone(), window.bounds, &attrs, deadline);
            if !regions.is_empty() {
                log::debug!(
                    "autoselect: AX found {} sub-region(s) in {} '{}'",
                    regions.len(),
                    window.owner,
                    window.title
                );
            }
            out.insert(window.id, regions);
        }
    }
    out
}

fn collect_window_regions(
    root: CFRetained<CFType>,
    bounds: Rect,
    attrs: &AxAttrs,
    deadline: Instant,
) -> Vec<Rect> {
    let mut found = Vec::new();
    let mut queue: VecDeque<(CFRetained<CFType>, usize)> = VecDeque::new();
    queue.push_back((root, 0));
    let mut nodes = 0usize;
    while let Some((element, depth)) = queue.pop_front() {
        if nodes % 16 == 0 && Instant::now() >= deadline {
            break;
        }
        nodes += 1;
        if nodes > AX_MAX_NODES {
            break;
        }
        let pointer = cf_ptr(&element);
        if let Some(role) = attribute_string(pointer, &attrs.role)
            && let Some((min_w, min_h)) = role_minimum(&role)
            && let Some(rect) = attribute_rect(pointer, attrs)
        {
            let clipped = rect.intersect(&bounds);
            if clipped.w >= min_w && clipped.h >= min_h && !is_full_shell(clipped, bounds) {
                found.push(clipped);
            }
        }
        if depth >= AX_MAX_DEPTH {
            continue;
        }
        let Some(children) = copy_attribute(pointer, &attrs.children) else {
            continue;
        };
        // SAFETY: `AXChildren` is a CFArray of CFType elements; retained
        // elements stay alive after the array is released.
        let children =
            unsafe { &*(CFRetained::as_ptr(&children).as_ptr() as *const CFArray<CFType>) };
        for index in 0..children.len() {
            if nodes + queue.len() >= AX_MAX_NODES {
                break;
            }
            if let Some(child) = children.get(index) {
                queue.push_back((child, depth + 1));
            }
        }
    }
    finish_regions(found, bounds)
}

fn is_full_shell(rect: Rect, bounds: Rect) -> bool {
    let insets = [
        (rect.x - bounds.x).abs(),
        (bounds.right() - rect.right()).abs(),
        (rect.y - bounds.y).abs(),
        (bounds.bottom() - rect.bottom()).abs(),
    ];
    if insets.iter().all(|inset| *inset <= 6.0) {
        return true;
    }
    let window_area = area(&bounds);
    window_area > 0.0 && area(&rect) >= window_area * 0.96
}

fn finish_regions(mut found: Vec<Rect>, bounds: Rect) -> Vec<Rect> {
    found.retain(|rect| {
        !rect.is_empty()
            && rect.x >= bounds.x - 0.5
            && rect.y >= bounds.y - 0.5
            && rect.right() <= bounds.right() + 0.5
            && rect.bottom() <= bounds.bottom() + 0.5
    });
    found.sort_by(|a, b| {
        area(a)
            .partial_cmp(&area(b))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut out: Vec<Rect> = Vec::with_capacity(found.len());
    for rect in found {
        if out.iter().any(|kept| edge_diff(*kept, rect) <= 6.0) {
            continue;
        }
        out.push(rect);
        if out.len() == AX_MAX_REGIONS {
            break;
        }
    }
    out
}

// --- Background harvest ----------------------------------------------------

/// The image wrapper that makes the retained `CGImage` movable to the
/// harvest thread. Core Graphics images are immutable once created, so
/// reading them from one background thread is safe; the retain keeps the
/// pixels alive even after the session replaces its frozen frame.
struct SendImage(CFRetained<CGImage>);
// SAFETY: `CGImage` is immutable and only read (rendered) on this thread.
unsafe impl Send for SendImage {}

/// Runs both engines off the main thread and delivers the rectangles through
/// `done` (the caller hops back to the main queue). The frozen frame is kept
/// alive until the analysis finishes and released immediately afterwards.
pub fn spawn_harvest<F>(
    screen: Screen,
    windows: Vec<WindowInfo>,
    image: CFRetained<CGImage>,
    done: F,
) where
    F: FnOnce(HashMap<u32, Vec<Rect>>) + Send + 'static,
{
    if windows.is_empty() {
        return;
    }
    let image = SendImage(image);
    let _ = std::thread::Builder::new()
        .name("koma-autoselect".to_owned())
        .spawn(move || {
            let started = Instant::now();
            let mut regions = collect_ax_subregions(&windows);
            let ax_ms = started.elapsed().as_secs_f64() * 1000.0;
            // Engine B only covers windows Engine A left empty, and only the
            // first three: more is not worth another frame of analysis.
            for window in windows.iter().take(3) {
                let empty = regions.get(&window.id).is_none_or(Vec::is_empty);
                if !empty {
                    continue;
                }
                let visual = detect_visual_subregions(&image.0, &screen, window);
                if !visual.is_empty() {
                    regions.insert(window.id, visual);
                }
            }
            log::info!(
                "autoselect: {} sub-region(s) for {} window(s) in {:.1} ms (AX {:.1} ms)",
                regions.values().map(Vec::len).sum::<usize>(),
                regions.len(),
                started.elapsed().as_secs_f64() * 1000.0,
                ax_ms
            );
            done(regions);
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(id: u32, x: f64, y: f64, w: f64, h: f64, owner: &str) -> WindowInfo {
        WindowInfo {
            id,
            bounds: Rect::new(x, y, w, h),
            layer: 0,
            alpha: 1.0,
            owner_pid: 100,
            owner: owner.into(),
            title: String::new(),
            bundle_id: String::new(),
            activation_policy: 0,
        }
    }

    fn assert_rect(actual: Rect, expected: Rect) {
        let close = (actual.x - expected.x).abs() < 0.75
            && (actual.y - expected.y).abs() < 0.75
            && (actual.w - expected.w).abs() < 0.75
            && (actual.h - expected.h).abs() < 0.75;
        assert!(close, "expected {expected:?}, got {actual:?}");
    }

    #[test]
    fn the_frontmost_sub_regions_come_first_then_window_then_lower_window_then_screen() {
        let front = win(1, 100.0, 100.0, 600.0, 400.0, "Front");
        let back = win(2, 50.0, 50.0, 700.0, 500.0, "Back");
        let mut index = AutoSelectIndex::new(
            vec![front.clone(), back.clone()],
            vec![Rect::new(0.0, 0.0, 1000.0, 800.0)],
        );
        let mut regions = HashMap::new();
        regions.insert(
            front.id,
            vec![
                Rect::new(300.0, 150.0, 200.0, 100.0),
                Rect::new(150.0, 150.0, 100.0, 80.0),
                Rect::new(100.0, 100.0, 600.0, 400.0),
            ],
        );
        // A lower window's sub-region must never leak through the front one.
        regions.insert(back.id, vec![Rect::new(320.0, 160.0, 60.0, 40.0)]);
        index.set_sub_regions(regions);

        let candidates = index.candidates_at(Point::new(330.0, 180.0));
        let kinds: Vec<RegionKind> = candidates.iter().map(|c| c.kind).collect();
        assert_eq!(
            kinds,
            vec![
                RegionKind::SubElement,
                RegionKind::Window,
                RegionKind::Window,
                RegionKind::Screen
            ]
        );
        // Smallest sub-region first (the 100×80 one does not contain x=330).
        assert_eq!(candidates[0].rect, Rect::new(300.0, 150.0, 200.0, 100.0));
        assert_eq!(candidates[1].rect, front.bounds);
        assert_eq!(candidates[2].rect, back.bounds);
        assert_eq!(candidates[3].rect, Rect::new(0.0, 0.0, 1000.0, 800.0));
        assert!(candidates[3].window_id.is_none());
        // The hidden back-window sub-region never appears.
        assert!(
            candidates
                .iter()
                .all(|c| c.rect != Rect::new(320.0, 160.0, 60.0, 40.0))
        );
    }

    #[test]
    fn sub_regions_are_smallest_first_and_near_window_shells_are_skipped() {
        let front = win(1, 100.0, 100.0, 600.0, 400.0, "Front");
        let mut index = AutoSelectIndex::new(vec![front.clone()], vec![]);
        let mut regions = HashMap::new();
        regions.insert(
            front.id,
            vec![
                Rect::new(300.0, 150.0, 200.0, 100.0),
                Rect::new(150.0, 150.0, 100.0, 80.0),
                Rect::new(101.0, 101.0, 598.0, 398.0),
            ],
        );
        index.set_sub_regions(regions);
        let candidates = index.candidates_at(Point::new(200.0, 180.0));
        // Point is inside the 100×80 sub-region; it is not inside the 200×100
        // one (x=200 is its left edge, excluded by `contains`).
        assert_eq!(candidates[0].rect, Rect::new(150.0, 150.0, 100.0, 80.0));
        let near_shell = Rect::new(101.0, 101.0, 598.0, 398.0);
        assert!(candidates.iter().all(|c| c.rect != near_shell));
    }

    #[test]
    fn empty_desktop_falls_back_to_the_whole_screen() {
        let index = AutoSelectIndex::new(
            vec![win(1, 100.0, 100.0, 200.0, 200.0, "App")],
            vec![Rect::new(0.0, 0.0, 1000.0, 800.0)],
        );
        let candidates = index.candidates_at(Point::new(900.0, 700.0));
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].kind, RegionKind::Screen);
        assert_eq!(candidates[0].rect, Rect::new(0.0, 0.0, 1000.0, 800.0));
    }

    #[test]
    fn depth_is_clamped_to_the_last_candidate() {
        let index = AutoSelectIndex::new(
            vec![win(1, 0.0, 0.0, 500.0, 500.0, "App")],
            vec![Rect::new(0.0, 0.0, 1000.0, 800.0)],
        );
        let point = Point::new(100.0, 100.0);
        let (first, total) = index.pick(point, 0).unwrap();
        assert_eq!(first.kind, RegionKind::Window);
        assert_eq!(total, 2);
        let (last, _) = index.pick(point, 99).unwrap();
        assert_eq!(last.kind, RegionKind::Screen);
    }

    fn three_pane_luma(sidebar: u8, topbar: u8, main: u8) -> (Vec<u8>, usize, usize) {
        // 320×240 pixels for an 800×600 pt window: the sidebar ends at
        // 200 pt (80 px), the top bar at 150 pt (60 px).
        let (width, height) = (320usize, 240usize);
        let mut luma = vec![0u8; width * height];
        for y in 0..height {
            for x in 0..width {
                luma[y * width + x] = if x < 80 {
                    sidebar
                } else if y < 60 {
                    topbar
                } else {
                    main
                };
            }
        }
        (luma, width, height)
    }

    #[test]
    fn a_light_three_pane_layout_detects_sidebar_topbar_and_main() {
        let (luma, width, height) = three_pane_luma(44, 211, 232);
        let bounds = Rect::new(100.0, 50.0, 800.0, 600.0);
        let regions = detect_visual_subregions_from_luma(&luma, width, height, bounds);
        assert_eq!(regions.len(), 3, "regions: {regions:?}");
        assert_rect(regions[0], Rect::new(300.0, 50.0, 600.0, 150.0));
        assert_rect(regions[1], Rect::new(100.0, 50.0, 200.0, 600.0));
        assert_rect(regions[2], Rect::new(300.0, 200.0, 600.0, 450.0));
    }

    #[test]
    fn a_dark_three_pane_layout_detects_the_same_panes() {
        let (luma, width, height) = three_pane_luma(16, 42, 58);
        let bounds = Rect::new(0.0, 0.0, 800.0, 600.0);
        let regions = detect_visual_subregions_from_luma(&luma, width, height, bounds);
        assert_eq!(regions.len(), 3, "regions: {regions:?}");
        assert_rect(regions[0], Rect::new(200.0, 0.0, 600.0, 150.0));
        assert_rect(regions[1], Rect::new(0.0, 0.0, 200.0, 600.0));
        assert_rect(regions[2], Rect::new(200.0, 150.0, 600.0, 450.0));
    }

    #[test]
    fn a_low_contrast_apple_light_sidebar_is_detected() {
        // Light macOS: sidebar #F5F5F7 (246), content white 255. There is no
        // dark hairline at all, only a 9-level fill difference.
        let (width, height) = (320usize, 240usize);
        let mut luma = vec![255u8; width * height];
        for y in 0..height {
            for x in 0..80 {
                luma[y * width + x] = 246;
            }
        }
        let bounds = Rect::new(100.0, 50.0, 800.0, 600.0);
        let regions = detect_visual_subregions_from_luma(&luma, width, height, bounds);
        assert_eq!(regions.len(), 2, "regions: {regions:?}");
        assert_rect(regions[0], Rect::new(100.0, 50.0, 200.0, 600.0));
        assert_rect(regions[1], Rect::new(300.0, 50.0, 600.0, 600.0));
    }

    #[test]
    fn a_faint_seven_level_sidebar_uses_the_soft_two_tone_path() {
        // Sidebar #F8F8F8 (248) vs content 255: below the old 10/12
        // threshold and below the new strong 8/10 one, so only the two-tone
        // local-mean comparison can find the split.
        let (width, height) = (320usize, 240usize);
        let mut luma = vec![255u8; width * height];
        for y in 0..height {
            for x in 0..80 {
                luma[y * width + x] = 248;
            }
        }
        let bounds = Rect::new(0.0, 0.0, 800.0, 600.0);
        let regions = detect_visual_subregions_from_luma(&luma, width, height, bounds);
        assert_eq!(regions.len(), 2, "regions: {regions:?}");
        assert_rect(regions[0], Rect::new(0.0, 0.0, 200.0, 600.0));
        assert_rect(regions[1], Rect::new(200.0, 0.0, 600.0, 600.0));
    }

    #[test]
    fn a_gentle_gradient_with_noise_is_not_split() {
        let (width, height) = (320usize, 240usize);
        let mut luma = vec![0u8; width * height];
        for y in 0..height {
            for x in 0..width {
                // ~0.04 grey levels per pixel: a smooth, nearly flat wash
                // with a little sensor-like noise.
                let base = 120.0 + 12.0 * x as f64 / width as f64;
                let noise = ((x * 7 + y * 13) % 5) as f64 - 2.0;
                luma[y * width + x] = (base + noise).round().clamp(0.0, 255.0) as u8;
            }
        }
        let regions = detect_visual_subregions_from_luma(
            &luma,
            width,
            height,
            Rect::new(0.0, 0.0, 800.0, 600.0),
        );
        assert!(regions.is_empty(), "regions: {regions:?}");
    }

    #[test]
    fn a_uniform_window_has_no_visual_panes() {
        let (width, height) = (320usize, 240usize);
        let luma = vec![120u8; width * height];
        let regions = detect_visual_subregions_from_luma(
            &luma,
            width,
            height,
            Rect::new(0.0, 0.0, 800.0, 600.0),
        );
        assert!(regions.is_empty());
    }

    #[test]
    fn a_one_pixel_divider_is_detected_once() {
        // A 1 px dark hairline at 120 px on an otherwise uniform pane.
        let (width, height) = (320usize, 240usize);
        let mut luma = vec![210u8; width * height];
        for x in 0..width {
            luma[120 * width + x] = 90;
        }
        let lines = detect_horizontal_lines(&luma, width, height, 600.0 / 240.0);
        assert!(!lines.is_empty());
        assert!(lines.iter().any(|line| line.pos.abs_diff(120) <= 1));
    }

    #[test]
    fn the_frozen_frame_luma_is_top_down() {
        use objc2_core_graphics::{
            CGBitmapContextCreateImage, CGColor, CGImageAlphaInfo, CGImageByteOrderInfo,
        };
        let space = CGColorSpace::new_device_rgb().unwrap();
        let info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
        let ctx = unsafe {
            CGBitmapContextCreate(std::ptr::null_mut(), 100, 100, 8, 400, Some(&space), info)
        }
        .unwrap();
        // CoreGraphics' context origin is bottom-left: y=50..100 is the
        // *top* half of the resulting image.
        let white = CGColor::new_generic_rgb(1.0, 1.0, 1.0, 1.0);
        CGContext::set_fill_color_with_color(Some(&ctx), Some(&white));
        CGContext::fill_rect(
            Some(&ctx),
            objc2_core_foundation::CGRect::new(CGPoint::new(0.0, 50.0), CGSize::new(100.0, 50.0)),
        );
        let image = CGBitmapContextCreateImage(Some(&ctx)).unwrap();
        let screen = Screen {
            id: 1,
            frame: Rect::new(0.0, 0.0, 100.0, 100.0),
            scale: 1.0,
        };
        let (luma, width, height) =
            luma_for_window(&image, &screen, Rect::new(0.0, 0.0, 100.0, 100.0)).unwrap();
        assert!(width >= 1 && height >= 1);
        assert!(luma[0] > 200, "top row should be white, got {}", luma[0]);
        assert!(
            luma[(height - 1) * width] < 50,
            "bottom row should be black, got {}",
            luma[(height - 1) * width]
        );
    }

    #[test]
    fn the_visual_engine_reads_the_frozen_frame_end_to_end() {
        use objc2_core_graphics::{
            CGBitmapContextCreateImage, CGColor, CGImageAlphaInfo, CGImageByteOrderInfo,
        };
        let (width, height) = (320usize, 240usize);
        let space = CGColorSpace::new_device_rgb().unwrap();
        let info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
        let ctx = unsafe {
            CGBitmapContextCreate(
                std::ptr::null_mut(),
                width,
                height,
                8,
                width * 4,
                Some(&space),
                info,
            )
        }
        .unwrap();
        let fill = |r: f64, g: f64, b: f64, rect: objc2_core_foundation::CGRect| {
            let colour = CGColor::new_generic_rgb(r, g, b, 1.0);
            CGContext::set_fill_color_with_color(Some(&ctx), Some(&colour));
            CGContext::fill_rect(Some(&ctx), rect);
        };
        let rect = |x: f64, y: f64, w: f64, h: f64| {
            objc2_core_foundation::CGRect::new(CGPoint::new(x, y), CGSize::new(w, h))
        };
        // Main 232, sidebar 44, top bar 211. CoreGraphics y is bottom-up, so
        // the top bar is y=180..240.
        fill(
            232.0 / 255.0,
            232.0 / 255.0,
            232.0 / 255.0,
            rect(0.0, 0.0, 320.0, 240.0),
        );
        fill(
            44.0 / 255.0,
            44.0 / 255.0,
            44.0 / 255.0,
            rect(0.0, 0.0, 80.0, 240.0),
        );
        fill(
            211.0 / 255.0,
            211.0 / 255.0,
            211.0 / 255.0,
            rect(80.0, 180.0, 240.0, 60.0),
        );
        let image = CGBitmapContextCreateImage(Some(&ctx)).unwrap();
        let screen = Screen {
            id: 1,
            frame: Rect::new(0.0, 0.0, 320.0, 240.0),
            scale: 1.0,
        };
        let regions =
            detect_visual_subregions(&image, &screen, &win(1, 0.0, 0.0, 320.0, 240.0, "App"));
        assert_eq!(regions.len(), 3, "regions: {regions:?}");
        assert_rect(regions[0], Rect::new(80.0, 0.0, 240.0, 60.0));
        assert_rect(regions[1], Rect::new(0.0, 0.0, 80.0, 240.0));
        assert_rect(regions[2], Rect::new(80.0, 60.0, 240.0, 180.0));
    }

    #[test]
    fn the_ax_engine_is_safe_without_permission() {
        // Only the read-only trust check runs; this must never prompt and
        // must not touch an empty window list.
        assert!(collect_ax_subregions(&[]).is_empty());
    }
}

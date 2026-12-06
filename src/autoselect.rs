//! The smart automatic-selection engine.
//!
//! The capture overlay asks this module one question at 120 Hz: *what is under
//! the pointer?* That path is pure Rust over immutable data: a front-to-back
//! window list and the displays. No AppKit, no `AXUIElement` IPC, no image
//! analysis and no background threads.
//!
//! Selection is intentionally simple and deterministic: hover always highlights
//! a complete real window (or the display over empty desktop), never a slice
//! of one. The window list is already cleaned by
//! [`crate::windows::selectable_for_screens`], which removes system chrome and
//! ghost shells before the index exists.

use crate::{
    geometry::{Point, Rect},
    windows::WindowInfo,
};

/// What a [`Candidate`] is: a real window or the display itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionKind {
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
    screens: Vec<Rect>,
}

impl AutoSelectIndex {
    pub fn new(windows: Vec<WindowInfo>, screens: Vec<Rect>) -> Self {
        AutoSelectIndex { windows, screens }
    }

    /// Replaces the window/screen snapshot for a new capture.
    pub fn reset(&mut self, windows: Vec<WindowInfo>, screens: Vec<Rect>) {
        self.windows = windows;
        self.screens = screens;
    }

    #[allow(dead_code)]
    pub fn windows(&self) -> &[WindowInfo] {
        &self.windows
    }

    #[allow(dead_code)]
    pub fn screens(&self) -> &[Rect] {
        &self.screens
    }

    /// Every distinct selection under `point`, front to back:
    ///
    /// 1. each real window containing the point, in front-to-back order
    ///    (`candidates[0]` is always the topmost complete window),
    /// 2. the display as the final fallback over empty desktop pixels.
    ///
    /// Rectangles whose four edges all agree within [`DUPLICATE_PT`] are
    /// skipped, so a shadow/backdrop copy of a window never appears twice and
    /// a full-screen window does not repeat as a screen candidate.
    pub fn candidates_at(&self, point: Point) -> Vec<Candidate> {
        let mut out: Vec<Candidate> = Vec::new();
        for window in &self.windows {
            if !window.bounds.contains(point) {
                continue;
            }
            if out
                .iter()
                .any(|candidate| edge_diff(candidate.rect, window.bounds) < DUPLICATE_PT)
            {
                continue;
            }
            out.push(Candidate {
                rect: window.bounds,
                window_id: Some(window.id),
                kind: RegionKind::Window,
            });
        }
        if let Some(screen) = self.screens.iter().find(|screen| screen.contains(point))
            && !out
                .iter()
                .any(|candidate| edge_diff(candidate.rect, *screen) < DUPLICATE_PT)
        {
            out.push(Candidate {
                rect: *screen,
                window_id: None,
                kind: RegionKind::Screen,
            });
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

/// Two rectangles are the same selection when every edge pair is closer than
/// this (points).
const DUPLICATE_PT: f64 = 4.0;

fn edge_diff(a: Rect, b: Rect) -> f64 {
    (a.x - b.x)
        .abs()
        .max((a.y - b.y).abs())
        .max((a.right() - b.right()).abs())
        .max((a.bottom() - b.bottom()).abs())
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

    fn kinds(candidates: &[Candidate]) -> Vec<RegionKind> {
        candidates.iter().map(|candidate| candidate.kind).collect()
    }

    #[test]
    fn hovering_a_single_window_always_returns_the_complete_window() {
        let window = win(1, 100.0, 100.0, 600.0, 400.0, "App");
        let screen = Rect::new(0.0, 0.0, 1000.0, 800.0);
        let index = AutoSelectIndex::new(vec![window.clone()], vec![screen]);

        // Any interior point, including ones that used to look like a
        // sidebar/content split, resolves to exactly the whole window.
        for point in [
            Point::new(101.0, 101.0),
            Point::new(320.0, 180.0),
            Point::new(699.0, 499.0),
        ] {
            let candidates = index.candidates_at(point);
            assert_eq!(
                kinds(&candidates),
                vec![RegionKind::Window, RegionKind::Screen],
                "point: {point:?}"
            );
            assert_eq!(candidates[0].rect, window.bounds);
            assert_eq!(candidates[0].window_id, Some(window.id));
        }

        let (first, total) = index.pick(Point::new(320.0, 180.0), 0).unwrap();
        assert_eq!(total, 2);
        assert_eq!(first.rect, window.bounds);
        assert_eq!(first.kind, RegionKind::Window);
    }

    #[test]
    fn overlapping_windows_are_front_to_back_and_depth_reaches_the_screen() {
        let front = win(1, 100.0, 100.0, 400.0, 300.0, "Front");
        let back = win(2, 400.0, 100.0, 400.0, 300.0, "Back");
        let screen = Rect::new(0.0, 0.0, 1000.0, 800.0);
        let index = AutoSelectIndex::new(vec![front.clone(), back.clone()], vec![screen]);

        // The exposed part of the lower window only hits that window.
        let exposed = index.candidates_at(Point::new(600.0, 200.0));
        assert_eq!(
            kinds(&exposed),
            vec![RegionKind::Window, RegionKind::Screen]
        );
        assert_eq!(exposed[0].rect, back.bounds);
        assert_eq!(exposed[0].window_id, Some(back.id));

        // In the overlap the topmost window wins by default; depth 1 pierces
        // to the window behind it and depth 2 reaches the whole display.
        let overlap = Point::new(450.0, 200.0);
        let candidates = index.candidates_at(overlap);
        assert_eq!(
            kinds(&candidates),
            vec![RegionKind::Window, RegionKind::Window, RegionKind::Screen]
        );
        assert_eq!(candidates[0].rect, front.bounds);
        assert_eq!(candidates[1].rect, back.bounds);
        assert_eq!(candidates[2].rect, screen);

        let (top, total) = index.pick(overlap, 0).unwrap();
        assert_eq!(total, 3);
        assert_eq!(top.rect, front.bounds);
        let (lower, _) = index.pick(overlap, 1).unwrap();
        assert_eq!(lower.rect, back.bounds);
        assert_eq!(lower.window_id, Some(back.id));
        let (whole_screen, _) = index.pick(overlap, 2).unwrap();
        assert_eq!(whole_screen.kind, RegionKind::Screen);
        assert!(whole_screen.window_id.is_none());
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
        assert!(candidates[0].window_id.is_none());
    }

    #[test]
    fn duplicate_rectangles_are_skipped_but_distinct_lower_windows_remain() {
        let front = win(1, 100.0, 100.0, 500.0, 400.0, "Front");
        let shadow = win(2, 100.5, 100.5, 499.5, 399.5, "Front shadow");
        let lower = win(3, 150.0, 120.0, 500.0, 400.0, "Lower");
        let screen = Rect::new(0.0, 0.0, 1000.0, 800.0);
        let index = AutoSelectIndex::new(vec![front.clone(), shadow, lower.clone()], vec![screen]);

        let candidates = index.candidates_at(Point::new(300.0, 200.0));
        assert_eq!(
            kinds(&candidates),
            vec![RegionKind::Window, RegionKind::Window, RegionKind::Screen]
        );
        assert_eq!(candidates[0].rect, front.bounds);
        assert_eq!(candidates[0].window_id, Some(front.id));
        assert_eq!(candidates[1].rect, lower.bounds);
        assert_eq!(candidates[1].window_id, Some(lower.id));
    }

    #[test]
    fn a_full_screen_window_does_not_repeat_as_the_screen() {
        let screen = Rect::new(0.0, 0.0, 1000.0, 800.0);
        let index =
            AutoSelectIndex::new(vec![win(1, 0.0, 0.0, 1000.0, 800.0, "Full")], vec![screen]);
        let candidates = index.candidates_at(Point::new(500.0, 400.0));
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].kind, RegionKind::Window);
        assert_eq!(candidates[0].rect, screen);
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

    #[test]
    fn reset_replaces_both_windows_and_screens() {
        let mut index = AutoSelectIndex::new(
            vec![win(1, 0.0, 0.0, 500.0, 500.0, "Old")],
            vec![Rect::new(0.0, 0.0, 1000.0, 800.0)],
        );
        let new_window = win(2, 200.0, 200.0, 300.0, 300.0, "New");
        index.reset(
            vec![new_window.clone()],
            vec![Rect::new(0.0, 0.0, 1200.0, 900.0)],
        );
        assert_eq!(index.windows(), &[new_window]);
        assert_eq!(index.screens(), &[Rect::new(0.0, 0.0, 1200.0, 900.0)]);
        let candidates = index.candidates_at(Point::new(250.0, 250.0));
        assert_eq!(candidates[0].window_id, Some(2));
    }
}

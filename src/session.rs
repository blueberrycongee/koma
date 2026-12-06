//! The capture helper's session: what is frozen, what is selected, and the
//! actions that leave the helper.
//!
//! One session exists per `koma --capture` process. It owns the frozen
//! `CGImage` per display (never NSH's image cache), the window list used
//! for snapping, and the overlay/toolbar windows. The native `CaptureView`
//! draws and takes input; this file is the state the views share.

use std::{
    cell::RefCell,
    collections::HashMap,
    rc::Rc,
    sync::mpsc,
    time::{Duration, Instant},
};

use dispatch2::{DispatchQueue, DispatchTime};
use nsh_base::button;
use nsh_core::prelude::*;
use nsh_platform_macos::{Components, objc2::rc::Retained, objc2_app_kit::NSView};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::CGImage;

use crate::{
    annotations::{self, Annotations, MosaicMode, Shape, Style, Tool, Weight},
    autoselect::{self, AutoSelectIndex, Candidate},
    capture_view::CaptureViewComponent,
    config::Config,
    geometry::{
        CORNER_HIT_RADIUS, Handle, Hit, Point, Rect, Screen, ScreenSet, clamp_corner_radius,
        corner_handle_at, corner_radius_for_drag, drag_rect, hit_test, resize_rect, toolbar_origin,
    },
    ocr_app, output,
    sc::{self, ScEngine},
    screens, text_input,
    windows::{self, WindowInfo},
};

/// The toolbar's content size in points: 16 icon buttons of 30 × 30, two
/// 1 pt dividers with 4 pt margins, 2 pt gaps, 8 pt side padding.
pub const TOOLBAR_SIZE: (f64, f64) = (548.0, 40.0);
/// The annotation style bar (three weights, six colours), tucked under the
/// toolbar while a drawing tool is active. The mosaic bar is narrower: it
/// swaps the six colours for the rect/brush mode switch.
pub const STYLES_SIZE: (f64, f64) = (252.0, 36.0);
/// The mosaic style bar: `框选 / 涂抹 ｜ three block sizes`, right-aligned
/// with the toolbar's trailing edge exactly like the normal bar.
pub const MOSAIC_STYLES_SIZE: (f64, f64) = (196.0, 36.0);
/// The gap between the toolbar and the style bar.
const STYLES_GAP: f64 = 6.0;

// The light frosted chrome shared by the toolbar and the style bar. The
// capsule is nearly opaque so the symbol inks stay legible over any
// screenshot, and the `NSVisualEffectView` under it (`macos_backdrop`) adds
// the material's depth without ever washing the icon colour out.
/// `rgba(248, 249, 251, 0.95)`.
const PANEL_BG: u32 = 0xF8F9FBF2;
/// `rgba(0, 0, 0, 0.094)`: the 0.5 pt hairline around the capsule.
const HAIRLINE: u32 = 0x00000018;
/// The resting symbol ink: `#2C2E33`.
const INK: u32 = 0x2C2E33FF;
/// An action that cannot run right now (undo/redo with empty history).
const INK_MUTED: u32 = 0x2C2E3345;
/// The system blue an active tool and swatch take: `#007AFF`.
const ACCENT: u32 = 0x007AFFFF;
/// The wash behind an active tool: `rgba(0, 122, 255, 0.10)`.
const ACCENT_WASH: u32 = 0x007AFF1A;
/// How much a button dims under the pointer (a 5% black veil — a wash over
/// the button's own fill, so the active tool's blue stays blue instead of
/// being replaced by a grey hover).
const HOVER_DIM: f32 = 0.95;
/// How much it dims while pressed.
const PRESS_DIM: f32 = 0.88;
/// Cancel's restrained red: `#E5484D`.
const DANGER: u32 = 0xE5484DFF;
/// The copy button's green: `#07C160`.
const SUCCESS: u32 = 0x07C160FF;

thread_local! {
    /// The one session of this helper, on the main thread. NSH's engine
    /// runs on a thread of its own; every touch of AppKit or of this Rc
    /// goes through [`dispatch`].
    static CURRENT: RefCell<Option<Rc<Session>>> = const { RefCell::new(None) };
    /// `--save-selftest`'s verdict; the capture helper turns it into the
    /// process' exit code after NSH's runloop returns.
    static SAVE_PROBE_PASSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the save selftest saw the panel above every hidden koma window.
pub fn save_probe_passed() -> bool {
    SAVE_PROBE_PASSED.with(std::cell::Cell::get)
}

/// What the engine thread asks the main thread to do.
#[derive(Clone, Debug)]
pub enum MainAction {
    Begin,
    Tick,
    AutoSelect,
    AutoCopy,
    Deadline,
    Copy,
    Save,
    Temp,
    Cancel,
    Refresh,
    Undo,
    Redo,
    /// Activate (or toggle off) an annotation tool by index.
    Tool(u8),
    /// Pick one of the three weights.
    Width(u8),
    /// Pick the mosaic mode: 0 = rectangle, 1 = brush.
    MosaicMode(u8),
    /// Pick one of the six preset colours.
    Color(u8),
    Ocr,
    /// Hand the annotated selection to `koma-helper --beautify` and exit.
    Beautify,
    Pin,
    /// Hand the selection to `koma-helper --scroll` and exit.
    Scroll,
    /// Raise the toolbar/style windows above the overlay (see
    /// [`raise_popups`]): NSH opens them at the overlay's window level.
    RaisePopups,
    /// Drive the performance probe once the overlay is interactive.
    PerfProbe,
    /// `--save-selftest`: inspect the live save panel, then cancel it.
    SaveProbe,
    /// The background selector finished: install its sub-regions.
    SubRegionsReady(HashMap<u32, Vec<Rect>>),
}

/// Installs the session on the main thread (before NSH starts).
pub fn install(session: Rc<Session>) {
    CURRENT.with(|slot| *slot.borrow_mut() = Some(session));
}

/// Runs `action` on the main thread. Safe to call from NSH's engine thread.
pub fn dispatch(action: MainAction) {
    DispatchQueue::main().exec_async(move || run_main(action));
}

fn run_main(action: MainAction) {
    let session = CURRENT.with(|slot| slot.borrow().clone());
    let Some(session) = session else {
        log::error!("capture: no session for {action:?}; quitting");
        std::process::exit(1);
    };
    match action {
        MainAction::Begin => session.begin(),
        MainAction::Tick => session.ensure_pointer_display(),
        MainAction::AutoSelect => session.auto_select(),
        MainAction::AutoCopy => {
            if session.state.borrow().selection.is_some() {
                if let Err(e) = session.copy_now() {
                    log::error!("capture: selftest copy failed: {e}");
                }
            }
        }
        MainAction::Deadline => {
            // A user choosing a path is not a walk-away. The modeless panel
            // keeps `saving` set until it closes, so the 60 s safety net can
            // never kill the helper under the user's hands.
            if session.state.borrow().saving {
                log::info!("capture: deadline skipped while the save panel is open");
            } else {
                log::warn!("capture: selftest deadline; quitting");
                crate::ui::push(crate::ui::UiCommand::Quit);
            }
        }
        MainAction::Copy => {
            if let Err(e) = session.copy_now() {
                log::error!("copy: {e}");
            }
        }
        MainAction::Save => {
            if let Err(e) = session.save_now() {
                log::error!("save: {e}");
            }
        }
        MainAction::Temp => {
            if let Err(e) = session.temp_now() {
                log::error!("temp: {e}");
            }
        }
        MainAction::Cancel => {
            log::info!("capture: cancelled from the toolbar");
            crate::ui::push(crate::ui::UiCommand::Quit);
        }
        MainAction::Refresh => session.refresh(),
        MainAction::Undo => session.undo(),
        MainAction::Redo => session.redo(),
        MainAction::Tool(index) => session.toggle_tool(index),
        MainAction::Width(index) => session.set_weight(index),
        MainAction::MosaicMode(index) => session.set_mosaic_mode(index),
        MainAction::Color(index) => session.set_color(index),
        MainAction::Ocr => {
            if let Err(e) = session.ocr_now() {
                log::error!("ocr: {e}");
            }
        }
        MainAction::Beautify => {
            if let Err(e) = session.beautify_now() {
                log::error!("beautify: {e}");
            }
        }
        MainAction::Scroll => {
            if let Err(e) = session.scroll_now() {
                log::error!("scroll: {e}");
            }
        }
        MainAction::Pin => {
            if let Err(e) = session.pin_now() {
                log::error!("pin: {e}");
            }
        }
        MainAction::RaisePopups => {
            // Raising the toolbar/style windows would put them back over a
            // save panel that just ordered them out.
            if !session.state.borrow().saving {
                raise_popups();
            }
        }
        MainAction::PerfProbe => session.perf_probe(),
        MainAction::SaveProbe => session.save_probe(),
        MainAction::SubRegionsReady(regions) => session.sub_regions_ready(regions),
    }
}

/// Takes every koma window off screen right now, on the calling (main)
/// thread: `orderOut` is synchronous, so the frozen overlay cannot cover
/// the save panel for even one frame. Mouse events are disabled too, so a
/// window the engine has not closed yet cannot swallow a click meant for
/// the panel.
fn hide_windows_now() {
    use nsh_platform_macos::objc2::MainThreadMarker;
    use nsh_platform_macos::objc2_app_kit::NSApplication;
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    // The hover capsule is one of those windows; drop its bookkeeping too so
    // a later hover schedules a fresh 150 ms instead of trusting a panel
    // that is already ordered out.
    crate::tooltip::hide();
    let app = NSApplication::sharedApplication(mtm);
    let windows = app.windows();
    let mut hidden = 0;
    for window in windows.iter() {
        if !window.isVisible() {
            continue;
        }
        window.orderOut(None);
        window.setIgnoresMouseEvents(true);
        hidden += 1;
    }
    log::info!("capture: ordered out {hidden} koma window(s) before the save panel");
}

/// NSH opens the toolbar and the style bar as popups at the overlay's window
/// level (`NSStatusWindowLevel`). macOS raises the *clicked* window, and the
/// overlay covers the screen — so clicking inside the selection would bury
/// the buttons under it. Moving the two small windows one level up keeps
/// them clickable for the whole capture without touching the overlay.
fn raise_popups() {
    use nsh_platform_macos::objc2::MainThreadMarker;
    use nsh_platform_macos::objc2_app_kit::{NSApplication, NSStatusWindowLevel};
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    let windows = app.windows();
    for window in windows.iter() {
        let size = window.frame().size;
        let near = |a: f64, b: f64| (a - b).abs() < 2.0;
        let popup = (near(size.width, TOOLBAR_SIZE.0) && near(size.height, TOOLBAR_SIZE.1))
            || (near(size.width, STYLES_SIZE.0) && near(size.height, STYLES_SIZE.1))
            || (near(size.width, MOSAIC_STYLES_SIZE.0) && near(size.height, MOSAIC_STYLES_SIZE.1));
        if popup && window.level() <= NSStatusWindowLevel {
            window.setLevel(NSStatusWindowLevel + 2);
            window.orderFrontRegardless();
            log::debug!("capture: raised popup at {:?}", window.frame());
        }
    }
}

fn after(ms: u64, action: MainAction) {
    let when = DispatchTime::try_from(Duration::from_millis(ms)).unwrap_or(DispatchTime::NOW);
    let _ = DispatchQueue::main().after(when, move || run_main(action));
}

/// A press starts from the rectangle that is visibly highlighted right now
/// (sub-pane, window, lower window or display), never from a fresh window
/// lookup. `mouse_up` then turns a click into exactly that rectangle.
fn drag_from_hover(anchor: Point, hover: Option<Rect>) -> Drag {
    Drag::New {
        anchor,
        window: hover,
    }
}

/// The hover state after one index lookup. Kept as a pure function so the
/// first-frame and depth-preservation rules are unit tested without a
/// window server.
#[derive(Clone, Copy, Debug, PartialEq)]
struct HoverTarget {
    rect: Option<Rect>,
    window_id: Option<u32>,
    depth: usize,
    anchor: Option<Rect>,
}

fn hover_target(
    index: &AutoSelectIndex,
    global: Point,
    previous_anchor: Option<Rect>,
    depth: usize,
) -> HoverTarget {
    let candidates: Vec<Candidate> = index.candidates_at(global);
    let anchor = candidates.first().map(|candidate| candidate.rect);
    let Some(anchor) = anchor else {
        return HoverTarget {
            rect: None,
            window_id: None,
            depth: 0,
            anchor: None,
        };
    };
    let changed = previous_anchor.is_some_and(|previous| {
        (previous.x - anchor.x).abs() > 2.0
            || (previous.y - anchor.y).abs() > 2.0
            || (previous.right() - anchor.right()).abs() > 2.0
            || (previous.bottom() - anchor.bottom()).abs() > 2.0
    });
    let depth = if changed {
        0
    } else {
        depth.min(candidates.len() - 1)
    };
    let candidate = candidates[depth];
    HoverTarget {
        rect: Some(candidate.rect),
        window_id: candidate.window_id,
        depth,
        anchor: Some(anchor),
    }
}

/// What a left press started.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Drag {
    #[default]
    None,
    /// A new free selection from `anchor`; `window` is the window under
    /// the press, selected when it turns out to be a click.
    New {
        anchor: Point,
        window: Option<Rect>,
    },
    Move {
        start: Rect,
        anchor: Point,
    },
    Resize {
        start: Rect,
        handle: Handle,
    },
    /// Drawing an annotation inside the fixed selection.
    Draw {
        anchor: Point,
    },
    /// Dragging the Figma-style corner control to round the selection.
    CornerRadius,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Starting,
    Selecting,
    Ready,
}

pub struct State {
    pub images: HashMap<u32, CFRetained<CGImage>>,
    pub selection: Option<Rect>,
    /// The window under the pointer (highlighted before a selection is
    /// made).
    pub hover: Option<Rect>,
    pub hover_window: Option<u32>,
    /// Which layer of [`AutoSelectIndex::candidates_at`] the visual highlight
    /// is on: 0 = sub-element, then window, lower windows, screen.
    pub hover_depth: usize,
    /// The innermost candidate the depth belongs to. Moving to another one
    /// resets the depth, so scroll/Tab expansion survives pixel jitter but
    /// not crossing into another pane.
    pub hover_anchor_rect: Option<Rect>,
    /// Accumulated precise-scroll distance for the trackpad depth switch.
    pub scroll_accum: f64,
    pub drag: Drag,
    pub last_pointer: Point,
    pub magnifier: bool,
    pub phase: Phase,
    pub option_down: bool,
    pub option_cycle: usize,
    pub copied_hex: Option<(String, Instant)>,
    /// For double-click detection that does not depend on AppKit's
    /// synthetic-event click count.
    pub last_down: Option<(Instant, Point)>,
    pub toolbar_open: bool,
    /// Where the toolbar is now (top-left global points); the style bar
    /// tucks under it.
    pub toolbar_frame: Option<Rect>,
    /// The save panel is modal: key events are AppKit's.
    pub saving: bool,
    // --- M2: annotations -------------------------------------------------
    pub annotations: Annotations,
    /// The active drawing tool, if any.
    pub tool: Option<Tool>,
    /// The selection's corner radius in points: 0 for a square shot, up to
    /// half the shorter side and never more than 64 pt. Reset by a new
    /// selection; copied, saved, pinned and beautified exactly as drawn.
    pub corner_radius: f64,
    /// A short-lived `圆角 N pt` announcement in the size pill after a
    /// keyboard adjustment.
    pub corner_feedback: Option<Instant>,
    /// Colour + weight used for the next shape.
    pub style: Style,
    /// Rectangle (default) or brush mosaic.
    pub mosaic_mode: MosaicMode,
    /// The shape being dragged right now (not committed yet).
    pub draft: Option<Shape>,
    /// Bumped whenever `draft` changes: the overlay rebuilds just the draft
    /// layers, not the committed ones.
    pub draft_version: u64,
    /// Bumped when the committed shapes change: the views rebuild their
    /// layers only then, not on every mouse move.
    pub revision: u64,
    /// The in-place text editor, if the text tool is typing.
    pub editor: Option<text_input::Editor>,
}

pub struct Session {
    pub set: ScreenSet,
    pub engine: RefCell<Option<ScEngine>>,
    /// A background capture of the pointer display, started before NSH's
    /// engine so its latency overlaps the helper's startup.
    pub precapture: RefCell<Option<(u32, mpsc::Receiver<Result<usize, String>>)>>,
    pub components: Components,
    pub state: RefCell<State>,
    /// Displays whose overlay was requested (the engine owns the windows).
    pub windows: RefCell<Vec<u32>>,
    pub windows_list: RefCell<Vec<WindowInfo>>,
    /// The pure-memory automatic-selection snapshot: windows front to back,
    /// harvested sub-regions, and the displays. The 120 Hz pointer path
    /// reads only this; no AX IPC and no image analysis happens here.
    pub auto_index: RefCell<AutoSelectIndex>,
    /// Displays whose capture failed; the pointer tick does not retry them.
    pub failed: RefCell<Vec<u32>>,
    views: RefCell<Vec<Rc<dyn Fn()>>>,
    /// Cursor-only refreshes: switching a tool must repaint `NSCursor` from
    /// the last pointer position without waiting for the next mouse move.
    cursor_views: RefCell<Vec<Rc<dyn Fn()>>>,
    pub started: Instant,
    pub synthetic: bool,
    /// `--selftest`: select a region and copy it without a human.
    pub auto: bool,
    /// `--annotate`: the selftest also draws one of every annotation, so
    /// the memory script measures the annotation path too.
    pub demo: bool,
    /// `--preview`: stop after the selection and show the toolbar with a
    /// tool active, for an automated screenshot of the UI.
    pub preview: bool,
    /// `--perf-probe`: measure the interactive hot path and print per-frame
    /// median/P99 timings before quitting.
    pub perf_probe: bool,
    /// `--save-selftest`: select, save, assert the panel/floating windows,
    /// cancel it and exit — the no-soft-freeze regression harness.
    pub save_probe: bool,
    /// The user's preferences, read once when the helper starts: default
    /// annotation colour/weight, magnifier visibility, output paths and
    /// format, and the scroll helper's defaults.
    pub config: Config,
    pub own_pid: i32,
}

/// The annotation style a fresh capture starts with, from the user's
/// `default_color` / `default_weight` preferences (out-of-range values fall
/// back to the built-in defaults).
fn initial_style(config: &Config) -> Style {
    Style {
        color: annotations::PRESETS
            .get(config.default_color as usize)
            .copied()
            .unwrap_or(annotations::DEFAULT_COLOR),
        weight: Weight::from_index(config.default_weight as usize),
    }
}

impl Session {
    pub fn new(
        set: ScreenSet,
        engine: Option<ScEngine>,
        precapture: Option<(u32, mpsc::Receiver<Result<usize, String>>)>,
        components: Components,
        started: Instant,
        synthetic: bool,
        auto: bool,
        demo: bool,
        preview: bool,
        perf_probe: bool,
        save_probe: bool,
        config: Config,
    ) -> Rc<Session> {
        let style = initial_style(&config);
        // The toolbar's buttons draw AppKit's own SF Symbols.
        crate::sf_icon::register(&components);
        let screen_frames: Vec<Rect> = set.screens.iter().map(|screen| screen.frame).collect();
        Rc::new(Session {
            set,
            engine: RefCell::new(engine),
            precapture: RefCell::new(precapture),
            components,
            state: RefCell::new(State {
                images: HashMap::new(),
                selection: None,
                hover: None,
                hover_window: None,
                hover_depth: 0,
                hover_anchor_rect: None,
                scroll_accum: 0.0,
                drag: Drag::None,
                last_pointer: Point::default(),
                magnifier: false,
                phase: Phase::Starting,
                option_down: false,
                option_cycle: 0,
                copied_hex: None,
                last_down: None,
                toolbar_open: false,
                toolbar_frame: None,
                saving: false,
                annotations: Annotations::new(),
                tool: None,
                corner_radius: 0.0,
                corner_feedback: None,
                style,
                mosaic_mode: MosaicMode::default(),
                draft: None,
                draft_version: 0,
                revision: 0,
                editor: None,
            }),
            windows: RefCell::new(Vec::new()),
            windows_list: RefCell::new(Vec::new()),
            auto_index: RefCell::new(AutoSelectIndex::new(Vec::new(), screen_frames)),
            failed: RefCell::new(Vec::new()),
            views: RefCell::new(Vec::new()),
            cursor_views: RefCell::new(Vec::new()),
            started,
            synthetic,
            auto,
            demo,
            preview,
            perf_probe,
            save_probe,
            config,
            own_pid: std::process::id() as i32,
        })
    }

    pub fn add_view(&self, refresh: Rc<dyn Fn()>) {
        self.views.borrow_mut().push(refresh);
    }

    /// Registers a cursor-only refresh (see [`Session::refresh_cursor`]).
    pub fn add_cursor_view(&self, refresh: Rc<dyn Fn()>) {
        self.cursor_views.borrow_mut().push(refresh);
    }

    /// Re-applies `NSCursor` from the last pointer position. Tool changes
    /// call this so a brush, rectangle, arrow, mosaic or text tool takes
    /// effect immediately instead of after the next mouse move.
    pub fn refresh_cursor(&self) {
        let views: Vec<Rc<dyn Fn()>> = self.cursor_views.borrow().iter().cloned().collect();
        for view in views {
            view();
        }
    }

    /// Schedules one refresh after `ms`: the magnifier's text is throttled
    /// to ~30 Hz, so a skipped update must still land when the pointer
    /// stops between two frames.
    pub fn refresh_later(&self, ms: u64) {
        after(ms, MainAction::Refresh);
    }

    /// Refreshes every overlay view. The view closures are cloned first so
    /// a refresh may call back into the session.
    pub fn refresh(&self) {
        let views: Vec<Rc<dyn Fn()>> = self.views.borrow().iter().cloned().collect();
        for view in views {
            view();
        }
    }

    /// The first overlay is on screen: the moment "capture is interactive"
    /// is measured from.
    pub fn overlay_ready(&self) {
        let mut state = self.state.borrow_mut();
        if state.phase == Phase::Starting {
            state.phase = Phase::Selecting;
            log::info!(
                "capture: overlay interactive in {:.0} ms",
                self.started.elapsed().as_secs_f64() * 1000.0
            );
        }
        drop(state);
        self.refresh();
    }

    /// Captures a display and records the frozen frame. Does nothing when
    /// it is already frozen (a second screen may be captured on demand).
    pub fn freeze(&self, screen: &Screen) -> bool {
        if self.state.borrow().images.contains_key(&screen.id) {
            return true;
        }
        let started = Instant::now();
        let mut image = None;
        // The pointer display may already be capturing in the background.
        let precapture = {
            let mut slot = self.precapture.borrow_mut();
            if slot.as_ref().is_some_and(|(id, _)| *id == screen.id) {
                slot.take()
            } else {
                None
            }
        };
        if let Some((_, rx)) = precapture {
            match rx.recv_timeout(Duration::from_secs(3)) {
                Ok(Ok(raw)) => {
                    image = sc::image_from_raw(raw);
                    if image.is_none() {
                        log::error!("capture: precapture sent a null image");
                    }
                }
                Ok(Err(e)) => log::error!("capture: precapture failed: {e}"),
                Err(e) => log::error!("capture: precapture did not finish: {e}"),
            }
        }
        if image.is_none() {
            image = self.capture_with_engine(screen);
        }
        if image.is_none() && self.synthetic {
            image = sc::synthetic_frame(screen.pixel_width(), screen.pixel_height());
        }
        let Some(image) = image else {
            log::warn!("capture: cannot freeze display {}", screen.id);
            let first = self.windows.borrow().is_empty();
            if !self.auto && first {
                crate::permission::fatal(
                    "无法抓取屏幕画面。请确认「屏幕录制」权限已授予 koma，\
                     并在系统设置中重新打开 koma。",
                );
            }
            self.failed.borrow_mut().push(screen.id);
            if first {
                crate::ui::push(crate::ui::UiCommand::Quit);
            }
            return false;
        };
        log::info!(
            "capture: frozen display {} ({}x{} px) in {:.0} ms",
            screen.id,
            screen.pixel_width(),
            screen.pixel_height(),
            started.elapsed().as_secs_f64() * 1000.0
        );
        self.state.borrow_mut().images.insert(screen.id, image);
        true
    }

    /// Connects ScreenCaptureKit lazily (the first screen is normally
    /// captured in the background) and captures `screen`.
    fn capture_with_engine(&self, screen: &Screen) -> Option<CFRetained<CGImage>> {
        if self.synthetic {
            return None;
        }
        let mut slot = self.engine.borrow_mut();
        if slot.is_none() {
            match ScEngine::connect() {
                Ok(engine) => *slot = Some(engine),
                Err(e) => {
                    log::error!("capture: {e}");
                    return None;
                }
            }
        }
        slot.as_ref()?.capture(screen).ok()
    }

    /// Freezes `screen` and opens its overlay window.
    pub fn open_display(self: &Rc<Self>, screen: &Screen) {
        if self.windows.borrow().contains(&screen.id) {
            return;
        }
        if !self.freeze(screen) {
            return;
        }
        let session = self.clone();
        let screen_for_view = screen.clone();
        let name = format!("koma-capture-{}", screen.id);
        self.components.register(
            &name,
            Rc::new(move |_context| {
                Box::new(CaptureViewComponent::new(
                    session.clone(),
                    screen_for_view.clone(),
                ))
            }),
        );
        crate::ui::push(crate::ui::UiCommand::OpenOverlay {
            screen_id: screen.id,
            x: screen.frame.x,
            y: screen.frame.y,
            w: screen.frame.w,
            h: screen.frame.h,
            component: name,
        });
        self.windows.borrow_mut().push(screen.id);
    }

    /// Forces one overlay to be key and first responder. Called from the
    /// native view when it moves into its window.
    #[allow(deprecated)]
    pub fn focus_overlay(&self, view: &nsh_platform_macos::objc2_app_kit::NSView) {
        use nsh_platform_macos::objc2::MainThreadMarker;
        use nsh_platform_macos::objc2_app_kit::{NSApplication, NSPanel};
        let mtm = MainThreadMarker::new().expect("the overlay is on the main thread");
        let app = NSApplication::sharedApplication(mtm);
        if let Some(window) = view.window() {
            // NSH opens the overlay as a panel and marks it
            // `becomesKeyOnlyIfNeeded`; a full-screen click surface has no
            // "needed" control, so the flag has to be cleared or the panel
            // never becomes key. Combined with `activate = true` on the
            // window attributes (no `NonactivatingPanel` mask), this makes
            // the overlay key regardless of which app was in front.
            if let Some(panel) = window.downcast_ref::<NSPanel>() {
                panel.setBecomesKeyOnlyIfNeeded(false);
            }
            app.activateIgnoringOtherApps(true);
            // `orderFrontRegardless` also works when activation was denied
            // (a helper launched from a terminal): a screenshot overlay must
            // appear over the frontmost app, not only over koma's windows.
            window.setLevel(nsh_platform_macos::objc2_app_kit::NSStatusWindowLevel);
            window.setAlphaValue(1.0);
            window.makeKeyAndOrderFront(None);
            window.orderFrontRegardless();
            window.makeFirstResponder(Some(view));
            log::info!(
                "capture: overlay window level {} visible {} key {}",
                window.level(),
                window.isVisible(),
                window.isKeyWindow()
            );
        }
    }

    pub fn refresh_window_list(&self) {
        let screen_frames: Vec<Rect> = self.set.screens.iter().map(|s| s.frame).collect();
        let list =
            windows::selectable_for_screens(windows::window_list(self.own_pid), &screen_frames);
        log::info!("capture: {} selectable window(s)", list.len());
        for (rank, w) in list.iter().take(5).enumerate() {
            log::info!(
                "capture: top window #{} id {} layer {} policy {} owner '{}' at ({:.0},{:.0}) {:.0}x{:.0}",
                rank + 1,
                w.id,
                w.layer,
                w.activation_policy,
                w.owner,
                w.bounds.x,
                w.bounds.y,
                w.bounds.w,
                w.bounds.h
            );
        }
        for w in &list {
            log::debug!(
                "capture: window {} '{}' layer {} alpha {:.2} at ({:.0},{:.0}) {:.0}x{:.0}",
                w.id,
                w.label(),
                w.layer,
                w.alpha,
                w.bounds.x,
                w.bounds.y,
                w.bounds.w,
                w.bounds.h
            );
        }
        self.auto_index
            .borrow_mut()
            .reset(list.clone(), screen_frames);
        *self.windows_list.borrow_mut() = list;
    }

    /// Opens the display under the pointer when it is not frozen yet. Used
    /// by the helper's 100 ms tick: the first overlay only covers one
    /// screen, and the user may start on another.
    pub fn ensure_pointer_display(self: &Rc<Self>) {
        let pointer = screens::pointer_top_left(&self.set);
        let Some(screen) = self.set.screen_at(pointer).cloned() else {
            return;
        };
        if self.windows.borrow().contains(&screen.id) {
            return;
        }
        if self.failed.borrow().contains(&screen.id) {
            return;
        }
        // The toolbar is a window of its own; do not capture while the
        // pointer is over it.
        if self.state.borrow().toolbar_open {
            return;
        }
        log::info!(
            "capture: pointer entered display {}; capturing on demand",
            screen.id
        );
        self.freeze(&screen);
        self.open_display(&screen);
        self.refresh();
    }

    /// Starts the session: freezes the pointer's display and shows its
    /// overlay.
    pub fn begin(self: &Rc<Self>) {
        self.install_key_monitor();
        self.refresh_window_list();
        let pointer = screens::pointer_top_left(&self.set);
        let screen = self
            .set
            .screen_at(pointer)
            .cloned()
            .or_else(|| self.set.screens.first().cloned());
        let Some(screen) = screen else {
            log::error!("capture: no display");
            crate::ui::push(crate::ui::UiCommand::Quit);
            return;
        };
        // The first frame is already the target frame: compute the hover
        // from the pointer before the overlay opens, so the user sees the
        // automatic selection and the magnifier without moving the mouse.
        {
            let mut state = self.state.borrow_mut();
            state.last_pointer = pointer;
            state.magnifier = self.config.show_magnifier;
            self.update_hover_locked(&mut state, pointer);
        }
        log::info!(
            "capture: display {} at {}x{} pt, scale {}",
            screen.id,
            screen.frame.w,
            screen.frame.h,
            screen.scale
        );
        self.open_display(&screen);
        // Only real captures harvest AX/visual panes: the synthetic frames
        // used by the selftests have no app windows to inspect and must keep
        // the deterministic perf probe path.
        if !self.synthetic {
            self.spawn_harvest(&screen);
        }
        if self.save_probe {
            // The no-soft-freeze gate: select, press save, let the panel
            // appear, then inspect and cancel it. The deadline stays as a
            // last resort but cannot fire while the panel is up.
            after(250, MainAction::AutoSelect);
            after(900, MainAction::Save);
            after(1600, MainAction::SaveProbe);
            after(20_000, MainAction::Deadline);
            return;
        }
        if self.perf_probe {
            after(400, MainAction::PerfProbe);
            after(20_000, MainAction::Deadline);
            return;
        }
        if self.auto {
            after(250, MainAction::AutoSelect);
            if !self.preview {
                after(1100, MainAction::AutoCopy);
            }
            after(8000, MainAction::Deadline);
        } else {
            // A helper left open by a walk-away does not keep a frozen frame
            // and an overlay alive forever. The save panel blocks the main
            // thread, so this only fires when the overlay is idle.
            after(60_000, MainAction::Deadline);
        }
    }

    /// Starts the one-shot background harvest for `screen` after its frame
    /// is frozen: the frontmost four windows on that display, the retained
    /// frame for Engine B, and a main-queue callback when both engines are
    /// done. Nothing here blocks the overlay's first paint.
    fn spawn_harvest(self: &Rc<Self>, screen: &Screen) {
        let Some(image) = self.state.borrow().images.get(&screen.id).cloned() else {
            return;
        };
        let windows: Vec<WindowInfo> = {
            let list = self.windows_list.borrow();
            list.iter()
                .filter(|window| window.bounds.intersects(&screen.frame))
                .take(4)
                .cloned()
                .collect()
        };
        if windows.is_empty() {
            return;
        }
        autoselect::spawn_harvest(screen.clone(), windows, image, |regions| {
            dispatch(MainAction::SubRegionsReady(regions));
        });
    }

    /// Installs the background selector's rectangles and re-evaluates the
    /// hover at the last pointer. The whole call is a handful of map/vector
    /// operations on the main thread; the expensive work already finished.
    pub fn sub_regions_ready(self: &Rc<Self>, regions: HashMap<u32, Vec<Rect>>) {
        {
            let mut auto = self.auto_index.borrow_mut();
            auto.merge_sub_regions(regions);
            log::info!(
                "capture: {} auto-select sub-region(s) ready",
                auto.sub_region_count()
            );
        }
        let mut state = self.state.borrow_mut();
        let refresh = state.selection.is_none() && matches!(state.drag, Drag::None);
        if refresh {
            let pointer = state.last_pointer;
            state.magnifier = self.config.show_magnifier;
            self.update_hover_locked(&mut state, pointer);
        }
        drop(state);
        if refresh {
            self.refresh();
        }
    }

    pub(crate) fn auto_select(self: &Rc<Self>) {
        let pointer = screens::pointer_top_left(&self.set);
        let screen = self
            .set
            .screen_at(pointer)
            .or_else(|| self.set.screens.first())
            .cloned();
        let Some(screen) = screen else { return };
        let rect = Rect::new(
            screen.frame.x + screen.frame.w * 0.15,
            screen.frame.y + screen.frame.h * 0.18,
            screen.frame.w * 0.55,
            screen.frame.h * 0.42,
        )
        .quantized(screen.scale);
        log::info!(
            "capture: selftest selection {}x{} px",
            (rect.w * screen.scale).round(),
            (rect.h * screen.scale).round()
        );
        self.state.borrow_mut().selection = Some(rect);
        {
            let mut state = self.state.borrow_mut();
            state.corner_radius = 0.0;
            state.corner_feedback = None;
        }
        self.show_toolbar();
        if self.demo {
            self.add_demo_annotations(rect);
        }
        if self.preview {
            // Show the style bar next to the toolbar for the screenshot.
            self.apply_tool(Some(Tool::Rect));
            after(6000, MainAction::Cancel);
            self.refresh();
            return;
        }
        if self.demo {
            // The memory script's seed image: the annotated selection as the
            // pin and OCR helpers will receive it.
            match self.composed() {
                Ok(image) => {
                    let path = output::temp_dir()
                        .map(|dir| dir.join("selftest-annotated.png"))
                        .unwrap_or_else(|_| {
                            std::path::PathBuf::from("/tmp/koma/selftest-annotated.png")
                        });
                    match output::write_png(&image, &path) {
                        Ok(bytes) => log::info!(
                            "capture: selftest image {}x{} px, {bytes} bytes at {}",
                            CGImage::width(Some(&image)),
                            CGImage::height(Some(&image)),
                            path.display()
                        ),
                        Err(e) => log::warn!("capture: selftest image: {e}"),
                    }
                }
                Err(e) => log::warn!("capture: selftest compose: {e}"),
            }
        }
        self.refresh();
    }

    /// `--perf-probe`: 200 synthetic moves through the real overlay for
    /// hover + magnifier, a new selection, a pen stroke and a mosaic stroke.
    /// Each sample is the wall time of the synchronous hot path (state +
    /// layer updates); the compositor is asynchronous and not measured.
    pub fn perf_probe(self: &Rc<Self>) {
        let Some(screen) = self.set.screens.first().cloned() else {
            crate::ui::push(crate::ui::UiCommand::Quit);
            return;
        };
        let frame = screen.frame;
        let hover = Rect::new(
            frame.x + frame.w * 0.12,
            frame.y + frame.h * 0.12,
            frame.w * 0.55,
            frame.h * 0.55,
        );
        // A deterministic window under the pointer, so the hover outline
        // and its label are part of the measured path.
        let perf_window = WindowInfo {
            id: 0x4b4f4d41,
            bounds: hover,
            layer: 0,
            alpha: 1.0,
            owner_pid: 0,
            owner: "koma".to_owned(),
            title: "perf".to_owned(),
            bundle_id: String::new(),
            activation_policy: 0,
        };
        *self.windows_list.borrow_mut() = vec![perf_window.clone()];
        self.auto_index
            .borrow_mut()
            .reset(vec![perf_window], vec![frame]);
        {
            let mut state = self.state.borrow_mut();
            state.selection = None;
            state.hover = None;
            state.hover_window = None;
            state.hover_depth = 0;
            state.hover_anchor_rect = None;
            state.scroll_accum = 0.0;
            state.drag = Drag::None;
            state.tool = None;
            state.draft = None;
            state.draft_version += 1;
            state.annotations.clear();
            state.revision += 1;
            state.magnifier = false;
            state.toolbar_open = false;
            state.corner_radius = 0.0;
            state.corner_feedback = None;
            state.phase = Phase::Selecting;
        }
        self.refresh();
        let hover_at = |i: usize| {
            Point::new(
                frame.x + frame.w * 0.2 + (i as f64 * 1.7) % (frame.w * 0.5),
                frame.y + frame.h * 0.2 + (i as f64 * 0.9) % (frame.h * 0.4),
            )
        };
        for i in 0..20 {
            self.mouse_moved(hover_at(i), false, false);
        }
        let hover_stats = perf_stats(|i| self.mouse_moved(hover_at(i), false, false), 200);

        // A new selection drag, exactly what `mouseDragged:` feeds.
        let anchor = Point::new(frame.x + frame.w * 0.18, frame.y + frame.h * 0.20);
        {
            let mut state = self.state.borrow_mut();
            state.selection = None;
            state.drag = Drag::New {
                anchor,
                window: None,
            };
            state.magnifier = true;
        }
        let select_at = |i: usize| {
            Point::new(
                anchor.x + 80.0 + i as f64 * 2.0,
                anchor.y + 60.0 + (i as f64 * 0.6).sin() * 80.0 + 80.0,
            )
        };
        for i in 0..5 {
            self.mouse_dragged(select_at(i), false, false, false);
        }
        let select_stats = perf_stats(
            |i| self.mouse_dragged(select_at(i), false, false, false),
            200,
        );
        let selection = self.state.borrow().selection.unwrap_or(Rect::new(
            frame.x + frame.w * 0.15,
            frame.y + frame.h * 0.15,
            frame.w * 0.6,
            frame.h * 0.6,
        ));

        // Pen: one draft layer whose path grows by one sample per event.
        let style = Style {
            color: annotations::PRESETS[0],
            weight: Weight::Medium,
        };
        let pen_anchor = Point::new(selection.x + 12.0, selection.y + 12.0);
        {
            let mut state = self.state.borrow_mut();
            state.selection = Some(selection);
            state.annotations.clear();
            state.revision += 1;
            state.tool = Some(Tool::Pen);
            state.style = style;
            state.draft = Some(Shape::Pen {
                points: vec![Point::new(12.0, 12.0)],
                style,
            });
            state.draft_version += 1;
            state.drag = Drag::Draw { anchor: pen_anchor };
            state.magnifier = true;
        }
        let pen_at = |i: usize| {
            Point::new(
                selection.x + 12.0 + i as f64 * 2.5,
                selection.y + selection.h * 0.5 + (i as f64 * 0.12).sin() * selection.h * 0.2,
            )
        };
        for i in 0..10 {
            self.mouse_dragged(pen_at(i), false, false, false);
        }
        let pen_stats = perf_stats(|i| self.mouse_dragged(pen_at(i), false, false, false), 200);

        // Mosaic: fresh draft so the block cache starts empty, then the
        // same per-event layer path.
        {
            let mut state = self.state.borrow_mut();
            state.draft = None;
            state.draft_version += 1;
            state.drag = Drag::None;
        }
        self.refresh();
        let mosaic_anchor = Point::new(selection.x + 12.0, selection.y + 16.0);
        {
            let mut state = self.state.borrow_mut();
            state.tool = Some(Tool::Mosaic);
            state.style = Style {
                color: annotations::PRESETS[1],
                weight: Weight::Medium,
            };
            state.draft = Some(Shape::Mosaic {
                points: vec![Point::new(12.0, 16.0)],
                brush: Weight::Medium.mosaic(),
            });
            state.draft_version += 1;
            state.drag = Drag::Draw {
                anchor: mosaic_anchor,
            };
            state.magnifier = true;
        }
        let mosaic_at = |i: usize| {
            Point::new(
                selection.x + 12.0 + i as f64 * 2.5,
                selection.y + 16.0 + (i as f64 * 0.09).sin() * selection.h * 0.22,
            )
        };
        for i in 0..10 {
            self.mouse_dragged(mosaic_at(i), false, false, false);
        }
        let mosaic_stats = perf_stats(
            |i| self.mouse_dragged(mosaic_at(i), false, false, false),
            200,
        );

        // Rectangle mosaic: every frame re-averages the cropped region into
        // the reused live layer (plus the 1 pt reference frame), the path
        // that must stay flicker-free while the box is stretched.
        {
            let mut state = self.state.borrow_mut();
            state.draft = None;
            state.draft_version += 1;
            state.drag = Drag::None;
        }
        self.refresh();
        let rect_anchor = Point::new(selection.x + 12.0, selection.y + 16.0);
        {
            let mut state = self.state.borrow_mut();
            state.tool = Some(Tool::Mosaic);
            state.mosaic_mode = MosaicMode::Rect;
            state.style = Style {
                color: annotations::PRESETS[1],
                weight: Weight::Medium,
            };
            state.draft = Some(Shape::MosaicRect {
                rect: Rect::new(12.0, 16.0, 1.0, 1.0),
                block: Weight::Medium.mosaic(),
            });
            state.draft_version += 1;
            state.drag = Drag::Draw {
                anchor: rect_anchor,
            };
            state.magnifier = true;
        }
        let rect_at = |i: usize| {
            Point::new(
                selection.x + 12.0 + i as f64 * 2.5,
                selection.y + 16.0 + (i as f64 * 0.09).sin() * selection.h * 0.22,
            )
        };
        for i in 0..10 {
            self.mouse_dragged(rect_at(i), false, false, false);
        }
        let rect_stats = perf_stats(|i| self.mouse_dragged(rect_at(i), false, false, false), 200);

        for (name, (median, p99)) in [
            ("hover+magnifier", hover_stats),
            ("selection drag", select_stats),
            ("pen drag", pen_stats),
            ("mosaic brush", mosaic_stats),
            ("mosaic rect", rect_stats),
        ] {
            log::info!("perf: {name:16} median {median:.3} ms   p99 {p99:.3} ms   (200 frames)");
        }
        let worst_median = hover_stats
            .0
            .max(select_stats.0)
            .max(pen_stats.0)
            .max(mosaic_stats.0)
            .max(rect_stats.0);
        let worst_p99 = hover_stats
            .1
            .max(select_stats.1)
            .max(pen_stats.1)
            .max(mosaic_stats.1)
            .max(rect_stats.1);
        if worst_median < 1.0 && worst_p99 < 8.3 {
            log::info!(
                "perf: PASS (worst median {worst_median:.3} ms < 1.0 ms, worst p99 {worst_p99:.3} ms < 8.3 ms)"
            );
            crate::ui::push(crate::ui::UiCommand::Quit);
        } else {
            log::error!(
                "perf: FAIL (worst median {worst_median:.3} ms, worst p99 {worst_p99:.3} ms; budget 1.0 / 8.3 ms)"
            );
            std::process::exit(3);
        }
    }

    /// `--annotate`: one of every shape, spread across the selection, so the
    /// selftest exercises the same preview + compose path a human would.
    fn add_demo_annotations(self: &Rc<Self>, selection: Rect) {
        use annotations::{PRESETS, Weight};
        let w = selection.w;
        let h = selection.h;
        let red = Style {
            color: PRESETS[0],
            weight: Weight::Medium,
        };
        let yellow = Style {
            color: PRESETS[1],
            weight: Weight::Thick,
        };
        let blue = Style {
            color: PRESETS[3],
            weight: Weight::Thin,
        };
        let mut shapes = vec![
            Shape::Rect {
                rect: Rect::new(w * 0.08, h * 0.12, w * 0.28, h * 0.24),
                style: red,
            },
            Shape::Ellipse {
                rect: Rect::new(w * 0.40, h * 0.12, w * 0.20, h * 0.24),
                style: yellow,
            },
            Shape::Arrow {
                from: Point::new(w * 0.10, h * 0.60),
                to: Point::new(w * 0.42, h * 0.46),
                style: red,
            },
            Shape::Pen {
                points: (0..60)
                    .map(|i| {
                        let t = i as f64 / 59.0;
                        Point::new(
                            w * (0.10 + 0.36 * t),
                            h * (0.78 + 0.10 * (t * std::f64::consts::TAU * 2.0).sin()),
                        )
                    })
                    .collect(),
                style: blue,
            },
            Shape::Mosaic {
                points: (0..40)
                    .map(|i| {
                        let t = i as f64 / 39.0;
                        Point::new(w * (0.56 + 0.30 * t), h * (0.30 + 0.20 * t))
                    })
                    .collect(),
                brush: Weight::Medium.mosaic(),
            },
            Shape::MosaicRect {
                rect: Rect::new(w * 0.56, h * 0.72, w * 0.30, h * 0.16),
                block: Weight::Thick.mosaic(),
            },
            Shape::Text {
                origin: Point::new(w * 0.52, h * 0.66),
                text: "koma 标注 M2".to_owned(),
                color: PRESETS[0],
                size: Weight::Thick.text_size(),
            },
        ];
        shapes.reverse();
        let count = shapes.len();
        let mut state = self.state.borrow_mut();
        for shape in shapes {
            state.annotations.push(shape);
        }
        state.revision += 1;
        drop(state);
        self.sync_history();
        log::info!("capture: selftest annotations added ({count} shapes)");
    }

    /// A local key monitor: the overlay is a non-activating panel, and
    /// NSH's root owns the keyboard focus, so key events are read here
    /// before any responder (and consumed when koma handles them).
    pub fn install_key_monitor(self: &Rc<Self>) {
        use block2::RcBlock;
        use nsh_platform_macos::objc2::runtime::AnyObject;
        use nsh_platform_macos::objc2_app_kit::{NSEvent, NSEventMask, NSEventType};
        use std::ptr::NonNull;

        thread_local! {
            static MONITOR: RefCell<Option<Retained<AnyObject>>> = const { RefCell::new(None) };
            static INSTALLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        if INSTALLED.with(|v| v.replace(true)) {
            return;
        }
        let session = self.clone();
        let block =
            RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
                let event = unsafe { event.as_ref() };
                let flags = event.modifierFlags();
                match event.r#type() {
                    NSEventType::KeyDown => {
                        if session.state.borrow().saving {
                            return event as *const NSEvent as *mut NSEvent;
                        }
                        let chars = event
                            .charactersIgnoringModifiers()
                            .map(|s| s.to_string().to_lowercase())
                            .unwrap_or_default();
                        let handled = session.handle_key(
                            event.keyCode(),
                            &chars,
                            flags.contains(
                                nsh_platform_macos::objc2_app_kit::NSEventModifierFlags::Command,
                            ),
                            flags.contains(
                                nsh_platform_macos::objc2_app_kit::NSEventModifierFlags::Shift,
                            ),
                            flags.contains(
                                nsh_platform_macos::objc2_app_kit::NSEventModifierFlags::Option,
                            ),
                        );
                        if handled {
                            return std::ptr::null_mut();
                        }
                    }
                    NSEventType::FlagsChanged => {
                        session.option_changed(flags.contains(
                            nsh_platform_macos::objc2_app_kit::NSEventModifierFlags::Option,
                        ));
                    }
                    _ => {}
                }
                event as *const NSEvent as *mut NSEvent
            });
        // SAFETY: AppKit's documented monitor; the block runs on the main
        // thread and returns a valid event (or null to consume it).
        let monitor = unsafe {
            NSEvent::addLocalMonitorForEventsMatchingMask_handler(
                NSEventMask::KeyDown | NSEventMask::FlagsChanged,
                &block,
            )
        };
        MONITOR.with(|slot| *slot.borrow_mut() = monitor);
    }

    /// Handles a key press. `true`: koma acted on it (the event is
    /// consumed). Runs on the main thread.
    pub fn handle_key(
        self: &Rc<Self>,
        key_code: u16,
        chars: &str,
        cmd: bool,
        shift: bool,
        _option: bool,
    ) -> bool {
        // While the text annotation is being typed, every key belongs to the
        // text view and (through it) to the input method — that is what makes
        // Chinese IME composition lossless. Only ⌘Enter (commit) and Esc
        // (cancel) are koma's.
        if self.state.borrow().editor.is_some() {
            if key_code == 53 {
                self.cancel_text();
                return true;
            }
            if cmd && matches!(key_code, 36 | 76) {
                self.commit_text();
                return true;
            }
            return false;
        }
        let has_selection = self.state.borrow().selection.is_some();
        match key_code {
            53 => {
                self.escape();
                return true;
            }
            36 | 76 => {
                if has_selection {
                    self.commit_text();
                    let _ = self.copy_now();
                }
                return true;
            }
            123 if has_selection => {
                self.nudge(if shift { -10.0 } else { -1.0 }, 0.0);
                return true;
            }
            124 if has_selection => {
                self.nudge(if shift { 10.0 } else { 1.0 }, 0.0);
                return true;
            }
            125 if has_selection => {
                self.nudge(0.0, if shift { 10.0 } else { 1.0 });
                return true;
            }
            126 if has_selection => {
                self.nudge(0.0, if shift { -10.0 } else { -1.0 });
                return true;
            }
            // Tab / Shift+Tab expands or shrinks the automatic selection
            // through sub-pane → window → lower window → screen.
            48 if !has_selection => {
                self.step_hover_depth(if shift { -1 } else { 1 }, true);
                return true;
            }
            _ => {}
        }
        if cmd {
            match chars {
                "a" => self.select_all(),
                "c" if shift => {
                    if let Err(e) = self.temp_now() {
                        log::error!("temp: {e}");
                    }
                }
                "c" => {
                    if has_selection {
                        self.commit_text();
                        let _ = self.copy_now();
                    }
                }
                "s" => {
                    if has_selection {
                        self.commit_text();
                        let _ = self.save_now();
                    }
                }
                "z" if shift => self.redo(),
                "z" => self.undo(),
                "p" => {
                    if let Err(e) = self.pin_now() {
                        log::error!("pin: {e}");
                    }
                }
                _ => return false,
            }
            return true;
        }
        match chars {
            "]" | "}" if has_selection => {
                self.adjust_corner_radius(4.0);
                true
            }
            "[" | "{" if has_selection => {
                self.adjust_corner_radius(-4.0);
                true
            }
            // WeChat-ish tool letters (P is the pin, so the brush is B).
            "r" | "e" | "a" | "b" | "m" | "t" if has_selection => {
                let index = match chars {
                    "r" => 0,
                    "e" => 1,
                    "a" => 2,
                    "b" => 3,
                    "m" => 4,
                    _ => 5,
                };
                self.toggle_tool(index);
                true
            }
            "f" if has_selection => {
                if let Err(e) = self.beautify_now() {
                    log::error!("beautify: {e}");
                }
                true
            }
            "c" => {
                let hex = {
                    let state = self.state.borrow();
                    let Some(screen) = self.set.screen_at(state.last_pointer) else {
                        return false;
                    };
                    let Some((px, py)) = screen.pixel_at(state.last_pointer) else {
                        return false;
                    };
                    let Some(image) = state.images.get(&screen.id) else {
                        return false;
                    };
                    crate::geometry::hex(crate::sc::sample_pixel(image, px, py))
                };
                self.copy_hex(hex);
                true
            }
            "o" if has_selection => {
                if let Err(e) = self.ocr_now() {
                    log::error!("ocr: {e}");
                }
                true
            }
            "p" if has_selection => {
                if let Err(e) = self.pin_now() {
                    log::error!("pin: {e}");
                }
                true
            }
            // L: long / scrolling screenshot of the same region.
            "l" if has_selection => {
                if let Err(e) = self.scroll_now() {
                    log::error!("scroll: {e}");
                }
                true
            }
            _ => false,
        }
    }

    // --- Pointer input ---------------------------------------------------

    /// Recomputes the highlighted target from the pure-memory index.
    ///
    /// `hover_depth` is kept while the innermost candidate stays the same
    /// (jitter of a pixel or two must not undo a scroll/Tab expansion) and
    /// reset when the pointer crosses into another pane (any edge moves by
    /// more than 2 pt).
    fn update_hover_locked(&self, state: &mut State, global: Point) {
        let result = {
            let auto = self.auto_index.borrow();
            hover_target(&auto, global, state.hover_anchor_rect, state.hover_depth)
        };
        state.hover = result.rect;
        state.hover_window = result.window_id;
        state.hover_depth = result.depth;
        state.hover_anchor_rect = result.anchor;
    }

    /// Steps the hover depth through the candidates under the last pointer.
    /// `wrap` is true for Tab / Option (a loop), false for the trackpad
    /// (clamped at the outermost layer).
    fn step_hover_depth(self: &Rc<Self>, direction: i32, wrap: bool) {
        let pointer = self.state.borrow().last_pointer;
        let candidates = {
            let auto = self.auto_index.borrow();
            auto.candidates_at(pointer)
        };
        let total = candidates.len();
        if total <= 1 {
            return;
        }
        let mut state = self.state.borrow_mut();
        let current = state.hover_depth.min(total - 1);
        let next = if wrap {
            (current as isize + direction as isize).rem_euclid(total as isize) as usize
        } else {
            (current as isize + direction as isize).clamp(0, total as isize - 1) as usize
        };
        state.hover_depth = next;
        let candidate = candidates[next];
        state.hover = Some(candidate.rect);
        state.hover_window = candidate.window_id;
        drop(state);
        log::debug!("capture: auto-select depth {next}/{total}");
        self.refresh();
    }

    /// Trackpad and mouse-wheel depth switching. Precise deltas accumulate
    /// to an 18 pt step; a classic wheel steps once per event.
    pub fn scroll_wheel(self: &Rc<Self>, delta: f64, precise: bool) {
        if self.state.borrow().selection.is_some() {
            return;
        }
        if !matches!(self.state.borrow().drag, Drag::None) {
            return;
        }
        let pointer = self.state.borrow().last_pointer;
        let total = {
            let auto = self.auto_index.borrow();
            auto.candidates_at(pointer).len()
        };
        if total <= 1 {
            self.state.borrow_mut().scroll_accum = 0.0;
            return;
        }
        let mut step = 0i32;
        {
            let mut state = self.state.borrow_mut();
            if precise {
                state.scroll_accum += delta;
                while state.scroll_accum >= 18.0 {
                    state.scroll_accum -= 18.0;
                    step += 1;
                }
                while state.scroll_accum <= -18.0 {
                    state.scroll_accum += 18.0;
                    step -= 1;
                }
            } else if delta > 0.0 {
                step = 1;
            } else if delta < 0.0 {
                step = -1;
            }
        }
        if step != 0 {
            self.step_hover_depth(step, false);
        }
    }

    pub fn mouse_moved(self: &Rc<Self>, global: Point, shift: bool, option: bool) {
        let mut state = self.state.borrow_mut();
        state.last_pointer = global;
        let drag = state.drag;
        if !matches!(drag, Drag::None) {
            return;
        }
        // Once a selection is fixed, moving inside it changes nothing the
        // overlay draws. Updating the cursor is the caller's job; skipping
        // `refresh()` here keeps a 120 Hz pointer from touching any layer.
        if state.selection.is_some() {
            state.hover = None;
            state.hover_window = None;
            state.magnifier = false;
            return;
        }
        state.magnifier = self.config.show_magnifier;
        // The whole hot path: rectangle containment in the prebuilt index.
        self.update_hover_locked(&mut state, global);
        let _ = (shift, option);
        drop(state);
        self.refresh();
    }

    pub fn mouse_down(
        self: &Rc<Self>,
        global: Point,
        click_count: usize,
        shift: bool,
        option: bool,
        host: &NSView,
    ) {
        let mut state = self.state.borrow_mut();
        state.last_pointer = global;
        state.magnifier = false;
        // A press on the overlay starts a selection, a move, a resize or a
        // drawing gesture: none of them may leave a hover capsule behind.
        crate::tooltip::hide();
        let now = Instant::now();
        let double = click_count >= 2
            || state.last_down.is_some_and(|(when, at)| {
                now.duration_since(when) < Duration::from_millis(350)
                    && (at.x - global.x).abs() < 4.0
                    && (at.y - global.y).abs() < 4.0
            });
        state.last_down = Some((now, global));
        // A click anywhere else confirms the text annotation first (the text
        // view itself is a subview, so its own clicks never reach here).
        if state.editor.is_some() {
            drop(state);
            self.commit_text();
            state = self.state.borrow_mut();
        }
        if double
            && state.selection.is_some()
            && state.tool.is_none()
            && state.annotations.is_empty()
        {
            drop(state);
            log::info!("capture: double-click inside the selection; copying");
            let _ = self.copy_now();
            return;
        }
        // The Figma-style corner control lives inside the top-left corner
        // and only exists on a fixed selection with no drawing tool active.
        // It must be tested before the move branch: the dot is inside the
        // selection, but it is not a hand drag.
        if let Some(selection) = state.selection
            && state.tool.is_none()
            && corner_handle_at(selection, state.corner_radius, global, CORNER_HIT_RADIUS)
        {
            self.hide_toolbar_locked(&mut state);
            state.corner_feedback = None;
            state.drag = Drag::CornerRadius;
            drop(state);
            self.refresh();
            return;
        }
        // With a drawing tool active the selection is frozen: a press inside
        // it draws instead of moving/resizing the frame (WeChat behaves the
        // same way, and it keeps one coordinate space for the annotations).
        if let (Some(selection), Some(tool)) = (state.selection, state.tool) {
            let local = Point::new(global.x - selection.x, global.y - selection.y);
            let inside = local.x >= 0.0
                && local.y >= 0.0
                && local.x <= selection.w
                && local.y <= selection.h;
            if inside {
                let anchor = Point::new(
                    local.x.clamp(0.0, selection.w),
                    local.y.clamp(0.0, selection.h),
                );
                let style = state.style;
                let mosaic_mode = state.mosaic_mode;
                if tool == Tool::Text {
                    drop(state);
                    self.begin_text(anchor, host);
                    return;
                }
                state.draft = Some(draft_shape(
                    tool,
                    mosaic_mode,
                    anchor,
                    anchor,
                    style,
                    selection,
                ));
                state.draft_version += 1;
                state.drag = Drag::Draw { anchor };
                drop(state);
                self.refresh();
                return;
            }
        }
        let existing = state.selection;
        let origin = self
            .set
            .screen_at(global)
            .map(|s| s.frame)
            .unwrap_or_default();
        let local = Point::new(global.x - origin.x, global.y - origin.y);
        let local_selection = existing.map(|r| Rect::new(r.x - origin.x, r.y - origin.y, r.w, r.h));
        let hit = hit_test(local_selection, local, 7.0);
        let _ = (shift, option);
        match (existing, hit) {
            (Some(rect), Hit::Handle(handle)) => {
                // The toolbar may overlap the selection near the screen's
                // bottom; it must not steal a handle drag.
                self.hide_toolbar_locked(&mut state);
                state.drag = Drag::Resize {
                    start: rect,
                    handle,
                };
            }
            (Some(rect), Hit::Inside) => {
                self.hide_toolbar_locked(&mut state);
                state.drag = Drag::Move {
                    start: rect,
                    anchor: global,
                };
            }
            _ => {
                // A new selection has its own coordinate space: the previous
                // annotations and the active tool go with the old one.
                state.selection = None;
                state.annotations.clear();
                state.revision += 1;
                state.tool = None;
                state.corner_radius = 0.0;
                state.corner_feedback = None;
                state.draft = None;
                state.draft_version += 1;
                crate::ui::set_tool(None);
                crate::ui::set_history(false, false);
                self.hide_toolbar_locked(&mut state);
                // What you see is what you get: the window/sub-region under
                // the highlight is exactly what a click selects, including
                // after Option/Tab/scroll moved the depth. Never re-resolve
                // the frontmost window here.
                state.drag = drag_from_hover(global, state.hover);
            }
        }
        drop(state);
        self.refresh();
    }

    pub fn mouse_dragged(self: &Rc<Self>, global: Point, shift: bool, option: bool, cmd: bool) {
        let mut state = self.state.borrow_mut();
        state.last_pointer = global;
        state.magnifier = self.config.show_magnifier;
        // A drag is not half of a double-click, however quickly it ends.
        state.last_down = None;
        let drag = state.drag;
        let scale = screen_scale(&self.set, global);
        let mut dirty = true;
        match drag {
            Drag::New { anchor, .. } => {
                let mut rect = drag_rect(anchor, global, shift, option);
                // Snap only to the six frontmost visible windows and the
                // display border, within a tight 5 pt tolerance. `⌘` turns
                // snapping off entirely for pixel-precise freehand drags.
                if !cmd {
                    let targets = {
                        let list = self.windows_list.borrow();
                        let mut targets: Vec<Rect> =
                            list.iter().take(6).map(|w| w.bounds).collect();
                        if let Some(screen) = self.set.screen_at(global) {
                            targets.push(screen.frame);
                        }
                        targets
                    };
                    rect = rect.snap_edges(&targets, 5.0);
                }
                let rect = self.set.clamp_to_virtual(rect.quantized(scale));
                state.selection = (!rect.is_empty()).then_some(rect);
                state.hover = None;
            }
            Drag::Move { start, anchor } => {
                let dx = global.x - anchor.x;
                let dy = global.y - anchor.y;
                let rect = Rect::new(start.x + dx, start.y + dy, start.w, start.h);
                let rect = self.set.clamp_to_virtual(rect.quantized(scale));
                state.selection = Some(rect);
            }
            Drag::Resize { start, handle } => {
                let local = self
                    .set
                    .screen_at(global)
                    .map(|s| s.to_local(global))
                    .unwrap_or(global);
                let screen_origin = self
                    .set
                    .screen_at(global)
                    .map(|s| s.frame)
                    .unwrap_or(Rect::default());
                let start_local = Rect::new(
                    start.x - screen_origin.x,
                    start.y - screen_origin.y,
                    start.w,
                    start.h,
                );
                let out = resize_rect(start_local, handle, local, shift, option);
                let rect = Rect::new(
                    out.x + screen_origin.x,
                    out.y + screen_origin.y,
                    out.w,
                    out.h,
                );
                let rect = self.set.clamp_to_virtual(rect.quantized(scale));
                state.selection = Some(rect);
                // A selection shrunk below the old radius keeps a legal,
                // visible corner instead of clamping only in the view.
                state.corner_radius = clamp_corner_radius(state.corner_radius, rect);
            }
            Drag::CornerRadius => {
                let Some(selection) = state.selection else {
                    return;
                };
                let next = corner_radius_for_drag(selection, global);
                if (next - state.corner_radius).abs() > f64::EPSILON {
                    state.corner_radius = next;
                } else {
                    dirty = false;
                }
            }
            Drag::Draw { anchor } => {
                let Some(selection) = state.selection else {
                    return;
                };
                let tool = state.tool;
                let style = state.style;
                let current = Point::new(
                    (global.x - selection.x).clamp(0.0, selection.w),
                    (global.y - selection.y).clamp(0.0, selection.h),
                );
                let freehand = tool.map(|t| t.is_freehand()).unwrap_or(false);
                let mosaic_mode = state.mosaic_mode;
                let mut changed = false;
                if let Some(shape) = state.draft.as_mut() {
                    match shape {
                        Shape::Pen { points, .. } | Shape::Mosaic { points, .. } => {
                            // Below MIN_STEP the new sample is not part of
                            // the stroke: no path, no bitmap, no refresh.
                            changed = annotations::push_point(points, current);
                        }
                        Shape::Rect { rect, .. }
                        | Shape::Ellipse { rect, .. }
                        | Shape::MosaicRect { rect, .. } => {
                            *rect = drag_rect(anchor, current, shift, option)
                                .intersect(&Rect::new(0.0, 0.0, selection.w, selection.h));
                            changed = true;
                        }
                        Shape::Arrow { to, .. } => {
                            *to = current;
                            changed = true;
                        }
                        Shape::Text { .. } => {}
                    }
                } else if !freehand && let Some(tool) = tool {
                    state.draft = Some(draft_shape(
                        tool,
                        mosaic_mode,
                        anchor,
                        current,
                        style,
                        selection,
                    ));
                    changed = true;
                }
                if changed {
                    state.draft_version += 1;
                }
                dirty = changed;
            }
            Drag::None => dirty = false,
        }
        drop(state);
        if dirty {
            self.refresh();
        }
    }

    pub fn mouse_up(self: &Rc<Self>, global: Point, shift: bool, option: bool) {
        let mut state = self.state.borrow_mut();
        let drag = std::mem::take(&mut state.drag);
        state.magnifier = false;
        if matches!(drag, Drag::Draw { .. }) {
            let mut committed = false;
            if let Some(shape) = state.draft.take()
                && is_drawable(&shape)
                && state.annotations.push(shape)
            {
                state.revision += 1;
                committed = true;
            }
            state.draft_version += 1;
            state.phase = Phase::Ready;
            drop(state);
            if committed {
                log::info!("capture: annotation committed");
            }
            self.sync_history();
            self.refresh();
            return;
        }
        match drag {
            Drag::New { anchor, window } => {
                let distance = (global.x - anchor.x).abs() + (global.y - anchor.y).abs();
                if distance < 4.0 {
                    if let Some(window) = window {
                        let scale = screen_scale(&self.set, global);
                        state.selection = Some(self.set.clamp_to_virtual(window.quantized(scale)));
                        state.hover = None;
                        log::info!(
                            "capture: selected window {}x{} pt",
                            window.w.round(),
                            window.h.round()
                        );
                    }
                }
                let _ = (shift, option);
            }
            Drag::Draw { .. } | Drag::Move { .. } | Drag::Resize { .. } | Drag::None => {}
            Drag::CornerRadius => {
                // The radius already followed the pointer; the release only
                // restores the toolbar and the pixel-size pill.
            }
        }
        if state.selection.is_some() {
            state.phase = Phase::Ready;
            let rect = state.selection.unwrap();
            log::info!(
                "capture: selection {}x{} px at ({}, {})",
                (rect.w * screen_scale(&self.set, rect.center())).round(),
                (rect.h * screen_scale(&self.set, rect.center())).round(),
                rect.x.round(),
                rect.y.round()
            );
        }
        drop(state);
        if self.state.borrow().selection.is_some() {
            self.show_toolbar();
        }
        self.refresh();
    }

    pub fn right_mouse_down(self: &Rc<Self>) {
        let has_selection = self.state.borrow().selection.is_some();
        if has_selection {
            self.clear_selection();
        } else {
            log::info!("capture: cancelled with the right button");
            crate::ui::push(crate::ui::UiCommand::Quit);
        }
    }

    // --- Keyboard --------------------------------------------------------

    /// Esc steps back one level: typing → tool → selection → quit.
    pub fn escape(self: &Rc<Self>) {
        if self.state.borrow().editor.is_some() {
            self.cancel_text();
            return;
        }
        if self.state.borrow().tool.is_some() {
            self.apply_tool(None);
            return;
        }
        if self.state.borrow().selection.is_some() {
            self.clear_selection();
        } else {
            log::info!("capture: cancelled with Escape");
            crate::ui::push(crate::ui::UiCommand::Quit);
        }
    }

    pub fn clear_selection(self: &Rc<Self>) {
        let mut state = self.state.borrow_mut();
        let pointer = state.last_pointer;
        state.selection = None;
        state.drag = Drag::None;
        state.phase = Phase::Selecting;
        state.tool = None;
        state.corner_radius = 0.0;
        state.corner_feedback = None;
        state.draft = None;
        state.draft_version += 1;
        state.annotations.clear();
        state.revision += 1;
        if let Some(editor) = state.editor.take() {
            editor.close();
        }
        self.hide_toolbar_locked(&mut state);
        // Back in selection mode: immediately restore the automatic
        // highlight and the magnifier where the pointer already is.
        state.magnifier = self.config.show_magnifier;
        state.hover_depth = 0;
        state.hover_anchor_rect = None;
        state.scroll_accum = 0.0;
        self.update_hover_locked(&mut state, pointer);
        drop(state);
        crate::ui::push(crate::ui::UiCommand::CloseStyles);
        crate::ui::set_tool(None);
        crate::ui::set_history(false, false);
        self.refresh();
        self.refresh_cursor();
    }

    pub fn select_all(self: &Rc<Self>) {
        let pointer = screens::pointer_top_left(&self.set);
        let screen = self
            .set
            .screen_at(pointer)
            .cloned()
            .or_else(|| {
                self.state
                    .borrow()
                    .selection
                    .and_then(|r| self.set.screen_at(r.center()).cloned())
            })
            .or_else(|| self.set.screens.first().cloned());
        let Some(screen) = screen else { return };
        let mut state = self.state.borrow_mut();
        state.selection = Some(screen.frame);
        state.magnifier = false;
        state.phase = Phase::Ready;
        state.corner_radius = 0.0;
        state.corner_feedback = None;
        state.annotations.clear();
        state.revision += 1;
        drop(state);
        crate::ui::set_history(false, false);
        log::info!("capture: selected the whole display");
        self.show_toolbar();
        self.refresh();
    }

    pub fn nudge(self: &Rc<Self>, dx: f64, dy: f64) {
        let mut state = self.state.borrow_mut();
        let Some(rect) = state.selection else { return };
        let scale = screen_scale(&self.set, rect.center());
        let step = 1.0 / scale;
        let moved = Rect::new(rect.x + dx * step, rect.y + dy * step, rect.w, rect.h);
        let moved = self.set.clamp_to_virtual(moved.quantized(scale));
        state.selection = Some(moved);
        drop(state);
        if self.state.borrow().toolbar_open {
            self.position_toolbar();
        }
        self.refresh();
    }

    /// `]` / `[` while a selection is fixed: grow or shrink the corner
    /// radius by 4 pt, clamped to what the selection allows. The size pill
    /// briefly reads `圆角 N pt` instead of the pixel size.
    pub fn adjust_corner_radius(self: &Rc<Self>, delta: f64) {
        let mut state = self.state.borrow_mut();
        let Some(rect) = state.selection else { return };
        let next = clamp_corner_radius(state.corner_radius + delta, rect);
        state.corner_radius = next;
        state.corner_feedback = Some(Instant::now());
        drop(state);
        log::info!("capture: corner radius {:.0} pt", next);
        self.refresh();
        // One refresh after the announcement window puts the pixel size
        // back in the pill even if the pointer never moves again.
        self.refresh_later(950);
    }

    pub fn option_changed(self: &Rc<Self>, down: bool) {
        let mut state = self.state.borrow_mut();
        let step = down && !state.option_down && state.selection.is_none();
        if down && !state.option_down {
            state.option_cycle = state.option_cycle.wrapping_add(1);
        }
        state.option_down = down;
        if !down {
            state.option_cycle = 0;
        }
        drop(state);
        if step {
            // Option keeps the old muscle memory (tap to widen the target:
            // pane → window → lower window → screen) and, crucially, the
            // press now really selects the widened target.
            self.step_hover_depth(1, true);
        } else {
            self.refresh();
        }
    }

    pub fn copy_hex(self: &Rc<Self>, hex: String) {
        let _ = output::copy_text(&hex);
        self.state.borrow_mut().copied_hex = Some((hex.clone(), Instant::now()));
        log::info!("capture: copied colour {hex}");
        self.refresh();
        after(950, MainAction::Refresh);
    }

    // --- Annotations -----------------------------------------------------

    /// Pushes the undo/redo availability to the toolbar's buttons.
    fn sync_history(&self) {
        let state = self.state.borrow();
        crate::ui::set_history(state.annotations.can_undo(), state.annotations.can_redo());
    }

    /// The toolbar's tool button: activate, or toggle the same tool off.
    pub fn toggle_tool(self: &Rc<Self>, index: u8) {
        self.commit_text();
        let Some(tool) = Tool::ALL.get(index as usize).copied() else {
            return;
        };
        if self.state.borrow().selection.is_none() {
            return;
        }
        let next = if self.state.borrow().tool == Some(tool) {
            None
        } else {
            Some(tool)
        };
        self.apply_tool(next);
    }

    /// Sets (or clears) the active tool and shows/hides the style bar with
    /// it. Clearing the tool keeps the selection and its annotations.
    fn apply_tool(self: &Rc<Self>, tool: Option<Tool>) {
        {
            let mut state = self.state.borrow_mut();
            state.tool = tool;
            state.draft = None;
            state.draft_version += 1;
        }
        log::info!("capture: tool {}", tool.map(|t| t.label()).unwrap_or("off"));
        crate::ui::set_tool(tool.map(|t| t as u8));
        self.refresh_styles();
        self.refresh();
        // The pointer may already be inside the selection: repaint the
        // cursor now so a brush/rect/arrow/mosaic shows a crosshair and the
        // text tool an I-beam without waiting for the next mouse move.
        self.refresh_cursor();
    }

    /// The style bar follows the toolbar: open it when a tool is active,
    /// close it otherwise, and move it when the toolbar moves.
    fn refresh_styles(&self) {
        let (tool, style, mosaic_mode, toolbar) = {
            let state = self.state.borrow();
            (
                state.tool,
                state.style,
                state.mosaic_mode,
                state.toolbar_frame,
            )
        };
        let Some(tool) = tool else {
            crate::ui::push(crate::ui::UiCommand::CloseStyles);
            return;
        };
        let Some(toolbar) = toolbar else {
            crate::ui::push(crate::ui::UiCommand::CloseStyles);
            return;
        };
        let Some(screen) = self.set.dominant_screen(toolbar).cloned() else {
            return;
        };
        let size = styles_size(Some(tool));
        let origin = styles_origin(toolbar, screen.frame, size);
        crate::ui::push(crate::ui::UiCommand::OpenStyles {
            x: origin.x,
            y: origin.y,
            w: size.0,
            h: size.1,
            width: style.weight.index() as u8,
            color: preset_index(style.color),
            mosaic: tool == Tool::Mosaic,
            mosaic_mode: mosaic_mode.as_u8(),
        });
    }

    pub fn set_weight(self: &Rc<Self>, index: u8) {
        let weight = Weight::from_index(index as usize);
        self.state.borrow_mut().style.weight = weight;
        log::info!("capture: weight {}", weight.label());
        self.refresh();
    }

    pub fn set_mosaic_mode(self: &Rc<Self>, index: u8) {
        let mode = MosaicMode::from_index(index);
        let changed = {
            let mut state = self.state.borrow_mut();
            let changed = state.mosaic_mode != mode;
            state.mosaic_mode = mode;
            changed
        };
        if changed {
            log::info!("capture: mosaic mode {}", mode.as_u8());
            crate::ui::set_mosaic_mode(mode.as_u8());
            self.refresh();
        }
    }

    pub fn set_color(self: &Rc<Self>, index: u8) {
        let color = annotations::PRESETS
            .get(index as usize)
            .copied()
            .unwrap_or(annotations::DEFAULT_COLOR);
        self.state.borrow_mut().style.color = color;
        log::info!("capture: colour {}", color.css());
        self.refresh();
    }

    pub fn undo(self: &Rc<Self>) {
        self.commit_text();
        let mut state = self.state.borrow_mut();
        if state.annotations.undo().is_some() {
            state.revision += 1;
            drop(state);
            log::info!("capture: undo");
            self.sync_history();
            self.refresh();
        }
    }

    pub fn redo(self: &Rc<Self>) {
        self.commit_text();
        let mut state = self.state.borrow_mut();
        if state.annotations.redo().is_some() {
            state.revision += 1;
            drop(state);
            log::info!("capture: redo");
            self.sync_history();
            self.refresh();
        }
    }

    /// Opens the borderless text view at `local` (selection-local points).
    fn begin_text(self: &Rc<Self>, local: Point, host: &NSView) {
        self.commit_text();
        let (selection, display, style) = {
            let state = self.state.borrow();
            let Some(selection) = state.selection else {
                return;
            };
            let Some(display) = self.set.dominant_screen(selection).cloned() else {
                return;
            };
            (selection, display, state.style)
        };
        let view_point = Point::new(
            local.x + selection.x - display.frame.x,
            local.y + selection.y - display.frame.y,
        );
        match text_input::Editor::open(host, view_point, local, style) {
            Some(editor) => {
                self.state.borrow_mut().editor = Some(editor);
                log::info!("capture: text editor at ({:.0}, {:.0})", local.x, local.y);
            }
            None => log::warn!("capture: cannot open the text editor"),
        }
    }

    /// Confirms the text annotation (⌘Enter or a click outside).
    pub fn commit_text(self: &Rc<Self>) {
        let editor = { self.state.borrow_mut().editor.take() };
        let Some(editor) = editor else {
            return;
        };
        // Resigning first responder commits the input method's marked text
        // into the view before `text()` reads it.
        editor.close();
        let text = editor.text();
        let origin = editor.origin;
        let style = editor.style;
        drop(editor);
        let text = text.trim_end().to_string();
        if text.trim().is_empty() {
            self.refresh();
            return;
        }
        let shape = Shape::Text {
            origin,
            text,
            color: style.color,
            size: style.weight.text_size(),
        };
        let mut state = self.state.borrow_mut();
        if state.annotations.push(shape) {
            state.revision += 1;
        }
        drop(state);
        log::info!("capture: text annotation committed");
        self.sync_history();
        self.refresh();
    }

    /// Esc while typing: drop the editor and the text in it.
    pub fn cancel_text(self: &Rc<Self>) {
        let editor = { self.state.borrow_mut().editor.take() };
        if let Some(editor) = editor {
            editor.close();
            log::info!("capture: text annotation cancelled");
            self.refresh();
        }
    }

    // --- Toolbar ---------------------------------------------------------

    fn hide_toolbar_locked(&self, state: &mut State) {
        // A capsule belongs to a visible toolbar: close it in the same turn
        // the buttons go away, so it can never float over the overlay.
        crate::tooltip::hide();
        if state.toolbar_open {
            crate::ui::push(crate::ui::UiCommand::CloseToolbar);
        }
        state.toolbar_open = false;
        state.toolbar_frame = None;
        crate::ui::push(crate::ui::UiCommand::CloseStyles);
    }

    /// Shows the toolbar under the selection (or above/inside when the
    /// screen has no room). The engine opens it on the next pump.
    pub fn show_toolbar(self: &Rc<Self>) {
        let (rect, screen) = {
            let state = self.state.borrow();
            let Some(rect) = state.selection else {
                return;
            };
            let Some(screen) = self.set.dominant_screen(rect).cloned() else {
                return;
            };
            (rect, screen)
        };
        let origin = toolbar_origin(rect, screen.frame, TOOLBAR_SIZE, 8.0);
        let frame = Rect::new(origin.x, origin.y, TOOLBAR_SIZE.0, TOOLBAR_SIZE.1);
        self.state.borrow_mut().toolbar_frame = Some(frame);
        if self.state.borrow().toolbar_open {
            crate::ui::push(crate::ui::UiCommand::MoveToolbar {
                x: origin.x,
                y: origin.y,
            });
        } else {
            crate::ui::push(crate::ui::UiCommand::OpenToolbar {
                x: origin.x,
                y: origin.y,
                w: TOOLBAR_SIZE.0,
                h: TOOLBAR_SIZE.1,
            });
            self.state.borrow_mut().toolbar_open = true;
            log::info!("capture: toolbar at ({:.0}, {:.0})", origin.x, origin.y);
        }
        self.refresh_styles();
        after(60, MainAction::RaisePopups);
    }

    fn position_toolbar(&self) {
        let state = self.state.borrow();
        let Some(rect) = state.selection else { return };
        let Some(screen) = self.set.dominant_screen(rect) else {
            return;
        };
        let origin = toolbar_origin(rect, screen.frame, TOOLBAR_SIZE, 8.0);
        let frame = Rect::new(origin.x, origin.y, TOOLBAR_SIZE.0, TOOLBAR_SIZE.1);
        let size = styles_size(state.tool);
        drop(state);
        self.state.borrow_mut().toolbar_frame = Some(frame);
        if self.state.borrow().toolbar_open {
            crate::ui::push(crate::ui::UiCommand::MoveToolbar {
                x: origin.x,
                y: origin.y,
            });
            if let Some(screen) = self.set.dominant_screen(rect).cloned() {
                let styles = styles_origin(frame, screen.frame, size);
                crate::ui::push(crate::ui::UiCommand::MoveStyles {
                    x: styles.x,
                    y: styles.y,
                });
            }
        }
    }

    pub fn hide_toolbar(self: &Rc<Self>) {
        let mut state = self.state.borrow_mut();
        self.hide_toolbar_locked(&mut state);
        drop(state);
        self.refresh();
    }

    // --- Output ----------------------------------------------------------

    fn composed(self: &Rc<Self>) -> Result<CFRetained<CGImage>, String> {
        let state = self.state.borrow();
        let Some(selection) = state.selection else {
            return Err("no selection".to_owned());
        };
        let displays: Vec<output::FrozenDisplay<'_>> = self
            .set
            .screens
            .iter()
            .filter_map(|screen| {
                let image = state.images.get(&screen.id)?;
                Some(output::FrozenDisplay { screen, image })
            })
            .collect();
        output::compose(
            selection,
            &displays,
            state.annotations.shapes(),
            state.corner_radius,
        )
    }

    pub fn copy_now(self: &Rc<Self>) -> Result<(), String> {
        let image = self.composed()?;
        output::copy_image(&image)?;
        let (w, h) = (CGImage::width(Some(&image)), CGImage::height(Some(&image)));
        log::info!("capture: copied {w}x{h} px to the clipboard; quitting");
        log::info!("capture: helper exit after copy");
        crate::ui::push(crate::ui::UiCommand::CloseOverlays);
        crate::ui::push(crate::ui::UiCommand::Quit);
        Ok(())
    }

    pub fn save_now(self: &Rc<Self>) -> Result<(), String> {
        let image = self.composed()?;
        let (w, h) = (CGImage::width(Some(&image)), CGImage::height(Some(&image)));
        let name = output::default_name();
        self.state.borrow_mut().saving = true;
        // The save panel is presented on this main-thread turn. NSH closes
        // its windows on the engine thread, too late for an
        // `NSStatusWindowLevel` overlay: it would sit over the panel and
        // freeze the screen until the panel closed. Order every koma window
        // out synchronously first, then tell NSH to drop its handles.
        crate::tooltip::hide();
        hide_windows_now();
        crate::ui::push(crate::ui::UiCommand::CloseOverlays);
        self.hide_toolbar();
        let session = self.clone();
        output::save_panel_async(image, &name, move |saved| {
            session.state.borrow_mut().saving = false;
            match saved {
                Some(path) => {
                    log::info!("capture: saved {w}x{h} px to {}; quitting", path.display())
                }
                None => log::info!("capture: save cancelled"),
            }
            crate::ui::push(crate::ui::UiCommand::Quit);
        });
        Ok(())
    }

    /// `--save-selftest`: assert what the user must see (every koma window
    /// gone, the panel on screen above the status level), then cancel the
    /// panel through its own button so the normal completion path exits.
    pub fn save_probe(self: &Rc<Self>) {
        use nsh_platform_macos::objc2::MainThreadMarker;
        use nsh_platform_macos::objc2_app_kit::{NSApplication, NSStatusWindowLevel};
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        let windows = app.windows();
        let mut visible_koma = 0;
        for window in windows.iter() {
            let title = window.title().to_string();
            if title == "koma" && window.isVisible() {
                visible_koma += 1;
                log::warn!(
                    "capture: save selftest: koma window still visible at level {} {:?}",
                    window.level(),
                    window.frame()
                );
            }
        }
        let panel = output::save_panel_state();
        let panel_visible = panel.is_some_and(|(visible, _)| visible);
        let panel_level = panel.map(|(_, level)| level).unwrap_or(0);
        let pass = visible_koma == 0
            && panel_visible
            && panel_level > NSStatusWindowLevel
            && self.state.borrow().saving;
        log::info!(
            "capture: save selftest: {} koma window(s) visible, panel visible {} at level {panel_level}; {}",
            visible_koma,
            panel_visible,
            if pass { "PASS" } else { "FAIL" }
        );
        SAVE_PROBE_PASSED.with(|cell| cell.set(pass));
        if !output::cancel_save_panel() {
            log::warn!("capture: save selftest: no panel to cancel; quitting");
            crate::ui::push(crate::ui::UiCommand::Quit);
        }
    }

    pub fn temp_now(self: &Rc<Self>) -> Result<(), String> {
        let image = self.composed()?;
        let path = output::temp_png(&image)?;
        let (w, h) = (CGImage::width(Some(&image)), CGImage::height(Some(&image)));
        log::info!(
            "capture: wrote {w}x{h} px to {} and copied its path; quitting",
            path.display()
        );
        crate::ui::push(crate::ui::UiCommand::CloseOverlays);
        crate::ui::push(crate::ui::UiCommand::Quit);
        Ok(())
    }

    /// OCR of the annotated selection in a helper of its own: this process
    /// exits with the frozen frame, the recognition happens in a few-MiB
    /// process that owns only the crop.
    pub fn ocr_now(self: &Rc<Self>) -> Result<(), String> {
        self.commit_text();
        let image = self.composed()?;
        let child = ocr_app::spawn_for_image(&image, "shot")
            .map_err(|e| format!("cannot start the OCR helper: {e}"))?;
        let (w, h) = (CGImage::width(Some(&image)), CGImage::height(Some(&image)));
        log::info!(
            "capture: OCR helper spawned (pid {}) for {w}x{h} px; quitting",
            child.id()
        );
        crate::ui::push(crate::ui::UiCommand::CloseOverlays);
        crate::ui::push(crate::ui::UiCommand::Quit);
        Ok(())
    }

    /// Hands the selection's global rectangle to `koma-helper --scroll`,
    /// which grows it into a long screenshot while the wheel scrolls the app
    /// below its click-through border. This process exits immediately, so
    /// the frozen full-screen frame and the overlay are released before the
    /// first stitched frame even arrives.
    pub fn scroll_now(self: &Rc<Self>) -> Result<(), String> {
        let selection = self
            .state
            .borrow()
            .selection
            .ok_or_else(|| "no selection".to_owned())?;
        if selection.w < 8.0 || selection.h < 8.0 {
            return Err("the selection is too small to scroll".to_owned());
        }
        let exe =
            std::env::current_exe().map_err(|e| format!("cannot find koma's executable: {e}"))?;
        let child = std::process::Command::new(exe)
            .arg("--scroll")
            .arg("--x")
            .arg(format!("{:.3}", selection.x))
            .arg("--y")
            .arg(format!("{:.3}", selection.y))
            .arg("--w")
            .arg(format!("{:.3}", selection.w))
            .arg("--h")
            .arg(format!("{:.3}", selection.h))
            .spawn()
            .map_err(|e| format!("cannot start the scroll helper: {e}"))?;
        log::info!(
            "capture: scroll helper spawned (pid {}) at ({:.0}, {:.0}) {:.0}x{:.0} pt; quitting",
            child.id(),
            selection.x,
            selection.y,
            selection.w,
            selection.h
        );
        crate::ui::push(crate::ui::UiCommand::CloseOverlays);
        crate::ui::push(crate::ui::UiCommand::Quit);
        Ok(())
    }

    /// Hands the annotated selection to `koma-helper --beautify`, which
    /// decodes the hand-off PNG, deletes it and opens the beautifier window.
    /// This process exits immediately, so the frozen frame and the overlay
    /// are gone before the user picks a backdrop.
    pub fn beautify_now(self: &Rc<Self>) -> Result<(), String> {
        self.commit_text();
        let image = self.composed()?;
        let selection = self
            .state
            .borrow()
            .selection
            .ok_or_else(|| "no selection".to_owned())?;
        let scale = self
            .set
            .screen_at(selection.center())
            .map(|screen| screen.scale)
            .unwrap_or(2.0);
        let child = crate::beautify::spawn_for_image(&image, scale)
            .map_err(|e| format!("cannot start the beautify helper: {e}"))?;
        let (w, h) = (CGImage::width(Some(&image)), CGImage::height(Some(&image)));
        log::info!(
            "capture: beautify helper spawned (pid {}) {w}x{h} px at {scale}×; quitting",
            child.id()
        );
        crate::ui::push(crate::ui::UiCommand::CloseOverlays);
        crate::ui::push(crate::ui::UiCommand::Quit);
        Ok(())
    }

    /// Pins the annotated selection as its own always-on-top window process.
    /// The capture helper (frozen frame, overlay, NSH) exits immediately, so
    /// a pin costs a few MiB instead of a whole capture session.
    pub fn pin_now(self: &Rc<Self>) -> Result<(), String> {
        self.commit_text();
        let image = self.composed()?;
        let selection = self
            .state
            .borrow()
            .selection
            .ok_or_else(|| "no selection".to_owned())?;
        let path = output::pin_png(&image)?;
        let exe =
            std::env::current_exe().map_err(|e| format!("cannot find koma's executable: {e}"))?;
        let child = std::process::Command::new(exe)
            .arg("--pin")
            .arg(&path)
            .arg("--x")
            .arg(format!("{:.3}", selection.x))
            .arg("--y")
            .arg(format!("{:.3}", selection.y))
            .arg("--w")
            .arg(format!("{:.3}", selection.w))
            .arg("--h")
            .arg(format!("{:.3}", selection.h))
            .spawn()
            .map_err(|e| format!("cannot start the pin helper: {e}"))?;
        let (w, h) = (CGImage::width(Some(&image)), CGImage::height(Some(&image)));
        log::info!(
            "capture: pin helper spawned (pid {}) {w}x{h} px at ({:.0}, {:.0}) {:.0}x{:.0} pt; quitting",
            child.id(),
            selection.x,
            selection.y,
            selection.w,
            selection.h
        );
        crate::ui::push(crate::ui::UiCommand::CloseOverlays);
        crate::ui::push(crate::ui::UiCommand::Quit);
        Ok(())
    }
}

/// Runs `run` `frames` times and returns `(median, p99)` in milliseconds.
fn perf_stats(mut run: impl FnMut(usize), frames: usize) -> (f64, f64) {
    let mut samples = Vec::with_capacity(frames);
    for i in 0..frames {
        // Real pointer input is paced by the display; a tight loop would
        // hide the throttled text path's true cost.
        std::thread::sleep(Duration::from_micros(8_000));
        let started = Instant::now();
        run(i);
        samples.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median = samples[samples.len() / 2];
    let p99 = samples[((samples.len() as f64 * 0.99) as usize).min(samples.len() - 1)];
    (median, p99)
}

fn screen_scale(set: &ScreenSet, global: Point) -> f64 {
    set.screen_at(global).map(|s| s.scale).unwrap_or(2.0)
}

/// The light frosted capsule the toolbar and the style bar both draw: the
/// popover material under the view's box, so the screenshot behind shows
/// through as a blur (the window is transparent), with the view's own pale
/// fill over it for legibility.
fn capsule_backdrop() -> MacOsBackdrop {
    let mut backdrop = MacOsBackdrop::default();
    backdrop.material = MacOsBackdropMaterial::Popover;
    backdrop.blending = MacOsBackdropBlending::BehindWindow;
    backdrop.state = MacOsBackdropState::Active;
    backdrop
}

/// A 1 pt hairline between the toolbar's groups (and the style bar's).
fn divider(height: f32, margin: f32) -> impl IntoElement {
    view()
        .w(px(1.0))
        .h(px(height))
        .mx(px(margin))
        .bg(rgba(HAIRLINE))
}

/// One 30 × 30 icon button: a hairline glyph (`sf_icon`) over the button's
/// own wash. `background` is the state wash (the active tool's blue tint, or
/// transparent); hover and press wash it further, exactly like a macOS
/// toolbar button. The glyph's title and key drive the 150 ms hover capsule
/// (`tooltip`), which is taken down the instant a button is pressed.
fn icon_button(
    glyph: &'static str,
    title: &'static str,
    key: &'static str,
    tint: impl IntoReactive<u32>,
    background: impl IntoReactive<AdaptiveColor>,
    on_press: impl Fn() + 'static,
) -> impl IntoElement {
    button()
        .w(px(30.0))
        .h(px(30.0))
        .rounded(px(7.0))
        .items_center()
        .justify_center()
        .bg(background)
        .hover(|style| style.brightness(HOVER_DIM))
        .active(|style| style.brightness(PRESS_DIM))
        .on_press(move || {
            crate::tooltip::hide();
            on_press();
        })
        .child(crate::sf_icon::icon(glyph, title, key, tint))
}

/// The wash under an icon button: the active tool's blue, or nothing.
fn tool_wash(active: bool) -> AdaptiveColor {
    if active {
        AdaptiveColor::from(rgba(ACCENT_WASH))
    } else {
        AdaptiveColor::from(rgba(0x00000000))
    }
}

/// The line under the toolbar. It carries its own signals, so clicking a
/// weight, swatch or mosaic mode highlights it without a round trip through
/// the main thread (the main thread is told either way).
///
/// Mosaic gets a bar of its own: the six colour dots are meaningless for
/// pixels, so it shows `框选 / 涂抹 ｜ three block sizes` instead. The panel
/// width follows the tool (`196 pt` vs `252 pt`) and stays right-aligned.
pub(crate) fn style_panel() -> impl IntoElement {
    let initial = crate::ui::initial_style();
    let width = signal(initial.0);
    let color = signal(initial.1);
    let is_mosaic = signal(false);
    let mosaic_mode = signal(0u8);
    crate::ui::register_style_signals(is_mosaic, mosaic_mode);
    view()
        .flex_row()
        .items_center()
        .justify_center()
        .h(px(STYLES_SIZE.1 as f32))
        .gap(px(2.0))
        .px(px(7.0))
        .rounded(px(9.0))
        .bg(rgba(PANEL_BG))
        .border_1()
        .border_color(rgba(HAIRLINE))
        .macos_backdrop(capsule_backdrop())
        .child(
            when(is_mosaic, move || mosaic_style_controls(width, mosaic_mode))
                .otherwise(move || colour_style_controls(width, color)),
        )
}

/// The three weight dots, shared by both style bars. The dot itself is the
/// visual: 5, 8 and 11 pt for thin, medium and thick.
fn weight_dots(width: Signal<u8>) -> AnyElement {
    let mut row = view().flex_row().items_center().gap(px(2.0));
    for (index, weight) in Weight::ALL.iter().enumerate() {
        let index = index as u8;
        let diameter = match weight {
            Weight::Thin => 5.0,
            Weight::Medium => 8.0,
            Weight::Thick => 11.0,
        };
        row = row.child(
            button()
                .w(px(26.0))
                .h(px(26.0))
                .rounded(px(6.0))
                .items_center()
                .justify_center()
                .bg(move || tool_wash(width.get() == index))
                .hover(|style| style.brightness(HOVER_DIM))
                .active(|style| style.brightness(PRESS_DIM))
                .on_press(move || {
                    width.set(index);
                    dispatch(MainAction::Width(index));
                })
                .child(
                    view()
                        .size(px(diameter))
                        .rounded(px(diameter / 2.0))
                        .bg(move || {
                            if width.get() == index {
                                AdaptiveColor::from(rgba(ACCENT))
                            } else {
                                AdaptiveColor::from(rgba(0x3A3D45FF))
                            }
                        }),
                ),
        );
    }
    row.into_element()
}

/// The normal toolbar's style row: three weights, a divider, six colours.
fn colour_style_controls(width: Signal<u8>, color: Signal<u8>) -> AnyElement {
    let mut row = view()
        .flex_row()
        .items_center()
        .gap(px(2.0))
        .child(weight_dots(width))
        .child(divider(16.0, 4.0));
    for (index, preset) in annotations::PRESETS.iter().enumerate() {
        let index = index as u8;
        let fill = style_color(*preset);
        // A thin rim keeps the white swatch visible on the pale capsule.
        let rim = if preset == &annotations::PRESETS[4] {
            rgba(0x00000024)
        } else {
            rgba(0x00000000)
        };
        row = row.child(
            button()
                .w(px(22.0))
                .h(px(22.0))
                .items_center()
                .justify_center()
                .rounded(px(11.0))
                .border_2()
                .border_color(move || {
                    if color.get() == index {
                        AdaptiveColor::from(rgba(ACCENT))
                    } else {
                        AdaptiveColor::from(rgba(0x00000000))
                    }
                })
                .hover(|style| style.brightness(HOVER_DIM))
                .active(|style| style.brightness(PRESS_DIM))
                .on_press(move || {
                    color.set(index);
                    dispatch(MainAction::Color(index));
                })
                .child(
                    view()
                        .size(px(16.0))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(rim)
                        .bg(fill),
                ),
        );
    }
    row.into_element()
}

/// The mosaic style row: rect/brush mode pills, a divider, three granularity
/// dots. There is deliberately no colour swatch in this branch.
fn mosaic_style_controls(width: Signal<u8>, mode: Signal<u8>) -> AnyElement {
    view()
        .flex_row()
        .items_center()
        .gap(px(2.0))
        .child(mode_pill("框选", 0, mode))
        .child(mode_pill("涂抹", 1, mode))
        .child(divider(16.0, 4.0))
        .child(weight_dots(width))
        .into_element()
}

/// One compact 26 pt mode pill: a pale blue wash and `#007AFF` text when
/// active, otherwise transparent with dark ink.
fn mode_pill(label: &'static str, index: u8, mode: Signal<u8>) -> AnyElement {
    button()
        .h(px(26.0))
        .px(px(9.0))
        .rounded(px(6.0))
        .items_center()
        .justify_center()
        .bg(move || {
            if mode.get() == index {
                AdaptiveColor::from(rgba(ACCENT_WASH))
            } else {
                AdaptiveColor::from(rgba(0x00000000))
            }
        })
        .hover(|style| style.brightness(HOVER_DIM))
        .active(|style| style.brightness(PRESS_DIM))
        .on_press(move || {
            mode.set(index);
            dispatch(MainAction::MosaicMode(index));
        })
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(move || {
                    if mode.get() == index {
                        AdaptiveColor::from(rgba(ACCENT))
                    } else {
                        AdaptiveColor::from(rgba(0x3A3D45FF))
                    }
                }),
        )
        .into_element()
}

/// A preset colour as the reactive fill of a swatch.
fn style_color(preset: annotations::Color) -> AdaptiveColor {
    AdaptiveColor::from(rgba(
        (preset.r as u32) << 24 | (preset.g as u32) << 16 | (preset.b as u32) << 8 | 0xFF,
    ))
}

/// The toolbar's six tool buttons, in the bar's own order (text before
/// mosaic, unlike `Tool::ALL`): the tool each activates, the glyph name and
/// the hover capsule's title + key. The action uses the tool's model index
/// (`Tool as u8`), never the row's position.
const TOOL_BUTTONS: [(Tool, &str, &str, &str); 6] = [
    (Tool::Rect, "rect", "矩形", "R"),
    (Tool::Ellipse, "ellipse", "椭圆", "E"),
    (Tool::Arrow, "arrow", "箭头", "A"),
    (Tool::Pen, "pen", "画笔", "B"),
    (Tool::Text, "text", "文字", "T"),
    (Tool::Mosaic, "mosaic", "马赛克", "M"),
];

/// NSH's light, frosted toolbar: six annotation tools, then pin, scrolling
/// screenshot, OCR and the path hand-off, then history, save, cancel and
/// copy. Every glyph is one of the sixteen hairline icons in `sf_icon`,
/// every button is a 30 × 30 target with a 150 ms hover capsule, and every
/// action hops to the main thread: NSH's `on_press` runs in the engine.
pub(crate) fn toolbar() -> impl IntoElement {
    let can_undo = signal(false);
    let can_redo = signal(false);
    let tool = signal(u8::MAX);
    crate::ui::register_signals(can_undo, can_redo, tool);
    let mut row = view()
        .flex_row()
        .items_center()
        .justify_center()
        .h(px(TOOLBAR_SIZE.1 as f32))
        .gap(px(2.0))
        .px(px(8.0))
        .rounded(px(10.0))
        .bg(rgba(PANEL_BG))
        .border_1()
        .border_color(rgba(HAIRLINE))
        .macos_backdrop(capsule_backdrop());

    for (entry, glyph, title, key) in TOOL_BUTTONS {
        let index = entry as u8;
        row = row.child(icon_button(
            glyph,
            title,
            key,
            move || if tool.get() == index { ACCENT } else { INK },
            move || tool_wash(tool.get() == index),
            move || dispatch(MainAction::Tool(index)),
        ));
    }

    row = row
        .child(divider(18.0, 4.0))
        .child(icon_button(
            "pin",
            "贴图",
            "P",
            INK,
            rgba(0x00000000),
            || dispatch(MainAction::Pin),
        ))
        .child(icon_button(
            "scroll",
            "滚动长截图",
            "L",
            INK,
            rgba(0x00000000),
            || dispatch(MainAction::Scroll),
        ))
        .child(icon_button(
            "ocr",
            "识别文字",
            "O",
            INK,
            rgba(0x00000000),
            || dispatch(MainAction::Ocr),
        ))
        .child(icon_button(
            "beautify",
            "美化背景",
            "F",
            INK,
            rgba(0x00000000),
            || dispatch(MainAction::Beautify),
        ))
        .child(icon_button(
            "temp",
            "复制临时路径",
            "⇧⌘C",
            INK,
            rgba(0x00000000),
            || dispatch(MainAction::Temp),
        ))
        .child(divider(18.0, 4.0))
        .child(icon_button(
            "undo",
            "撤销",
            "⌘Z",
            move || if can_undo.get() { INK } else { INK_MUTED },
            rgba(0x00000000),
            || dispatch(MainAction::Undo),
        ))
        .child(icon_button(
            "redo",
            "重做",
            "⇧⌘Z",
            move || if can_redo.get() { INK } else { INK_MUTED },
            rgba(0x00000000),
            || dispatch(MainAction::Redo),
        ))
        .child(icon_button(
            "save",
            "保存",
            "⌘S",
            INK,
            rgba(0x00000000),
            || dispatch(MainAction::Save),
        ))
        .child(icon_button(
            "cancel",
            "取消",
            "Esc",
            DANGER,
            rgba(0x00000000),
            || dispatch(MainAction::Cancel),
        ))
        .child(icon_button(
            "copy",
            "复制到剪贴板",
            "↵",
            SUCCESS,
            rgba(0x00000000),
            || dispatch(MainAction::Copy),
        ));
    row
}

/// A fresh draft for `tool` as the pointer moves from `anchor` to `current`
/// (both selection-local points). Text never has a draft: it is created by
/// the editor on commit. Mosaic starts as a rect or a brush dot according to
/// the style bar's mode; the drag loop updates either representation.
fn draft_shape(
    tool: Tool,
    mosaic_mode: MosaicMode,
    anchor: Point,
    current: Point,
    style: Style,
    selection: Rect,
) -> Shape {
    let bounds = Rect::new(0.0, 0.0, selection.w, selection.h);
    match tool {
        Tool::Rect => Shape::Rect {
            rect: Rect::from_points(anchor, current).intersect(&bounds),
            style,
        },
        Tool::Ellipse => Shape::Ellipse {
            rect: Rect::from_points(anchor, current).intersect(&bounds),
            style,
        },
        Tool::Arrow => Shape::Arrow {
            from: anchor,
            to: current,
            style,
        },
        Tool::Pen => Shape::Pen {
            points: vec![anchor],
            style,
        },
        Tool::Mosaic => match mosaic_mode {
            MosaicMode::Rect => Shape::MosaicRect {
                rect: Rect::from_points(anchor, current).intersect(&bounds),
                block: style.weight.mosaic(),
            },
            MosaicMode::Brush => Shape::Mosaic {
                points: vec![anchor],
                brush: style.weight.mosaic(),
            },
        },
        Tool::Text => Shape::Text {
            origin: anchor,
            text: String::new(),
            color: style.color,
            size: style.weight.text_size(),
        },
    }
}

/// Whether a finished drag is worth committing (a click with the rect tool
/// is not a rectangle).
fn is_drawable(shape: &Shape) -> bool {
    match shape {
        Shape::Rect { rect, .. } | Shape::Ellipse { rect, .. } => rect.w >= 1.5 && rect.h >= 1.5,
        Shape::Arrow { from, to, .. } => (to.x - from.x).hypot(to.y - from.y) >= 3.0,
        Shape::Pen { points, .. } => !points.is_empty(),
        Shape::Mosaic { points, .. } => !points.is_empty(),
        Shape::MosaicRect { rect, .. } => rect.w >= 2.0 && rect.h >= 2.0,
        Shape::Text { text, .. } => !text.trim().is_empty(),
    }
}

/// The style bar's window size for `tool`: compact for mosaic (no colours),
/// the normal weights-and-colours width for everything else.
fn styles_size(tool: Option<Tool>) -> (f64, f64) {
    if tool == Some(Tool::Mosaic) {
        MOSAIC_STYLES_SIZE
    } else {
        STYLES_SIZE
    }
}

/// Where the style bar goes: under the toolbar, above it when the screen
/// ends, right-aligned with the toolbar's trailing edge.
fn styles_origin(toolbar: Rect, screen: Rect, size: (f64, f64)) -> Point {
    let below = toolbar.bottom() + STYLES_GAP;
    let y = if below + size.1 <= screen.bottom() - 4.0 {
        below
    } else {
        (toolbar.y - STYLES_GAP - size.1).max(screen.y + 4.0)
    };
    let x = (toolbar.right() - size.0).clamp(
        screen.x + 4.0,
        (screen.right() - size.0 - 4.0).max(screen.x + 4.0),
    );
    Point::new(x, y)
}

/// The index of a preset colour (for the style bar's initial highlight).
fn preset_index(color: annotations::Color) -> u8 {
    annotations::PRESETS
        .iter()
        .position(|preset| *preset == color)
        .unwrap_or(0) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a_style() -> Style {
        Style {
            color: annotations::PRESETS[3],
            weight: Weight::Thin,
        }
    }

    #[test]
    fn a_drag_builds_the_shape_its_tool_asks_for() {
        let selection = Rect::new(0.0, 0.0, 200.0, 100.0);
        let style = a_style();
        let anchor = Point::new(20.0, 30.0);
        let current = Point::new(80.0, 90.0);
        match draft_shape(
            Tool::Rect,
            MosaicMode::Rect,
            anchor,
            current,
            style,
            selection,
        ) {
            Shape::Rect { rect, style: s } => {
                assert_eq!(rect, Rect::new(20.0, 30.0, 60.0, 60.0));
                assert_eq!(s, style);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            draft_shape(
                Tool::Ellipse,
                MosaicMode::Rect,
                anchor,
                current,
                style,
                selection
            ),
            Shape::Ellipse { .. }
        ));
        match draft_shape(
            Tool::Arrow,
            MosaicMode::Rect,
            anchor,
            current,
            style,
            selection,
        ) {
            Shape::Arrow { from, to, .. } => {
                assert_eq!(from, anchor);
                assert_eq!(to, current);
            }
            other => panic!("{other:?}"),
        }
        // Freehand tools start with the press point; mosaic takes the
        // weight's block size.
        match draft_shape(
            Tool::Pen,
            MosaicMode::Rect,
            anchor,
            current,
            style,
            selection,
        ) {
            Shape::Pen { points, .. } => assert_eq!(points, vec![anchor]),
            other => panic!("{other:?}"),
        }
        // Mosaic's default mode drags the whole rectangle…
        match draft_shape(
            Tool::Mosaic,
            MosaicMode::Rect,
            anchor,
            current,
            style,
            selection,
        ) {
            Shape::MosaicRect { rect, block } => {
                assert_eq!(rect, Rect::new(20.0, 30.0, 60.0, 60.0));
                assert_eq!(block, Weight::Thin.mosaic());
            }
            other => panic!("{other:?}"),
        }
        // …while brush mode starts with the press point.
        match draft_shape(
            Tool::Mosaic,
            MosaicMode::Brush,
            anchor,
            current,
            style,
            selection,
        ) {
            Shape::Mosaic { points, brush } => {
                assert_eq!(points, vec![anchor]);
                assert_eq!(brush, Weight::Thin.mosaic());
            }
            other => panic!("{other:?}"),
        }
        // A draft is clamped to the selection: a drag past the edge does not
        // draw outside the copied area.
        match draft_shape(
            Tool::Rect,
            MosaicMode::Rect,
            anchor,
            Point::new(-50.0, 500.0),
            style,
            selection,
        ) {
            Shape::Rect { rect, .. } => {
                assert_eq!(rect.x, 0.0);
                assert_eq!(rect.bottom(), 100.0);
                assert!(rect.right() <= 200.0);
            }
            other => panic!("{other:?}"),
        }
        match draft_shape(
            Tool::Mosaic,
            MosaicMode::Rect,
            Point::new(150.0, 80.0),
            Point::new(500.0, -100.0),
            style,
            selection,
        ) {
            Shape::MosaicRect { rect, .. } => {
                assert_eq!(rect, Rect::new(150.0, 0.0, 50.0, 80.0));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_click_is_not_worth_committing() {
        let selection = Rect::new(0.0, 0.0, 200.0, 100.0);
        let style = a_style();
        let at = Point::new(10.0, 10.0);
        assert!(!is_drawable(&draft_shape(
            Tool::Rect,
            MosaicMode::Rect,
            at,
            at,
            style,
            selection
        )));
        assert!(!is_drawable(&draft_shape(
            Tool::Arrow,
            MosaicMode::Rect,
            at,
            at,
            style,
            selection
        )));
        assert!(is_drawable(&draft_shape(
            Tool::Pen,
            MosaicMode::Rect,
            at,
            at,
            style,
            selection
        )));
        assert!(is_drawable(&draft_shape(
            Tool::Rect,
            MosaicMode::Rect,
            at,
            Point::new(40.0, 40.0),
            style,
            selection
        )));
        // A mosaic rectangle needs a real two-point box in both directions.
        assert!(!is_drawable(&draft_shape(
            Tool::Mosaic,
            MosaicMode::Rect,
            at,
            Point::new(11.9, 40.0),
            style,
            selection
        )));
        assert!(is_drawable(&draft_shape(
            Tool::Mosaic,
            MosaicMode::Rect,
            at,
            Point::new(12.0, 12.0),
            style,
            selection
        )));
    }

    #[test]
    fn every_tool_has_one_button_with_its_model_index() {
        let mut seen = [false; 6];
        for (tool, glyph, title, key) in TOOL_BUTTONS {
            let index = tool as usize;
            assert!(!seen[index], "{tool:?} has two buttons");
            seen[index] = true;
            assert_eq!(Tool::ALL[index], tool, "the action uses the model's index");
            assert!(!glyph.is_empty());
            assert!(!title.is_empty());
            assert!(!key.is_empty(), "{title} names its key");
        }
        assert!(seen.iter().all(|seen| *seen), "a tool has no button");
    }

    #[test]
    fn the_style_bar_hugs_the_toolbar() {
        let screen = Rect::new(0.0, 0.0, 1800.0, 1169.0);
        let toolbar = Rect::new(600.0, 400.0, TOOLBAR_SIZE.0, TOOLBAR_SIZE.1);
        let normal = styles_size(Some(Tool::Rect));
        let mosaic = styles_size(Some(Tool::Mosaic));
        assert_eq!(normal, STYLES_SIZE);
        assert_eq!(mosaic, MOSAIC_STYLES_SIZE);
        assert_eq!(styles_size(None), STYLES_SIZE);
        let p = styles_origin(toolbar, screen, normal);
        // Right-aligned with the toolbar, just below it.
        assert_eq!(p.x + normal.0, toolbar.right());
        assert_eq!(p.y, toolbar.bottom() + STYLES_GAP);
        // The compact mosaic bar keeps the same trailing edge.
        let compact = styles_origin(toolbar, screen, mosaic);
        assert_eq!(compact.x + mosaic.0, toolbar.right());
        assert!(compact.x > p.x, "the narrower bar starts further right");
        // Near the bottom of the screen it flips above the toolbar.
        let low = Rect::new(600.0, 1169.0 - 60.0, TOOLBAR_SIZE.0, TOOLBAR_SIZE.1);
        let p = styles_origin(low, screen, normal);
        assert!(p.y + normal.1 <= low.y);
        assert!(p.y >= screen.y);
        let p = styles_origin(low, screen, mosaic);
        assert!(p.y + mosaic.1 <= low.y);
        assert!(p.y >= screen.y);
    }

    #[test]
    fn a_new_capture_starts_with_the_configured_style() {
        let mut config = Config::default();
        config.default_color = 3;
        config.default_weight = 2;
        let style = initial_style(&config);
        assert_eq!(style.color, annotations::PRESETS[3]);
        assert_eq!(style.weight, Weight::Thick);

        // Out-of-range values fall back instead of panicking.
        config.default_color = 250;
        config.default_weight = 250;
        let fallback = initial_style(&config);
        assert_eq!(fallback.color, annotations::DEFAULT_COLOR);
        assert_eq!(fallback.weight, Weight::Thick);
    }

    #[test]
    fn preset_colours_round_trip_to_their_index() {
        for (index, preset) in annotations::PRESETS.iter().enumerate() {
            assert_eq!(preset_index(*preset), index as u8);
        }
        assert_eq!(preset_index(annotations::Color::rgb(1, 2, 3)), 0);
    }

    #[test]
    fn a_click_starts_from_the_highlighted_target() {
        let anchor = Point::new(420.0, 260.0);
        let pane = Rect::new(300.0, 150.0, 200.0, 100.0);
        // A press starts exactly from the hovered sub-pane, not from a new
        // frontmost-window lookup (the old click-what-you-see bug).
        assert_eq!(
            drag_from_hover(anchor, Some(pane)),
            Drag::New {
                anchor,
                window: Some(pane)
            }
        );
        // With nothing highlighted a fresh freehand drag starts cleanly.
        assert_eq!(
            drag_from_hover(anchor, None),
            Drag::New {
                anchor,
                window: None
            }
        );
    }

    #[test]
    fn a_widened_hover_depth_is_used_for_the_click() {
        // Option/Tab widened the highlight to the window after the pointer
        // was already inside a pane; `mouse_up` must keep the widened rect.
        let expected = Rect::new(100.0, 100.0, 600.0, 400.0);
        let drag = drag_from_hover(Point::new(320.0, 180.0), Some(expected));
        match drag {
            Drag::New { window, .. } => assert_eq!(window, Some(expected)),
            other => panic!("unexpected drag {other:?}"),
        }
    }

    #[test]
    fn the_first_frame_hover_is_the_innermost_candidate() {
        let window = WindowInfo {
            id: 7,
            bounds: Rect::new(100.0, 100.0, 600.0, 400.0),
            layer: 0,
            alpha: 1.0,
            owner_pid: 100,
            owner: "App".into(),
            title: String::new(),
            bundle_id: String::new(),
            activation_policy: 0,
        };
        let pane = Rect::new(300.0, 150.0, 200.0, 100.0);
        let mut index = AutoSelectIndex::new(
            vec![window.clone()],
            vec![Rect::new(0.0, 0.0, 1000.0, 800.0)],
        );
        let mut regions = HashMap::new();
        regions.insert(window.id, vec![pane]);
        index.merge_sub_regions(regions);
        let pointer = Point::new(320.0, 180.0);
        // The very first frame (no previous anchor, depth 0) already lands
        // on the sub-pane: no mouse movement is needed for the target.
        let first = hover_target(&index, pointer, None, 0);
        assert_eq!(first.rect, Some(pane));
        assert_eq!(first.window_id, Some(window.id));
        assert_eq!(first.depth, 0);
        // A widened depth survives a sub-pixel move inside the same pane...
        let widened = hover_target(&index, pointer, first.anchor, 1);
        assert_eq!(widened.rect, Some(window.bounds));
        assert_eq!(widened.depth, 1);
        // ...and resets as soon as the pointer enters another pane.
        let moved = hover_target(
            &index,
            Point::new(500.0, 180.0),
            widened.anchor,
            widened.depth,
        );
        assert_eq!(moved.depth, 0);
        assert_eq!(moved.rect, Some(window.bounds));
    }
}

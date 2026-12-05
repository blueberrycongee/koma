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
use nsh_platform_macos::{Components, objc2::rc::Retained};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::CGImage;

use crate::{
    capture_view::CaptureViewComponent,
    geometry::{
        Handle, Hit, Point, Rect, Screen, ScreenSet, drag_rect, hit_test, resize_rect,
        toolbar_origin,
    },
    output,
    sc::{self, ScEngine},
    screens,
    windows::{self, WindowInfo},
};

/// The toolbar's content size in points (one row of compact actions).
pub const TOOLBAR_SIZE: (f64, f64) = (566.0, 48.0);

thread_local! {
    /// The one session of this helper, on the main thread. NSH's engine
    /// runs on a thread of its own; every touch of AppKit or of this Rc
    /// goes through [`dispatch`].
    static CURRENT: RefCell<Option<Rc<Session>>> = const { RefCell::new(None) };
}

/// What the engine thread asks the main thread to do.
#[derive(Clone, Copy, Debug)]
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
            log::warn!("capture: selftest deadline; quitting");
            crate::ui::push(crate::ui::UiCommand::Quit);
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
    }
}

fn after(ms: u64, action: MainAction) {
    let when = DispatchTime::try_from(Duration::from_millis(ms)).unwrap_or(DispatchTime::NOW);
    let _ = DispatchQueue::main().after(when, move || run_main(action));
}

/// What a left press started.
#[derive(Clone, Copy, Debug, Default)]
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
    pub hover_label: String,
    pub hover_window: Option<u32>,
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
    /// The save panel is modal: key events are AppKit's.
    pub saving: bool,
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
    /// Displays whose capture failed; the pointer tick does not retry them.
    pub failed: RefCell<Vec<u32>>,
    views: RefCell<Vec<Rc<dyn Fn()>>>,
    pub started: Instant,
    pub synthetic: bool,
    /// `--selftest`: select a region and copy it without a human.
    pub auto: bool,
    pub own_pid: i32,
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
    ) -> Rc<Session> {
        Rc::new(Session {
            set,
            engine: RefCell::new(engine),
            precapture: RefCell::new(precapture),
            components,
            state: RefCell::new(State {
                images: HashMap::new(),
                selection: None,
                hover: None,
                hover_label: String::new(),
                hover_window: None,
                drag: Drag::None,
                last_pointer: Point::default(),
                magnifier: false,
                phase: Phase::Starting,
                option_down: false,
                option_cycle: 0,
                copied_hex: None,
                last_down: None,
                toolbar_open: false,
                saving: false,
            }),
            windows: RefCell::new(Vec::new()),
            windows_list: RefCell::new(Vec::new()),
            failed: RefCell::new(Vec::new()),
            views: RefCell::new(Vec::new()),
            started,
            synthetic,
            auto,
            own_pid: std::process::id() as i32,
        })
    }

    pub fn add_view(&self, refresh: Rc<dyn Fn()>) {
        self.views.borrow_mut().push(refresh);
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
        use nsh_platform_macos::objc2_app_kit::NSApplication;
        let mtm = MainThreadMarker::new().expect("the overlay is on the main thread");
        let app = NSApplication::sharedApplication(mtm);
        app.activateIgnoringOtherApps(true);
        if let Some(window) = view.window() {
            // `orderFrontRegardless` also works when activation was denied
            // (a helper launched from a terminal): a screenshot overlay must
            // appear over the frontmost app, not only over koma's windows.
            window.setLevel(nsh_platform_macos::objc2_app_kit::NSStatusWindowLevel);
            window.setAlphaValue(1.0);
            window.makeFirstResponder(Some(view));
            window.orderFrontRegardless();
            window.makeKeyWindow();
            log::info!(
                "capture: overlay window level {} visible {} key {}",
                window.level(),
                window.isVisible(),
                window.isKeyWindow()
            );
        }
    }

    pub fn refresh_window_list(&self) {
        let list = windows::selectable(windows::window_list(self.own_pid));
        log::info!("capture: {} selectable window(s)", list.len());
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
        log::info!(
            "capture: display {} at {}x{} pt, scale {}",
            screen.id,
            screen.frame.w,
            screen.frame.h,
            screen.scale
        );
        self.open_display(&screen);
        if self.auto {
            after(250, MainAction::AutoSelect);
            after(1100, MainAction::AutoCopy);
            after(8000, MainAction::Deadline);
        } else {
            // A helper left open by a walk-away does not keep a frozen frame
            // and an overlay alive forever. The save panel blocks the main
            // thread, so this only fires when the overlay is idle.
            after(60_000, MainAction::Deadline);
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
        self.show_toolbar();
        self.refresh();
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
        match key_code {
            53 => {
                self.escape();
                return true;
            }
            36 | 76 => {
                if self.state.borrow().selection.is_some() {
                    let _ = self.copy_now();
                }
                return true;
            }
            123 if self.state.borrow().selection.is_some() => {
                self.nudge(if shift { -10.0 } else { -1.0 }, 0.0);
                return true;
            }
            124 if self.state.borrow().selection.is_some() => {
                self.nudge(if shift { 10.0 } else { 1.0 }, 0.0);
                return true;
            }
            125 if self.state.borrow().selection.is_some() => {
                self.nudge(0.0, if shift { 10.0 } else { 1.0 });
                return true;
            }
            126 if self.state.borrow().selection.is_some() => {
                self.nudge(0.0, if shift { -10.0 } else { -1.0 });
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
                    if self.state.borrow().selection.is_some() {
                        let _ = self.copy_now();
                    }
                }
                "s" => {
                    if self.state.borrow().selection.is_some() {
                        let _ = self.save_now();
                    }
                }
                _ => return false,
            }
            return true;
        }
        if chars == "c" {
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
            return true;
        }
        false
    }

    // --- Pointer input ---------------------------------------------------

    pub fn mouse_moved(self: &Rc<Self>, global: Point, shift: bool, option: bool) {
        let mut state = self.state.borrow_mut();
        state.last_pointer = global;
        let drag = state.drag;
        if !matches!(drag, Drag::None) {
            return;
        }
        if state.selection.is_some() {
            state.hover = None;
            state.magnifier = false;
        } else {
            let list = self.windows_list.borrow();
            let cycle = option.then_some(state.option_cycle);
            state.hover = windows::window_at(&list, global, cycle).map(|w| w.bounds);
            state.hover_window = windows::window_at(&list, global, cycle).map(|w| w.id);
            state.hover_label = windows::window_at(&list, global, cycle)
                .map(|w| {
                    format!(
                        "{}   {}",
                        w.label(),
                        size_label(w.bounds, screen_scale(&self.set, global))
                    )
                })
                .unwrap_or_default();
            drop(list);
            state.magnifier = true;
            log::debug!(
                "capture: hover {:?} under ({:.0}, {:.0})",
                state.hover_window,
                global.x,
                global.y
            );
            let _ = shift;
        }
        drop(state);
        self.refresh();
    }

    pub fn mouse_down(
        self: &Rc<Self>,
        global: Point,
        click_count: usize,
        shift: bool,
        option: bool,
    ) {
        let mut state = self.state.borrow_mut();
        state.last_pointer = global;
        state.magnifier = false;
        let now = Instant::now();
        let double = click_count >= 2
            || state.last_down.is_some_and(|(when, at)| {
                now.duration_since(when) < Duration::from_millis(350)
                    && (at.x - global.x).abs() < 4.0
                    && (at.y - global.y).abs() < 4.0
            });
        state.last_down = Some((now, global));
        if double && state.selection.is_some() {
            drop(state);
            log::info!("capture: double-click inside the selection; copying");
            let _ = self.copy_now();
            return;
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
                state.selection = None;
                self.hide_toolbar_locked(&mut state);
                let window =
                    windows::window_at(&self.windows_list.borrow(), global, None).map(|w| w.bounds);
                state.drag = Drag::New {
                    anchor: global,
                    window,
                };
                state.hover = window;
            }
        }
        drop(state);
        self.refresh();
    }

    pub fn mouse_dragged(self: &Rc<Self>, global: Point, shift: bool, option: bool) {
        let mut state = self.state.borrow_mut();
        state.last_pointer = global;
        state.magnifier = true;
        // A drag is not half of a double-click, however quickly it ends.
        state.last_down = None;
        let drag = state.drag;
        let screen_scale = screen_scale(&self.set, global);
        match drag {
            Drag::New { anchor, .. } => {
                let mut rect = drag_rect(anchor, global, shift, option);
                let targets: Vec<Rect> = self
                    .windows_list
                    .borrow()
                    .iter()
                    .map(|w| w.bounds)
                    .collect();
                rect = rect.snap_edges(&targets, 8.0);
                let rect = self.set.clamp_to_virtual(rect.quantized(screen_scale));
                state.selection = (!rect.is_empty()).then_some(rect);
                state.hover = None;
            }
            Drag::Move { start, anchor } => {
                let dx = global.x - anchor.x;
                let dy = global.y - anchor.y;
                let rect = Rect::new(start.x + dx, start.y + dy, start.w, start.h);
                let rect = self.set.clamp_to_virtual(rect.quantized(screen_scale));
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
                let rect = self.set.clamp_to_virtual(rect.quantized(screen_scale));
                state.selection = Some(rect);
            }
            Drag::None => {}
        }
        drop(state);
        self.refresh();
    }

    pub fn mouse_up(self: &Rc<Self>, global: Point, shift: bool, option: bool) {
        let mut state = self.state.borrow_mut();
        let drag = std::mem::take(&mut state.drag);
        state.magnifier = false;
        match drag {
            Drag::New { anchor, window } => {
                let distance = (global.x - anchor.x).abs() + (global.y - anchor.y).abs();
                if distance < 4.0 {
                    if let Some(window) = window {
                        let scale = screen_scale(&self.set, global);
                        state.selection = Some(self.set.clamp_to_virtual(window.quantized(scale)));
                        state.hover = None;
                        state.hover_label.clear();
                        log::info!(
                            "capture: selected window {}x{} pt",
                            window.w.round(),
                            window.h.round()
                        );
                    }
                }
                let _ = (shift, option);
            }
            Drag::Move { .. } | Drag::Resize { .. } | Drag::None => {}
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

    pub fn escape(self: &Rc<Self>) {
        if self.state.borrow().selection.is_some() {
            self.clear_selection();
        } else {
            log::info!("capture: cancelled with Escape");
            crate::ui::push(crate::ui::UiCommand::Quit);
        }
    }

    pub fn clear_selection(self: &Rc<Self>) {
        let mut state = self.state.borrow_mut();
        state.selection = None;
        state.drag = Drag::None;
        state.hover = None;
        state.hover_label.clear();
        state.phase = Phase::Selecting;
        self.hide_toolbar_locked(&mut state);
        drop(state);
        self.refresh();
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
        drop(state);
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

    pub fn option_changed(self: &Rc<Self>, down: bool) {
        let mut state = self.state.borrow_mut();
        if down && !state.option_down && state.selection.is_none() {
            state.option_cycle = state.option_cycle.wrapping_add(1);
            let pointer = state.last_pointer;
            let list = self.windows_list.borrow();
            if let Some(w) = windows::window_at(&list, pointer, Some(state.option_cycle)) {
                state.hover = Some(w.bounds);
                state.hover_window = Some(w.id);
                state.hover_label = format!(
                    "{}   {}",
                    w.label(),
                    size_label(w.bounds, screen_scale(&self.set, pointer))
                );
                log::info!("capture: option cycled to window {}", w.id);
            }
        }
        state.option_down = down;
        if !down {
            state.option_cycle = 0;
        }
        drop(state);
        self.refresh();
    }

    pub fn copy_hex(self: &Rc<Self>, hex: String) {
        let _ = output::copy_text(&hex);
        self.state.borrow_mut().copied_hex = Some((hex.clone(), Instant::now()));
        log::info!("capture: copied colour {hex}");
        self.refresh();
        after(950, MainAction::Refresh);
    }

    // --- Toolbar ---------------------------------------------------------

    fn hide_toolbar_locked(&self, state: &mut State) {
        if state.toolbar_open {
            crate::ui::push(crate::ui::UiCommand::CloseToolbar);
        }
        state.toolbar_open = false;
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
    }

    fn position_toolbar(&self) {
        let state = self.state.borrow();
        let Some(rect) = state.selection else { return };
        let Some(screen) = self.set.dominant_screen(rect) else {
            return;
        };
        let origin = toolbar_origin(rect, screen.frame, TOOLBAR_SIZE, 8.0);
        if state.toolbar_open {
            crate::ui::push(crate::ui::UiCommand::MoveToolbar {
                x: origin.x,
                y: origin.y,
            });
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
        output::compose(selection, &displays)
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
        // The overlay would cover the save panel; the action is terminal,
        // so hide it first.
        crate::ui::push(crate::ui::UiCommand::CloseOverlays);
        self.hide_toolbar();
        let name = output::default_name();
        self.state.borrow_mut().saving = true;
        let saved = output::save_panel(&image, &name);
        self.state.borrow_mut().saving = false;
        match saved {
            Some(path) => log::info!("capture: saved {w}x{h} px to {}; quitting", path.display()),
            None => log::info!("capture: save cancelled"),
        }
        crate::ui::push(crate::ui::UiCommand::Quit);
        Ok(())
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
}

fn screen_scale(set: &ScreenSet, global: Point) -> f64 {
    set.screen_at(global).map(|s| s.scale).unwrap_or(2.0)
}

fn size_label(rect: Rect, scale: f64) -> String {
    format!(
        "{} × {}",
        (rect.w * scale).round() as i64,
        (rect.h * scale).round() as i64
    )
}

/// NSH's native, HUD-material toolbar. Enabled actions are M1; the
/// annotation group is the M2 slot. Every action hops to the main thread:
/// NSH's `on_press` runs in the engine.
pub(crate) fn toolbar() -> impl IntoElement {
    view()
        .flex_row()
        .items_center()
        .gap_1()
        .px_2()
        .py_1()
        .rounded(px(12.0))
        .bg(rgba(0x1c1c1eeb))
        .border_1()
        .border_color(rgba(0xffffff26))
        .child(tool_button("复制", true, || dispatch(MainAction::Copy)))
        .child(tool_button("保存", true, || dispatch(MainAction::Save)))
        .child(tool_button("临时 + 路径", true, || {
            dispatch(MainAction::Temp)
        }))
        .child(tool_button("取消", true, || dispatch(MainAction::Cancel)))
        .child(view().w(px(1.0)).h(px(22.0)).mx_1().bg(rgba(0xffffff2e)))
        .child(
            text("标注")
                .text_size(px(11.0))
                .text_color(rgba(0xffffff80)),
        )
        .child(
            text("▢  ○  ↗  ✎  ▦  T  ↩")
                .text_size(px(13.0))
                .text_color(rgba(0xffffff4d)),
        )
        .child(text("M2").text_size(px(9.0)).text_color(rgba(0xffffff40)))
}

fn tool_button(
    label: &'static str,
    enabled: bool,
    action: impl Fn() + 'static,
) -> impl IntoElement {
    let mut b = button()
        .px_3()
        .py_1()
        .rounded(px(7.0))
        .bg(rgba(0xffffff14))
        .active(|s| s.bg(rgba(0xffffff2b)));
    if enabled {
        b = b.on_press(action);
    } else {
        b = b.opacity(0.35);
    }
    b.child(text(label).text_size(px(12.0)).text_color(rgba(0xfffffff2)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_labels_use_physical_pixels() {
        assert_eq!(
            size_label(Rect::new(0.0, 0.0, 100.0, 50.0), 2.0),
            "200 × 100"
        );
        assert_eq!(
            size_label(Rect::new(0.0, 0.0, 100.0, 50.0), 1.0),
            "100 × 50"
        );
    }
}

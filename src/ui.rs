//! A tiny command queue from the main thread to NSH's engine thread, plus
//! the reactive glue for the toolbar's state.
//!
//! NSH core functions (`open_window`, `WindowRef::set_bounds`, `quit`) must
//! run where the reactive runtime lives: the engine thread. koma's state
//! and AppKit work live on the main thread. The two meet here: main pushes
//! plain `Send` commands, an 8 ms engine interval drains them and owns the
//! NSH window handles.
//!
//! The toolbar shows live state (is there something to undo? which tool is
//! active?) through signals created inside its component. The engine thread
//! keeps their handles ([`Signals`]) so a command from the main thread can
//! update them without re-creating the window.

use std::{cell::RefCell, collections::VecDeque, sync::Mutex};

use nsh_core::{
    desktop::{
        WindowAttributes, WindowFrame, WindowKind, WindowLevel, WindowPointerEvents,
        WindowPosition, Workspaces,
    },
    element::desktop::{open_window, quit, window},
    prelude::*,
};

use crate::session::{self, toolbar};

#[derive(Clone, Debug)]
pub enum UiCommand {
    OpenOverlay {
        screen_id: u32,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        component: String,
    },
    OpenToolbar {
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    },
    MoveToolbar {
        x: f64,
        y: f64,
    },
    CloseToolbar,
    /// The annotation style panel, tucked under the toolbar.
    OpenStyles {
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        width: u8,
        color: u8,
        mosaic: bool,
        mosaic_mode: u8,
    },
    MoveStyles {
        x: f64,
        y: f64,
    },
    CloseStyles,
    /// The overlay views are gone with the selection.
    CloseOverlays,
    /// The toolbar's undo/redo availability changed.
    SetHistory {
        can_undo: bool,
        can_redo: bool,
    },
    /// The active annotation tool changed (`u8::MAX` = none).
    SetTool {
        tool: u8,
    },
    /// The mosaic mode changed (0 = rectangle, 1 = brush).
    SetMosaicMode {
        mode: u8,
    },
    Quit,
}

static PENDING: Mutex<VecDeque<UiCommand>> = Mutex::new(VecDeque::new());

pub fn push(command: UiCommand) {
    if let Ok(mut queue) = PENDING.lock() {
        queue.push_back(command);
    }
}

/// The toolbar's live state, written from the engine thread.
#[derive(Default)]
struct UiState {
    toolbar: Option<nsh_core::element::desktop::WindowRef>,
    overlays: Vec<nsh_core::element::desktop::WindowRef>,
    styles: Option<nsh_core::element::desktop::WindowRef>,
    signals: Signals,
}

/// Signal handles for state the toolbar displays. They are created by the
/// toolbar's component (on the engine thread) and updated by [`pump`].
///
/// The last values are kept too: a tool chosen (or a history change made)
/// before the toolbar's component ran would otherwise be lost, leaving the
/// toolbar one state behind — a real race for the `--preview` selftest,
/// which selects and picks a tool in the same main-thread turn the toolbar
/// opens.
#[derive(Default)]
struct Signals {
    can_undo: Option<Signal<bool>>,
    can_redo: Option<Signal<bool>>,
    tool: Option<Signal<u8>>,
    /// The style panel's mosaic branch and its rect/brush choice.
    styles_is_mosaic: Option<Signal<bool>>,
    styles_mosaic_mode: Option<Signal<u8>>,
    can_undo_value: bool,
    can_redo_value: bool,
    /// `None`: no tool has been chosen yet (the toolbar's `u8::MAX`).
    tool_value: Option<u8>,
    styles_is_mosaic_value: bool,
    styles_mosaic_mode_value: u8,
}

impl Signals {
    fn set_history(&mut self, can_undo: bool, can_redo: bool) {
        self.can_undo_value = can_undo;
        self.can_redo_value = can_redo;
        if let Some(signal) = self.can_undo {
            let _ = signal.try_set(can_undo);
        }
        if let Some(signal) = self.can_redo {
            let _ = signal.try_set(can_redo);
        }
    }

    fn set_tool(&mut self, tool: u8) {
        self.tool_value = Some(tool);
        if let Some(signal) = self.tool {
            let _ = signal.try_set(tool);
        }
        self.set_styles_is_mosaic(tool == crate::annotations::Tool::Mosaic as u8);
    }

    fn set_styles_is_mosaic(&mut self, is_mosaic: bool) {
        self.styles_is_mosaic_value = is_mosaic;
        if let Some(signal) = self.styles_is_mosaic {
            let _ = signal.try_set(is_mosaic);
        }
    }

    fn set_styles_mosaic_mode(&mut self, mode: u8) {
        self.styles_mosaic_mode_value = mode;
        if let Some(signal) = self.styles_mosaic_mode {
            let _ = signal.try_set(mode);
        }
    }
}

thread_local! {
    static UI: RefCell<UiState> = RefCell::new(UiState::default());
}

/// Called by the toolbar's component so the engine can update its view.
pub(crate) fn register_signals(can_undo: Signal<bool>, can_redo: Signal<bool>, tool: Signal<u8>) {
    UI.with(|ui| {
        let mut ui = ui.borrow_mut();
        // A fresh signal starts at its default; give it what the session
        // already decided before this component existed.
        can_undo.set(ui.signals.can_undo_value);
        can_redo.set(ui.signals.can_redo_value);
        if let Some(chosen) = ui.signals.tool_value {
            tool.set(chosen);
        }
        ui.signals.can_undo = Some(can_undo);
        ui.signals.can_redo = Some(can_redo);
        ui.signals.tool = Some(tool);
    });
}

/// Called by the style panel's component so the engine can switch its
/// mosaic branch (and highlight the mode) without rebuilding the window.
pub(crate) fn register_style_signals(is_mosaic: Signal<bool>, mosaic_mode: Signal<u8>) {
    UI.with(|ui| {
        let mut ui = ui.borrow_mut();
        is_mosaic.set(ui.signals.styles_is_mosaic_value);
        mosaic_mode.set(ui.signals.styles_mosaic_mode_value);
        ui.signals.styles_is_mosaic = Some(is_mosaic);
        ui.signals.styles_mosaic_mode = Some(mosaic_mode);
    });
}

/// The style bar's first highlight values, set just before the panel opens.
static INITIAL_STYLE: Mutex<(u8, u8)> = Mutex::new((1, 0));

/// The weights/colour the style bar should start with.
pub fn initial_style() -> (u8, u8) {
    INITIAL_STYLE
        .lock()
        .map(|initial| *initial)
        .unwrap_or((1, 0))
}

/// Drains the queue on the engine thread. Called by an engine interval.
pub fn pump() {
    let commands: Vec<UiCommand> = PENDING
        .lock()
        .map(|mut q| q.drain(..).collect())
        .unwrap_or_default();
    for command in commands {
        apply(command);
    }
}

fn apply(command: UiCommand) {
    UI.with(|ui| {
        let mut ui = ui.borrow_mut();
        match command {
            UiCommand::OpenOverlay {
                screen_id,
                x,
                y,
                w,
                h,
                component,
            } => {
                let mut attributes = WindowAttributes::default();
                attributes.pointer_events = Some(WindowPointerEvents::Auto);
                attributes.focusable = Some(true);
                // The overlay must actually become the key window: a
                // non-activating panel never receives `mouseMoved`,
                // `scrollWheel` or the Tab/Option/Esc/⌘C key equivalents,
                // so the automatic target and the keyboard would depend on
                // whichever app happened to be focused before the hotkey.
                attributes.activate = Some(true);
                attributes.close_on_escape = Some(false);
                attributes.close_on_blur = Some(false);
                attributes.shadow = Some(false);
                attributes.transparent = Some(true);
                attributes.level = Some(WindowLevel::AboveDock);
                attributes.workspaces = Some(Workspaces::All);
                let name = component.clone();
                let opened = open_window(
                    window()
                        .id(format!("koma-overlay-{screen_id}"))
                        .kind(WindowKind::Overlay)
                        .title("koma")
                        .default_size(Size::new(Points(w as f32), Points(h as f32)))
                        .default_position(WindowPosition::At(point(
                            Points(x as f32),
                            Points(y as f32),
                        )))
                        .attributes(attributes)
                        .on_open_change(|change| {
                            log::info!("capture: overlay open change: {change:?}");
                        })
                        .content(move || {
                            view()
                                .w_full()
                                .h_full()
                                .child(native(&name).w_full().h_full())
                        }),
                );
                match opened {
                    Some(opened) => ui.overlays.push(opened),
                    None => log::warn!("capture: overlay for display {screen_id} did not open"),
                }
            }
            UiCommand::OpenToolbar { x, y, w, h } => {
                if let Some(toolbar) = &ui.toolbar {
                    toolbar.set_bounds(WindowFrame {
                        x: Some(Points(x as f32)),
                        y: Some(Points(y as f32)),
                        width: Some(Points(w as f32)),
                        height: Some(Points(h as f32)),
                        animated: Some(false),
                    });
                    return;
                }
                let mut attributes = WindowAttributes::default();
                attributes.frame = Some(nsh_core::desktop::WindowFrameStyle::None);
                // No window material: the toolbar's own rounded view draws
                // the pale capsule and its `macos_backdrop` material inside
                // that shape; a window backdrop would only add a square
                // halo around it.
                attributes.backdrop = Some(nsh_core::desktop::Backdrop::None);
                attributes.transparent = Some(true);
                attributes.shadow = Some(true);
                attributes.level = Some(WindowLevel::AboveDock);
                attributes.workspaces = Some(Workspaces::All);
                attributes.movable = Some(false);
                attributes.resizable = Some(false);
                attributes.closable = Some(false);
                // The overlay keeps the keyboard; the toolbar is a mouse
                // surface (a focus ring on a button would look wrong).
                attributes.focusable = Some(false);
                attributes.activate = Some(false);
                attributes.close_on_blur = Some(false);
                attributes.close_on_escape = Some(false);
                attributes.pointer_events = Some(WindowPointerEvents::Auto);
                let opened = open_window(
                    window()
                        .id("koma-toolbar")
                        .kind(WindowKind::Popup)
                        .title("koma")
                        .default_size(Size::new(Points(w as f32), Points(h as f32)))
                        .default_position(WindowPosition::At(point(
                            Points(x as f32),
                            Points(y as f32),
                        )))
                        .attributes(attributes)
                        .content(toolbar),
                );
                if let Some(opened) = opened {
                    ui.toolbar = Some(opened);
                    log::info!("capture: toolbar at ({x:.0}, {y:.0})");
                }
            }
            UiCommand::MoveToolbar { x, y } => {
                if let Some(toolbar) = &ui.toolbar {
                    toolbar.set_bounds(WindowFrame {
                        x: Some(Points(x as f32)),
                        y: Some(Points(y as f32)),
                        width: None,
                        height: None,
                        animated: Some(false),
                    });
                }
            }
            UiCommand::CloseToolbar => {
                if let Some(toolbar) = ui.toolbar.take() {
                    toolbar.close();
                }
                // The window's signals are disposed with its component; a
                // later SetTool/SetHistory must not write through them.
                ui.signals.can_undo = None;
                ui.signals.can_redo = None;
                ui.signals.tool = None;
            }
            UiCommand::OpenStyles {
                x,
                y,
                w,
                h,
                width,
                color,
                mosaic,
                mosaic_mode,
            } => {
                // The panel's content is tool-dependent (weights + colours,
                // or the mosaic mode + block sizes), so the signal is updated
                // even when the window already exists. Its width also follows
                // the tool and stays right-aligned with the toolbar.
                ui.signals.set_styles_is_mosaic(mosaic);
                ui.signals.set_styles_mosaic_mode(mosaic_mode);
                if let Some(styles) = &ui.styles {
                    styles.set_bounds(WindowFrame {
                        x: Some(Points(x as f32)),
                        y: Some(Points(y as f32)),
                        width: Some(Points(w as f32)),
                        height: Some(Points(h as f32)),
                        animated: Some(false),
                    });
                    return;
                }
                INITIAL_STYLE
                    .lock()
                    .map(|mut initial| *initial = (width, color))
                    .ok();
                let mut attributes = WindowAttributes::default();
                attributes.frame = Some(nsh_core::desktop::WindowFrameStyle::None);
                attributes.backdrop = Some(nsh_core::desktop::Backdrop::None);
                attributes.transparent = Some(true);
                attributes.shadow = Some(true);
                attributes.level = Some(WindowLevel::AboveDock);
                attributes.workspaces = Some(Workspaces::All);
                attributes.movable = Some(false);
                attributes.resizable = Some(false);
                attributes.closable = Some(false);
                attributes.focusable = Some(false);
                attributes.activate = Some(false);
                attributes.close_on_blur = Some(false);
                attributes.close_on_escape = Some(false);
                attributes.pointer_events = Some(WindowPointerEvents::Auto);
                let opened = open_window(
                    window()
                        .id("koma-styles")
                        .kind(WindowKind::Popup)
                        .title("koma")
                        .default_size(Size::new(Points(w as f32), Points(h as f32)))
                        .default_position(WindowPosition::At(point(
                            Points(x as f32),
                            Points(y as f32),
                        )))
                        .attributes(attributes)
                        .content(session::style_panel),
                );
                match opened {
                    Some(opened) => {
                        ui.styles = Some(opened);
                        log::info!("capture: style panel at ({x:.0}, {y:.0})");
                    }
                    None => log::warn!("capture: style panel did not open"),
                }
            }
            UiCommand::MoveStyles { x, y } => {
                if let Some(styles) = &ui.styles {
                    styles.set_bounds(WindowFrame {
                        x: Some(Points(x as f32)),
                        y: Some(Points(y as f32)),
                        width: None,
                        height: None,
                        animated: Some(false),
                    });
                }
            }
            UiCommand::CloseStyles => {
                if let Some(styles) = ui.styles.take() {
                    styles.close();
                }
                ui.signals.styles_is_mosaic = None;
                ui.signals.styles_mosaic_mode = None;
            }
            UiCommand::CloseOverlays => {
                for overlay in ui.overlays.drain(..) {
                    overlay.close();
                }
                if let Some(styles) = ui.styles.take() {
                    styles.close();
                }
                ui.signals = Signals::default();
            }
            UiCommand::SetHistory { can_undo, can_redo } => {
                ui.signals.set_history(can_undo, can_redo)
            }
            UiCommand::SetTool { tool } => ui.signals.set_tool(tool),
            UiCommand::SetMosaicMode { mode } => ui.signals.set_styles_mosaic_mode(mode),
            UiCommand::Quit => {
                log::info!("capture: quitting");
                quit();
            }
        }
    });
}

/// Updates the toolbar's undo/redo availability.
pub fn set_history(can_undo: bool, can_redo: bool) {
    push(UiCommand::SetHistory { can_undo, can_redo });
}

/// Updates the toolbar's active tool highlight.
pub fn set_tool(tool: Option<u8>) {
    push(UiCommand::SetTool {
        tool: tool.unwrap_or(u8::MAX),
    });
}

/// Updates the style panel's rect/brush highlight.
pub fn set_mosaic_mode(mode: u8) {
    push(UiCommand::SetMosaicMode { mode });
}

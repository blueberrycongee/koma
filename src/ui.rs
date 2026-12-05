//! A tiny command queue from the main thread to NSH's engine thread.
//!
//! NSH core functions (`open_window`, `WindowRef::set_bounds`, `quit`) must
//! run where the reactive runtime lives: the engine thread. koma's state
//! and AppKit work live on the main thread. The two meet here: main pushes
//! plain `Send` commands, an 8 ms engine interval drains them and owns the
//! NSH window handles.

use std::{cell::RefCell, collections::VecDeque, sync::Mutex};

use nsh_core::{
    desktop::{
        WindowAttributes, WindowFrame, WindowKind, WindowLevel, WindowPointerEvents,
        WindowPosition, Workspaces,
    },
    element::desktop::{open_window, quit, window},
    prelude::*,
};

use crate::session::toolbar;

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
    CloseOverlays,
    Quit,
}

static PENDING: Mutex<VecDeque<UiCommand>> = Mutex::new(VecDeque::new());

pub fn push(command: UiCommand) {
    if let Ok(mut queue) = PENDING.lock() {
        queue.push_back(command);
    }
}

#[derive(Default)]
struct UiState {
    toolbar: Option<nsh_core::element::desktop::WindowRef>,
    overlays: Vec<nsh_core::element::desktop::WindowRef>,
}

thread_local! {
    static UI: RefCell<UiState> = RefCell::new(UiState::default());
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
                attributes.activate = Some(false);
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
                attributes.backdrop = Some(nsh_core::desktop::Backdrop::Hud);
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
            }
            UiCommand::CloseOverlays => {
                for overlay in ui.overlays.drain(..) {
                    overlay.close();
                }
            }
            UiCommand::Quit => {
                log::info!("capture: quitting");
                quit();
            }
        }
    });
}

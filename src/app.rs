//! The M0 helper process: one NSH panel, created on demand and destroyed
//! when it closes.
//!
//! This is the part of koma that runs NSH and AppKit windows. It is a
//! short-lived process on purpose: the resident agent (`src/agent.rs`)
//! never shows a window, so it keeps its 10–15 MB baseline, while every
//! buffer this process touches is returned to the system when it exits.

use std::time::Duration;

use nsh_base::{button, theme};
use nsh_core::{
    desktop::{WindowAttributes, WindowKind},
    element::desktop::{current_window, open_window, quit, window},
    prelude::*,
};
use nsh_platform_macos::{
    ActivationPolicy, AppOptions, AppSource, Components, Root, perf::ProcessSampler,
};

use crate::probe;

/// The panel's id.
const PANEL: &str = "m0-panel";

/// Runs the panel helper. Must run on the main thread.
pub fn run_panel() -> std::process::ExitCode {
    let components = Components::default();
    probe::register(&components);
    let options = AppOptions {
        app_id: "com.blueberrycongee.koma".to_owned(),
        title: "koma".to_owned(),
        size: (1, 1),
        activation_policy: ActivationPolicy::Accessory,
        components,
        ..AppOptions::default()
    };
    nsh_platform_macos::run_app(AppSource::Rust(Root::of::<App>()), options)
}

/// The helper's app root: no window of its own, one panel opened on start.
#[component]
pub fn App() -> impl IntoElement {
    effect(open_on_start);
    view()
}

/// Opens the panel as the process starts; closing it quits the process.
fn open_on_start() {
    log_footprint("helper start");
    let window = open_panel();
    if std::env::args().any(|arg| arg == "--selftest") {
        let window = window.clone();
        set_timeout(Duration::from_millis(2500), move || {
            log_footprint("helper panel open");
            if let Some(window) = window {
                window.close();
            }
        });
        // A safety net: a helper that cannot close its panel must still not
        // stay around (for the selftest, and for a broken window later).
        set_timeout(Duration::from_secs(6), || {
            log::warn!("helper selftest: closing the process after its deadline");
            quit();
        });
    }
}

/// Opens the M0 panel, whose close quits the helper.
fn open_panel() -> Option<nsh_core::element::desktop::WindowRef> {
    log::info!("opening the M0 panel");
    let mut attributes = WindowAttributes::default();
    attributes.close_on_escape = Some(true);
    let opened = open_window(
        window()
            .id(PANEL)
            .kind(WindowKind::Panel)
            .title("koma · M0")
            .default_size(Size::new(Points(440.0), Points(300.0)))
            .attributes(attributes)
            .on_open_change(|change| {
                log::info!("M0 panel open change: {change:?}");
                if !change.open {
                    log_footprint("helper panel closed");
                    log::info!("{} native probe(s) alive at close", probe::live());
                    log::info!("helper: quitting after its panel closed");
                    quit();
                }
            })
            .content(panel),
    );
    if opened.is_none() {
        log::warn!("the M0 panel did not open; the helper quits");
        quit();
    }
    opened
}

/// What the panel shows: NSH text and buttons around one native `NSView`.
fn panel() -> impl IntoElement {
    let footprint = footprint_mb();
    view()
        .flex_col()
        .flex_1()
        .gap_3()
        .p_5()
        .bg(move || theme().background)
        .child(
            text("koma · M0")
                .text_size(px(20.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(move || theme().foreground),
        )
        .child(
            text("菜单栏常驻骨架：这是一个按需启动的辅助进程，关闭面板即退出。")
                .text_size(px(12.0))
                .text_color(move || theme().muted_foreground),
        )
        .child(native(probe::NAME).w_full().size(px(56.0)).rounded(px(6.0)))
        .child(
            text(match footprint {
                Some(mb) => format!("helper phys_footprint ≈ {mb:.1} MB"),
                None => "phys_footprint: unavailable".to_owned(),
            })
            .text_size(px(12.0))
            .text_color(move || theme().muted_foreground),
        )
        .child(
            text("关闭此面板会销毁它的 NSView 树和 probe，随后进程退出。")
                .text_size(px(12.0))
                .text_color(move || theme().muted_foreground),
        )
        .child(
            view()
                .flex_row()
                .gap_2()
                .child(
                    button()
                        .px_4()
                        .py_2()
                        .rounded(move || theme().radius)
                        .bg(move || theme().primary)
                        .active(|s| s.opacity(0.7))
                        .on_press(|| current_window().close())
                        .child(
                            text("关闭并释放")
                                .text_size(px(13.0))
                                .text_color(move || theme().primary_foreground),
                        ),
                )
                .child(
                    button()
                        .px_4()
                        .py_2()
                        .rounded(move || theme().radius)
                        .border_1()
                        .border_color(move || theme().border)
                        .active(|s| s.opacity(0.7))
                        .on_press(quit)
                        .child(
                            text("退出")
                                .text_size(px(13.0))
                                .text_color(move || theme().foreground),
                        ),
                ),
        )
}

/// The process' physical footprint in MiB (`TASK_VM_INFO`, Activity
/// Monitor's Memory), as NSH's own sampler reads it.
fn footprint_mb() -> Option<f64> {
    ProcessSampler::new()
        .sample()
        .memory
        .map(|bytes| bytes as f64 / (1024.0 * 1024.0))
}

/// Logs the helper's footprint so the measurement script can pair it with
/// the agent's.
fn log_footprint(why: &str) {
    match footprint_mb() {
        Some(mb) => log::info!("{why}: phys_footprint ≈ {mb:.2} MB"),
        None => log::warn!("{why}: phys_footprint unavailable"),
    }
    log::info!("{why}: {} native probe(s) alive", probe::live());
}

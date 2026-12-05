//! The `koma --capture` helper: permission, one frozen frame, the native
//! overlays and the toolbar, then exit.

use std::{cell::RefCell, time::Duration};

use nsh_core::prelude::*;
use nsh_platform_macos::{
    ActivationPolicy, AppOptions, AppSource, Appearance, Components, Root, objc2::MainThreadMarker,
    objc2_app_kit::NSApplication,
};

use crate::{
    permission,
    sc::ScEngine,
    screens,
    session::{self, MainAction, Session},
};

thread_local! {
    static STARTED: RefCell<bool> = const { RefCell::new(false) };
}

/// Runs the capture helper. Must be called on the main thread.
pub fn run_capture() -> std::process::ExitCode {
    let started = std::time::Instant::now();
    let mtm = MainThreadMarker::new().expect("the capture helper runs on the main thread");

    let headless = std::env::args().any(|a| a == "--headless");
    let auto = std::env::args().any(|a| a == "--selftest") || headless;
    let synthetic = std::env::args().any(|a| a == "--synthetic");
    // `--annotate`: the headless selftest also draws every annotation kind,
    // so `scripts/measure-memory.sh` measures the annotation/compose path.
    let demo = std::env::args().any(|a| a == "--annotate");
    // `--preview`: an automated screenshot of the UI itself (selection,
    // toolbar and style bar), for visual QA without a human.
    let preview = std::env::args().any(|a| a == "--preview");
    // `--save-selftest`: select, press save, assert that the overlay is
    // gone and the modeless panel is on top, cancel it and exit.
    let save_probe = std::env::args().any(|a| a == "--save-selftest");
    // `--perf-probe`: drive 200 synthetic mouse moves/drags through the
    // real overlay and report per-frame median/P99 latency.
    let perf_probe = std::env::args().any(|a| a == "--perf-probe");

    // Discover the displays first and start ScreenCaptureKit before any of
    // AppKit/NSH's slower initialization. `screens::screen_set` only needs
    // NSScreen; `NSApplication` follows and overlaps the capture thread.
    let set = screens::screen_set();
    if set.screens.is_empty() {
        log::error!("capture: no display; quitting");
        return std::process::ExitCode::FAILURE;
    }
    let pointer = screens::pointer_top_left(&set);
    let first_screen = set
        .screen_at(pointer)
        .cloned()
        .or_else(|| set.screens.first().cloned());
    let precapture = if synthetic {
        None
    } else {
        first_screen
            .as_ref()
            .map(|screen| (screen.id, crate::sc::spawn_precapture(screen.clone())))
    };

    // NSApplication exists before ScreenCaptureKit's completion handlers,
    // NSAlert and NSH are used.
    let _app = NSApplication::sharedApplication(mtm);
    log::info!("capture: start (headless={headless}, auto={auto}, synthetic={synthetic})");

    let granted = synthetic || permission::granted();
    if !granted && !headless {
        permission::guide_and_exit();
    }
    // The engine is connected lazily: the first screen is already being
    // captured by the background thread; cross-screen captures connect on
    // demand.
    let engine: Option<ScEngine> = None;
    let use_synthetic = synthetic || !granted;
    if use_synthetic {
        log::warn!("capture: using a synthetic frame (no TCC grant or --synthetic)");
    }

    let components = Components::default();
    let session = Session::new(
        set.clone(),
        engine,
        precapture,
        components.clone(),
        started,
        use_synthetic,
        auto || preview || save_probe,
        demo,
        preview,
        perf_probe,
        save_probe,
        crate::config::Config::load(),
    );
    session::install(session);

    let options = AppOptions {
        app_id: "com.blueberrycongee.koma".to_owned(),
        title: "koma".to_owned(),
        size: (1, 1),
        activation_policy: ActivationPolicy::Accessory,
        // The toolbar and the style bar are pale frosted capsules: force the
        // light appearance so their popover material and symbol inks match
        // at any system theme (the overlay is native layers, unaffected).
        appearance: Appearance::Light,
        components,
        ..AppOptions::default()
    };
    // A Rust root must declare the overlay window: without a declaration
    // NSH grants every window kind except overlays (and click-through).
    let root = Root::of::<CaptureApp>()
        .capabilities_json(r#"{"windows":{"overlay":true},"application":true}"#);
    let code = nsh_platform_macos::run_app(AppSource::Rust(root), options);
    if save_probe && !session::save_probe_passed() {
        log::error!("capture: save selftest failed");
        return std::process::ExitCode::FAILURE;
    }
    code
}

#[component]
fn CaptureApp() -> impl IntoElement {
    effect(begin_session);
    view()
}

fn begin_session() {
    if STARTED.with(|s| s.replace(true)) {
        return;
    }
    // NSH window handles live on the engine: open/close/move requests from
    // the main thread are drained here.
    std::mem::forget(set_interval(Duration::from_millis(4), crate::ui::pump));
    session::dispatch(MainAction::Begin);
    // The tick only runs while the helper lives; the handle can be
    // forgotten because the process owns both.
    std::mem::forget(set_interval(Duration::from_millis(120), || {
        session::dispatch(MainAction::Tick);
    }));
}

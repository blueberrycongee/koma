//! koma — an ultra-low-memory macOS screenshot tool.
//!
//! This crate is the **helper** half: every NSH window, ScreenCaptureKit
//! frame, annotation, pin and Vision request. It is linked into
//! `koma-helper`, never into the resident `koma` launcher (whose source is
//! `src/main.rs` + `src/agent.rs`), so the idle process does not map NSH or
//! the heavy Apple frameworks at all.
//!
//! The resident launcher starts one helper per task (capture, M0 panel,
//! pin, OCR, scrolling screenshot, settings); each exits when its last
//! window closes, so no buffer survives a task and the launcher keeps its
//! low baseline. The helper roles are selected by the usual `--capture`,
//! `--pin`, `--ocr`, `--scroll`, `--settings` and `--m0-panel` arguments.
//!
//! The architecture and the memory budget are in `docs/architecture.md`;
//! the measured split and its limits are in `docs/memory-profile.md`.

mod stitch;

#[cfg(target_os = "macos")]
mod annotations;
#[cfg(target_os = "macos")]
mod app;
#[cfg(target_os = "macos")]
mod autoselect;
#[cfg(target_os = "macos")]
mod beautify;
#[cfg(target_os = "macos")]
mod beautify_render;
#[cfg(target_os = "macos")]
mod ca;
#[cfg(target_os = "macos")]
mod capture_app;
#[cfg(target_os = "macos")]
mod capture_view;
/// The preferences layer: pure `std`, no window, safe to use from the
/// resident agent and from every helper.
pub mod config;
#[cfg(target_os = "macos")]
mod geometry;
#[cfg(target_os = "macos")]
mod launch_agent;
#[cfg(target_os = "macos")]
mod ocr;
#[cfg(target_os = "macos")]
mod ocr_app;
#[cfg(target_os = "macos")]
mod output;
#[cfg(target_os = "macos")]
mod permission;
#[cfg(target_os = "macos")]
mod pin;
#[cfg(target_os = "macos")]
mod probe;
#[cfg(target_os = "macos")]
mod render;
#[cfg(target_os = "macos")]
mod sc;
#[cfg(target_os = "macos")]
mod screens;
#[cfg(target_os = "macos")]
mod scroll;
#[cfg(target_os = "macos")]
mod session;
#[cfg(target_os = "macos")]
mod settings_app;
/// The toolbar's sixteen hairline glyphs, drawn as vectors (`src/sf_icon.rs`).
#[cfg(target_os = "macos")]
mod sf_icon;
#[cfg(target_os = "macos")]
mod text_input;
/// The toolbar's 150 ms hover capsule, a native panel (`src/tooltip.rs`).
#[cfg(target_os = "macos")]
mod tooltip;
#[cfg(target_os = "macos")]
mod ui;
#[cfg(target_os = "macos")]
mod windows;

#[cfg(target_os = "macos")]
pub fn run() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if let Some(index) = args.iter().position(|arg| arg == "--tcc-probe") {
        let out = args
            .get(index + 1)
            .filter(|arg| !arg.starts_with("--"))
            .map(std::path::PathBuf::from);
        permission::probe(out.as_deref());
        return std::process::ExitCode::SUCCESS;
    }
    if args.iter().any(|arg| arg == "--beautify") {
        beautify::run_beautify(&args)
    } else if args.iter().any(|arg| arg == "--scroll") {
        scroll::run_scroll(&args)
    } else if args.iter().any(|arg| arg == "--capture") {
        capture_app::run_capture()
    } else if let Some(index) = args.iter().position(|arg| arg == "--ocr") {
        let path = args.get(index + 1).map(std::path::PathBuf::from);
        ocr_app::run_ocr(path)
    } else if args.iter().any(|arg| arg == "--pin") {
        pin::run_pin(&args)
    } else if args.iter().any(|arg| arg == "--settings") {
        settings_app::run_settings()
    } else if args.iter().any(|arg| arg == "--m0-panel") {
        app::run_panel()
    } else {
        eprintln!(
            "koma-helper: this is the on-demand helper; run `koma` for the menu-bar app\n\
             usage: koma-helper --capture | --pin <png> … | --ocr <png> | --beautify <png> | --m0-panel | --tcc-probe [out]"
        );
        std::process::ExitCode::FAILURE
    }
}

/// Off macOS koma does not build a windowing app; this keeps `cargo check`
/// honest on other hosts without pretending the product exists there.
#[cfg(not(target_os = "macos"))]
pub fn run() -> std::process::ExitCode {
    eprintln!("koma is a macOS app (NSH's AppKit backend)");
    std::process::ExitCode::FAILURE
}

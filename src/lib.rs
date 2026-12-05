//! koma — an ultra-low-memory macOS screenshot tool.
//!
//! Two process roles, one binary:
//!
//! - the resident **agent** (no arguments): an `NSStatusItem`, a Carbon
//!   hot key and process management, with no NSH engine and no window;
//! - short-lived **helpers** (`--capture`, `--pins`, `--ocr`, `--settings`):
//!   NSH + AppKit windows for capture, pins, OCR results and settings.
//!   They exit when their last window closes, so the resident process keeps
//!   its 10–15 MB baseline and no buffer survives a task.
//!
//! The architecture and the memory budget are in `docs/architecture.md`.

#[cfg(target_os = "macos")]
mod agent;
#[cfg(target_os = "macos")]
mod annotations;
#[cfg(target_os = "macos")]
mod app;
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
mod session;
#[cfg(target_os = "macos")]
mod settings_app;
#[cfg(target_os = "macos")]
mod text_input;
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
    if args.iter().any(|arg| arg == "--capture") {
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
        agent::run()
    }
}

/// Off macOS koma does not build a windowing app; this keeps `cargo check`
/// honest on other hosts without pretending the product exists there.
#[cfg(not(target_os = "macos"))]
pub fn run() -> std::process::ExitCode {
    eprintln!("koma is a macOS app (NSH's AppKit backend)");
    std::process::ExitCode::FAILURE
}

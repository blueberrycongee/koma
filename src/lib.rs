//! koma — an ultra-low-memory macOS screenshot tool.
//!
//! Two process roles, one binary:
//!
//! - the resident **agent** (no arguments): an `NSStatusItem`, a Carbon
//!   hot key and process management, with no NSH engine and no window;
//! - short-lived **helpers** (`--m0-panel` today, `--capture`, `--pins`,
//!   `--settings` later): NSH + AppKit windows for capture, pins and
//!   settings. They exit when their last window closes, so the resident
//!   process keeps its 10–15 MB baseline and no buffer survives a task.
//!
//! The architecture and the memory budget are in `docs/architecture.md`.

#[cfg(target_os = "macos")]
mod agent;
#[cfg(target_os = "macos")]
mod app;
#[cfg(target_os = "macos")]
mod probe;

#[cfg(target_os = "macos")]
pub fn run() -> std::process::ExitCode {
    if std::env::args().any(|arg| arg == "--m0-panel") {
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

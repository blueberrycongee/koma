//! The resident half of Koma: a menu-bar item, a global shortcut and a
//! process manager, and nothing else.
//!
//! `koma` deliberately links no NSH, no ScreenCaptureKit, no Vision and no
//! image codecs. Those live in the sibling `koma-helper` Mach-O, which this
//! binary starts on demand. The split is what keeps the process that idles
//! all day (and its frameworks) small; it also means the Screen Recording
//! grant belongs to the one app bundle both executables live in.
//!
//! Helper-style arguments are forwarded to `koma-helper`, so the
//! `Koma.app/Contents/MacOS/koma --capture` command line (and the scripts
//! built around it) keeps working.
//!
//! The launcher compiles `config.rs` directly (it is pure `std`): the menu
//! bar shows the configured shortcut, the 2 s tick hot-reloads a settings
//! write, and nothing in that path pulls NSH or ScreenCaptureKit in.

#[cfg(target_os = "macos")]
#[path = "config.rs"]
#[allow(dead_code)]
// the launcher uses the hot key/reload half; the settings half lives in the helper
mod config;

#[cfg(target_os = "macos")]
#[path = "agent.rs"]
mod agent;

#[path = "version.rs"]
mod version;

fn main() -> std::process::ExitCode {
    // Answer `--version` before AppKit, the logger or anything else starts.
    if version::requested() {
        version::print("koma");
        return std::process::ExitCode::SUCCESS;
    }

    #[cfg(target_os = "macos")]
    {
        agent::init_logging();
        agent::run()
    }
    #[cfg(not(target_os = "macos"))]
    {
        eprintln!("koma is a macOS app (NSH's AppKit backend)");
        std::process::ExitCode::FAILURE
    }
}

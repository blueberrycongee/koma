//! `koma-helper`: the on-demand, short-lived half of Koma.
//!
//! The resident `koma` launcher starts this binary with one role
//! (`--capture`, `--pin`, `--ocr`, `--m0-panel`) and the process exits when
//! its last window closes. All NSH, ScreenCaptureKit, Vision and image codec
//! work lives here; the launcher never maps any of it.
//!
//! It also accepts `--tcc-probe [out]`, which reports the bundle identity,
//! executable path and Screen Recording preflight as seen from inside the
//! app bundle.

#[path = "../version.rs"]
mod version;

fn main() -> std::process::ExitCode {
    // Answer `--version` before the logger, NSApplication or any framework.
    if version::requested() {
        version::print("koma-helper");
        return std::process::ExitCode::SUCCESS;
    }

    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn,koma=info,nsh_platform_macos=warn"),
    )
    .format_timestamp_millis()
    .init();
    koma::run()
}

//! The Screen Recording permission gate.
//!
//! A silent empty screenshot is the worst failure mode, so a helper without
//! the TCC grant says what is missing, offers to open the right System
//! Settings pane and refuses to pretend it captured anything.

use nsh_platform_macos::{
    objc2::MainThreadMarker,
    objc2_app_kit::{NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSApplication, NSWorkspace},
    objc2_foundation::{NSString, NSURL},
};

use crate::sc;

const SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";

/// Whether the capture helper may read the screen.
pub fn granted() -> bool {
    let ok = sc::preflight();
    log::info!("capture: screen recording preflight = {ok}");
    ok
}

/// Shows the native guide and exits unless the user opens System Settings
/// and grants the permission (which needs a new helper anyway).
pub fn guide_and_exit() -> ! {
    let mtm = MainThreadMarker::new().expect("the permission guide runs on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.activate();
    let alert = NSAlert::new(mtm);
    alert.setAlertStyle(NSAlertStyle::Warning);
    alert.setMessageText(&NSString::from_str("koma 需要「屏幕录制」权限"));
    alert.setInformativeText(&NSString::from_str(
        "在「系统设置 › 隐私与安全性 › 屏幕录制」中勾选 koma，\n\
         然后重新按一次截图快捷键。\n\n\
         截图只在本机的短命 helper 进程内处理，不会上传。",
    ));
    alert.addButtonWithTitle(&NSString::from_str("打开系统设置"));
    alert.addButtonWithTitle(&NSString::from_str("退出"));
    let response = alert.runModal();
    if response == NSAlertFirstButtonReturn {
        if let Some(url) = NSURL::URLWithString(&NSString::from_str(SETTINGS_URL)) {
            let _ = NSWorkspace::sharedWorkspace().openURL(&url);
        }
        let _ = sc::request();
    }
    log::warn!("capture: screen recording permission is missing; quitting");
    std::process::exit(0);
}

/// A fatal, visible error (ScreenCaptureKit could not start, for example).
pub fn fatal(message: &str) -> ! {
    let mtm = MainThreadMarker::new().expect("the error alert runs on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.activate();
    let alert = NSAlert::new(mtm);
    alert.setAlertStyle(NSAlertStyle::Critical);
    alert.setMessageText(&NSString::from_str("koma 无法截图"));
    alert.setInformativeText(&NSString::from_str(message));
    alert.addButtonWithTitle(&NSString::from_str("退出"));
    alert.runModal();
    log::error!("capture: {message}");
    std::process::exit(1);
}

/// `--tcc-probe [out]`: reports what this executable's bundle may capture.
/// Used to verify that an app bundle is its own TCC subject (the terminal's
/// grant does not carry over to a LaunchServices-launched bundle) and that
/// the same binary's `--capture` helper shares the bundle's grant.
pub fn probe(out: Option<&std::path::Path>) -> bool {
    use nsh_platform_macos::objc2_foundation::NSBundle;

    let granted = sc::preflight();
    let bundle = NSBundle::mainBundle()
        .bundleIdentifier()
        .map(|s| s.to_string())
        .unwrap_or_else(|| "<none>".to_owned());
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "<unknown>".to_owned());
    let inside = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.display().to_string()))
        .unwrap_or_default();
    let line = format!(
        "tcc-probe bundle={bundle} executable={exe} dir={inside} screen_recording_preflight={granted}"
    );
    println!("{line}");
    if let Some(path) = out {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, format!("{line}\n"));
    }
    granted
}

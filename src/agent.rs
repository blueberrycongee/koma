//! The resident agent: an `NSStatusItem`, a Carbon hot key and process
//! management.
//!
//! It deliberately does **not** start NSH or AppKit windows. Measurements
//! on macOS 26/27 show that the first window a process ever shows leaves
//! about 5 MB of WindowServer/Core Animation state behind after it closes;
//! a resident screenshot tool that opened its overlay in-process could
//! therefore never return to its 10–15 MB idle baseline. koma's overlay,
//! pin and settings windows live in short-lived `koma-helper` processes
//! (spawned with `--capture`, later `--pins`, `--settings`), which exit when
//! their last window closes.

use std::{
    cell::RefCell,
    ffi::c_void,
    path::PathBuf,
    ptr,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

// The launcher links `objc2` directly (not through NSH) and imports only
// the AppKit/Foundation features it names in Cargo.toml, so its dependency
// graph stays the tiny one the memory budget is built on.
use objc2::{
    AnyThread, MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained,
    runtime::AnyObject, runtime::Sel, sel,
};
use objc2_app_kit::{
    NSAccessibility, NSApplication, NSApplicationActivationPolicy, NSCellImagePosition,
    NSEventModifierFlags, NSImage, NSMenu, NSMenuItem, NSStatusBar, NSStatusBarButton,
    NSVariableStatusItemLength,
};
use objc2_foundation::{NSBundle, NSObject, NSObjectProtocol, NSSize, NSString, NSTimer};

use crate::config;

/// The shortcut koma last registered, for `UnregisterEventHotKey` on a
/// config reload. The pointers only ever live on the main thread; the
/// mutex is what makes the static safe to name at all.
static HOTKEYS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
/// The reload stamp the agent has already acted on.
static LAST_RELOAD_EPOCH: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// The capture item, whose key equivalent carries the active shortcut.
    static CAPTURE_ITEM: RefCell<Option<Retained<NSMenuItem>>> = const { RefCell::new(None) };
    /// The status item's button, whose tooltip carries it too.
    static STATUS_BUTTON: RefCell<Option<Retained<NSStatusBarButton>>> = const { RefCell::new(None) };
}

/// The one capture helper the agent may have running. Repeated presses of
/// the shortcut must not stack overlays.
static CAPTURE: Mutex<Option<std::process::Child>> = Mutex::new(None);
/// The one settings helper the agent may have running.
static SETTINGS: Mutex<Option<std::process::Child>> = Mutex::new(None);

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ()]
    #[name = "KomaMenuTarget"]
    struct MenuTarget;

    unsafe impl NSObjectProtocol for MenuTarget {}

    impl MenuTarget {
        #[unsafe(method(captureScreen:))]
        fn capture_screen(&self, _sender: Option<&NSMenuItem>) {
            spawn_capture();
        }

        #[unsafe(method(openSettings:))]
        fn open_settings(&self, _sender: Option<&NSMenuItem>) {
            spawn_settings();
        }

        #[unsafe(method(tick:))]
        fn tick(&self, _timer: Option<&NSTimer>) {
            reap(&CAPTURE, "capture");
            reap(&SETTINGS, "settings");
            reload_if_changed();
        }

        #[unsafe(method(quitKoma:))]
        fn quit_koma(&self, _sender: Option<&NSMenuItem>) {
            let app = NSApplication::sharedApplication(self.mtm());
            app.terminate(None);
        }
    }
);

impl MenuTarget {
    fn new(mtm: MainThreadMarker) -> Retained<MenuTarget> {
        // SAFETY: NSObject's initializer, on the main thread.
        unsafe { msg_send![super(MenuTarget::alloc(mtm).set_ivars(())), init] }
    }
}

/// Installs the launcher's logger. It is deliberately tiny: the resident
/// binary must not carry `env_logger`'s filter parser, ANSI styling and
/// timestamp machinery for four startup lines. `RUST_LOG=info` (or
/// `koma=debug`) selects the level; the launcher default is info, like the
/// helper.
pub fn init_logging() {
    let level = match std::env::var("RUST_LOG").ok().as_deref() {
        Some(value) if value.contains("trace") => log::LevelFilter::Trace,
        Some(value) if value.contains("debug") => log::LevelFilter::Debug,
        Some(value) if value.contains("info") => log::LevelFilter::Info,
        Some(value) if value.contains("off") => log::LevelFilter::Off,
        _ => log::LevelFilter::Info,
    };
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(level);
}

struct LauncherLogger;

static LOGGER: LauncherLogger = LauncherLogger;

impl log::Log for LauncherLogger {
    fn enabled(&self, _metadata: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        if record.level() <= log::max_level() {
            eprintln!("[{} {}] {}", record.level(), record.target(), record.args());
        }
    }

    fn flush(&self) {}
}

/// Runs the agent. Must be called on the main thread.
pub fn run() -> std::process::ExitCode {
    // A helper role on this command line is forwarded to the sibling
    // `koma-helper` before any AppKit state exists, so `Koma.app/Contents/
    // MacOS/koma --capture` keeps working while the resident launcher stays
    // lean. The real agent is started with no arguments. Unknown arguments
    // (LaunchServices used to pass `-psn_…`) are ignored rather than treated
    // as a helper role, so the menu bar item always appears.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "--capture"
                | "--pin"
                | "--ocr"
                | "--beautify"
                | "--scroll"
                | "--settings"
                | "--m0-panel"
                | "--tcc-probe"
                | "--perf-probe"
        )
    }) {
        return forward_to_helper(&args);
    }
    if !args.is_empty() {
        log::warn!("agent: ignoring unknown arguments {args:?}");
    }

    let mtm = MainThreadMarker::new().expect("the agent runs on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let target = MenuTarget::new(mtm);

    let settings = config::Config::load();
    LAST_RELOAD_EPOCH.store(config::reload_epoch(), Ordering::Relaxed);
    let hotkey = install_hotkey(settings.hotkey);
    let hotkey_label = shortcut_label(hotkey);
    let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("koma"));
    // Three items, the way a first-class macOS utility orders them: the
    // task, the settings, the exit. Everything else koma can do is a
    // command-line role for scripts and tests, not a menu entry.
    let capture = action_item(
        mtm,
        CAPTURE_TITLE,
        sel!(captureScreen:),
        &target,
        "",
        NSEventModifierFlags::Command,
    );
    show_shortcut(&capture, hotkey);
    menu.addItem(&capture);
    CAPTURE_ITEM.with(|item| *item.borrow_mut() = Some(capture));
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    menu.addItem(&action_item(
        mtm,
        "设置…",
        sel!(openSettings:),
        &target,
        ",",
        NSEventModifierFlags::Command,
    ));
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    menu.addItem(&action_item(
        mtm,
        "退出 koma",
        sel!(quitKoma:),
        &target,
        "q",
        NSEventModifierFlags::Command,
    ));

    let status = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
    if let Some(button) = status.button(mtm) {
        // A template image (a black shape plus alpha) lets AppKit invert it
        // for light/dark menu bars and pick the @2x file on Retina displays.
        // Without the asset (a dev checkout of the source alone) the text
        // label keeps the menu bar item visible.
        if let Some(image) = menubar_image() {
            image.setSize(NSSize::new(18.0, 18.0));
            image.setTemplate(true);
            button.setImage(Some(&image));
            button.setImagePosition(NSCellImagePosition::ImageOnly);
            button.setTitle(&NSString::from_str(""));
        } else {
            button.setTitle(&NSString::from_str("koma"));
        }
        button.setToolTip(Some(&NSString::from_str(&tooltip(hotkey))));
        button.setAccessibilityLabel(Some(&NSString::from_str("koma")));
        STATUS_BUTTON.with(|slot| *slot.borrow_mut() = Some(button));
    }
    status.setMenu(Some(&menu));
    // Reap finished helpers and pick up a settings write even when the
    // user never presses the shortcut again (a zombie would otherwise stay
    // a kernel entry, and a new shortcut would wait for a restart).
    // SAFETY: Foundation's timer constructor on the main thread; `target`
    // outlives the menu and the app's run loop.
    let _ = unsafe {
        NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
            2.0,
            &target,
            sel!(tick:),
            None,
            true,
        )
    };

    log::info!("koma agent: menu bar item and {hotkey_label} installed");
    log_footprint("agent idle");
    // The status bar retains the item and its menu; the target must outlive
    // the menu (items hold targets weakly), so it stays here until Quit.
    app.run();
    // The status bar retains the item; these drops just make the lifetime
    // explicit after the loop ends.
    drop(status);
    drop(menu);
    drop(target);
    std::process::ExitCode::SUCCESS
}

/// The menu-bar template icon: `NSBundle` first (AppKit resolves the
/// `@2x` representation by name), then the bundle-relative Resources path
/// and the in-checkout `assets/` directory so `cargo run` shows the icon
/// too.
fn menubar_image() -> Option<Retained<NSImage>> {
    let name = NSString::from_str("menubar-template");
    if let Some(image) = NSImage::imageNamed(&name) {
        log::info!("agent: menu bar icon from the main bundle");
        return Some(image);
    }
    for path in menubar_candidates() {
        if !path.is_file() {
            continue;
        }
        let file = NSString::from_str(&path.to_string_lossy());
        if let Some(image) = NSImage::initWithContentsOfFile(NSImage::alloc(), &file) {
            log::info!("agent: menu bar icon from {}", path.display());
            return Some(image);
        }
    }
    log::info!("agent: no menubar-template.png found; falling back to the text label");
    None
}

/// Where the menu-bar icon may live: `Contents/Resources/` in a bundle, and
/// `assets/` two levels above `target/release/koma` in a checkout.
fn menubar_candidates() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let bundle = NSBundle::mainBundle();
    if let Some(path) = bundle.pathForResource_ofType(
        Some(&NSString::from_str("menubar-template")),
        Some(&NSString::from_str("png")),
    ) {
        paths.push(PathBuf::from(path.to_string()));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        paths.push(dir.join("../Resources/menubar-template.png"));
        paths.push(dir.join("../../assets/menubar-template.png"));
        paths.push(dir.join("../../../assets/menubar-template.png"));
    }
    paths
}

/// An `NSMenuItem` that calls `action` on `target`. `key` is AppKit's key
/// equivalent and `modifiers` its mask, the pair AppKit draws right-aligned
/// in grey (`⌘,`), so koma never spells a shortcut into a title.
fn action_item(
    mtm: MainThreadMarker,
    title: &str,
    action: Sel,
    target: &MenuTarget,
    key: &str,
    modifiers: NSEventModifierFlags,
) -> Retained<NSMenuItem> {
    // SAFETY: AppKit's initializer, a valid selector and a single-character
    // key equivalent (empty while a fallback is still being chosen).
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            Some(action),
            &NSString::from_str(key),
        )
    };
    // SAFETY: `target` answers every action above and outlives the menu.
    unsafe { item.setTarget(Some(target as &AnyObject)) };
    item.setKeyEquivalentModifierMask(modifiers);
    item
}

/// The menu item that starts a capture. Its title is just the task; the
/// active global shortcut is the item's key equivalent, which AppKit draws
/// itself.
const CAPTURE_TITLE: &str = "截图";

/// Puts `active` on the capture item as AppKit's key equivalent, or clears
/// it when every candidate shortcut was taken.
fn show_shortcut(item: &NSMenuItem, active: Option<config::Hotkey>) {
    match active.and_then(menu_shortcut) {
        Some((key, modifiers)) => {
            item.setKeyEquivalent(&NSString::from_str(&key));
            item.setKeyEquivalentModifierMask(modifiers);
        }
        None => {
            item.setKeyEquivalent(&NSString::from_str(""));
            item.setKeyEquivalentModifierMask(NSEventModifierFlags::Command);
        }
    }
}

/// The status button's tooltip, the one place the shortcut is also readable
/// without opening the menu.
fn tooltip(active: Option<config::Hotkey>) -> String {
    match active {
        Some(hotkey) => format!("koma — 截图（{}）", hotkey.label()),
        None => "koma — 截图".to_owned(),
    }
}

/// The active shortcut for logs, or the reason there is none.
fn shortcut_label(active: Option<config::Hotkey>) -> String {
    active
        .map(|hotkey| hotkey.label())
        .unwrap_or_else(|| "无可用快捷键".to_owned())
}

/// AppKit's key equivalent for a Carbon shortcut: the single character it
/// draws in the shortcut column and the modifier glyphs it prints before
/// it, in the same order and spelling as `Hotkey::label` (`⌃⌥⇧⌘`).
fn menu_shortcut(hotkey: config::Hotkey) -> Option<(String, NSEventModifierFlags)> {
    let mut key = key_equivalent(hotkey.key_code)?;
    let mut modifiers = NSEventModifierFlags::empty();
    if hotkey.modifiers & config::MOD_CONTROL != 0 {
        modifiers |= NSEventModifierFlags::Control;
    }
    if hotkey.modifiers & config::MOD_OPTION != 0 {
        modifiers |= NSEventModifierFlags::Option;
    }
    if hotkey.modifiers & config::MOD_SHIFT != 0 {
        modifiers |= NSEventModifierFlags::Shift;
        // AppKit matches a shifted key against the character it produces.
        key = shifted_key(&key);
    }
    if hotkey.modifiers & config::MOD_CMD != 0 {
        modifiers |= NSEventModifierFlags::Command;
    }
    Some((key, modifiers))
}

/// The single character AppKit draws for a Carbon virtual key code. The
/// names come from `config::key_name`, so the menu and the settings panel
/// can never disagree about which key a code is.
fn key_equivalent(key_code: u32) -> Option<String> {
    let name = config::key_name(key_code)?;
    Some(match name {
        "Minus" => "-".to_owned(),
        "Equal" => "=".to_owned(),
        "BracketLeft" => "[".to_owned(),
        "BracketRight" => "]".to_owned(),
        "Backslash" => "\\".to_owned(),
        "Semicolon" => ";".to_owned(),
        "Quote" => "'".to_owned(),
        "Comma" => ",".to_owned(),
        "Period" => ".".to_owned(),
        "Slash" => "/".to_owned(),
        "Backquote" => "`".to_owned(),
        "Return" | "Enter" => "\r".to_owned(),
        "Tab" => "\t".to_owned(),
        "Space" => " ".to_owned(),
        "Escape" => "\u{1b}".to_owned(),
        "Backspace" => "\u{8}".to_owned(),
        // AppKit's function-key characters: it draws these as ⌦, ↖, ↘, ⇞,
        // ⇟ and the arrow glyphs.
        "ForwardDelete" => "\u{f728}".to_owned(),
        "Home" => "\u{f729}".to_owned(),
        "End" => "\u{f72b}".to_owned(),
        "PageUp" => "\u{f72c}".to_owned(),
        "PageDown" => "\u{f72d}".to_owned(),
        "Left" => "\u{f702}".to_owned(),
        "Right" => "\u{f703}".to_owned(),
        "Up" => "\u{f700}".to_owned(),
        "Down" => "\u{f701}".to_owned(),
        // Letters and digits, and F1…F20 on AppKit's NSF1FunctionKey…
        single if single.len() == 1 => single.to_ascii_lowercase(),
        function => {
            let number: u32 = function.strip_prefix('F')?.parse().ok()?;
            char::from_u32(0xF704 + number - 1)?.to_string()
        }
    })
}

/// The character `key` produces with Shift held, which is what AppKit
/// compares a shifted key equivalent against (US layout, like koma's codes).
fn shifted_key(key: &str) -> String {
    let shifted = match key {
        "-" => "_",
        "=" => "+",
        "[" => "{",
        "]" => "}",
        "\\" => "|",
        ";" => ":",
        "'" => "\"",
        "," => "<",
        "." => ">",
        "/" => "?",
        "`" => "~",
        _ => return key.to_ascii_uppercase(),
    };
    shifted.to_owned()
}

/// Launches the sibling `koma-helper` with `args` and waits for it: the
/// command-line compatibility path for scripts and `--tcc-probe`.
fn forward_to_helper(args: &[String]) -> std::process::ExitCode {
    let Some(helper) = helper_path() else {
        return std::process::ExitCode::FAILURE;
    };
    log::info!("agent: forwarding {:?} to {}", args, helper.display());
    match std::process::Command::new(&helper).args(args).status() {
        Ok(status) => match status.code() {
            Some(code) => std::process::ExitCode::from(code as u8),
            None => std::process::ExitCode::FAILURE,
        },
        Err(e) => {
            log::error!("agent: cannot run {}: {e}", helper.display());
            std::process::ExitCode::FAILURE
        }
    }
}

/// The path of the sibling helper in the same directory as this executable
/// (both live in `Koma.app/Contents/MacOS/` in a bundle, or in
/// `target/release/` in a checkout). `KOMA_HELPER` overrides it for tests.
fn helper_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("KOMA_HELPER") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
        log::warn!("agent: KOMA_HELPER={} is not a file", path.display());
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            log::error!("cannot find koma's own executable: {e}");
            return None;
        }
    };
    let helper = exe.parent()?.join("koma-helper");
    if helper.is_file() {
        Some(helper)
    } else {
        log::error!(
            "agent: missing helper at {} (build the koma-helper bin or set KOMA_HELPER)",
            helper.display()
        );
        None
    }
}

/// Launches `koma-helper` in `role`, detached from the agent, with its
/// output going to the same log destination.
fn spawn_helper(role: &str) -> Option<std::process::Child> {
    let helper = helper_path()?;
    match std::process::Command::new(&helper).arg(role).spawn() {
        Ok(child) => {
            log::info!(
                "agent: spawned {role} helper {} (pid {})",
                helper.display(),
                child.id()
            );
            Some(child)
        }
        Err(e) => {
            log::error!("agent: cannot spawn {role} from {}: {e}", helper.display());
            None
        }
    }
}

/// Spawns `--capture` unless a helper from an earlier press is still alive.
fn spawn_capture() {
    let mut slot = CAPTURE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(child) = slot.as_mut() {
        match child.try_wait() {
            Ok(None) => {
                log::info!(
                    "agent: a capture helper is already running (pid {}); not stacking another",
                    child.id()
                );
                return;
            }
            Ok(Some(status)) => {
                log::info!("agent: previous capture helper exited ({status})");
                *slot = None;
            }
            Err(e) => {
                log::warn!("agent: cannot check the capture helper: {e}");
                *slot = None;
            }
        }
    }
    if let Some(child) = spawn_helper("--capture") {
        *slot = Some(child);
    }
}

/// Spawns `--settings` unless an earlier settings panel is still open.
fn spawn_settings() {
    let mut slot = SETTINGS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(child) = slot.as_mut() {
        match child.try_wait() {
            Ok(None) => {
                log::info!(
                    "agent: the settings panel is already open (pid {}); not stacking another",
                    child.id()
                );
                return;
            }
            Ok(Some(status)) => {
                log::info!("agent: previous settings helper exited ({status})");
                *slot = None;
            }
            Err(e) => {
                log::warn!("agent: cannot check the settings helper: {e}");
                *slot = None;
            }
        }
    }
    if let Some(child) = spawn_helper("--settings") {
        *slot = Some(child);
    }
}

/// Reaps a finished helper from `slot`, keeping the kernel's process table
/// clean when the user never opens another one.
fn reap(slot: &Mutex<Option<std::process::Child>>, role: &str) {
    let mut slot = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(child) = slot.as_mut()
        && let Ok(Some(status)) = child.try_wait()
    {
        log::info!("agent: {role} helper exited ({status})");
        *slot = None;
    }
}

/// Logs the agent's physical footprint, the number the memory budget is
/// judged by. `TASK_VM_INFO` is the same field Activity Monitor calls
/// "Memory" and `footprint(1)` calls `phys_footprint`; it leaves out the
/// clean, shared framework pages that dominate RSS.
fn log_footprint(why: &str) {
    if let Some(bytes) = phys_footprint() {
        log::info!("{why}: phys_footprint ≈ {:.2} MB", bytes as f64 / 1048576.0);
    }
}

#[cfg(target_os = "macos")]
fn phys_footprint() -> Option<u64> {
    /// `struct task_vm_info` (`mach/task_info.h`) up to `phys_footprint`,
    /// the fields `TASK_VM_INFO_REV1_COUNT` covers. The `libc` crate does
    /// not declare the struct.
    #[repr(C)]
    struct TaskVmInfo {
        before: [u64; 18],
        phys_footprint: u64,
    }
    unsafe extern "C" {
        static mach_task_self_: libc::mach_port_t;
    }
    const TASK_VM_INFO: libc::task_flavor_t = 22;
    const _: () = assert!(std::mem::size_of::<TaskVmInfo>() == 152);
    let words = std::mem::size_of::<TaskVmInfo>() / std::mem::size_of::<libc::natural_t>();
    let mut count = words as libc::mach_msg_type_number_t;
    let mut info = std::mem::MaybeUninit::<TaskVmInfo>::uninit();
    // SAFETY: `mach_task_self_` is set before any code runs; `info` has room
    // for `count` words and `count` says how many were written.
    let status = unsafe {
        libc::task_info(
            mach_task_self_,
            TASK_VM_INFO,
            info.as_mut_ptr().cast::<libc::integer_t>(),
            &mut count,
        )
    };
    (status == libc::KERN_SUCCESS && count as usize == words)
        .then(|| unsafe { info.assume_init() }.phys_footprint)
}

// Carbon's hot keys (RegisterEventHotKey): the one system-wide shortcut API
// that needs neither Accessibility nor Input Monitoring permission.
type OsStatus = i32;
type EventRef = *mut c_void;
type EventTargetRef = *mut c_void;
type EventHandlerRef = *mut c_void;
type EventHandlerCallRef = *mut c_void;
type EventHotKeyRef = *mut c_void;

#[repr(C)]
struct EventTypeSpec {
    event_class: u32,
    event_kind: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct EventHotKeyId {
    signature: u32,
    id: u32,
}

const EVENT_CLASS_KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
const EVENT_HOT_KEY_PRESSED: u32 = 5;
const EVENT_NOT_HANDLED: OsStatus = -9874;

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn GetApplicationEventTarget() -> EventTargetRef;
    fn InstallEventHandler(
        target: EventTargetRef,
        handler: Option<
            unsafe extern "C" fn(EventHandlerCallRef, EventRef, *mut c_void) -> OsStatus,
        >,
        count: usize,
        types: *const EventTypeSpec,
        user_data: *mut c_void,
        out: *mut EventHandlerRef,
    ) -> OsStatus;
    fn RegisterEventHotKey(
        key_code: u32,
        modifiers: u32,
        id: EventHotKeyId,
        target: EventTargetRef,
        options: u32,
        out: *mut EventHotKeyRef,
    ) -> OsStatus;
    fn UnregisterEventHotKey(reference: EventHotKeyRef) -> OsStatus;
}

/// The action the hot key runs; a plain `fn` because the Carbon callback is
/// a C function pointer.
static ON_HOTKEY: OnceLock<fn()> = OnceLock::new();

unsafe extern "C" fn hotkey_pressed(
    _call: EventHandlerCallRef,
    _event: EventRef,
    _user_data: *mut c_void,
) -> OsStatus {
    log::info!("agent: global shortcut pressed");
    if let Some(f) = ON_HOTKEY.get() {
        f();
    }
    EVENT_NOT_HANDLED
}

/// The Carbon event handler is installed once; reloads only swap the
/// registered shortcut under it.
static HANDLER_STATUS: OnceLock<OsStatus> = OnceLock::new();

/// Unregisters every shortcut this process registered, before a config
/// reload registers the new one.
fn clear_hotkeys() {
    let mut references = HOTKEYS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for reference in references.drain(..) {
        if reference == 0 {
            continue;
        }
        // SAFETY: a reference RegisterEventHotKey returned above and that
        // has not been unregistered yet.
        unsafe { UnregisterEventHotKey(reference as EventHotKeyRef) };
    }
}

/// Installs the event handler once and registers `configured`, falling back
/// through the presets when the system or another app already holds it.
/// Returns the shortcut that is actually active, or `None` when every
/// candidate is taken (the menu still starts a capture).
fn install_hotkey(configured: config::Hotkey) -> Option<config::Hotkey> {
    let _ = ON_HOTKEY.set(spawn_capture);
    let signature = u32::from_be_bytes(*b"KOMA");
    let specs = [EventTypeSpec {
        event_class: EVENT_CLASS_KEYBOARD,
        event_kind: EVENT_HOT_KEY_PRESSED,
    }];
    let first_install = HANDLER_STATUS.get().is_none();
    let status = *HANDLER_STATUS.get_or_init(|| {
        let mut handler: EventHandlerRef = ptr::null_mut();
        // SAFETY: Carbon's application event target and documented calls;
        // the handler is a C function with the documented signature, and
        // the out pointer is a valid stack slot. Carbon copies the event
        // type list.
        unsafe {
            InstallEventHandler(
                GetApplicationEventTarget(),
                Some(hotkey_pressed),
                specs.len(),
                specs.as_ptr(),
                ptr::null_mut(),
                &mut handler,
            )
        }
    });
    if first_install {
        log::info!("agent: InstallEventHandler status {status}");
    }
    if status != 0 {
        log::error!("agent: InstallEventHandler failed: {status}");
        return None;
    }

    let mut candidates = Vec::with_capacity(config::Hotkey::PRESETS.len() + 1);
    candidates.push(configured);
    for preset in config::Hotkey::PRESETS {
        if !candidates.contains(&preset) {
            candidates.push(preset);
        }
    }

    // SAFETY: Carbon's documented registration call; the out pointer is a
    // valid stack slot. Every reference is kept in HOTKEYS for unload.
    unsafe {
        let target = GetApplicationEventTarget();
        for (index, candidate) in candidates.iter().enumerate() {
            let mut reference: EventHotKeyRef = ptr::null_mut();
            let status = RegisterEventHotKey(
                candidate.key_code,
                candidate.modifiers,
                EventHotKeyId {
                    signature,
                    id: index as u32 + 1,
                },
                target,
                0,
                &mut reference,
            );
            let label = candidate.label();
            log::info!("agent: RegisterEventHotKey {label} status {status}");
            if status == 0 {
                HOTKEYS
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(reference as usize);
                log::info!("agent: registered global shortcut {label}");
                return Some(*candidate);
            }
            log::info!("agent: {label} is taken (status {status}); trying the next fallback");
        }
    }
    log::error!("agent: no global shortcut could be registered");
    None
}

/// Applies a config the settings helper has written: re-registers the hot
/// key and updates the menu / tooltip that show it.
fn apply_config() {
    let config = config::Config::load();
    clear_hotkeys();
    let active = install_hotkey(config.hotkey);
    let label = shortcut_label(active);
    CAPTURE_ITEM.with(|slot| {
        let slot = slot.borrow();
        if let Some(item) = slot.as_ref() {
            show_shortcut(item, active);
        }
    });
    let tip = tooltip(active);
    STATUS_BUTTON.with(|slot| {
        let slot = slot.borrow();
        if let Some(button) = slot.as_ref() {
            button.setToolTip(Some(&NSString::from_str(&tip)));
        }
    });
    log::info!("agent: reloaded config; shortcut {label}");
}

/// Picks up a settings write: the reload stamp next to the config moves
/// when the panel saves, and the 2 s tick reads its few bytes.
fn reload_if_changed() {
    let epoch = config::reload_epoch();
    if epoch == 0 || epoch == LAST_RELOAD_EPOCH.load(Ordering::Relaxed) {
        return;
    }
    LAST_RELOAD_EPOCH.store(epoch, Ordering::Relaxed);
    log::info!("agent: config reload requested");
    apply_config();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_and_digits_become_lowercase_key_equivalents() {
        // Carbon key codes, not alphabetical order.
        assert_eq!(key_equivalent(0x00).as_deref(), Some("a"));
        assert_eq!(key_equivalent(0x08).as_deref(), Some("c"));
        assert_eq!(key_equivalent(0x2E).as_deref(), Some("m"));
        assert_eq!(key_equivalent(0x1D).as_deref(), Some("0"));
        assert_eq!(key_equivalent(0x12).as_deref(), Some("1"));
    }

    #[test]
    fn named_and_function_keys_use_app_kits_characters() {
        assert_eq!(key_equivalent(0x31).as_deref(), Some(" "));
        assert_eq!(key_equivalent(0x24).as_deref(), Some("\r"));
        assert_eq!(key_equivalent(0x33).as_deref(), Some("\u{8}"));
        assert_eq!(key_equivalent(0x75).as_deref(), Some("\u{f728}"));
        assert_eq!(key_equivalent(0x7E).as_deref(), Some("\u{f700}"));
        assert_eq!(key_equivalent(0x7A).as_deref(), Some("\u{f704}"));
        assert_eq!(key_equivalent(0x6F).as_deref(), Some("\u{f70f}"));
        assert_eq!(key_equivalent(0x10F), None);
    }

    #[test]
    fn the_default_hotkey_draws_as_control_command_a() {
        let (key, modifiers) = menu_shortcut(config::DEFAULT_HOTKEY).expect("a menu equivalent");
        assert_eq!(key, "a");
        assert_eq!(
            modifiers,
            NSEventModifierFlags::Control | NSEventModifierFlags::Command
        );
    }

    #[test]
    fn shift_produces_the_shifted_character_and_glyph() {
        // ⌃⇧A is a preset: AppKit matches the uppercase character.
        let (key, modifiers) =
            menu_shortcut(config::Hotkey::PRESETS[2]).expect("a menu equivalent");
        assert_eq!(key, "A");
        assert_eq!(
            modifiers,
            NSEventModifierFlags::Control | NSEventModifierFlags::Shift
        );
        assert_eq!(shifted_key("-"), "_");
        assert_eq!(shifted_key("["), "{");
        assert_eq!(shifted_key("0"), "0");
    }

    #[test]
    fn the_menu_tooltip_names_the_active_shortcut() {
        assert_eq!(tooltip(Some(config::DEFAULT_HOTKEY)), "koma — 截图（⌃⌘A）");
        assert_eq!(tooltip(None), "koma — 截图");
        assert_eq!(shortcut_label(None), "无可用快捷键");
    }
}

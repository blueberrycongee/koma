//! The resident agent: an `NSStatusItem`, a Carbon hot key and process
//! management.
//!
//! It deliberately does **not** start NSH or AppKit windows. Measurements
//! on macOS 26/27 show that the first window a process ever shows leaves
//! about 5 MB of WindowServer/Core Animation state behind after it closes;
//! a resident screenshot tool that opened its overlay in-process could
//! therefore never return to its 10–15 MB idle baseline. koma's overlay,
//! pin and settings windows live in short-lived helper processes (this same
//! binary with `--capture`, later `--pins`, `--settings`), which exit when
//! their last window closes.

use std::{
    cell::RefCell,
    ffi::c_void,
    ptr,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use nsh_platform_macos::{
    objc2::{
        MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained, runtime::AnyObject,
        runtime::Sel, sel,
    },
    objc2_app_kit::{
        NSAccessibility, NSApplication, NSApplicationActivationPolicy, NSMenu, NSMenuItem,
        NSStatusBar, NSStatusBarButton, NSVariableStatusItemLength,
    },
    objc2_foundation::{NSObject, NSObjectProtocol, NSString, NSTimer},
    perf::ProcessSampler,
};

use crate::config;

/// The shortcut koma last registered, for `UnregisterEventHotKey` on a
/// config reload. The pointers only ever live on the main thread; the
/// mutex is what makes the static safe to name at all.
static HOTKEYS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
/// The reload stamp the agent has already acted on.
static LAST_RELOAD_EPOCH: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// The Capture Screen item, whose title carries the active shortcut.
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

        #[unsafe(method(openPanel:))]
        fn open_panel(&self, _sender: Option<&NSMenuItem>) {
            spawn_helper("--m0-panel");
        }

        #[unsafe(method(openSettings:))]
        fn open_settings(&self, _sender: Option<&NSMenuItem>) {
            spawn_settings();
        }

        #[unsafe(method(printFootprint:))]
        fn print_footprint(&self, _sender: Option<&NSMenuItem>) {
            log_footprint("agent");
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

/// Runs the agent. Must be called on the main thread.
pub fn run() -> std::process::ExitCode {
    let mtm = MainThreadMarker::new().expect("the agent runs on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let target = MenuTarget::new(mtm);

    let settings = config::Config::load();
    LAST_RELOAD_EPOCH.store(config::reload_epoch(), Ordering::Relaxed);
    let hotkey = install_hotkey(settings.hotkey);
    let hotkey_label = hotkey
        .map(|hotkey| hotkey.label())
        .unwrap_or_else(|| "无可用快捷键".to_owned());
    let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("koma"));
    let capture = action_item(
        mtm,
        &format!("截取屏幕 / Capture Screen   {hotkey_label}"),
        sel!(captureScreen:),
        &target,
        "",
    );
    menu.addItem(&capture);
    CAPTURE_ITEM.with(|item| *item.borrow_mut() = Some(capture));
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    menu.addItem(&action_item(
        mtm,
        "打开 M0 诊断面板",
        sel!(openPanel:),
        &target,
        "",
    ));
    menu.addItem(&action_item(
        mtm,
        "设置…",
        sel!(openSettings:),
        &target,
        ",",
    ));
    menu.addItem(&action_item(
        mtm,
        "记录内存基线",
        sel!(printFootprint:),
        &target,
        "",
    ));
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    menu.addItem(&action_item(mtm, "退出 koma", sel!(quitKoma:), &target, ""));

    let status = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
    if let Some(button) = status.button(mtm) {
        button.setTitle(&NSString::from_str("koma"));
        button.setToolTip(Some(&NSString::from_str(&format!(
            "koma — 极低内存截图（{hotkey_label}）"
        ))));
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

/// An `NSMenuItem` that calls `action` on `target`.
fn action_item(
    mtm: MainThreadMarker,
    title: &str,
    action: Sel,
    target: &MenuTarget,
    key: &str,
) -> Retained<NSMenuItem> {
    // SAFETY: AppKit's initializer, a valid selector and an empty key
    // equivalent (the status item's menu has no key window).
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
    item
}

/// Launches this executable in `role`, detached from the agent, with its
/// output going to the same log destination.
fn spawn_helper(role: &str) -> Option<std::process::Child> {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            log::error!("cannot find koma's own executable: {e}");
            return None;
        }
    };
    match std::process::Command::new(&exe).arg(role).spawn() {
        Ok(child) => {
            log::info!("agent: spawned {role} helper (pid {})", child.id());
            Some(child)
        }
        Err(e) => {
            log::error!("agent: cannot spawn {role}: {e}");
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
/// judged by.
fn log_footprint(why: &str) {
    let sample = ProcessSampler::new().sample();
    if let Some(bytes) = sample.memory {
        log::info!("{why}: phys_footprint ≈ {:.2} MB", bytes as f64 / 1048576.0);
    }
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
    let label = active
        .map(|hotkey| hotkey.label())
        .unwrap_or_else(|| "无可用快捷键".to_owned());
    let title = format!("截取屏幕 / Capture Screen   {label}");
    CAPTURE_ITEM.with(|slot| {
        let slot = slot.borrow();
        if let Some(item) = slot.as_ref() {
            item.setTitle(&NSString::from_str(&title));
        }
    });
    let tooltip = format!("koma — 极低内存截图（{label}）");
    STATUS_BUTTON.with(|slot| {
        let slot = slot.borrow();
        if let Some(button) = slot.as_ref() {
            button.setToolTip(Some(&NSString::from_str(&tooltip)));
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

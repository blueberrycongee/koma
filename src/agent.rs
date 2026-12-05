//! The resident agent: an `NSStatusItem`, a Carbon hot key and the tiny
//! amount of process management koma needs.
//!
//! It deliberately does **not** start NSH or AppKit windows. Measurements
//! on macOS 26/27 show that the first window a process ever shows leaves
//! about 5 MB of WindowServer/Core Animation state behind after it closes;
//! a resident screenshot tool that opened its overlay in-process could
//! therefore never return to its 10–15 MB idle baseline. koma's overlay,
//! pin and settings windows live in short-lived helper processes (this same
//! binary with `--m0-panel`, and later `--capture`, `--pins`,
//! `--settings`), which exit when their last window closes.

use std::{ffi::c_void, ptr, sync::OnceLock};

use nsh_platform_macos::{
    objc2::{
        MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained, runtime::AnyObject,
        runtime::Sel, sel,
    },
    objc2_app_kit::{
        NSAccessibility, NSApplication, NSApplicationActivationPolicy, NSMenu, NSMenuItem,
        NSStatusBar, NSVariableStatusItemLength,
    },
    objc2_foundation::{NSObject, NSObjectProtocol, NSString},
    perf::ProcessSampler,
};

/// The screenshot shortcut: WeChat's ⌘⇧A.
const HOTKEY: &str = "mod+shift+a";
const VK_ANSI_A: u32 = 0x00;
const CARBON_CMD: u32 = 1 << 8;
const CARBON_SHIFT: u32 = 1 << 9;

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ()]
    #[name = "KomaMenuTarget"]
    struct MenuTarget;

    unsafe impl NSObjectProtocol for MenuTarget {}

    impl MenuTarget {
        #[unsafe(method(openPanel:))]
        fn open_panel(&self, _sender: Option<&NSMenuItem>) {
            spawn_helper("--m0-panel");
        }

        #[unsafe(method(printFootprint:))]
        fn print_footprint(&self, _sender: Option<&NSMenuItem>) {
            log_footprint("agent");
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

    let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("koma"));
    menu.addItem(&action_item(
        mtm,
        "打开 M0 面板",
        sel!(openPanel:),
        &target,
        "",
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
        button.setToolTip(Some(&NSString::from_str("koma — 极低内存截图（M0）")));
        button.setAccessibilityLabel(Some(&NSString::from_str("koma")));
    }
    status.setMenu(Some(&menu));
    install_hotkey();

    log::info!("koma agent: menu bar item and {HOTKEY} installed");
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
fn spawn_helper(role: &str) {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            log::error!("cannot find koma's own executable: {e}");
            return;
        }
    };
    match std::process::Command::new(&exe).arg(role).spawn() {
        Ok(child) => log::info!("agent: spawned {role} helper (pid {})", child.id()),
        Err(e) => log::error!("agent: cannot spawn {role}: {e}"),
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
}

/// The action the hot key runs; a plain `fn` because the Carbon callback is
/// a C function pointer.
static ON_HOTKEY: OnceLock<fn()> = OnceLock::new();

unsafe extern "C" fn hotkey_pressed(
    _call: EventHandlerCallRef,
    _event: EventRef,
    _user_data: *mut c_void,
) -> OsStatus {
    if let Some(f) = ON_HOTKEY.get() {
        f();
    }
    EVENT_NOT_HANDLED
}

/// Registers ⌘⇧A with Carbon, and makes it spawn the capture helper.
fn install_hotkey() {
    let _ = ON_HOTKEY.set(|| spawn_helper("--m0-panel"));
    // 'KOMA'
    let signature = u32::from_be_bytes(*b"KOMA");
    let specs = [EventTypeSpec {
        event_class: EVENT_CLASS_KEYBOARD,
        event_kind: EVENT_HOT_KEY_PRESSED,
    }];
    let mut handler: EventHandlerRef = ptr::null_mut();
    let mut hotkey: EventHotKeyRef = ptr::null_mut();
    // SAFETY: Carbon's application event target and documented calls; the
    // handler is a C function with the documented signature, and the out
    // pointers are valid stack slots.
    let status = unsafe {
        let target = GetApplicationEventTarget();
        InstallEventHandler(
            target,
            Some(hotkey_pressed),
            specs.len(),
            specs.as_ptr(),
            ptr::null_mut(),
            &mut handler,
        );
        RegisterEventHotKey(
            VK_ANSI_A,
            CARBON_CMD | CARBON_SHIFT,
            EventHotKeyId { signature, id: 1 },
            target,
            0,
            &mut hotkey,
        )
    };
    if status != 0 {
        log::error!("agent: RegisterEventHotKey failed: {status}");
    }
}

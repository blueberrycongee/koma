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
    ffi::c_void,
    path::PathBuf,
    ptr,
    sync::{Mutex, OnceLock},
};

use objc2::{
    MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained, runtime::AnyObject,
    runtime::Sel, sel,
};
use objc2_app_kit::{
    NSAccessibility, NSApplication, NSApplicationActivationPolicy, NSMenu, NSMenuItem, NSStatusBar,
    NSVariableStatusItemLength,
};
use objc2_foundation::{NSObject, NSObjectProtocol, NSString, NSTimer};

/// One candidate global shortcut. WeChat's screenshot shortcut is ⌃⌘A;
/// when the system or WeChat already holds it, koma falls back in order.
struct Hotkey {
    key_code: u32,
    modifiers: u32,
    label: &'static str,
}

const VK_ANSI_A: u32 = 0x00;
const CARBON_CMD: u32 = 1 << 8;
const CARBON_SHIFT: u32 = 1 << 9;
const CARBON_OPTION: u32 = 1 << 11;
const CARBON_CONTROL: u32 = 1 << 12;

const CANDIDATES: [Hotkey; 4] = [
    Hotkey {
        key_code: VK_ANSI_A,
        modifiers: CARBON_CONTROL | CARBON_CMD,
        label: "⌃⌘A",
    },
    Hotkey {
        key_code: VK_ANSI_A,
        modifiers: CARBON_OPTION | CARBON_CMD,
        label: "⌥⌘A",
    },
    Hotkey {
        key_code: VK_ANSI_A,
        modifiers: CARBON_CONTROL | CARBON_SHIFT,
        label: "⌃⇧A",
    },
    Hotkey {
        key_code: VK_ANSI_A,
        modifiers: CARBON_CMD | CARBON_SHIFT,
        label: "⌘⇧A",
    },
];

/// The one capture helper the agent may have running. Repeated presses of
/// the shortcut must not stack overlays.
static CAPTURE: Mutex<Option<std::process::Child>> = Mutex::new(None);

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

        #[unsafe(method(printFootprint:))]
        fn print_footprint(&self, _sender: Option<&NSMenuItem>) {
            log_footprint("agent");
        }

        #[unsafe(method(reapCapture:))]
        fn reap_capture(&self, _timer: Option<&NSTimer>) {
            let mut slot = CAPTURE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(child) = slot.as_mut()
                && let Ok(Some(status)) = child.try_wait()
            {
                log::info!("agent: capture helper exited ({status})");
                *slot = None;
            }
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
            "--capture" | "--pin" | "--ocr" | "--m0-panel" | "--tcc-probe"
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

    let hotkey = install_hotkey();
    let hotkey_label = hotkey.unwrap_or("无可用快捷键");
    let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("koma"));
    menu.addItem(&action_item(
        mtm,
        &format!("截取屏幕 / Capture Screen   {hotkey_label}"),
        sel!(captureScreen:),
        &target,
        "",
    ));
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
    }
    status.setMenu(Some(&menu));
    // Reap a finished capture helper even when the user never presses the
    // shortcut again (a zombie would otherwise stay a kernel entry).
    // SAFETY: Foundation's timer constructor on the main thread; `target`
    // outlives the menu and the app's run loop.
    let _ = unsafe {
        NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
            2.0,
            &target,
            sel!(reapCapture:),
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

/// Installs the event handler and registers the first shortcut the system
/// grants. Returns the active label, or `None` when every candidate is
/// taken (the menu still starts a capture).
fn install_hotkey() -> Option<&'static str> {
    let _ = ON_HOTKEY.set(spawn_capture);
    let signature = u32::from_be_bytes(*b"KOMA");
    let specs = [EventTypeSpec {
        event_class: EVENT_CLASS_KEYBOARD,
        event_kind: EVENT_HOT_KEY_PRESSED,
    }];
    let mut handler: EventHandlerRef = ptr::null_mut();
    // SAFETY: Carbon's application event target and documented calls; the
    // handler is a C function with the documented signature, and the out
    // pointers are valid stack slots.
    unsafe {
        let target = GetApplicationEventTarget();
        let status = InstallEventHandler(
            target,
            Some(hotkey_pressed),
            specs.len(),
            specs.as_ptr(),
            ptr::null_mut(),
            &mut handler,
        );
        log::info!("agent: InstallEventHandler status {status}");
        if status != 0 {
            log::error!("agent: InstallEventHandler failed: {status}");
            return None;
        }
        for (index, candidate) in CANDIDATES.iter().enumerate() {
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
            log::info!(
                "agent: RegisterEventHotKey {} status {status}",
                candidate.label
            );
            if status == 0 {
                log::info!("agent: registered global shortcut {}", candidate.label);
                return Some(candidate.label);
            }
            log::info!(
                "agent: {} is taken (status {status}); trying the next fallback",
                candidate.label
            );
        }
    }
    log::error!("agent: no global shortcut could be registered");
    None
}

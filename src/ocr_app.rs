//! `koma --ocr <png>`: the short-lived OCR helper and its result panel.
//!
//! The capture helper crops the selection, writes it to a temp PNG, spawns
//! this helper and exits — so the 40 MiB frozen screen frame and the
//! overlay are gone before the user reads a single recognised word. This
//! process decodes the crop, runs Vision on a background thread, deletes
//! the temp file and shows a compact NSH panel with the text in a native
//! `NSTextView` (selectable, scrollable, copyable) and the character count.
//! Closing the panel exits the process.

use std::{
    path::PathBuf,
    sync::{Mutex, OnceLock, mpsc},
    time::Duration,
};

use nsh_base::button;
use nsh_core::{
    desktop::{WindowAttributes, WindowKind},
    element::desktop::{open_window, quit, window},
    prelude::*,
};
use nsh_platform_macos::{
    ActivationPolicy, AppOptions, AppSource, ComponentContext, Components, NativeComponent, Root,
    objc2::{MainThreadMarker, MainThreadOnly, rc::Retained},
    objc2_app_kit::{
        NSAutoresizingMaskOptions, NSBorderType, NSColor, NSEvent, NSEventMask, NSFont,
        NSScrollView, NSTextView, NSView,
    },
    objc2_foundation::{NSPoint, NSRect, NSSize, NSString},
};
use objc2_core_foundation::CFURL;
use objc2_core_graphics::CGImage;
use objc2_image_io::CGImageSource;

use crate::ocr;

/// The native text view's component name.
const TEXT_NAME: &str = "koma-ocr-text";
const PANEL: &str = "koma-ocr";
/// The panel's size in points.
const PANEL_SIZE: (f32, f32) = (520.0, 400.0);

/// The result, shared with the engine thread through a `static` (the NSH
/// engine renders on its own thread; `Ocr` is plain `Send` data).
static RESULT: OnceLock<ocr::Ocr> = OnceLock::new();
/// The recognised text, for the pasteboard actions.
static TEXT: Mutex<String> = Mutex::new(String::new());
/// The host-channel events that reach the panel from AppKit's main thread:
/// a copy landed (the keyboard monitor has no engine thread of its own),
/// and Escape asked to dismiss the panel. The host channel is the
/// documented bridge that any thread may post to.
const COPIED_EVENT: &str = "koma-ocr-copied";
const CLOSE_EVENT: &str = "koma-ocr-close";
const COPIED_SECONDS: u64 = 650;
/// Set once the app's host channel exists, posts an event from any thread.
static HOST_SEND: OnceLock<Box<dyn Fn(&str) + Send + Sync>> = OnceLock::new();

fn host_event(name: &str) {
    if let Some(send) = HOST_SEND.get() {
        send(name);
    }
}

/// Starts `koma --ocr <path>` for an already-written PNG.
pub fn spawn(path: &std::path::Path) -> std::io::Result<std::process::Child> {
    let exe = std::env::current_exe()?;
    std::process::Command::new(exe)
        .arg("--ocr")
        .arg(path)
        .spawn()
}

/// Writes `image` to a temp PNG and starts the OCR helper on it.
pub fn spawn_for_image(image: &CGImage, tag: &str) -> std::io::Result<std::process::Child> {
    let dir = std::env::temp_dir().join("koma-ocr");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{tag}-{}.png", std::process::id()));
    crate::output::write_png(image, &path).map_err(std::io::Error::other)?;
    spawn(&path)
}

/// Reads and removes the hand-off file, then recognises its text. Runs on a
/// background thread (ImageIO and Vision are both thread-safe).
fn recognise_file(path: &std::path::Path) -> Result<ocr::Ocr, String> {
    let url = CFURL::from_file_path(path).ok_or_else(|| format!("bad path {}", path.display()))?;
    // SAFETY: ImageIO's documented one-shot decode of a file URL; the
    // source is dropped before the recognition starts.
    let image = unsafe {
        let source = CGImageSource::with_url(&url, None)
            .ok_or_else(|| format!("cannot read {}", path.display()))?;
        source
            .image_at_index(0, None)
            .ok_or_else(|| format!("cannot decode {}", path.display()))?
    };
    // Vision reads the image before the hand-off file is removed: ImageIO
    // decodes lazily, so unlinking first would leave an undrawable image.
    let result = ocr::recognize(&image);
    drop(image);
    let _ = std::fs::remove_file(path);
    result
}

/// Runs the OCR helper. Must be called on the main thread.
pub fn run_ocr(path: Option<PathBuf>) -> std::process::ExitCode {
    let started = std::time::Instant::now();
    let Some(path) = path else {
        log::error!("ocr: --ocr needs an image path");
        return std::process::ExitCode::FAILURE;
    };
    let selftest = std::env::args().any(|a| a == "--selftest");
    // Decode + recognise on a background thread: Vision must never block
    // the main thread, and the crop is decoded off it as well.
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("koma-ocr".into())
        .spawn(move || {
            let _ = tx.send(recognise_file(&path));
        })
        .ok();
    let result = match rx.recv_timeout(Duration::from_secs(30)) {
        Ok(Ok(result)) => result,
        Ok(Err(e)) => {
            log::error!("ocr: {e}");
            if selftest {
                return std::process::ExitCode::FAILURE;
            }
            ocr::Ocr {
                text: String::new(),
                lines: Vec::new(),
                elapsed_ms: 0.0,
                empty: true,
            }
        }
        Err(_) => {
            log::error!("ocr: Vision did not answer within 30 s");
            return std::process::ExitCode::FAILURE;
        }
    };
    log::info!(
        "ocr: {} chars, {} line(s), Vision {:.0} ms, helper ready in {:.0} ms",
        result.char_count(),
        result.lines.len(),
        result.elapsed_ms,
        started.elapsed().as_secs_f64() * 1000.0
    );
    if result.text.trim().is_empty() {
        log::info!("ocr: 未识别到文字");
    } else {
        for line in &result.lines {
            log::debug!("ocr: {:.2} {}", line.confidence, line.text);
        }
    }
    if selftest {
        // The memory script's mode: no window, no NSH, just the numbers.
        return std::process::ExitCode::SUCCESS;
    }

    *TEXT.lock().unwrap_or_else(|p| p.into_inner()) = result.text.clone();
    let _ = RESULT.set(result);
    install_keys();

    let components = Components::default();
    components.register(
        TEXT_NAME,
        std::rc::Rc::new(|_context: ComponentContext| {
            Box::new(OcrTextView::new()) as Box<dyn NativeComponent>
        }),
    );
    let options = AppOptions {
        app_id: "com.blueberrycongee.koma".to_owned(),
        title: "识别文字".to_owned(),
        size: (1, 1),
        activation_policy: ActivationPolicy::Accessory,
        // The result panel is a pale frosted card, like the capture toolbar.
        appearance: Appearance::Light,
        components,
        ..AppOptions::default()
    };
    // Any thread may post to the host channel; the panel listens on the
    // engine thread and flips its copy button to "已复制".
    let host = options.host.clone();
    let _ = HOST_SEND.set(Box::new(move |name| {
        if let Err(e) = host.send(name.to_owned(), Default::default()) {
            log::debug!("ocr: {name} unavailable: {e}");
        }
    }));
    nsh_platform_macos::run_app(AppSource::Rust(Root::of::<OcrApp>()), options)
}

#[component]
fn OcrApp() -> impl IntoElement {
    effect(open_panel);
    view()
}

fn open_panel() {
    let result = RESULT.get();
    let empty = result.map(|r| r.text.trim().is_empty()).unwrap_or(true);
    // The count is the only subtitle worth showing: recognition time and
    // the engine's name are implementation details to the reader.
    let summary = result.map(|r| format!("共 {} 字", r.char_count()));
    let mut attributes = WindowAttributes::default();
    attributes.frame = Some(nsh_core::desktop::WindowFrameStyle::None);
    // A result panel is something the user may want to move aside to
    // compare against the picture it came from.
    attributes.movable = Some(true);
    attributes.resizable = Some(false);
    attributes.close_on_escape = Some(true);
    attributes.shadow = Some(true);
    // A rounded card: the window itself must be see-through so only the
    // card and its shadow show.
    attributes.transparent = Some(true);
    attributes.backdrop = Some(nsh_core::desktop::Backdrop::None);
    let opened = open_window(
        window()
            .id(PANEL)
            .kind(WindowKind::Panel)
            .title("识别文字")
            .default_size(Size::new(Points(PANEL_SIZE.0), Points(PANEL_SIZE.1)))
            .attributes(attributes)
            .on_open_change(|change| {
                log::info!("ocr: panel open change: {change:?}");
                if !change.open {
                    log::info!("ocr: panel closed; quitting");
                    quit();
                }
            })
            .content(move || {
                // "已复制" is the panel's own state; the host event also
                // reaches it from the ⌘C monitor on AppKit's main thread.
                let copied = signal(false);
                // The monitor sees Escape before AppKit's responder chain:
                // the read-only text view otherwise swallows it.
                on_host_event(CLOSE_EVENT, move |_| quit());
                if !empty {
                    let token = signal(0u32);
                    on_host_event(COPIED_EVENT, move |_| {
                        copied.set(true);
                        let now = token.get().wrapping_add(1);
                        token.set(now);
                        set_timeout(Duration::from_millis(COPIED_SECONDS), move || {
                            if token.get() == now {
                                copied.set(false);
                            }
                        });
                    });
                }
                let mut body = view()
                    .flex_1()
                    .w_full()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(rgba(0x00000014))
                    .bg(rgba(0xFFFFFFFF))
                    .overflow_hidden();
                if empty {
                    body = body.items_center().justify_center().child(
                        text("未识别到文字")
                            .text_size(px(13.0))
                            .text_color(rgba(0x6E6E73FF)),
                    );
                } else {
                    body = body.child(native(TEXT_NAME).w_full().h_full());
                }
                let mut header = view().flex_row().items_center().gap_3().child(
                    text("识别文字")
                        .text_size(px(15.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgba(0x1D1D1FFF)),
                );
                if !empty && let Some(summary) = summary.clone() {
                    header = header.child(
                        text(summary)
                            .text_size(px(11.0))
                            .text_color(rgba(0x6E6E73FF)),
                    );
                }
                // An empty result has one way out only: two "close"
                // buttons side by side read as a bug, not a choice.
                let mut actions = view().flex_row().items_center().justify_end().gap_2();
                if !empty {
                    actions = actions.child(copy_button(copied));
                }
                actions = actions.child(quiet_button("关闭", || quit()));
                view()
                    .flex_col()
                    .flex_1()
                    .gap_3()
                    .p_4()
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(rgba(0x00000018))
                    .bg(rgba(0xF8F9FBF2))
                    .macos_backdrop(capsule_backdrop())
                    // A borderless card has no title bar to grab; the card
                    // itself is the drag handle (buttons and the native
                    // text view keep their own presses).
                    .window_drag(true)
                    .child(header)
                    .child(body)
                    .child(actions)
            }),
    );
    if opened.is_none() {
        log::warn!("ocr: the panel did not open; quitting");
        quit();
    }
}

fn copy_all() {
    let text = TEXT.lock().unwrap_or_else(|p| p.into_inner()).clone();
    if text.is_empty() {
        return;
    }
    // The pasteboard is AppKit: hop to the main thread.
    dispatch2::DispatchQueue::main().exec_async(move || match crate::output::copy_text(&text) {
        Ok(()) => {
            log::info!("ocr: copied {} chars", text.chars().count());
            host_event(COPIED_EVENT);
        }
        Err(e) => log::warn!("ocr: copy failed: {e}"),
    });
}

/// The panel's frosted body: the popover material, blending what the
/// transparent window lets through.
fn capsule_backdrop() -> MacOsBackdrop {
    let mut backdrop = MacOsBackdrop::default();
    backdrop.material = MacOsBackdropMaterial::Popover;
    backdrop.blending = MacOsBackdropBlending::BehindWindow;
    backdrop.state = MacOsBackdropState::Active;
    backdrop
}

/// The primary action: a solid system-blue capsule that turns green for
/// a moment once the text is on the clipboard.
fn copy_button(copied: Signal<bool>) -> impl IntoElement {
    button()
        .px_3()
        .py_1()
        .rounded(px(13.0))
        .bg(move || {
            if copied.get() {
                rgba(0x07C1601A)
            } else {
                rgba(0x007AFFFF)
            }
        })
        .hover(|style| style.brightness(0.98))
        .active(|style| style.brightness(0.92))
        .on_press(copy_all)
        .child(
            text(move || {
                if copied.get() {
                    "已复制".to_owned()
                } else {
                    "复制全部".to_owned()
                }
            })
            .text_size(px(12.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(move || {
                if copied.get() {
                    rgba(0x07C160FF)
                } else {
                    rgba(0xFFFFFFFF)
                }
            }),
        )
}

/// The quiet dismissal: a pale grey capsule, never competing with the
/// primary action.
fn quiet_button(label: &'static str, action: impl Fn() + 'static) -> impl IntoElement {
    button()
        .px_3()
        .py_1()
        .rounded(px(13.0))
        .bg(rgba(0xF2F2F7FF))
        .hover(|style| style.brightness(0.97))
        .active(|style| style.brightness(0.92))
        .on_press(action)
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgba(0x1D1D1FFF)),
        )
}

/// ⌘C copies the whole text; Esc asks the panel to close through the host
/// channel (the read-only text view would otherwise swallow the key). The
/// panel is koma's only window, so a local monitor is enough.
fn install_keys() {
    use block2::RcBlock;
    use std::{cell::RefCell, ptr::NonNull};
    thread_local! {
        static MONITOR: RefCell<Option<Retained<nsh_platform_macos::objc2::runtime::AnyObject>>> =
            const { RefCell::new(None) };
    }
    let block = RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
        // SAFETY: the monitor hands us a live event for the call.
        let event = unsafe { event.as_ref() };
        let flags = event.modifierFlags();
        let cmd = flags.contains(nsh_platform_macos::objc2_app_kit::NSEventModifierFlags::Command);
        // Esc closes the panel from anywhere, including while the native
        // text view is the first responder (it is read-only, so the key has
        // no other job here).
        if event.keyCode() == 53 {
            host_event(CLOSE_EVENT);
            return std::ptr::null_mut();
        }
        if cmd && event.keyCode() == 8 {
            // The same path as the button, so ⌘C lights the same feedback.
            copy_all();
            return std::ptr::null_mut();
        }
        event as *const NSEvent as *mut NSEvent
    });
    // SAFETY: AppKit's documented local monitor; the block runs on the main
    // thread and returns a valid event (or null to consume it).
    let monitor = unsafe {
        NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &block)
    };
    MONITOR.with(|slot| *slot.borrow_mut() = monitor);
}

/// A selectable, scrollable native text view for the recognised text.
struct OcrTextView {
    scroll: Retained<NSScrollView>,
    text: Retained<NSTextView>,
}

impl OcrTextView {
    fn new() -> OcrTextView {
        let mtm = MainThreadMarker::new().expect("a native component is made on the main thread");
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(480.0, 260.0));
        let scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), frame);
        scroll.setHasVerticalScroller(true);
        scroll.setHasHorizontalScroller(false);
        scroll.setBorderType(NSBorderType::NoBorder);
        scroll.setDrawsBackground(true);
        scroll.setBackgroundColor(&NSColor::textBackgroundColor());
        scroll.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        let text = NSTextView::initWithFrame(NSTextView::alloc(mtm), frame);
        text.setEditable(false);
        text.setSelectable(true);
        text.setRichText(false);
        text.setImportsGraphics(false);
        text.setUsesFontPanel(false);
        text.setFont(Some(&NSFont::systemFontOfSize(13.0)));
        text.setTextColor(Some(&NSColor::textColor()));
        text.setBackgroundColor(&NSColor::textBackgroundColor());
        text.setVerticallyResizable(true);
        text.setHorizontallyResizable(false);
        text.setTextContainerInset(NSSize::new(10.0, 10.0));
        text.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
        // SAFETY: AppKit's documented accessor on a text view we own.
        if let Some(container) = unsafe { text.textContainer() } {
            container.setWidthTracksTextView(true);
        }
        let content = RESULT
            .get()
            .map(|r| r.text.clone())
            .unwrap_or_else(|| "未识别到文字".to_owned());
        text.setString(&NSString::from_str(&content));
        scroll.setDocumentView(Some(&text));
        OcrTextView { scroll, text }
    }
}

impl NativeComponent for OcrTextView {
    fn view(&self) -> Retained<NSView> {
        Retained::into_super(self.scroll.clone())
    }

    fn set_prop(&mut self, _name: &str, _value: Option<&nsh_core::JsonValue>) {}
}

impl Drop for OcrTextView {
    fn drop(&mut self) {
        // Dropping the text view releases the recognised string with the
        // panel; the process exits right after.
        let _ = &self.text;
        log::info!("ocr: result text view dropped");
    }
}

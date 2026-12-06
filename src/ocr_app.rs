//! `koma --ocr <png>`: the short-lived OCR helper and its result panel.
//!
//! The capture helper crops the selection, writes it to a temp PNG, spawns
//! this helper and exits — so the 40 MiB frozen screen frame and the
//! overlay are gone before the user reads a single recognised word. This
//! process decodes the crop, runs Vision on a background thread, deletes
//! the temp file and shows a compact NSH panel with the text in a native
//! `NSTextView` (selectable, scrollable, copyable) and the character count.
//! The card is only as tall as the text needs: a few lines make a small
//! Quick Look–like card, a long result grows to a scrollable reading card.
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
    objc2::{AnyThread, MainThreadMarker, MainThreadOnly, rc::Retained, runtime::AnyObject},
    objc2_app_kit::{
        NSAutoresizingMaskOptions, NSBorderType, NSColor, NSEvent, NSEventMask, NSFont,
        NSFontAttributeName, NSForegroundColorAttributeName, NSLayoutManager,
        NSMutableParagraphStyle, NSParagraphStyleAttributeName, NSScrollView, NSScrollerStyle,
        NSTextContainer, NSTextStorage, NSTextView, NSView,
    },
    objc2_foundation::{NSAttributedString, NSDictionary, NSPoint, NSRect, NSSize, NSString},
};
use objc2_core_foundation::CFURL;
use objc2_core_graphics::CGImage;
use objc2_image_io::CGImageSource;

use crate::ocr;

/// The native text view's component name.
const TEXT_NAME: &str = "koma-ocr-text";
const PANEL: &str = "koma-ocr";

/// The card's geometry, in points. The width is fixed; the height follows
/// the recognised text (see [`panel_height`]).
const PANEL_WIDTH: f32 = 440.0;
const HEADER_H: f32 = 42.0;
const FOOTER_H: f32 = 46.0;
/// The breathing room around the white reading card: 12 pt above, 12 pt
/// below, and 8 pt under the action bar.
const BODY_TOP_GAP: f32 = 12.0;
const BODY_BOTTOM_GAP: f32 = 12.0;
const PANEL_BOTTOM_GAP: f32 = 8.0;
/// The panel never shrinks below a small card or grows past a tall one.
const MIN_PANEL_H: f32 = 200.0;
const MAX_PANEL_H: f32 = 460.0;
/// The reading card: about 26 Chinese-equivalent characters per visual
/// line, 22.5 pt per line, two 12 pt insets and 6 pt of breathing room.
const CHARS_PER_LINE: f32 = 26.0;
const TEXT_LINE_H: f32 = 22.5;
const TEXT_BASE_H: f32 = 30.0;
const MIN_TEXT_H: f32 = 84.0;
const MAX_TEXT_H: f32 = 340.0;
/// The card's hairline and rounded edge shave a few points off the native
/// view NSH lays out; the measured scroll view is 412 × (card − 4) pt.
const CARD_CHROME: f32 = 4.0;
const TEXT_INSET_X: f32 = 14.0;
const TEXT_INSET_Y: f32 = 12.0;
/// The text view's width with its scroller hidden, and the text container
/// width inside its two insets (412 − 28 = 384).
const TEXT_VIEW_WIDTH: f32 = PANEL_WIDTH - 2.0 * 12.0 - CARD_CHROME;
const TEXT_CONTENT_WIDTH: f32 = TEXT_VIEW_WIDTH - 2.0 * TEXT_INSET_X;

/// The result, shared with the engine thread through a `static` (the NSH
/// engine renders on its own thread; `Ocr` is plain `Send` data).
static RESULT: OnceLock<ocr::Ocr> = OnceLock::new();
/// The measured card height, taken once on the main thread with the same
/// TextKit stack the panel uses. Falls back to [`panel_height`] if absent.
static CARD_HEIGHT: OnceLock<f32> = OnceLock::new();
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

/// The visual lines a result needs at [`PANEL_WIDTH`]: explicit newlines
/// always break, and each segment wraps at about 26 Chinese-equivalent
/// characters (ASCII counts 0.55, everything else 1.0).
pub fn visual_lines(text: &str) -> usize {
    if text.trim().is_empty() {
        return 0;
    }
    text.split('\n')
        .map(|line| {
            let width: f32 = line
                .chars()
                .map(|c| if c.is_ascii() { 0.55 } else { 1.0 })
                .sum();
            (width / CHARS_PER_LINE).ceil().max(1.0) as usize
        })
        .sum()
}

/// The reading card's target height: every visual line gets 22.5 pt, plus
/// two insets, clamped so an empty result still has a comfortable card and
/// a long one starts scrolling instead of growing without bound.
pub fn text_area_height(text: &str) -> f32 {
    (visual_lines(text) as f32 * TEXT_LINE_H + TEXT_BASE_H).clamp(MIN_TEXT_H, MAX_TEXT_H)
}

/// Everything around the reading card: the header, both gaps, the bottom
/// breathing room, and the action bar.
fn panel_chrome() -> f32 {
    HEADER_H + BODY_TOP_GAP + BODY_BOTTOM_GAP + PANEL_BOTTOM_GAP + FOOTER_H
}

/// The window height for `text`: the card plus its chrome, clamped to
/// `MIN_PANEL_H..=MAX_PANEL_H`. An empty result is the smallest card.
pub fn panel_height(text: &str) -> f32 {
    if text.trim().is_empty() {
        return MIN_PANEL_H;
    }
    (panel_chrome() + text_area_height(text)).clamp(MIN_PANEL_H, MAX_PANEL_H)
}

/// The exact height TextKit will use for `text` at the card's content
/// width, before the card's maximum: the layout manager runs the same
/// attributed string the native view shows, so the window is never taller
/// than its words.
fn laid_out_text_height(text: &str) -> f32 {
    if text.trim().is_empty() {
        return MIN_TEXT_H;
    }
    let storage = NSTextStorage::new();
    storage.setAttributedString(&styled_text(text));
    let layout = NSLayoutManager::new();
    storage.addLayoutManager(&layout);
    let container = NSTextContainer::initWithSize(
        NSTextContainer::alloc(),
        NSSize::new(TEXT_CONTENT_WIDTH as f64, f64::MAX),
    );
    container.setLineFragmentPadding(0.0);
    container.setWidthTracksTextView(false);
    layout.addTextContainer(&container);
    layout.ensureLayoutForTextContainer(&container);
    let used = layout.usedRectForTextContainer(&container);
    used.size.height as f32 + 2.0 * TEXT_INSET_Y
}

/// The reading card's height: TextKit's real layout, clamped so a long
/// result scrolls instead of turning the panel into a column.
fn measured_text_height(text: &str) -> f32 {
    laid_out_text_height(text).clamp(MIN_TEXT_H, MAX_TEXT_H)
}

/// [`panel_height`], but using TextKit's real line breaks. The heuristic is
/// the fallback (and what the unit tests pin); this is what the window gets,
/// so hard OCR line breaks and ragged last lines never leave a white void.
fn measured_panel_height(text: &str) -> f32 {
    if text.trim().is_empty() {
        return MIN_PANEL_H;
    }
    (panel_chrome() + CARD_CHROME + measured_text_height(text)).clamp(MIN_PANEL_H, MAX_PANEL_H)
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
    let height = measured_panel_height(&result.text);
    let _ = CARD_HEIGHT.set(height);
    log::info!(
        "ocr: card {} × {:.0} pt (heuristic {:.0} pt)",
        PANEL_WIDTH,
        height,
        panel_height(&result.text)
    );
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
    let text = result.map(|r| r.text.as_str()).unwrap_or("");
    // The count is the only subtitle worth showing: recognition time and
    // the engine's name are implementation details to the reader.
    let summary = result.map(|r| format!("{} 字", r.char_count()));
    let height = CARD_HEIGHT
        .get()
        .copied()
        .unwrap_or_else(|| panel_height(text));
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
            .default_size(Size::new(Points(PANEL_WIDTH), Points(height)))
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

                let header = header(summary.clone(), empty);
                let body = reading_card(empty);
                let footer = action_bar(empty, copied);

                view()
                    .flex_col()
                    .flex_1()
                    .w_full()
                    .rounded(px(12.0))
                    // A soft frosted shell, a hairline edge: the same pale
                    // card language as the capture toolbar and settings.
                    .border_1()
                    .border_color(rgba(0x00000016))
                    .bg(rgba(0xF8F9FBF5))
                    .macos_backdrop(capsule_backdrop())
                    .child(header)
                    .child(body)
                    .child(footer)
                    // The window is a card, not a sheet with a title bar;
                    // a little air under the action bar keeps the shadow
                    // from feeling clipped.
                    .child(view().w_full().h(px(PANEL_BOTTOM_GAP)))
            }),
    );
    if opened.is_none() {
        log::warn!("ocr: the panel did not open; quitting");
        quit();
    }
}

/// The header: the title and its quiet count on the left, a light circular
/// close button on the right. The whole row drags the borderless window.
fn header(summary: Option<String>, empty: bool) -> impl IntoElement {
    let mut title = view().flex_row().items_center().gap(px(8.0)).child(
        text("识别文字")
            .text_size(px(13.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(rgba(0x1D1D1FFF)),
    );
    if !empty && let Some(summary) = summary {
        title = title.child(
            text(summary)
                .text_size(px(11.5))
                .text_color(rgba(0x8E8E93FF)),
        );
    }
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .h(px(HEADER_H))
        .px(px(16.0))
        // A borderless card has no title bar to grab; the header is the
        // drag handle (the close button keeps its own presses).
        .window_drag(true)
        .child(title)
        .child(close_button())
}

/// A 24 × 24 light-dismiss button: transparent until hovered, then a pale
/// grey circle with a darker ×. It reads as an accessory, not an action.
fn close_button() -> impl IntoElement {
    let hovered = signal(false);
    button()
        .w(px(24.0))
        .h(px(24.0))
        .rounded(px(12.0))
        .items_center()
        .justify_center()
        .role(AccessibilityRole::Button)
        .accessibility_label("关闭")
        .bg(move || {
            if hovered.get() {
                rgba(0x0000000F)
            } else {
                rgba(0x00000000)
            }
        })
        .on_mouse_enter(move |_: &MouseEvent| hovered.set(true))
        .on_mouse_leave(move |_: &MouseEvent| hovered.set(false))
        .on_press(quit)
        .child(text("×").text_size(px(16.0)).text_color(move || {
            if hovered.get() {
                rgba(0x1D1D1FFF)
            } else {
                rgba(0x8E8E93FF)
            }
        }))
}

/// The white reading card, inset 12 pt from the shell's sides. A long text
/// scrolls inside it; a short one leaves no dead space below.
fn reading_card(empty: bool) -> impl IntoElement {
    let mut card = view()
        .w_full()
        .h_full()
        .rounded(px(9.0))
        .border_1()
        .border_color(rgba(0x0000000D))
        .bg(rgba(0xFFFFFFFF))
        .overflow_hidden();
    if empty {
        card = card.items_center().justify_center().child(
            text("未识别到文字")
                .text_size(px(13.0))
                .text_color(rgba(0x8E8E93FF)),
        );
    } else {
        card = card.child(native(TEXT_NAME).w_full().h_full());
    }
    view()
        .w_full()
        .flex_1()
        .mt(px(BODY_TOP_GAP))
        .mb(px(BODY_BOTTOM_GAP))
        .px(px(12.0))
        .child(card)
}

/// The action bar: a quiet instruction on the left and exactly one primary
/// action on the right (or one subdued close button for an empty result).
fn action_bar(empty: bool, copied: Signal<bool>) -> impl IntoElement {
    let mut bar = view()
        .flex_row()
        .items_center()
        .w_full()
        .h(px(FOOTER_H))
        .px(px(16.0));
    if !empty {
        bar = bar.child(
            text("可划选部分文字")
                .text_size(px(11.5))
                .text_color(rgba(0x8E8E93FF)),
        );
    }
    // A spacer keeps the action at the trailing edge whether or not the
    // hint is there.
    bar.child(view().flex_1()).child(if empty {
        quiet_button("关闭", quit).into_element()
    } else {
        copy_button(copied).into_element()
    })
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

/// The primary action: a crisp macOS rectangular button (not a capsule)
/// that turns green for a moment once the text is on the clipboard.
fn copy_button(copied: Signal<bool>) -> impl IntoElement {
    button()
        .h(px(28.0))
        .px(px(14.0))
        .rounded(px(7.0))
        .items_center()
        .justify_center()
        .bg(move || {
            if copied.get() {
                rgba(0x07C1601A)
            } else {
                rgba(0x007AFFFF)
            }
        })
        .hover(|style| style.brightness(0.97))
        .active(|style| style.brightness(0.92))
        .on_press(copy_all)
        .child(
            text(move || {
                if copied.get() {
                    "✓ 已复制".to_owned()
                } else {
                    "复制全部".to_owned()
                }
            })
            .text_size(px(12.5))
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

/// The quiet dismissal for an empty result: a pale grey rectangle, never
/// competing with a primary action.
fn quiet_button(label: &'static str, action: impl Fn() + 'static) -> impl IntoElement {
    button()
        .h(px(28.0))
        .px(px(14.0))
        .rounded(px(7.0))
        .items_center()
        .justify_center()
        .bg(rgba(0x0000000A))
        .hover(|style| style.brightness(0.97))
        .active(|style| style.brightness(0.92))
        .on_press(action)
        .child(
            text(label)
                .text_size(px(12.5))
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

/// The recognised text as one attributed string: SF Pro / PingFang SC at
/// 13.5 pt, deep charcoal instead of black, and a 5.5 pt paragraph gap so
/// Chinese and Latin lines both breathe.
fn styled_text(content: &str) -> Retained<NSAttributedString> {
    let paragraph = NSMutableParagraphStyle::new();
    paragraph.setLineSpacing(5.5);
    let font = NSFont::systemFontOfSize(13.5);
    let ink = NSColor::colorWithSRGBRed_green_blue_alpha(0.114, 0.114, 0.122, 1.0);
    // SAFETY: the three attribute-name statics are immutable AppKit
    // constants, and font, colour and paragraph style are their documented
    // value types.
    let keys = unsafe {
        [
            NSFontAttributeName,
            NSForegroundColorAttributeName,
            NSParagraphStyleAttributeName,
        ]
    };
    let values: [&AnyObject; 3] = [&font, &ink, &paragraph];
    let attributes = NSDictionary::from_slices(&keys, &values);
    unsafe { NSAttributedString::new_with_attributes(&NSString::from_str(content), &attributes) }
}

/// A selectable, scrollable native text view for the recognised text.
struct OcrTextView {
    scroll: Retained<NSScrollView>,
    text: Retained<NSTextView>,
}

impl OcrTextView {
    fn new() -> OcrTextView {
        let mtm = MainThreadMarker::new().expect("a native component is made on the main thread");
        // The content string is fixed for this panel; lay it out before
        // the views exist so their widths and heights agree exactly.
        let content = RESULT
            .get()
            .map(|r| r.text.clone())
            .unwrap_or_else(|| "未识别到文字".to_owned());
        let laid_out = laid_out_text_height(&content);
        // At the panel's 460 pt ceiling the card is 340 pt tall and its
        // native scroll view 336 pt: cap the document to what the card can
        // really show, and let the overlay scroller cover the overflow.
        let card_inner = measured_panel_height(&content) - panel_chrome() - CARD_CHROME;
        let content_height = laid_out.min(card_inner).clamp(MIN_TEXT_H, MAX_TEXT_H);
        let scrolling = laid_out > card_inner;
        let frame = NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(TEXT_VIEW_WIDTH as f64, content_height as f64),
        );
        let scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), frame);
        // A result that fits gets no scroller at all: nothing to reserve,
        // nothing to hide. Only the clamped long text scrolls.
        scroll.setHasVerticalScroller(scrolling);
        scroll.setHasHorizontalScroller(false);
        // Overlay scrollers float over the text and vanish completely when
        // everything fits: no permanent, coarse grey trough.
        scroll.setScrollerStyle(NSScrollerStyle::Overlay);
        scroll.setAutohidesScrollers(true);
        scroll.setBorderType(NSBorderType::NoBorder);
        scroll.setDrawsBackground(false);
        scroll.setBackgroundColor(&NSColor::clearColor());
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
        text.setFont(Some(&NSFont::systemFontOfSize(13.5)));
        text.setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
            0.114, 0.114, 0.122, 1.0,
        )));
        text.setDrawsBackground(false);
        text.setBackgroundColor(&NSColor::clearColor());
        text.setVerticallyResizable(true);
        text.setHorizontallyResizable(false);
        text.setMinSize(NSSize::new(0.0, content_height as f64));
        text.setMaxSize(NSSize::new(f64::MAX, f64::MAX));
        text.setTextContainerInset(NSSize::new(TEXT_INSET_X as f64, TEXT_INSET_Y as f64));
        text.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
        let paragraph = NSMutableParagraphStyle::new();
        paragraph.setLineSpacing(5.5);
        text.setDefaultParagraphStyle(Some(&paragraph));
        // SAFETY: setting the storage of a text view we own from the main
        // thread is AppKit's documented path; the attributed string is
        // immutable.
        if let Some(storage) = unsafe { text.textStorage() } {
            storage.setAttributedString(&styled_text(&content));
        } else {
            text.setString(&NSString::from_str(&content));
        }
        scroll.setDocumentView(Some(&text));
        // SAFETY: AppKit's documented accessor on a text view we own.
        // Configure the container after installing the document view:
        // that is when AppKit finalizes the clip view's geometry.
        if let Some(container) = unsafe { text.textContainer() } {
            container.setWidthTracksTextView(true);
            // The inset alone should be the text's margin: no extra 5 pt
            // line-fragment padding hiding inside it.
            container.setLineFragmentPadding(0.0);
            log::info!(
                "ocr: text container padding {:.1} pt, width {:.1} pt, scrolling {}",
                container.lineFragmentPadding(),
                container.size().width,
                scrolling
            );
        }
        // Re-assert the overlay style after the document view exists: a
        // scroll view may otherwise fall back to the system's legacy style
        // and keep a 17 pt scroller trough reserved.
        scroll.setScrollerStyle(NSScrollerStyle::Overlay);
        scroll.setAutohidesScrollers(true);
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The four-line mixed Chinese/English paragraph from the panel's QA
    /// image: about four visual lines at the card's width.
    const SHORT: &str = "代码在 gcr.rs，开的是高精度档（Accurate）+ 语言纠错 + 自动语种检测，优先 zh-Hans / zh-Hant / en-US，平时热调用 ~300ms 出结果，且跑在独立短命进程里，关窗就把模型百来 MB 内存彻底还给系统。";

    #[test]
    fn empty_text_is_the_compact_card() {
        assert_eq!(visual_lines(""), 0);
        assert_eq!(panel_height(""), MIN_PANEL_H);
        assert_eq!(panel_height("   \n  "), MIN_PANEL_H);
    }

    #[test]
    fn four_line_result_fits_a_compact_card() {
        assert_eq!(visual_lines(SHORT), 4);
        let height = panel_height(SHORT);
        assert!(
            (225.0..=240.0).contains(&height),
            "four lines should make a compact card, got {height}"
        );
    }

    #[test]
    fn a_long_result_clamps_to_the_tallest_card() {
        let text = (0..30)
            .map(|line| {
                format!("第 {line} 行：这是一段足够长的识别文字，用来验证窗口不会无限长高。")
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(visual_lines(&text) >= 30);
        assert_eq!(panel_height(&text), MAX_PANEL_H);
        assert_eq!(text_area_height(&text), MAX_TEXT_H);
    }

    #[test]
    fn short_text_keeps_the_reading_card_comfortable() {
        assert_eq!(visual_lines("你好"), 1);
        // One line is still taller than the minimum card.
        assert_eq!(text_area_height("你好"), MIN_TEXT_H);
        assert_eq!(
            panel_height("你好"),
            HEADER_H + BODY_TOP_GAP + BODY_BOTTOM_GAP + PANEL_BOTTOM_GAP + FOOTER_H + MIN_TEXT_H
        );
    }

    #[test]
    fn wrapping_counts_ascii_narrower_than_cjk() {
        // 26 Chinese characters exactly fill one line.
        assert_eq!(visual_lines(&"字".repeat(26)), 1);
        assert_eq!(visual_lines(&"字".repeat(27)), 2);
        // 47 ASCII characters are about 26 Chinese-equivalent cells.
        assert_eq!(visual_lines(&"a".repeat(47)), 1);
        assert_eq!(visual_lines(&"a".repeat(48)), 2);
        // Explicit newlines always count, even for empty rows.
        assert_eq!(visual_lines("a\n\nb"), 3);
    }
}

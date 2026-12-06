//! `koma --ocr <png>`: the short-lived OCR helper and its result panel.
//!
//! The capture helper crops the selection, writes it to a temp PNG, spawns
//! this helper and exits — so the 40 MiB frozen screen frame and the
//! overlay are gone before the user reads a single recognised word. This
//! process decodes the crop, runs Vision on a background thread, deletes
//! the temp file and shows a compact NSH panel: a drag strip, then a white
//! code block whose bar carries the character count and a Copy button over
//! a native, selectable `NSTextView`. The block is only as tall as the text
//! needs — a few lines make a tight card, a long result stops at 440 pt and
//! scrolls — and closing the panel exits the process.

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
/// The drag strip: the title on the left, the close button on the right.
const HEADER_H: f32 = 38.0;
const HEADER_PX: f32 = 14.0;
/// The code block's own top bar: the count on the left, Copy on the right.
const CODE_BAR_H: f32 = 30.0;
/// Air above and below the code block, inside the shell.
const CARD_GAP: f32 = 12.0;
/// The shell's and the card's hairlines. NSH lays borders out inside a
/// box (CSS border-box), so each pair costs two points of the height the
/// native text view really gets.
const HAIRLINE: f32 = 1.0;
/// Everything a non-empty panel spends outside the text area: the header,
/// both gaps, the shell's and the card's hairlines, and the code block's
/// bar (38 + 12 + 12 + 2 + 2 + 30 = 96 pt).
const BODY_CHROME: f32 = HEADER_H + 2.0 * CARD_GAP + 4.0 * HAIRLINE + CODE_BAR_H;
/// The same without the code block's bar: the empty card's chrome (66 pt).
const EMPTY_BODY_CHROME: f32 = HEADER_H + 2.0 * CARD_GAP + 4.0 * HAIRLINE;
/// The panel never shrinks below a one-line card or grows past a tall one.
const MIN_PANEL_H: f32 = 164.0;
const MAX_PANEL_H: f32 = 440.0;
const TEXT_INSET_X: f32 = 14.0;
const TEXT_INSET_Y: f32 = 11.0;
/// The paragraph gap that gives Chinese and Latin lines the same breath.
const TEXT_LINE_GAP: f32 = 5.5;
/// The reading card: about 26 Chinese-equivalent characters per visual
/// line, 21.6 pt per line (13.5 pt type plus the paragraph gap), and the
/// first line's leading inside the two 11 pt insets.
const CHARS_PER_LINE: f32 = 26.0;
const TEXT_LINE_H: f32 = 21.6;
const TEXT_BASE_H: f32 = 2.0 * TEXT_INSET_Y - TEXT_LINE_GAP;
const MAX_TEXT_H: f32 = MAX_PANEL_H - BODY_CHROME;
/// The native scroll view's width (the card's content box: 440 − 2 shell
/// − 24 gaps − 2 card borders = 412), and the text container's width
/// inside the two 14 pt insets (384).
const TEXT_VIEW_WIDTH: f32 = PANEL_WIDTH - 4.0 * HAIRLINE - 2.0 * CARD_GAP;
const TEXT_CONTENT_WIDTH: f32 = TEXT_VIEW_WIDTH - 2.0 * TEXT_INSET_X;

/// The result, shared with the engine thread through a `static` (the NSH
/// engine renders on its own thread; `Ocr` is plain `Send` data).
static RESULT: OnceLock<ocr::Ocr> = OnceLock::new();
/// The measured panel height, taken once on the main thread with the same
/// TextKit stack the panel uses. Falls back to [`panel_height`] if absent.
static CARD_HEIGHT: OnceLock<f32> = OnceLock::new();
/// The recognised text, for the pasteboard actions.
static TEXT: Mutex<String> = Mutex::new(String::new());
// The panel's one text view, so the ⌘C monitor can tell an empty selection
// (copy every word) from a fragment the user selected (let AppKit copy it).
thread_local! {
    static LIVE_TEXT: std::cell::RefCell<Option<Retained<NSTextView>>> =
        const { std::cell::RefCell::new(None) };
}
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

/// The reading card's target text-area height: one line per 26
/// Chinese-equivalent characters, 21.6 pt per line plus the first line's
/// leading, clamped so a long result scrolls instead of growing without
/// bound.
pub fn text_area_height(text: &str) -> f32 {
    if text.trim().is_empty() {
        return 0.0;
    }
    (visual_lines(text) as f32 * TEXT_LINE_H + TEXT_BASE_H).min(MAX_TEXT_H)
}

/// The window height for `text`: header, both 12 pt gaps, the code block's
/// bar (when there is text) and the text area, clamped to
/// `MIN_PANEL_H..=MAX_PANEL_H`. An empty result is the smallest card.
pub fn panel_height(text: &str) -> f32 {
    if text.trim().is_empty() {
        return MIN_PANEL_H;
    }
    (BODY_CHROME + text_area_height(text)).clamp(MIN_PANEL_H, MAX_PANEL_H)
}

/// The exact height TextKit will use for `text` at the card's content
/// width, before the card's maximum: the layout manager runs the same
/// attributed string the native view shows, so the window is never taller
/// than its words.
fn laid_out_text_height(text: &str) -> f32 {
    if text.trim().is_empty() {
        return 0.0;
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

/// The reading card's text area: TextKit's real layout, clamped so a long
/// result scrolls instead of turning the panel into a column.
fn measured_text_height(text: &str) -> f32 {
    laid_out_text_height(text).min(MAX_TEXT_H)
}

/// [`panel_height`], but using TextKit's real line breaks. The heuristic is
/// the fallback (and what the unit tests pin); this is what the window gets,
/// so hard OCR line breaks and ragged last lines never leave a white void.
/// Whole points keep the borderless window's edges crisp.
fn measured_panel_height(text: &str) -> f32 {
    if text.trim().is_empty() {
        return MIN_PANEL_H;
    }
    (BODY_CHROME + measured_text_height(text))
        .clamp(MIN_PANEL_H, MAX_PANEL_H)
        .ceil()
}

/// The native text area's height: the window minus the header, both gaps,
/// both hairlines and (with text) the code block's bar. This is exactly
/// the height NSH lays the native scroll view out to, so the insets are
/// symmetric and no strip is left under the last line.
fn text_body_height(text: &str) -> f32 {
    if text.trim().is_empty() {
        MIN_PANEL_H - EMPTY_BODY_CHROME
    } else {
        measured_panel_height(text) - BODY_CHROME
    }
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
        "ocr: panel {} × {:.0} pt (heuristic {:.0} pt, text area {:.1} pt)",
        PANEL_WIDTH,
        height,
        panel_height(&result.text),
        text_body_height(&result.text)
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
    // The count is the bar's only label: recognition time and the engine's
    // name are implementation details to the reader.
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

                let header = header();
                let card = reading_card(empty, summary.clone(), copied);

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
                    // The card is the whole body now: there is no footer to
                    // leave a strip of shell under the last line.
                    .child(card)
            }),
    );
    if opened.is_none() {
        log::warn!("ocr: the panel did not open; quitting");
        quit();
    }
}

/// The 38 pt drag strip: the title on the left, a light circular close
/// button on the right. The count now lives in the code block's bar, so the
/// header carries nothing but the panel's name and one accessory.
fn header() -> impl IntoElement {
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .h(px(HEADER_H))
        .px(px(HEADER_PX))
        // A borderless card has no title bar to grab; the header is the
        // drag handle (the close button keeps its own presses).
        .window_drag(true)
        .child(
            text("识别文字")
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgba(0x1D1D1FFF)),
        )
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

/// The white code block: a 30 pt bar with the count and Copy over a
/// selectable native text view, inset 12 pt from the shell. A long text
/// scrolls inside it; a short one ends exactly where its words do.
fn reading_card(empty: bool, summary: Option<String>, copied: Signal<bool>) -> impl IntoElement {
    let card = view()
        .w_full()
        .h_full()
        .rounded(px(9.0))
        .border_1()
        .border_color(rgba(0x00000010))
        .bg(rgba(0xFFFFFFFF))
        .overflow_hidden()
        .flex_col();

    let card = if empty {
        card.items_center().justify_center().child(
            text("未识别到文字")
                .text_size(px(13.0))
                .text_color(rgba(0x8E8E93FF)),
        )
    } else {
        card.child(code_bar(summary.unwrap_or_default(), copied))
            .child(
                view()
                    .w_full()
                    .flex_1()
                    .child(native(TEXT_NAME).w_full().h_full()),
            )
    };

    view()
        .w_full()
        .flex_1()
        .mt(px(CARD_GAP))
        .mb(px(CARD_GAP))
        .px(px(CARD_GAP))
        .child(card)
}

/// The code block's own top bar: a very pale character count on the left,
/// the Copy affordance on the right, and one hairline separating both from
/// the text.
fn code_bar(count: String, copied: Signal<bool>) -> impl IntoElement {
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .h(px(CODE_BAR_H))
        .px(px(12.0))
        .bg(rgba(0xF7F8FAFF))
        .border_b_1()
        .border_color(rgba(0x0000000B))
        .child(text(count).text_size(px(11.5)).text_color(rgba(0x8E8E93FF)))
        .child(inline_copy_button(copied))
}

/// The code block's Copy action: a 22 pt quiet pill in the bar that turns
/// green for 650 ms once the text lands on the clipboard. The glyph is two
/// hairline rounded squares drawn from 12 × 12 pt layout boxes, so it aligns
/// with the 11.5 pt label on the same centre line.
fn inline_copy_button(copied: Signal<bool>) -> impl IntoElement {
    let hovered = signal(false);
    // The bar's paper, or the bar plus the button's 5 % hover ink: the
    // front square fills with it to occlude the back square's edges.
    let paper = move || {
        if hovered.get() {
            rgba(0xEBECEEFF)
        } else {
            rgba(0xF7F8FAFF)
        }
    };

    button()
        .h(px(22.0))
        .px(px(8.0))
        .rounded(px(5.0))
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(4.0))
        .role(AccessibilityRole::Button)
        .accessibility_label("复制")
        .bg(move || {
            if copied.get() {
                rgba(0x07C1601A)
            } else if hovered.get() {
                rgba(0x0000000C)
            } else {
                rgba(0x00000000)
            }
        })
        .on_mouse_enter(move |_: &MouseEvent| hovered.set(true))
        .on_mouse_leave(move |_: &MouseEvent| hovered.set(false))
        .on_press(copy_all)
        .child(when(move || !copied.get(), move || copy_glyph(paper)).into_element())
        .child(
            text(move || {
                if copied.get() {
                    "✓ 已复制"
                } else {
                    "复制"
                }
            })
            .text_size(px(11.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(move || {
                if copied.get() {
                    rgba(0x07C160FF)
                } else {
                    rgba(0x52555EFF)
                }
            }),
        )
}

/// A 12 pt copy mark: a back page whose hidden edges are covered by the
/// front page's opaque paper, exactly as the standard two-sheet glyph is
/// cut. Pure layout boxes keep it crisp at every scale.
fn copy_glyph(paper: impl Fn() -> Rgba + 'static) -> impl IntoElement {
    let page = |top: f32, left: f32| {
        view()
            .absolute()
            .top(px(top))
            .left(px(left))
            .w(px(7.0))
            .h(px(8.5))
            .rounded(px(1.6))
            .border_1()
            .border_color(rgba(0x52555EFF))
    };
    view()
        .w(px(12.0))
        .h(px(12.0))
        .child(page(0.5, 0.5))
        .child(page(3.0, 4.0).bg(paper))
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

/// Whether the native text view has a non-empty selection. Reading it is
/// cheap; the view lives on the main thread with the monitor.
fn has_text_selection() -> bool {
    LIVE_TEXT.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|view| view.selectedRange().length > 0)
    })
}

/// Esc closes the panel; ⌘C copies the whole result and lights the bar's
/// feedback when nothing is selected, or leaves the key to AppKit when the
/// user selected a fragment (the standard Copy of that fragment). The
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
            // With no selection this is the Copy-all path, so ⌘C lights the
            // same feedback as the bar's button. A selected fragment keeps
            // AppKit's own Copy rather than replacing it with every word.
            if !has_text_selection() {
                copy_all();
                return std::ptr::null_mut();
            }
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
    paragraph.setLineSpacing(TEXT_LINE_GAP as f64);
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
        // The card's body is the window minus its chrome; the window is
        // sized from the same TextKit layout, so a result that fits uses
        // every point and one that does not scrolls under an overlay
        // scroller (never a reserved trough).
        let body_h = text_body_height(&content);
        let scrolling = laid_out > body_h + 0.5;
        let document_h = if scrolling { laid_out } else { body_h };
        let frame = NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(TEXT_VIEW_WIDTH as f64, body_h as f64),
        );
        let text_frame = NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(TEXT_VIEW_WIDTH as f64, document_h as f64),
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
        let text = NSTextView::initWithFrame(NSTextView::alloc(mtm), text_frame);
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
        text.setMinSize(NSSize::new(0.0, document_h as f64));
        text.setMaxSize(NSSize::new(f64::MAX, f64::MAX));
        text.setTextContainerInset(NSSize::new(TEXT_INSET_X as f64, TEXT_INSET_Y as f64));
        text.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
        let paragraph = NSMutableParagraphStyle::new();
        paragraph.setLineSpacing(TEXT_LINE_GAP as f64);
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
        // The attributed string can make the text view grow: put it back on
        // the exact document height the card was measured for.
        text.setFrameSize(NSSize::new(TEXT_VIEW_WIDTH as f64, document_h as f64));
        // SAFETY: AppKit's documented accessor on a text view we own.
        // Configure the container after installing the document view:
        // that is when AppKit finalizes the clip view's geometry.
        if let Some(container) = unsafe { text.textContainer() } {
            container.setWidthTracksTextView(true);
            // The inset alone should be the text's margin: no extra 5 pt
            // line-fragment padding hiding inside it.
            container.setLineFragmentPadding(0.0);
            log::info!(
                "ocr: body {:.1} pt, document {:.1} pt, container {:.1} pt wide, scrolling {}",
                body_h,
                document_h,
                container.size().width,
                scrolling
            );
        }
        // Re-assert the overlay style after the document view exists: a
        // scroll view may otherwise fall back to the system's legacy style
        // and keep a 17 pt scroller trough reserved.
        scroll.setScrollerStyle(NSScrollerStyle::Overlay);
        scroll.setAutohidesScrollers(true);
        // The ⌘C monitor reads this view's selection: one panel, one text
        // view, on the monitor's own thread.
        LIVE_TEXT.with(|slot| *slot.borrow_mut() = Some(text.clone()));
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
        LIVE_TEXT.with(|slot| slot.borrow_mut().take());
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
        assert_eq!(text_area_height(""), 0.0);
        assert_eq!(panel_height(""), MIN_PANEL_H);
        assert_eq!(panel_height("   \n  "), MIN_PANEL_H);
        // The empty native body is the card inside the shell, without a bar.
        assert_eq!(text_body_height(""), 98.0);
        // No bar, no footer: just the header, both gaps and a short card.
        assert_eq!(
            MIN_PANEL_H,
            HEADER_H + 2.0 * CARD_GAP + 4.0 * HAIRLINE + 98.0
        );
    }

    #[test]
    fn four_line_result_fits_a_compact_card() {
        assert_eq!(visual_lines(SHORT), 4);
        let height = panel_height(SHORT);
        assert!(
            (195.0..=202.0).contains(&height),
            "four lines should make a compact card, got {height}"
        );
        // One tight code block: header, both gaps, the bar, the text area
        // and the four hairlines — and nothing else.
        assert_eq!(height, BODY_CHROME + 4.0 * TEXT_LINE_H + TEXT_BASE_H);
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
        // One line is still taller than the minimum window.
        assert_eq!(text_area_height("你好"), TEXT_LINE_H + TEXT_BASE_H);
        assert_eq!(panel_height("你好"), MIN_PANEL_H);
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

//! `koma-helper --beautify <png>`: the short-lived screenshot beautifier.
//!
//! The capture helper (or a pin's context menu) hands this process a PNG,
//! which is decoded once and deleted immediately. The window is the whole
//! lifetime of the process: closing it exits, returning the decoded bitmap
//! and NSH's engine to the system. Nothing here survives in the resident
//! agent.
//!
//! ## The preview is layers, not pixels
//!
//! Dragging a native slider must feel instantaneous on a 6K capture.
//! Re-compositing a Retina bitmap on every frame would not. The left stage
//! is therefore one native layer tree — a checkerboard, a backplate whose
//! `contents` is one cached ~640 px backdrop, two soft shadow layers, the
//! picture layer and its hairline — and a change only sets frames/colours
//! inside a `CATransaction` with actions disabled. The backplate bitmap is
//! only regenerated when the background or the canvas aspect changes,
//! never while padding/radius/shadow are dragged. The one full-resolution
//! CPU render, [`crate::beautify_render::render`], happens only when the
//! user exports (copy, save, temp path or pin).
//!
//! ## The window
//!
//! 840 × 540 pt, light, a pale stage on the left and a 252 pt white control
//! column on the right: a 2 × 5 grid of real backdrop thumbnails, three
//! continuous native `NSSlider`s (padding, radius, shadow), a four-segment
//! aspect control, then copy/save/temp-path/pin. `Esc`, `⌘C`, `↩`, `⌘S`
//! and `⇧⌘C` are the same actions without the pointer. `--selftest` renders
//! all ten backdrops from an in-memory image and opens/closes the real
//! window; `--preview` opens it for two seconds for the QA screenshot.

use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use block2::RcBlock;
use dispatch2::DispatchQueue;
use nsh_base::button;
use nsh_core::{
    JsonValue,
    desktop::{WindowAttributes, WindowKind},
    element::desktop::{open_window, quit, window},
    prelude::*,
};
use nsh_platform_macos::{
    ActivationPolicy, AppOptions, AppSource, Components, NativeComponent, Root,
    objc2::{
        DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
        rc::{Retained, Weak},
        runtime::AnyObject,
        sel,
    },
    objc2_app_kit::{
        NSColor, NSControlSize, NSEvent, NSEventMask, NSFont, NSFontWeightMedium,
        NSFontWeightSemibold, NSSlider, NSTextAlignment, NSTextField, NSView,
    },
    objc2_foundation::{NSObjectProtocol, NSPoint, NSRect, NSSize, NSString},
};
use objc2_core_foundation::{CFRetained, CFURL, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColor, CGColorSpace, CGContext,
    CGGradient, CGGradientDrawingOptions, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo, CGPath,
    kCGColorSpaceSRGB,
};
use objc2_image_io::CGImageSource;
use objc2_quartz_core::{CALayer, kCAFilterLinear, kCAGravityResize, kCAGravityTopLeft};

use crate::{
    beautify_render::{
        Aspect, Background, DEFAULT_PADDING, Layout, PADDING_RANGE, Params, RADIUS_RANGE,
        SHADOW_RANGE, layout, render, render_backdrop, shadow_layers,
    },
    ca::{NoAnimations, disable_implicit_actions, set_layer_image},
    geometry::Rect,
    output, screens,
};

/// The preview's native view.
const PREVIEW_COMPONENT: &str = "koma-beautify-preview";
/// The 2 × 5 backdrop grid's native view.
const BACKDROP_COMPONENT: &str = "koma-beautify-backdrops";
/// The three native sliders' view.
const SLIDER_COMPONENT: &str = "koma-beautify-sliders";
/// The window id.
const PANEL: &str = "koma-beautify";
/// The window's content size in points.
const WINDOW_SIZE: (f32, f32) = (840.0, 540.0);
/// The right control column: fixed, white, hairline on its left.
const SIDEBAR_W: f32 = 252.0;

// The macOS light palette the panel is drawn with.
/// The page behind both columns: `#F5F5F7`.
const PAGE: u32 = 0xF5F5F7FF;
/// The preview stage, a touch deeper than the page.
const STAGE: u32 = 0xECEDF0FF;
/// The control column.
const SIDEBAR: u32 = 0xFFFFFFFF;
/// The column's left hairline: `rgba(0, 0, 0, 0.06)`.
const HAIRLINE: u32 = 0x0000000F;
/// Labels and primary text: `#1D1D1F`.
const LABEL: u32 = 0x1D1D1FFF;
/// Section captions and quiet labels: `#6E6E73`.
const SECONDARY: u32 = 0x6E6E73FF;
/// The segmented trough.
const SEGMENT_BG: u32 = 0xEFEFF4FF;
/// The system blue.
const ACCENT: u32 = 0x007AFFFF;
/// The primary button pressed state.
const ACCENT_DARK: u32 = 0x0066D6FF;
/// A secondary button's fill.
const CONTROL_BG: u32 = 0xF2F2F7FF;
/// A control's pressed fill.
const CONTROL_PRESSED: u32 = 0xE5E5EAFF;

/// The backdrop grid: five 40 × 30 cards with 5 pt gaps are exactly the
/// column's 220 pt content width, two rows with an 8 pt gutter.
const GRID_W: f32 = 220.0;
const GRID_H: f32 = 68.0;
const CELL_W: f32 = 40.0;
const CELL_H: f32 = 30.0;
const CELL_GAP_X: f32 = 5.0;
const CELL_GAP_Y: f32 = 8.0;
/// One 46 pt row (26 pt label line + 20 pt slider) per control, with a
/// 14 pt gutter: 3 × 46 + 2 × 14 = 166 pt.
const SLIDER_STACK_H: f32 = 166.0;
const SLIDER_ROW_H: f32 = 46.0;
const SLIDER_ROW_GAP: f32 = 14.0;
/// The transparent card's checker tile and every swatch thumbnail: 2× the
/// 40 × 30 pt card, so Retina displays never upscale a swatch.
const SWATCH_PX_W: u32 = 80;
const SWATCH_PX_H: u32 = 60;

const CLOSE_EVENT: &str = "koma-beautify-close";

thread_local! {
    /// The decoded picture and the display scale it came from. Kept on the
    /// main thread; the preview component clones the image only by retain.
    static STAGE_STATE: RefCell<StageState> = const {
        RefCell::new(StageState { image: None, scale: 2.0 })
    };
}

struct StageState {
    image: Option<CFRetained<CGImage>>,
    scale: f64,
}

/// The composition currently selected by the controls.
static CHOSEN: OnceLock<Mutex<Params>> = OnceLock::new();
/// Any thread may post to NSH's host channel; the engine listens.
static HOST_SEND: OnceLock<Box<dyn Fn(&str) + Send + Sync>> = OnceLock::new();
/// The save panel is modal on the main thread; the key monitor must not
/// start a second export behind it.
static SAVING: AtomicBool = AtomicBool::new(false);
/// `--selftest`'s verdicts.
static SELFTEST_RENDER_OK: AtomicBool = AtomicBool::new(false);
static SELFTEST_WINDOW_OPENED: AtomicBool = AtomicBool::new(false);
static SELFTEST_WINDOW_CLOSED: AtomicBool = AtomicBool::new(false);

fn chosen() -> Params {
    *CHOSEN
        .get_or_init(|| Mutex::new(Params::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Applies one control change and repaints every live preview synchronously.
/// The slider's action runs on the main thread at the pointer's event rate;
/// the preview repaint is a batch of frame/border/contents assignments with
/// implicit animations off, so a drag never queues a Core Animation
/// animation behind the pointer.
fn update_params(change: impl FnOnce(&mut Params)) {
    {
        let mut params = CHOSEN
            .get_or_init(|| Mutex::new(Params::default()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        change(&mut params);
    }
    refresh_previews();
}

thread_local! {
    /// The live preview views. A weak list keeps a closed helper from
    /// pinning its decoded picture through the registry; stale entries are
    /// pruned on the next repaint.
    static PREVIEWS: RefCell<Vec<Weak<PreviewView>>> = const { RefCell::new(Vec::new()) };
}

/// Repaints the stage in place. No bitmap is recomputed unless the backdrop
/// itself changed (see `PreviewView::refresh`).
///
/// The AppKit controls call this on the main thread while the pointer moves
/// (immediate). NSH's own DOM controls (the aspect segments) run their
/// handlers on the engine thread, so a repaint there is handed to the main
/// queue; touching a view off the main thread would be undefined.
fn refresh_previews() {
    if MainThreadMarker::new().is_some() {
        repaint_previews();
    } else {
        DispatchQueue::main().exec_async(repaint_previews);
    }
}

fn repaint_previews() {
    let views = PREVIEWS.with(|slot| {
        let mut slot = slot.borrow_mut();
        slot.retain(|weak| weak.load().is_some());
        slot.iter().filter_map(Weak::load).collect::<Vec<_>>()
    });
    for view in views {
        view.refresh();
    }
}

fn host_event(name: &str) {
    if let Some(send) = HOST_SEND.get() {
        send(name);
    }
}

#[derive(Clone, Copy, Debug)]
enum Action {
    Copy,
    Save,
    Temp,
    Pin,
    Close,
}

fn dispatch(action: Action) {
    DispatchQueue::main().exec_async(move || run_action(action));
}

fn frame_exit() {
    host_event(CLOSE_EVENT);
}

/// Runs an export on the main thread, then asks the engine to close.
fn run_action(action: Action) {
    if SAVING.load(Ordering::Relaxed) {
        return;
    }
    match action {
        Action::Close => frame_exit(),
        Action::Copy => match render_now() {
            Ok(image) => match output::copy_image(&image) {
                Ok(()) => {
                    let (w, h) = (CGImage::width(Some(&image)), CGImage::height(Some(&image)));
                    log::info!("beautify: copied {w}x{h} px; closing");
                    frame_exit();
                }
                Err(error) => log::error!("beautify: copy failed: {error}"),
            },
            Err(error) => log::error!("beautify: copy: {error}"),
        },
        Action::Save => {
            let Ok(image) = render_now() else {
                return;
            };
            SAVING.store(true, Ordering::Relaxed);
            let name = output::default_name();
            let saved = output::save_panel(&image, &name);
            SAVING.store(false, Ordering::Relaxed);
            match saved {
                Some(path) => {
                    log::info!("beautify: saved to {}; closing", path.display());
                    frame_exit();
                }
                None => log::info!("beautify: save cancelled"),
            }
        }
        Action::Temp => match render_now() {
            Ok(image) => match output::temp_png(&image) {
                Ok(path) => {
                    log::info!(
                        "beautify: wrote {} and copied its path; closing",
                        path.display()
                    );
                    frame_exit();
                }
                Err(error) => log::error!("beautify: temp path failed: {error}"),
            },
            Err(error) => log::error!("beautify: temp path: {error}"),
        },
        Action::Pin => match render_now() {
            Ok(image) => match spawn_pin(&image) {
                Ok(pid) => {
                    log::info!("beautify: pin helper spawned (pid {pid}); closing");
                    frame_exit();
                }
                Err(error) => log::error!("beautify: pin failed: {error}"),
            },
            Err(error) => log::error!("beautify: pin: {error}"),
        },
    }
}

fn render_now() -> Result<CFRetained<CGImage>, String> {
    let (image, scale) = STAGE_STATE.with(|stage| {
        let stage = stage.borrow();
        (stage.image.clone(), stage.scale)
    });
    let image = image.ok_or_else(|| "no picture decoded".to_owned())?;
    render(&image, scale, chosen())
        .ok_or_else(|| "CoreGraphics could not render the canvas".to_owned())
}

/// Writes the rendered canvas to a hand-off PNG and starts the pin helper
/// at a comfortable, screen-fitted size.
fn spawn_pin(image: &CGImage) -> Result<u32, String> {
    let path = output::pin_png(image)?;
    let (source_w, source_h, scale) = STAGE_STATE.with(|stage| {
        let stage = stage.borrow();
        let image = stage.image.as_ref();
        (
            image.map(|image| CGImage::width(Some(image))).unwrap_or(1),
            image.map(|image| CGImage::height(Some(image))).unwrap_or(1),
            stage.scale,
        )
    });
    let layout = layout(source_w as u32, source_h as u32, scale, chosen());
    let frame = pin_frame(layout);
    let exe = std::env::current_exe().map_err(|e| format!("cannot find koma's executable: {e}"))?;
    let child = std::process::Command::new(exe)
        .arg("--pin")
        .arg(&path)
        .arg("--x")
        .arg(format!("{:.3}", frame.x))
        .arg("--y")
        .arg(format!("{:.3}", frame.y))
        .arg("--w")
        .arg(format!("{:.3}", frame.w))
        .arg("--h")
        .arg(format!("{:.3}", frame.h))
        .spawn()
        .map_err(|e| {
            let _ = std::fs::remove_file(&path);
            format!("cannot start the pin helper: {e}")
        })?;
    Ok(child.id())
}

/// The pin's initial frame: the canvas' point size, centred on the primary
/// display and capped at 72 % of its usable area so a tall 16:9 canvas does
/// not hang off the screen.
fn pin_frame(layout: Layout) -> Rect {
    let set = screens::screen_set();
    let screen = set
        .screens
        .first()
        .map(|screen| screen.frame)
        .unwrap_or(Rect::new(0.0, 0.0, 1440.0, 900.0));
    let max_w = (screen.w * 0.72).max(1.0);
    let max_h = (screen.h * 0.72).max(1.0);
    let ratio = (layout.canvas_w / layout.canvas_h.max(1.0)).max(0.01);
    let mut w = layout.canvas_w.min(max_w);
    let mut h = w / ratio;
    if h > max_h {
        h = max_h;
        w = h * ratio;
    }
    Rect::new(
        screen.x + (screen.w - w) / 2.0,
        screen.y + (screen.h - h) / 2.0,
        w.max(1.0),
        h.max(1.0),
    )
}

// ---------------------------------------------------------------------------
// The window
// ---------------------------------------------------------------------------

#[component]
fn BeautifyApp() -> impl IntoElement {
    effect(open_beautify_window);
    view()
}

fn open_beautify_window() {
    let mut attributes = WindowAttributes::default();
    attributes.resizable = Some(false);
    attributes.minimizable = Some(false);
    attributes.maximizable = Some(false);
    attributes.close_on_escape = Some(true);
    attributes.activate = Some(true);
    let opened = open_window(
        window()
            .id(PANEL)
            .kind(WindowKind::Dialog)
            .title("美化截图")
            .default_size(Size::new(Points(WINDOW_SIZE.0), Points(WINDOW_SIZE.1)))
            .attributes(attributes)
            .on_open_change(|change| {
                log::info!("beautify: window open change: {change:?}");
                if change.open {
                    SELFTEST_WINDOW_OPENED.store(true, Ordering::Relaxed);
                } else {
                    SELFTEST_WINDOW_CLOSED.store(true, Ordering::Relaxed);
                    quit();
                }
            })
            .content(content),
    );
    if opened.is_none() {
        log::error!("beautify: the window did not open");
        quit();
        return;
    }
    if selftest() {
        SELFTEST_WINDOW_OPENED.store(true, Ordering::Relaxed);
    }
    if selftest() || preview() {
        let delay = if selftest() {
            900
        } else {
            std::env::var("KOMA_BEAUTIFY_PREVIEW_MS")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(2_000)
        };
        let window = opened.clone();
        set_timeout(Duration::from_millis(delay), move || {
            if let Some(window) = window {
                window.close();
            }
        });
        // The window closing is the normal exit; this is the safety net that
        // keeps a helper which cannot close from owning its decoded picture.
        set_timeout(Duration::from_millis(delay + 8_000), || {
            log::warn!("beautify: display window deadline; quitting");
            quit();
        });
    }
}

fn selftest() -> bool {
    std::env::args().any(|arg| arg == "--selftest")
}

fn preview() -> bool {
    std::env::args().any(|arg| arg == "--preview")
}

/// The page: a preview stage and the control column.
fn content() -> impl IntoElement {
    let aspect = signal(Aspect::Auto.index());

    // A host close from the key monitor or an export lands on the engine
    // thread, which owns `quit`.
    on_host_event(CLOSE_EVENT, |_| {
        log::info!("beautify: closing; quitting");
        quit();
    });

    view()
        .flex_row()
        .flex_1()
        .w_full()
        .h_full()
        .bg(rgba(PAGE))
        .child(preview_stage())
        .child(control_column(aspect))
}

fn preview_stage() -> AnyElement {
    view()
        .flex_1()
        .h_full()
        .p(px(16.0))
        .child(
            view()
                .flex_1()
                .w_full()
                .h_full()
                .rounded(px(12.0))
                .bg(rgba(STAGE))
                .p(px(24.0))
                .child(native(PREVIEW_COMPONENT).w_full().h_full()),
        )
        .into_element()
}

fn control_column(aspect: Signal<u8>) -> AnyElement {
    let aspects = segmented(&["自动", "16:9", "4:3", "1:1"], aspect, move |index| {
        aspect.set(index);
        update_params(|params| params.aspect = Aspect::from_index(index));
    });

    view()
        .w(px(SIDEBAR_W))
        .h_full()
        .flex_col()
        .bg(rgba(SIDEBAR))
        .border_l_1()
        .border_l_color(rgba(HAIRLINE))
        .p(px(16.0))
        .gap(px(14.0))
        .child(section(
            "背景",
            native(BACKDROP_COMPONENT)
                .w(px(GRID_W))
                .h(px(GRID_H))
                .into_element(),
        ))
        .child(native(SLIDER_COMPONENT).w_full().h(px(SLIDER_STACK_H)))
        .child(section("画幅", aspects))
        .child(view().flex_1())
        .child(actions())
        .into_element()
}

fn section(label: &'static str, control: AnyElement) -> AnyElement {
    view()
        .flex_col()
        .w_full()
        .gap(px(8.0))
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgba(SECONDARY)),
        )
        .child(control)
        .into_element()
}

fn actions() -> AnyElement {
    view()
        .flex_col()
        .w_full()
        .gap(px(6.0))
        .child(primary_button())
        .child(secondary_buttons())
        .into_element()
}

fn primary_button() -> AnyElement {
    button()
        .flex_row()
        .w_full()
        .h(px(34.0))
        .items_center()
        .justify_center()
        .rounded(px(8.0))
        .bg(rgba(ACCENT))
        .active(|style| style.bg(rgba(ACCENT_DARK)))
        .on_press(|| dispatch(Action::Copy))
        .child(
            text("复制图片")
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgba(0xFFFFFFFF)),
        )
        .into_element()
}

fn secondary_buttons() -> AnyElement {
    view()
        .flex_row()
        .w_full()
        .gap(px(6.0))
        .child(secondary_button("保存", Action::Save))
        .child(secondary_button("复制路径", Action::Temp))
        .child(secondary_button("贴图", Action::Pin))
        .into_element()
}

fn secondary_button(label: &'static str, action: Action) -> AnyElement {
    button()
        .flex_1()
        .flex_row()
        .h(px(28.0))
        .items_center()
        .justify_center()
        .rounded(px(7.0))
        .bg(rgba(CONTROL_BG))
        .active(|style| style.bg(rgba(CONTROL_PRESSED)))
        .on_press(move || dispatch(action))
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgba(LABEL)),
        )
        .into_element()
}

// ---------------------------------------------------------------------------
// The native controls: a real 2 × 5 backdrop grid and three NSSliders
// ---------------------------------------------------------------------------

/// The three continuous controls. Titles and value formatting live here so
/// the AppKit row and the renderer cannot disagree about a range.
#[derive(Clone, Copy, Debug)]
enum SliderKind {
    Padding,
    Radius,
    Shadow,
}

impl SliderKind {
    const ALL: [SliderKind; 3] = [SliderKind::Padding, SliderKind::Radius, SliderKind::Shadow];

    fn title(self) -> &'static str {
        match self {
            SliderKind::Padding => "内边距",
            SliderKind::Radius => "圆角",
            SliderKind::Shadow => "阴影",
        }
    }

    fn range(self) -> (f64, f64) {
        match self {
            SliderKind::Padding => PADDING_RANGE,
            SliderKind::Radius => RADIUS_RANGE,
            SliderKind::Shadow => SHADOW_RANGE,
        }
    }

    fn value(self, params: &Params) -> f64 {
        match self {
            SliderKind::Padding => params.padding,
            SliderKind::Radius => params.radius,
            SliderKind::Shadow => params.shadow,
        }
    }

    fn format(self, value: f64) -> String {
        match self {
            SliderKind::Padding | SliderKind::Radius => format!("{:.0} pt", value.max(0.0)),
            SliderKind::Shadow => format!("{:.0}%", value.max(0.0)),
        }
    }

    fn apply(self, params: &mut Params, value: f64) {
        let (min, max) = self.range();
        let value = value.clamp(min, max);
        match self {
            SliderKind::Padding => params.padding = value,
            SliderKind::Radius => params.radius = value,
            SliderKind::Shadow => params.shadow = value,
        }
    }
}

/// One slider's target: updates the live number, the shared composition and
/// the preview in the same main-thread turn. No engine round trip is in the
/// drag path.
struct SliderTargetIvars {
    kind: SliderKind,
    value_label: Retained<NSTextField>,
}

define_class!(
    #[unsafe(super(nsh_platform_macos::objc2::runtime::NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = SliderTargetIvars]
    #[name = "KomaBeautifySliderTarget"]
    struct SliderTarget;

    unsafe impl NSObjectProtocol for SliderTarget {}

    impl SliderTarget {
        #[unsafe(method(sliderChanged:))]
        fn slider_changed(&self, sender: &NSSlider) {
            let kind = self.ivars().kind;
            let (min, max) = kind.range();
            let value = sender.doubleValue().clamp(min, max);
            self.ivars()
                .value_label
                .setStringValue(&NSString::from_str(&kind.format(value)));
            update_params(|params| kind.apply(params, value));
        }
    }
);

impl SliderTarget {
    fn new(
        mtm: MainThreadMarker,
        kind: SliderKind,
        value_label: Retained<NSTextField>,
    ) -> Retained<SliderTarget> {
        let ivars = SliderTargetIvars { kind, value_label };
        // SAFETY: NSObject's initializer on the main thread.
        unsafe { msg_send![super(SliderTarget::alloc(mtm).set_ivars(ivars)), init] }
    }
}

struct SliderStackIvars {
    titles: [Retained<NSTextField>; 3],
    values: [Retained<NSTextField>; 3],
    sliders: [Retained<NSSlider>; 3],
    #[allow(dead_code)] // Retained for the controls' weak targets.
    targets: [Retained<SliderTarget>; 3],
}

define_class!(
    /// The three full-width native sliders plus their title/value line. The
    /// whole column is one view, so AppKit owns the drag tracking and sends
    /// a continuous action on every pointer move.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = SliderStackIvars]
    #[name = "KomaBeautifySliders"]
    struct SliderStackView;

    unsafe impl NSObjectProtocol for SliderStackView {}

    impl SliderStackView {
        #[unsafe(method(setFrameSize:))]
        fn set_frame_size(&self, size: NSSize) {
            // SAFETY: NSView's own implementation, on the main thread.
            let _: () = unsafe { msg_send![super(self), setFrameSize: size] };
            self.layout_rows();
        }
    }
);

impl SliderStackView {
    fn new() -> Retained<SliderStackView> {
        let mtm = MainThreadMarker::new().expect("a native slider is made on the main thread");
        let params = chosen();
        let kinds = SliderKind::ALL;
        let titles = std::array::from_fn(|index| title_label(kinds[index].title(), mtm));
        let values = std::array::from_fn(|index| {
            value_label(&kinds[index].format(kinds[index].value(&params)), mtm)
        });

        let mut slider_list = Vec::with_capacity(3);
        let mut target_list = Vec::with_capacity(3);
        for index in 0..3 {
            let kind = kinds[index];
            let (min, max) = kind.range();
            let target = SliderTarget::new(mtm, kind, values[index].clone());
            // SAFETY: AppKit's convenience initializer; the target answers
            // `sliderChanged:` and outlives the slider in `targets`.
            let slider = unsafe {
                NSSlider::sliderWithValue_minValue_maxValue_target_action(
                    kind.value(&params),
                    min,
                    max,
                    Some(&*target as &AnyObject),
                    Some(sel!(sliderChanged:)),
                    mtm,
                )
            };
            slider.setContinuous(true);
            slider.setControlSize(NSControlSize::Small);
            slider.setAllowsTickMarkValuesOnly(false);
            // The filled portion of the track is the system blue, matching
            // the primary action and the selected swatch ring.
            slider.setTrackFillColor(Some(&NSColor::controlAccentColor()));
            slider_list.push(slider);
            target_list.push(target);
        }
        let sliders: [Retained<NSSlider>; 3] =
            slider_list.try_into().unwrap_or_else(|_| unreachable!());
        let targets: [Retained<SliderTarget>; 3] =
            target_list.try_into().unwrap_or_else(|_| unreachable!());

        let ivars = SliderStackIvars {
            titles,
            values,
            sliders,
            targets,
        };
        let view = SliderStackView::alloc(mtm).set_ivars(ivars);
        // SAFETY: NSView's designated initializer on the main thread.
        let view: Retained<SliderStackView> = unsafe {
            msg_send![super(view), initWithFrame: NSRect::new(
                NSPoint::new(0.0, 0.0),
                NSSize::new(GRID_W as f64, SLIDER_STACK_H as f64),
            )]
        };
        for index in 0..3 {
            view.addSubview(&view.ivars().titles[index]);
            view.addSubview(&view.ivars().values[index]);
            view.addSubview(&view.ivars().sliders[index]);
        }
        view.layout_rows();
        view
    }

    fn layout_rows(&self) {
        let bounds = self.bounds().size;
        let ivars = self.ivars();
        for index in 0..3 {
            let y = bounds.height
                - (index as f64 + 1.0) * SLIDER_ROW_H as f64
                - index as f64 * SLIDER_ROW_GAP as f64;
            let value_w = 64.0;
            ivars.titles[index].setFrame(NSRect::new(
                NSPoint::new(0.0, y + 26.0),
                NSSize::new(bounds.width - value_w, 16.0),
            ));
            ivars.values[index].setFrame(NSRect::new(
                NSPoint::new(bounds.width - value_w, y + 26.0),
                NSSize::new(value_w, 16.0),
            ));
            ivars.sliders[index].setFrame(NSRect::new(
                NSPoint::new(0.0, y),
                NSSize::new(bounds.width, 22.0),
            ));
        }
    }
}

fn title_label(title: &str, mtm: MainThreadMarker) -> Retained<NSTextField> {
    let label = NSTextField::labelWithString(&NSString::from_str(title), mtm);
    // SAFETY: these are AppKit's exported weight constants.
    label.setFont(Some(&NSFont::systemFontOfSize_weight(12.0, unsafe {
        NSFontWeightMedium
    })));
    label.setTextColor(Some(&NSColor::secondaryLabelColor()));
    label
}

fn value_label(value: &str, mtm: MainThreadMarker) -> Retained<NSTextField> {
    let label = NSTextField::labelWithString(&NSString::from_str(value), mtm);
    // SAFETY: these are AppKit's exported weight constants.
    label.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(
        11.5,
        unsafe { NSFontWeightSemibold },
    )));
    label.setTextColor(Some(&NSColor::labelColor()));
    label.setAlignment(NSTextAlignment::Right);
    label
}

struct BackdropGridIvars {
    root: Retained<CALayer>,
    swatches: Vec<Retained<CALayer>>,
    rings: Vec<Retained<CALayer>>,
    selected: Cell<u8>,
}

define_class!(
    /// The 2 × 5 backdrop cards: ten real `render_backdrop` thumbnails, each
    /// a layer whose contents is the same bitmap the canvas would paint.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = BackdropGridIvars]
    #[name = "KomaBeautifyBackdrops"]
    struct BackdropGridView;

    unsafe impl NSObjectProtocol for BackdropGridView {}

    impl BackdropGridView {
        #[unsafe(method(setFrameSize:))]
        fn set_frame_size(&self, size: NSSize) {
            // SAFETY: NSView's own implementation, on the main thread.
            let _: () = unsafe { msg_send![super(self), setFrameSize: size] };
            self.layout_grid();
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let point = self.convertPoint_fromView(event.locationInWindow(), None);
            let height = self.bounds().size.height;
            let x = point.x;
            let y = height - point.y;
            if x < 0.0 || y < 0.0 {
                return;
            }
            let step_x = (CELL_W + CELL_GAP_X) as f64;
            let step_y = (CELL_H + CELL_GAP_Y) as f64;
            let column = (x / step_x).floor() as usize;
            let row = (y / step_y).floor() as usize;
            if row >= 2 || column >= 5 {
                return;
            }
            let local_x = x - column as f64 * step_x;
            let local_y = y - row as f64 * step_y;
            if local_x > CELL_W as f64 || local_y > CELL_H as f64 {
                return;
            }
            self.select((row * 5 + column) as u8);
        }
    }
);

impl BackdropGridView {
    fn new() -> Retained<BackdropGridView> {
        let mtm = MainThreadMarker::new().expect("a native grid is made on the main thread");
        let root = CALayer::new();
        root.setMasksToBounds(false);
        let checker = checker_image(SWATCH_PX_W, SWATCH_PX_H, 2.0);
        let mut swatches = Vec::with_capacity(Background::ALL.len());
        let mut rings = Vec::with_capacity(Background::ALL.len());
        for background in Background::ALL {
            let swatch = CALayer::new();
            swatch.setCornerRadius(6.0);
            swatch.setMasksToBounds(true);
            swatch.setContentsGravity(unsafe { kCAGravityResize });
            swatch.setBorderWidth(0.5);
            swatch.setBorderColor(Some(&CGColor::new_srgb(0.0, 0.0, 0.0, 0.08)));
            if background.is_transparent() {
                if let Some(tile) = &checker {
                    set_layer_image(&swatch, tile);
                }
            } else if let Some(thumb) = render_backdrop(background, SWATCH_PX_W, SWATCH_PX_H) {
                set_layer_image(&swatch, &thumb);
            }
            disable_implicit_actions(&swatch);
            root.addSublayer(&swatch);

            let ring = CALayer::new();
            ring.setCornerRadius(8.0);
            ring.setBorderWidth(2.0);
            ring.setBorderColor(Some(&CGColor::new_srgb(0.0, 0x7A as f64 / 255.0, 1.0, 1.0)));
            ring.setShadowColor(Some(&CGColor::new_srgb(0.0, 0.0, 0.0, 0.22)));
            ring.setShadowOpacity(1.0);
            ring.setShadowRadius(4.0);
            ring.setShadowOffset(CGSize::new(0.0, -1.0));
            ring.setHidden(true);
            disable_implicit_actions(&ring);
            root.addSublayer(&ring);

            swatches.push(swatch);
            rings.push(ring);
        }
        disable_implicit_actions(&root);
        let selected = chosen().background.index();
        let ivars = BackdropGridIvars {
            root,
            swatches,
            rings,
            selected: Cell::new(selected),
        };
        let view = BackdropGridView::alloc(mtm).set_ivars(ivars);
        // SAFETY: NSView's designated initializer on the main thread.
        let view: Retained<BackdropGridView> = unsafe {
            msg_send![super(view), initWithFrame: NSRect::new(
                NSPoint::new(0.0, 0.0),
                NSSize::new(GRID_W as f64, GRID_H as f64),
            )]
        };
        view.setLayer(Some(&view.ivars().root));
        view.setWantsLayer(true);
        view.layout_grid();
        view.apply_selection();
        view
    }

    fn layout_grid(&self) {
        let bounds = self.bounds().size;
        let ivars = self.ivars();
        ivars.root.setFrame(CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(bounds.width, bounds.height),
        ));
        for index in 0..Background::ALL.len() {
            let row = index / 5;
            let column = index % 5;
            let x = column as f64 * (CELL_W + CELL_GAP_X) as f64;
            let y = bounds.height - CELL_H as f64 - row as f64 * (CELL_H + CELL_GAP_Y) as f64;
            let cell = CGRect::new(
                CGPoint::new(x, y),
                CGSize::new(CELL_W as f64, CELL_H as f64),
            );
            ivars.swatches[index].setFrame(cell);
            ivars.rings[index].setFrame(CGRect::new(
                CGPoint::new(x - 2.0, y - 2.0),
                CGSize::new(CELL_W as f64 + 4.0, CELL_H as f64 + 4.0),
            ));
        }
    }

    fn select(&self, index: u8) {
        if index as usize >= Background::ALL.len() {
            return;
        }
        self.ivars().selected.set(index);
        self.apply_selection();
        update_params(|params| params.background = Background::from_index(index));
    }

    fn apply_selection(&self) {
        let ivars = self.ivars();
        let selected = ivars.selected.get() as usize;
        for (index, ring) in ivars.rings.iter().enumerate() {
            ring.setHidden(index != selected);
        }
    }
}

/// A macOS segmented control: a tinted trough with a white, hairline-edged
/// capsule for the chosen segment.
fn segmented(
    labels: &'static [&'static str],
    selected: Signal<u8>,
    on_select: impl Fn(u8) + 'static,
) -> AnyElement {
    let on_select: Rc<dyn Fn(u8)> = Rc::new(on_select);
    let mut control = view()
        .flex_row()
        .items_center()
        .h(px(26.0))
        .p(px(2.0))
        .rounded(px(7.0))
        .bg(rgba(SEGMENT_BG));
    for (index, label) in labels.iter().enumerate() {
        let index = index as u8;
        let on_select = on_select.clone();
        control = control.child(
            button()
                .w(px(50.0))
                .h(px(22.0))
                .flex_row()
                .items_center()
                .justify_center()
                .rounded(px(5.0))
                .bg(move || {
                    if selected.get() == index {
                        AdaptiveColor::from(rgba(SIDEBAR))
                    } else {
                        AdaptiveColor::from(rgba(0x00000000))
                    }
                })
                .border_1()
                .border_color(move || {
                    if selected.get() == index {
                        AdaptiveColor::from(rgba(0x00000014))
                    } else {
                        AdaptiveColor::from(rgba(0x00000000))
                    }
                })
                .shadow_xs()
                .on_press(move || on_select(index))
                .child(
                    text(*label)
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(move || {
                            if selected.get() == index {
                                AdaptiveColor::from(rgba(LABEL))
                            } else {
                                AdaptiveColor::from(rgba(0x3C3C43E0))
                            }
                        }),
                ),
        );
    }
    control.into_element()
}

// ---------------------------------------------------------------------------
// The layer-backed preview
// ---------------------------------------------------------------------------

/// Registry hook for the native stage and controls.
pub fn register(components: &Components) {
    components.register(
        PREVIEW_COMPONENT,
        Rc::new(|_context| Box::new(PreviewComponent::new()) as Box<dyn NativeComponent>),
    );
    components.register(
        BACKDROP_COMPONENT,
        Rc::new(|_context| Box::new(BackdropGridComponent::new()) as Box<dyn NativeComponent>),
    );
    components.register(
        SLIDER_COMPONENT,
        Rc::new(|_context| Box::new(SliderComponent::new()) as Box<dyn NativeComponent>),
    );
}

struct PreviewComponent {
    view: Retained<PreviewView>,
}

impl PreviewComponent {
    fn new() -> PreviewComponent {
        PreviewComponent {
            view: PreviewView::new(),
        }
    }
}

impl NativeComponent for PreviewComponent {
    fn view(&self) -> Retained<NSView> {
        Retained::into_super(self.view.clone())
    }

    fn set_prop(&mut self, _name: &str, _value: Option<&JsonValue>) {
        // The native controls update the shared composition directly; the
        // preview reads it on every repaint, so it needs no props.
    }
}

struct BackdropGridComponent {
    view: Retained<BackdropGridView>,
}

impl BackdropGridComponent {
    fn new() -> BackdropGridComponent {
        BackdropGridComponent {
            view: BackdropGridView::new(),
        }
    }
}

impl NativeComponent for BackdropGridComponent {
    fn view(&self) -> Retained<NSView> {
        Retained::into_super(self.view.clone())
    }

    fn set_prop(&mut self, _name: &str, _value: Option<&JsonValue>) {}
}

struct SliderComponent {
    view: Retained<SliderStackView>,
}

impl SliderComponent {
    fn new() -> SliderComponent {
        SliderComponent {
            view: SliderStackView::new(),
        }
    }
}

impl NativeComponent for SliderComponent {
    fn view(&self) -> Retained<NSView> {
        Retained::into_super(self.view.clone())
    }

    fn set_prop(&mut self, _name: &str, _value: Option<&JsonValue>) {}
}

/// One cached preview backplate: its background recipe, the aspect mode it
/// was painted for, and the bitmap itself.
struct BackdropCache {
    background: Option<Background>,
    aspect: Option<Aspect>,
    image: Option<CFRetained<CGImage>>,
}

struct PreviewIvars {
    root: Retained<CALayer>,
    /// The exact output canvas. Everything inside is clipped to it, so a
    /// shadow the export would cut at the canvas edge is cut here too.
    clip: Retained<CALayer>,
    checker: Retained<CALayer>,
    backdrop: Retained<CALayer>,
    ambient: Retained<CALayer>,
    contact: Retained<CALayer>,
    picture: Retained<CALayer>,
    rim: Retained<CALayer>,
    image: CFRetained<CGImage>,
    source_scale: f64,
    checker_size: Cell<(u32, u32)>,
    backdrop_cache: RefCell<BackdropCache>,
}

define_class!(
    /// A layer-hosting, non-drawing view: the preview is the layer tree.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = PreviewIvars]
    #[name = "KomaBeautifyPreview"]
    struct PreviewView;

    unsafe impl NSObjectProtocol for PreviewView {}

    impl PreviewView {
        #[unsafe(method(setFrameSize:))]
        fn set_frame_size(&self, size: NSSize) {
            // SAFETY: NSView's own implementation, on the main thread.
            let _: () = unsafe { msg_send![super(self), setFrameSize: size] };
            self.refresh();
        }
    }
);

impl PreviewView {
    fn new() -> Retained<PreviewView> {
        let mtm = MainThreadMarker::new().expect("a native preview is made on the main thread");
        let (image, source_scale) = STAGE_STATE.with(|stage| {
            let stage = stage.borrow();
            (stage.image.clone(), stage.scale)
        });
        let image = image.unwrap_or_else(blank_image);

        let root = CALayer::new();
        root.setMasksToBounds(true);

        let clip = CALayer::new();
        clip.setMasksToBounds(true);

        let checker = CALayer::new();
        checker.setContentsGravity(unsafe { kCAGravityTopLeft });
        checker.setMasksToBounds(true);
        checker.setHidden(true);

        let backdrop = CALayer::new();
        backdrop.setContentsGravity(unsafe { kCAGravityResize });
        backdrop.setMasksToBounds(true);

        let ambient = shadow_layer();
        let contact = shadow_layer();

        let picture = CALayer::new();
        picture.setContentsGravity(unsafe { kCAGravityResize });
        picture.setMagnificationFilter(unsafe { kCAFilterLinear });
        picture.setMinificationFilter(unsafe { kCAFilterLinear });
        picture.setMasksToBounds(true);
        set_layer_image(&picture, &image);

        let rim = CALayer::new();

        for layer in [
            &checker as &CALayer,
            &backdrop,
            &ambient,
            &contact,
            &picture,
            &rim,
        ] {
            disable_implicit_actions(layer);
            clip.addSublayer(layer);
        }
        disable_implicit_actions(&clip);
        root.addSublayer(&clip);

        let ivars = PreviewIvars {
            root,
            clip,
            checker,
            backdrop,
            ambient,
            contact,
            picture,
            rim,
            image,
            source_scale: if source_scale > 0.0 {
                source_scale
            } else {
                2.0
            },
            checker_size: Cell::new((0, 0)),
            backdrop_cache: RefCell::new(BackdropCache {
                background: None,
                aspect: None,
                image: None,
            }),
        };
        let view = PreviewView::alloc(mtm).set_ivars(ivars);
        // SAFETY: NSView's designated initializer, on the main thread.
        let view: Retained<PreviewView> = unsafe {
            msg_send![
                super(view),
                initWithFrame: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1.0, 1.0))
            ]
        };
        view.setLayer(Some(&view.ivars().root));
        view.setWantsLayer(true);
        // The controls repaint this one stage in place; keep it weak so the
        // registry cannot outlive the window's decoded picture.
        PREVIEWS.with(|slot| slot.borrow_mut().push(Weak::from_retained(&view)));
        view.refresh();
        view
    }

    fn refresh(&self) {
        let ivars = self.ivars();
        let bounds = self.bounds().size;
        if bounds.width <= 1.0 || bounds.height <= 1.0 {
            return;
        }
        let display_scale = self
            .window()
            .map(|window| window.backingScaleFactor())
            .unwrap_or(2.0)
            .max(1.0);
        let params = chosen();
        let image_w = CGImage::width(Some(&ivars.image));
        let image_h = CGImage::height(Some(&ivars.image));
        let canvas = layout(image_w as u32, image_h as u32, ivars.source_scale, params);
        let fit = (bounds.width / canvas.canvas_w.max(1.0))
            .min(bounds.height / canvas.canvas_h.max(1.0))
            .min(1.0)
            .max(0.01);
        let canvas_w = canvas.canvas_w * fit;
        let canvas_h = canvas.canvas_h * fit;
        let origin_x = (bounds.width - canvas_w) / 2.0;
        let origin_y = (bounds.height - canvas_h) / 2.0;
        let picture_x = canvas.image_x * fit;
        let picture_y = canvas.image_y * fit;
        let picture_w = canvas.image_w * fit;
        let picture_h = canvas.image_h * fit;
        let radius = params.radius.clamp(RADIUS_RANGE.0, RADIUS_RANGE.1) * fit;

        let _no_animations = NoAnimations::new();
        ivars.root.setFrame(CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(bounds.width, bounds.height),
        ));
        ivars.clip.setFrame(CGRect::new(
            CGPoint::new(origin_x, origin_y),
            CGSize::new(canvas_w, canvas_h),
        ));

        // Checkerboard: only for the transparent backdrop, clipped to the
        // canvas. It is generated once per view size, never per click.
        let checker_w = (bounds.width * display_scale).round().max(1.0) as u32;
        let checker_h = (bounds.height * display_scale).round().max(1.0) as u32;
        ivars.checker.setFrame(CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(canvas_w, canvas_h),
        ));
        ivars.checker.setContentsScale(display_scale);
        ivars.checker.setHidden(!params.background.is_transparent());
        if params.background.is_transparent() && ivars.checker_size.get() != (checker_w, checker_h)
        {
            if let Some(tile) = checker_image(checker_w, checker_h, display_scale) {
                set_layer_image(&ivars.checker, &tile);
                ivars.checker_size.set((checker_w, checker_h));
            }
        }

        // The backplate: one cached, softly lit ~640 px bitmap. It is
        // repainted only when the background recipe or the chosen aspect
        // mode changes; dragging padding/radius/shadow merely stretches
        // this layer, so a continuous drag never runs CoreGraphics.
        ivars.backdrop.setFrame(CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(canvas_w, canvas_h),
        ));
        ivars.backdrop.setHidden(params.background.is_transparent());
        if !params.background.is_transparent() {
            let needs_render = {
                let cache = ivars.backdrop_cache.borrow();
                cache.background != Some(params.background)
                    || cache.aspect != Some(params.aspect)
                    || cache.image.is_none()
            };
            if needs_render {
                let ratio = preview_backdrop_ratio(params, canvas.image_w, canvas.image_h);
                let (backdrop_w, backdrop_h) = preview_backdrop_size(ratio);
                if let Some(image) = render_backdrop(params.background, backdrop_w, backdrop_h) {
                    set_layer_image(&ivars.backdrop, &image);
                    ivars.backdrop.setContentsScale(display_scale);
                    *ivars.backdrop_cache.borrow_mut() = BackdropCache {
                        background: Some(params.background),
                        aspect: Some(params.aspect),
                        image: Some(image),
                    };
                }
            }
        }

        // The picture's rounded shape carries both the clipping and the
        // shadow silhouette. The shadow layers are opaque fills under the
        // picture, so their shadows come from the same rounded rectangle.
        let picture_frame = CGRect::new(
            CGPoint::new(picture_x, picture_y),
            CGSize::new(picture_w.max(0.0), picture_h.max(0.0)),
        );
        let has_shadow = params.shadow.clamp(SHADOW_RANGE.0, SHADOW_RANGE.1) > 0.0;
        for layer in [&ivars.ambient, &ivars.contact] {
            layer.setFrame(picture_frame);
            layer.setCornerRadius(radius);
            layer.setHidden(!has_shadow);
        }
        if has_shadow {
            let profile = shadow_layers(params.shadow);
            apply_shadow(
                &ivars.ambient,
                Some(&profile[0]),
                fit,
                radius,
                picture_w,
                picture_h,
            );
            apply_shadow(
                &ivars.contact,
                Some(&profile[1]),
                fit,
                radius,
                picture_w,
                picture_h,
            );
        }

        ivars.picture.setFrame(picture_frame);
        ivars.picture.setCornerRadius(radius);
        ivars.picture.setContentsScale(display_scale);

        let line = 0.5 * fit;
        let (r, g, b, a) = params.background.hairline();
        ivars.rim.setFrame(CGRect::new(
            CGPoint::new(picture_x + line / 2.0, picture_y + line / 2.0),
            CGSize::new((picture_w - line).max(0.0), (picture_h - line).max(0.0)),
        ));
        ivars.rim.setCornerRadius((radius - line / 2.0).max(0.0));
        ivars.rim.setBorderWidth(line);
        ivars
            .rim
            .setBorderColor(Some(&CGColor::new_srgb(r, g, b, a)));
    }
}

fn srgb_space() -> Option<CFRetained<CGColorSpace>> {
    // SAFETY: an immutable Core Graphics color-space constant.
    CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))
}

fn shadow_layer() -> Retained<CALayer> {
    let layer = CALayer::new();
    layer.setBackgroundColor(Some(&CGColor::new_srgb(0.0, 0.0, 0.0, 1.0)));
    layer.setShadowOpacity(1.0);
    layer
}

fn apply_shadow(
    layer: &CALayer,
    profile: Option<&crate::beautify_render::ShadowLayer>,
    fit: f64,
    radius: f64,
    width: f64,
    height: f64,
) {
    let Some(profile) = profile else {
        layer.setHidden(true);
        return;
    };
    layer.setHidden(false);
    layer.setShadowColor(Some(&CGColor::new_srgb(0.0, 0.0, 0.0, profile.alpha)));
    layer.setShadowRadius(profile.blur * fit);
    layer.setShadowOffset(CGSize::new(0.0, -profile.offset_y * fit));
    // The path is the rounded rectangle itself: no offscreen render and a
    // shadow that stays crisp while the panel resizes.
    let path = unsafe {
        CGPath::with_rounded_rect(
            CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(width.max(0.0), height.max(0.0)),
            ),
            radius.max(0.0),
            radius.max(0.0),
            std::ptr::null(),
        )
    };
    layer.setShadowPath(Some(&path));
}

/// The preview backplate's maximum edge. ~640 px is about 1 MiB at RGBA8:
/// enough for a Retina stage, far below a full composition, and never
/// repainted while a slider moves.
const PREVIEW_BACKDROP_MAX: f64 = 640.0;

/// The backplate's design ratio. A fixed aspect uses its exact ratio; Auto
/// uses the picture plus the *default* padding, not the live padding, so a
/// padding drag can never invalidate the cached preview bitmap. The layer
/// stretches a few percent around the real canvas ratio, which is invisible
/// for a soft glow.
fn preview_backdrop_ratio(params: Params, image_w: f64, image_h: f64) -> f64 {
    match params.aspect.ratio() {
        Some(ratio) => ratio,
        None => ((image_w + 2.0 * DEFAULT_PADDING) / (image_h + 2.0 * DEFAULT_PADDING))
            .clamp(0.05, 20.0),
    }
}

/// The backplate's pixel size for a canvas ratio: keep the longer edge at
/// 640 and round the shorter one, so the glow positions stay where the
/// export would put them.
fn preview_backdrop_size(ratio: f64) -> (u32, u32) {
    let ratio = ratio.clamp(0.05, 20.0);
    if ratio >= 1.0 {
        (
            PREVIEW_BACKDROP_MAX as u32,
            (PREVIEW_BACKDROP_MAX / ratio)
                .round()
                .clamp(1.0, PREVIEW_BACKDROP_MAX) as u32,
        )
    } else {
        (
            (PREVIEW_BACKDROP_MAX * ratio)
                .round()
                .clamp(1.0, PREVIEW_BACKDROP_MAX) as u32,
            PREVIEW_BACKDROP_MAX as u32,
        )
    }
}

/// A pale 8 pt checkerboard at the backing scale, used only behind a
/// transparent canvas.
fn checker_image(width: u32, height: u32, scale: f64) -> Option<CFRetained<CGImage>> {
    let space = srgb_space()?;
    let info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
    // SAFETY: our own RGBA bitmap of exactly `width × height` pixels.
    let ctx = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            width as usize,
            height as usize,
            8,
            width as usize * 4,
            Some(&space),
            info,
        )
    }?;
    CGContext::set_fill_color_with_color(Some(&ctx), Some(&CGColor::new_srgb(1.0, 1.0, 1.0, 1.0)));
    CGContext::fill_rect(
        Some(&ctx),
        CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(width as f64, height as f64),
        ),
    );
    let dark = CGColor::new_srgb(0.918, 0.922, 0.933, 1.0);
    CGContext::set_fill_color_with_color(Some(&ctx), Some(&dark));
    let square = (8.0 * scale).round().max(2.0) as u32;
    let mut y = 0;
    let mut row = 0;
    while y < height {
        let mut x = 0;
        let mut column = 0;
        while x < width {
            if (row + column) % 2 == 1 {
                CGContext::fill_rect(
                    Some(&ctx),
                    CGRect::new(
                        CGPoint::new(x as f64, y as f64),
                        CGSize::new(square as f64, square as f64),
                    ),
                );
            }
            x += square;
            column += 1;
        }
        y += square;
        row += 1;
    }
    CGBitmapContextCreateImage(Some(&ctx))
}

fn blank_image() -> CFRetained<CGImage> {
    let space = srgb_space().expect("srgb");
    let info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
    // SAFETY: our own 1 × 1 RGBA bitmap.
    let ctx =
        unsafe { CGBitmapContextCreate(std::ptr::null_mut(), 1, 1, 8, 4, Some(&space), info) }
            .expect("1x1 context");
    CGContext::set_fill_color_with_color(Some(&ctx), Some(&CGColor::new_srgb(0.5, 0.5, 0.5, 1.0)));
    CGContext::fill_rect(
        Some(&ctx),
        CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1.0, 1.0)),
    );
    CGBitmapContextCreateImage(Some(&ctx)).expect("1x1 image")
}

// ---------------------------------------------------------------------------
// Entry, decoding and selftests
// ---------------------------------------------------------------------------

/// Writes `image` to a hand-off PNG and starts its beautifier process.
///
/// The child decodes the PNG and deletes it immediately; when spawning
/// fails the file is removed here instead, so no temporary image is left
/// behind. `scale` is the display scale the capture came from, so the
/// process' point-based padding matches the picture's real density.
pub fn spawn_for_image(image: &CGImage, scale: f64) -> Result<std::process::Child, String> {
    let directory = output::temp_dir()?;
    let path = directory.join(format!("beautify-{}.png", std::process::id()));
    output::write_png(image, &path)?;
    let exe = std::env::current_exe().map_err(|e| format!("cannot find koma's executable: {e}"))?;
    let child = std::process::Command::new(exe)
        .arg("--beautify")
        .arg(&path)
        .arg("--scale")
        .arg(format!("{scale:.2}"))
        .spawn()
        .map_err(|e| {
            let _ = std::fs::remove_file(&path);
            format!("cannot start the beautify helper: {e}")
        })?;
    log::info!(
        "beautify: wrote {} ({}x{} px) and spawned pid {} at {scale}×",
        path.display(),
        CGImage::width(Some(image)),
        CGImage::height(Some(image)),
        child.id()
    );
    Ok(child)
}

/// Runs `koma-helper --beautify <png>`. Must be called on the main thread.
pub fn run_beautify(argv: &[String]) -> std::process::ExitCode {
    let selftest = argv.iter().any(|arg| arg == "--selftest");
    let preview = argv.iter().any(|arg| arg == "--preview");
    let path = argv
        .iter()
        .position(|arg| arg == "--beautify")
        .and_then(|index| argv.get(index + 1))
        .filter(|arg| !arg.starts_with("--"))
        .map(PathBuf::from);
    let scale = argv
        .iter()
        .position(|arg| arg == "--scale")
        .and_then(|index| argv.get(index + 1))
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(2.0)
        .clamp(0.5, 8.0);

    let image = match path {
        Some(path) => match load_image(&path) {
            Ok(image) => image,
            Err(error) => {
                log::error!("beautify: {error}");
                if selftest || preview {
                    log::warn!("beautify: using the synthetic demo image");
                    demo_image()
                } else {
                    return std::process::ExitCode::FAILURE;
                }
            }
        },
        None if selftest || preview => demo_image(),
        None => {
            log::error!("beautify: --beautify needs an image path");
            return std::process::ExitCode::FAILURE;
        }
    };

    STAGE_STATE.with(|stage| {
        let mut stage = stage.borrow_mut();
        stage.image = Some(image.clone());
        stage.scale = scale;
    });

    // The first paint always starts from the designed preset, regardless of
    // what an earlier process chose.
    *CHOSEN
        .get_or_init(|| Mutex::new(Params::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Params::default();

    if selftest {
        let ok = selftest_render(&image, scale);
        SELFTEST_RENDER_OK.store(ok, Ordering::Relaxed);
        log::info!(
            "beautify selftest: ten backdrops rendered: {}",
            if ok { "PASS" } else { "FAIL" }
        );
    }

    install_keys();

    let components = Components::default();
    register(&components);
    let options = AppOptions {
        app_id: "com.blueberrycongee.koma".to_owned(),
        title: "美化截图".to_owned(),
        size: (1, 1),
        activation_policy: ActivationPolicy::Regular,
        appearance: Appearance::Light,
        components,
        ..AppOptions::default()
    };
    let host = options.host.clone();
    let _ = HOST_SEND.set(Box::new(move |name| {
        if let Err(error) = host.send(name.to_owned(), Default::default()) {
            log::debug!("beautify: {name} unavailable: {error}");
        }
    }));
    let code = nsh_platform_macos::run_app(AppSource::Rust(Root::of::<BeautifyApp>()), options);

    if selftest {
        let render_ok = SELFTEST_RENDER_OK.load(Ordering::Relaxed);
        let opened = SELFTEST_WINDOW_OPENED.load(Ordering::Relaxed);
        let closed = SELFTEST_WINDOW_CLOSED.load(Ordering::Relaxed);
        let pass = render_ok && opened && closed;
        log::info!(
            "beautify selftest: {} (render {}, window open {}, closed {})",
            if pass { "PASS" } else { "FAIL" },
            render_ok,
            opened,
            closed
        );
        if !pass {
            return std::process::ExitCode::FAILURE;
        }
    }
    code
}

/// Renders every background from the in-memory image; the rest of the
/// pipeline (backdrop, shadow, corners, export dimensions) is shared.
fn selftest_render(image: &CGImage, scale: f64) -> bool {
    for background in Background::ALL {
        let params = Params {
            background,
            ..Params::default()
        };
        let Some(rendered) = render(image, scale, params) else {
            log::error!(
                "beautify selftest: {} render returned nil",
                background.label()
            );
            return false;
        };
        let width = CGImage::width(Some(&rendered));
        let height = CGImage::height(Some(&rendered));
        if width == 0 || height == 0 {
            log::error!(
                "beautify selftest: {} rendered {width}x{height}",
                background.label()
            );
            return false;
        }
        log::info!(
            "beautify selftest: {:>12} → {width}x{height} px",
            background.label()
        );
    }
    true
}

/// Decodes the hand-off PNG and deletes it before the window appears, so
/// no temporary file survives the process.
fn load_image(path: &Path) -> Result<CFRetained<CGImage>, String> {
    use objc2_core_foundation::{CFBoolean, CFDictionary, CFString};
    use objc2_image_io::kCGImageSourceShouldCacheImmediately;
    let url = CFURL::from_file_path(path).ok_or_else(|| format!("bad path {}", path.display()))?;
    // Force the decode while the file exists; the layer must not keep a
    // lazy ImageIO provider on a file this process deletes.
    let options: CFRetained<CFDictionary<CFString, CFBoolean>> = CFDictionary::from_slices(
        &[unsafe { kCGImageSourceShouldCacheImmediately }],
        &[unsafe { objc2_core_foundation::kCFBooleanTrue }.expect("kCFBooleanTrue")],
    );
    // SAFETY: ImageIO's documented one-shot decode of a file URL with a
    // boolean option; the source is dropped at the end of this function.
    let decoded = unsafe {
        CGImageSource::with_url(&url, None)
            .ok_or_else(|| format!("cannot read {}", path.display()))
            .and_then(|source| {
                source
                    .image_at_index(0, Some(options.as_ref()))
                    .ok_or_else(|| format!("cannot decode {}", path.display()))
            })
    };
    // The hand-off file is this process' now, whether the decode succeeded
    // or not: never leave a temporary screenshot beside the real ones.
    let _ = std::fs::remove_file(path);
    let image = decoded?;
    log::info!("beautify: decoded and deleted {}", path.display());
    Ok(image)
}

/// A synthetic screenshot for `--preview` and `--selftest`: a pale desktop,
/// a white window with traffic lights, a sidebar and four pastel cards.
fn demo_image() -> CFRetained<CGImage> {
    let width = 1200u32;
    let height = 800u32;
    let space = srgb_space().expect("srgb");
    let info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
    // SAFETY: our own RGBA bitmap of exactly 1200 × 800 pixels.
    let ctx = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            width as usize,
            height as usize,
            8,
            width as usize * 4,
            Some(&space),
            info,
        )
    }
    .expect("demo context");
    CGContext::set_should_antialias(Some(&ctx), true);

    // A soft blue-gray desktop with a light bloom in the top-right.
    let Some(desktop) = demo_gradient((0.905, 0.925, 0.958), (0.973, 0.957, 0.933)) else {
        return blank_image();
    };
    CGContext::draw_linear_gradient(
        Some(&ctx),
        Some(&desktop),
        CGPoint::new(0.0, height as f64),
        CGPoint::new(width as f64, 0.0),
        CGGradientDrawingOptions::DrawsBeforeStartLocation
            | CGGradientDrawingOptions::DrawsAfterEndLocation,
    );

    // A floating white window with a soft, short shadow.
    CGContext::save_g_state(Some(&ctx));
    CGContext::set_shadow_with_color(
        Some(&ctx),
        CGSize::new(0.0, -18.0),
        36.0,
        Some(&CGColor::new_srgb(0.08, 0.10, 0.16, 0.20)),
    );
    fill_rounded(
        &ctx,
        CGRect::new(CGPoint::new(60.0, 60.0), CGSize::new(1080.0, 680.0)),
        24.0,
        (1.0, 1.0, 1.0),
        1.0,
    );
    CGContext::restore_g_state(Some(&ctx));

    // The title bar's hairline and three traffic lights.
    fill_rect(
        &ctx,
        CGRect::new(CGPoint::new(60.0, 686.0), CGSize::new(1080.0, 1.0)),
        (0.0, 0.0, 0.0),
        0.06,
    );
    for (index, color) in [(0.98, 0.37, 0.35), (0.99, 0.76, 0.28), (0.28, 0.80, 0.38)]
        .iter()
        .enumerate()
    {
        let x = 92.0 + index as f64 * 24.0;
        fill_rounded(
            &ctx,
            CGRect::new(CGPoint::new(x, 709.0), CGSize::new(14.0, 14.0)),
            7.0,
            *color,
            1.0,
        );
    }

    // The sidebar and its quiet placeholder rows.
    fill_rect(
        &ctx,
        CGRect::new(CGPoint::new(60.0, 60.0), CGSize::new(230.0, 626.0)),
        (0.965, 0.970, 0.978),
        1.0,
    );
    fill_rect(
        &ctx,
        CGRect::new(CGPoint::new(290.0, 60.0), CGSize::new(1.0, 626.0)),
        (0.0, 0.0, 0.0),
        0.06,
    );
    for row in 0..5 {
        let y = 600.0 - row as f64 * 64.0;
        let width = if row == 0 { 134.0 } else { 112.0 };
        fill_rounded(
            &ctx,
            CGRect::new(CGPoint::new(92.0, y), CGSize::new(width, 14.0)),
            7.0,
            if row == 0 {
                (0.27, 0.32, 0.40)
            } else {
                (0.72, 0.75, 0.80)
            },
            1.0,
        );
    }

    // The content: a headline, a line of copy and four pastel cards.
    fill_rounded(
        &ctx,
        CGRect::new(CGPoint::new(334.0, 620.0), CGSize::new(492.0, 30.0)),
        8.0,
        (0.13, 0.15, 0.18),
        1.0,
    );
    fill_rounded(
        &ctx,
        CGRect::new(CGPoint::new(334.0, 582.0), CGSize::new(356.0, 14.0)),
        7.0,
        (0.66, 0.69, 0.74),
        1.0,
    );
    let cards = [
        ((334.0, 392.0, 306.0, 156.0), (0.22, 0.63, 1.0)),
        ((664.0, 392.0, 306.0, 156.0), (1.0, 0.60, 0.55)),
        ((334.0, 220.0, 306.0, 136.0), (0.39, 0.90, 0.75)),
        ((664.0, 220.0, 306.0, 136.0), (0.48, 0.38, 1.0)),
    ];
    for (rect, color) in cards {
        fill_rounded(
            &ctx,
            CGRect::new(CGPoint::new(rect.0, rect.1), CGSize::new(rect.2, rect.3)),
            18.0,
            color,
            1.0,
        );
    }
    // A small dark footer line, like a status bar.
    fill_rounded(
        &ctx,
        CGRect::new(CGPoint::new(334.0, 104.0), CGSize::new(240.0, 11.0)),
        5.5,
        (0.74, 0.77, 0.82),
        1.0,
    );

    CGBitmapContextCreateImage(Some(&ctx)).expect("demo image")
}

fn demo_gradient(start: (f64, f64, f64), end: (f64, f64, f64)) -> Option<CFRetained<CGGradient>> {
    let space = srgb_space()?;
    let components = [start.0, start.1, start.2, 1.0, end.0, end.1, end.2, 1.0];
    let locations = [0.0_f64, 1.0];
    // SAFETY: two stops, four components each, both arrays live for the call.
    unsafe {
        CGGradient::with_color_components(Some(&space), components.as_ptr(), locations.as_ptr(), 2)
    }
}

fn fill_rounded(ctx: &CGContext, rect: CGRect, radius: f64, rgb: (f64, f64, f64), alpha: f64) {
    let path = unsafe { CGPath::with_rounded_rect(rect, radius, radius, std::ptr::null()) };
    CGContext::set_fill_color_with_color(
        Some(ctx),
        Some(&CGColor::new_srgb(rgb.0, rgb.1, rgb.2, alpha)),
    );
    CGContext::add_path(Some(ctx), Some(&path));
    CGContext::fill_path(Some(ctx));
}

fn fill_rect(ctx: &CGContext, rect: CGRect, rgb: (f64, f64, f64), alpha: f64) {
    CGContext::set_fill_color_with_color(
        Some(ctx),
        Some(&CGColor::new_srgb(rgb.0, rgb.1, rgb.2, alpha)),
    );
    CGContext::fill_rect(Some(ctx), rect);
}

/// The window's shortcuts. The window is a normal key window, but the
/// monitor also catches chords while a button has focus and keeps the
/// actions in one place.
fn install_keys() {
    thread_local! {
        static MONITOR: RefCell<Option<Retained<AnyObject>>> = const { RefCell::new(None) };
        static INSTALLED: Cell<bool> = const { Cell::new(false) };
    }
    if INSTALLED.with(|flag| flag.replace(true)) {
        return;
    }
    let block = RcBlock::new(move |event: std::ptr::NonNull<NSEvent>| -> *mut NSEvent {
        // SAFETY: the monitor hands us a live event for the call.
        let event = unsafe { event.as_ref() };
        if SAVING.load(Ordering::Relaxed) {
            return event as *const NSEvent as *mut NSEvent;
        }
        let flags = event.modifierFlags();
        let cmd = flags.contains(nsh_platform_macos::objc2_app_kit::NSEventModifierFlags::Command);
        let shift = flags.contains(nsh_platform_macos::objc2_app_kit::NSEventModifierFlags::Shift);
        match event.keyCode() {
            53 => {
                dispatch(Action::Close);
                std::ptr::null_mut()
            }
            36 | 76 => {
                dispatch(Action::Copy);
                std::ptr::null_mut()
            }
            8 if cmd && shift => {
                dispatch(Action::Temp);
                std::ptr::null_mut()
            }
            8 if cmd => {
                dispatch(Action::Copy);
                std::ptr::null_mut()
            }
            1 if cmd => {
                dispatch(Action::Save);
                std::ptr::null_mut()
            }
            _ => event as *const NSEvent as *mut NSEvent,
        }
    });
    // SAFETY: AppKit's documented local monitor; the block runs on the main
    // thread and returns a valid event (or null to consume it).
    let monitor = unsafe {
        NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &block)
    };
    MONITOR.with(|slot| *slot.borrow_mut() = monitor);
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_is_the_designed_size() {
        assert_eq!(WINDOW_SIZE, (840.0, 540.0));
        assert_eq!(SIDEBAR_W, 252.0);
    }

    #[test]
    fn the_swatch_grid_fits_the_control_column() {
        // Five 40 pt cards and four 5 pt gaps are exactly the column's
        // 220 pt content width.
        assert_eq!(
            5.0 * CELL_W + 4.0 * CELL_GAP_X,
            SIDEBAR_W - 32.0,
            "the 2 × 5 grid does not reach the column edges"
        );
        assert_eq!(2.0 * CELL_H + CELL_GAP_Y, GRID_H);
        // Three 46 pt slider rows and two 14 pt gutters are the native
        // stack's designed height.
        assert_eq!(3.0 * SLIDER_ROW_H + 2.0 * SLIDER_ROW_GAP, SLIDER_STACK_H);
        // The segmented control uses the same content width.
        assert_eq!(4.0 * 50.0 + 4.0, 204.0);
        assert!(204.0 <= SIDEBAR_W - 32.0);
    }

    #[test]
    fn the_slider_ranges_are_the_designed_ranges() {
        assert_eq!(PADDING_RANGE, (0.0, 120.0));
        assert_eq!(RADIUS_RANGE, (0.0, 40.0));
        assert_eq!(SHADOW_RANGE, (0.0, 100.0));
        let defaults = Params::default();
        assert_eq!(defaults.padding, 48.0);
        assert_eq!(defaults.radius, 14.0);
        assert_eq!(defaults.shadow, 55.0);
        assert_eq!(SliderKind::Padding.format(defaults.padding), "48 pt");
        assert_eq!(SliderKind::Radius.format(defaults.radius), "14 pt");
        assert_eq!(SliderKind::Shadow.format(defaults.shadow), "55%");
    }

    #[test]
    fn dragging_padding_never_invalidates_the_preview_backdrop() {
        // The cached backplate's ratio must be independent of the live
        // padding, or every slider tick would run CoreGraphics.
        let auto = Params::default();
        let tight = Params {
            padding: 0.0,
            ..auto
        };
        let wide = Params {
            padding: 120.0,
            ..auto
        };
        let a = preview_backdrop_ratio(auto, 600.0, 400.0);
        assert_eq!(a, preview_backdrop_ratio(tight, 600.0, 400.0));
        assert_eq!(a, preview_backdrop_ratio(wide, 600.0, 400.0));
        assert!((a - 696.0 / 496.0).abs() < 1e-9, "auto ratio {a}");
        assert_eq!(
            preview_backdrop_ratio(
                Params {
                    aspect: Aspect::Wide,
                    ..auto
                },
                600.0,
                400.0
            ),
            16.0 / 9.0
        );
    }

    #[test]
    fn a_pin_frame_is_centred_and_fits_the_screen() {
        let set = screens::screen_set();
        let screen = set.screens.first().expect("a display");
        let layout = Layout {
            canvas_w: 648.0,
            canvas_h: 536.0,
            image_x: 48.0,
            image_y: 48.0,
            image_w: 552.0,
            image_h: 440.0,
            scale: 2.0,
        };
        let frame = pin_frame(layout);
        assert!(frame.w > 0.0 && frame.h > 0.0);
        assert!(frame.w <= screen.frame.w + 1.0);
        assert!(frame.h <= screen.frame.h + 1.0);
        let left = frame.x - screen.frame.x;
        let right = screen.frame.right() - frame.right();
        assert!((left - right).abs() <= 1.0, "not centred");
    }
}

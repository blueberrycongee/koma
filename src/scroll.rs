//! `koma --scroll --x … --y … --w … --h …`: a short-lived scrolling
//! long-screenshot helper.
//!
//! The helper owns four things and nothing else:
//!
//! - a click-through, selection-blue border around the requested screen
//!   region (it never takes the pointer, so the wheel keeps scrolling the
//!   app below);
//! - a light, frosted control bar with a plain-language status and
//!   save/copy-path/cancel/finish actions (`Esc` cancels, `Enter` copies);
//! - a live preview card beside the region that grows with the stitched
//!   image and keeps the newest rows in view, fed by a ≤2 MiB thumbnail
//!   buffer inside [`crate::stitch`];
//! - a ScreenCaptureKit worker that captures **only the requested region**
//!   every `--interval` ms and hands RGBA frames to [`crate::stitch`]. The
//!   frame is dropped as soon as its new rows are confirmed; the stitcher
//!   keeps a grayscale band and a disk spool, never the frames.
//!
//! Finishing copies the image, writes a PNG or saves the temp path and then
//! terminates the process, so the spool, the SCK objects and the windows are
//! all gone immediately. `--scroll --selftest` runs the whole stitching
//! algorithm with synthetic frames, writes and decodes a real PNG, prints a
//! machine-readable PASS line and exits — no TCC grant or human needed, so
//! the memory gate can include it. `--scroll --preview` scrolls a synthetic
//! light page on screen (no TCC) so the chrome can be checked visually.

use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    ptr::NonNull,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    time::{Duration, Instant},
};

use block2::RcBlock;
use nsh_platform_macos::objc2::{
    AnyThread, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, Sel},
    sel,
};
use nsh_platform_macos::objc2_app_kit::{
    NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua, NSApplication,
    NSApplicationActivationPolicy, NSAutoresizingMaskOptions, NSBackingStoreType, NSBezelStyle,
    NSBezierPath, NSButton, NSColor, NSControlSize, NSEvent, NSEventMask, NSEventModifierFlags,
    NSFocusRingType, NSFont, NSFontAttributeName, NSForegroundColorAttributeName, NSPanel,
    NSSavePanel, NSStatusWindowLevel, NSTextAlignment, NSTextField, NSView,
    NSVisualEffectBlendingMode, NSVisualEffectMaterial, NSVisualEffectState, NSVisualEffectView,
    NSWindowCollectionBehavior, NSWindowStyleMask,
};
use nsh_platform_macos::objc2_foundation::{
    NSArray, NSAttributedString, NSDictionary, NSError, NSObject, NSObjectProtocol, NSPoint,
    NSRect, NSSize, NSString, NSTimer,
};
use objc2_core_foundation::{CFRetained, CFURL, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColor, CGColorSpace, CGContext, CGImage,
    CGImageAlphaInfo, CGImageByteOrderInfo,
};
use objc2_image_io::CGImageSource;
use objc2_quartz_core::CALayer;
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCScreenshotManager, SCShareableContent, SCStreamConfiguration,
    SCWindow,
};

use crate::geometry::{Point, Rect, Screen, ScreenSet};
use crate::stitch::{FrameView, Step, StitchConfig, Stitcher, SyntheticPage};
use crate::{ca, output, permission, screens};

/// The glow drawn outside the captured region (click-through).
const GLOW: f64 = 10.0;
/// The scrolling helper's light, frosted chrome.
const PANEL_BG: u32 = 0xF8F9FB;
const PANEL_ALPHA: f64 = 0.94;
const HAIRLINE: u32 = 0x000000;
const HAIRLINE_ALPHA: f64 = 0.10;
const INK: u32 = 0x1D1D1F;
const MUTED_INK: u32 = 0x6E6E73;
const SYSTEM_BLUE: u32 = 0x007AFF;
const WECHAT_GREEN: u32 = 0x07C160;
const WARNING_ORANGE: u32 = 0xFF9500;
const DANGER_RED: u32 = 0xE5484D;
const SECONDARY_FILL: u32 = 0xF2F2F7;
/// The main overlay's selection blue (`#2985FF`).
const SELECT_BLUE: u32 = 0x2985FF;
/// Control-bar size in points.
const BAR_WIDTH: f64 = 420.0;
const BAR_HEIGHT: f64 = 42.0;
const BAR_RADIUS: f64 = 10.0;
const BUTTON_RADIUS: f64 = 7.0;
/// Gap between the region and the control bar.
const BAR_GAP: f64 = 10.0;
/// The live preview card: fixed width, a small shadow margin inside its
/// transparent panel, and a pinned 20 pt caption strip.
const PREVIEW_WIDTH: f64 = 136.0;
const PREVIEW_GAP: f64 = 12.0;
const PREVIEW_PADDING: f64 = 6.0;
const PREVIEW_LABEL_HEIGHT: f64 = 20.0;
const PREVIEW_THUMB_WIDTH: f64 = PREVIEW_WIDTH - 2.0 * PREVIEW_PADDING;
const PREVIEW_MIN_HEIGHT: f64 = 96.0;
const PREVIEW_MAX_HEIGHT: f64 = 520.0;
const PREVIEW_SHADOW_PAD: f64 = 10.0;
/// 248 preview pixels shown in 124 pt: the @2× preview scale.
const PREVIEW_SCALE: f64 = 2.0;
/// How often the main thread drains captured frames and updates the label.
const UI_TICK: Duration = Duration::from_millis(100);
/// Default capture cadence; the requirement's 180–250 ms band.
const DEFAULT_INTERVAL_MS: u64 = 180;
/// The demo page `--scroll --preview` scrolls on screen for visual QA.
const PREVIEW_DEMO_FRAMES: [u32; 9] = [0, 90, 220, 360, 500, 640, 780, 920, 1060];

/// The parsed command line.
#[derive(Clone, Debug, PartialEq)]
struct Args {
    region: Option<Rect>,
    interval_ms: u64,
    selftest: bool,
    preview: bool,
}

fn parse(argv: &[String]) -> Result<Args, String> {
    let mut x = None;
    let mut y = None;
    let mut w = None;
    let mut h = None;
    let mut interval_ms = DEFAULT_INTERVAL_MS;
    let mut selftest = false;
    let mut preview = false;
    let mut i = 0;
    while i < argv.len() {
        let name = argv[i].clone();
        let take = |i: &mut usize| -> Result<String, String> {
            *i += 1;
            argv.get(*i)
                .cloned()
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match argv[i].as_str() {
            "--scroll" => {}
            "--selftest" => selftest = true,
            "--preview" => preview = true,
            "--x" => x = Some(take(&mut i)?.parse::<f64>().map_err(|_| "bad --x")?),
            "--y" => y = Some(take(&mut i)?.parse::<f64>().map_err(|_| "bad --y")?),
            "--w" => w = Some(take(&mut i)?.parse::<f64>().map_err(|_| "bad --w")?),
            "--h" => h = Some(take(&mut i)?.parse::<f64>().map_err(|_| "bad --h")?),
            "--interval" => {
                interval_ms = take(&mut i)?.parse().map_err(|_| "bad --interval")?;
            }
            _ => {}
        }
        i += 1;
    }
    if selftest {
        return Ok(Args {
            region: None,
            interval_ms,
            selftest: true,
            preview: false,
        });
    }
    if !(100..=2000).contains(&interval_ms) {
        return Err("--interval must be between 100 and 2000 ms".to_owned());
    }
    // `--preview` supplies its own region (centred on the primary display)
    // when the caller does not pass one.
    if x.is_none() && y.is_none() && w.is_none() && h.is_none() && preview {
        return Ok(Args {
            region: None,
            interval_ms,
            selftest: false,
            preview: true,
        });
    }
    let region = match (x, y, w, h) {
        (Some(x), Some(y), Some(w), Some(h)) => {
            if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() {
                return Err("--x/--y/--w/--h must be finite".to_owned());
            }
            if w < 8.0 || h < 8.0 {
                return Err("--w/--h must be at least 8 points".to_owned());
            }
            Rect::new(x, y, w, h)
        }
        _ => {
            return Err(
                "--scroll needs --x <pt> --y <pt> --w <pt> --h <pt> (or --selftest)".to_owned(),
            );
        }
    };
    Ok(Args {
        region: Some(region),
        interval_ms,
        selftest: false,
        preview,
    })
}

/// Entry point called from `lib.rs` on the main thread.
pub fn run_scroll(argv: &[String]) -> std::process::ExitCode {
    let args = match parse(argv) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("koma --scroll: {message}");
            return std::process::ExitCode::FAILURE;
        }
    };
    if args.selftest {
        return match selftest() {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("scroll-selftest: FAIL: {message}");
                std::process::ExitCode::FAILURE
            }
        };
    }
    run_interactive(args)
}

// ---------------------------------------------------------------------------
// Interactive helper
// ---------------------------------------------------------------------------

fn run_interactive(args: Args) -> std::process::ExitCode {
    let started = Instant::now();
    let mtm = match MainThreadMarker::new() {
        Some(mtm) => mtm,
        None => {
            eprintln!("koma --scroll must run on the main thread");
            return std::process::ExitCode::FAILURE;
        }
    };
    let set = screens::screen_set();
    let resolved = match args.region {
        Some(requested) => resolve_region(requested, &set),
        None if args.preview => default_preview_region(&set),
        None => {
            Err("--scroll needs --x <pt> --y <pt> --w <pt> --h <pt> (or --selftest)".to_owned())
        }
    };
    let (region, screen) = match resolved {
        Ok(value) => value,
        Err(message) => {
            eprintln!("koma --scroll: {message}");
            return std::process::ExitCode::FAILURE;
        }
    };

    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    if let Some(appearance) = aqua_appearance() {
        app.setAppearance(Some(&appearance));
    }
    if !args.preview && !permission::granted() {
        permission::guide_and_exit();
    }

    let config = StitchConfig::default();
    let stitcher = Stitcher::new(config);
    let controller = Controller::new(mtm);
    let bar = make_bar(mtm, &controller, &set, &region, &screen);
    let border = make_border(mtm, &set, &region);
    let preview = PreviewPanel::new(mtm, set.primary_height);
    let session = Rc::new(Session {
        region,
        screen: screen.clone(),
        interval: Duration::from_millis(args.interval_ms),
        stitcher: RefCell::new(stitcher),
        capture: RefCell::new(None),
        bar,
        border: border.clone(),
        preview,
        controller: controller.clone(),
        timer: RefCell::new(None),
        monitor: RefCell::new(None),
        busy: Cell::new(false),
        shutting_down: Cell::new(false),
        error: RefCell::new(None),
        last_status: RefCell::new(String::new()),
        last_thumb_revision: Cell::new(None),
        demo: RefCell::new(None),
    });
    SESSION.with(|slot| *slot.borrow_mut() = Some(session.clone()));

    let monitor = install_key_monitor();
    *session.monitor.borrow_mut() = monitor;
    let timer = unsafe {
        NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
            UI_TICK.as_secs_f64(),
            &controller,
            sel!(tick:),
            None,
            true,
        )
    };
    *session.timer.borrow_mut() = Some(timer);

    // Show the overlays before opening ScreenCaptureKit: the capture filter
    // excludes this process' own windows (the border, the control bar and
    // the preview card), and it can only exclude windows that already exist.
    border.orderFrontRegardless();
    session.preview.order_front();
    app.activate();
    session.bar.panel.makeKeyAndOrderFront(None);
    session.bar.panel.makeKeyWindow();
    if args.preview {
        session.start_demo();
    } else {
        session.start_capture();
    }
    session.refresh_status();
    log::info!(
        "scroll: region {:.0}x{:.0} pt at ({:.0}, {:.0}) on display {} ({:.1}x), {}x{} px, every {} ms",
        region.w,
        region.h,
        region.x,
        region.y,
        screen.id,
        screen.scale,
        (region.w * screen.scale).round() as u32,
        (region.h * screen.scale).round() as u32,
        args.interval_ms
    );

    app.run();
    // `NSApplication::terminate` does not run Rust destructors; the session
    // has already done the explicit cleanup.
    session.cleanup_after_run();
    SESSION.with(|slot| *slot.borrow_mut() = None);
    log::info!(
        "scroll: helper finished in {:.0} ms",
        started.elapsed().as_secs_f64() * 1000.0
    );
    std::process::ExitCode::SUCCESS
}

fn resolve_region(requested: Rect, set: &ScreenSet) -> Result<(Rect, Screen), String> {
    if requested.w < 8.0 || requested.h < 8.0 {
        return Err("the region is smaller than 8 × 8 points".to_owned());
    }
    let screen = set
        .dominant_screen(requested)
        .ok_or_else(|| "no display covers the requested region".to_owned())?
        .clone();
    // Capture a single display; a region that crosses displays is cut at
    // the dominant display's edge.
    let region = requested.intersect(&screen.frame);
    if region.w < 8.0 || region.h < 8.0 {
        return Err("the region does not lie on one display".to_owned());
    }
    let pixel_w = (region.w * screen.scale).round().max(1.0) as u32;
    let pixel_h = (region.h * screen.scale).round().max(1.0) as u32;
    if pixel_w < 16 || pixel_h < 16 {
        return Err("the region is smaller than 16 × 16 pixels".to_owned());
    }
    // Make the edges land on the physical pixel grid so `sourceRect` and
    // the captured image agree exactly.
    let region = Rect::new(
        region.x,
        region.y,
        pixel_w as f64 / screen.scale,
        pixel_h as f64 / screen.scale,
    );
    let region = region.intersect(&screen.frame);
    Ok((region, screen))
}

/// The `--scroll --preview` demo area: a roomy selection centred on the
/// primary display, leaving room for the preview card on its right.
fn default_preview_region(set: &ScreenSet) -> Result<(Rect, Screen), String> {
    let screen = set
        .screens
        .first()
        .cloned()
        .ok_or_else(|| "no display is available".to_owned())?;
    let w = (screen.frame.w * 0.46).clamp(320.0, 720.0);
    let h = (screen.frame.h * 0.48).clamp(260.0, 520.0);
    let region = Rect::new(
        screen.frame.x + (screen.frame.w - w) / 2.0,
        screen.frame.y + (screen.frame.h - h) / 2.0,
        w,
        h,
    );
    resolve_region(region, set)
}

// ---------------------------------------------------------------------------
// Session: state, capture feed, actions
// ---------------------------------------------------------------------------

thread_local! {
    static SESSION: RefCell<Option<Rc<Session>>> = const { RefCell::new(None) };
}

fn with_session<R>(f: impl FnOnce(&Session) -> R) -> Option<R> {
    SESSION.with(|slot| slot.borrow().as_ref().map(|session| f(session)))
}

struct Session {
    region: Rect,
    screen: Screen,
    interval: Duration,
    stitcher: RefCell<Stitcher>,
    capture: RefCell<Option<CaptureFeed>>,
    bar: ScrollBar,
    border: Retained<NSPanel>,
    preview: PreviewPanel,
    #[allow(dead_code)]
    controller: Retained<Controller>,
    timer: RefCell<Option<Retained<NSTimer>>>,
    monitor: RefCell<Option<Retained<AnyObject>>>,
    busy: Cell<bool>,
    shutting_down: Cell<bool>,
    error: RefCell<Option<(String, Instant)>>,
    last_status: RefCell<String>,
    last_thumb_revision: Cell<Option<u64>>,
    demo: RefCell<Option<Demo>>,
}

/// `--scroll --preview`: a synthetic page scrolled on screen for visual QA.
/// It exercises the real stitcher and the real preview card without TCC.
struct Demo {
    page: DemoPage,
    index: usize,
    next_at: Instant,
    stop_at: Instant,
}

/// A light, article-like page for `--scroll --preview`: a fixed navigation
/// bar, a fixed input bar and soft tinted cards, so the QA screenshot shows
/// the real frosted chrome around recognisable content instead of a test
/// pattern. Every row has a unique landmark so the stitcher's matcher sees
/// exactly what it would see on a real page.
struct DemoPage {
    width: u32,
    header: u32,
    footer: u32,
    viewport: u32,
    content_rows: u32,
    content: Vec<u8>,
}

impl DemoPage {
    fn new() -> Self {
        let width = 720u32;
        let content_rows = 2000u32;
        let mut content = Vec::with_capacity(width as usize * content_rows as usize * 4);
        for y in 0..content_rows {
            for x in 0..width {
                content.extend_from_slice(&demo_content_pixel(x, y, width));
            }
        }
        DemoPage {
            width,
            header: 42,
            footer: 48,
            viewport: 760,
            content_rows,
            content,
        }
    }

    fn frame_height(&self) -> u32 {
        self.header + self.viewport + self.footer
    }

    fn max_scroll(&self) -> u32 {
        self.content_rows.saturating_sub(self.viewport)
    }

    fn frame(&self, scroll: u32) -> Vec<u8> {
        let scroll = scroll.min(self.max_scroll());
        let row_bytes = self.width as usize * 4;
        let mut out = Vec::with_capacity(row_bytes * self.frame_height() as usize);
        for y in 0..self.header {
            for x in 0..self.width {
                out.extend_from_slice(&demo_header_pixel(x, y, self.width));
            }
        }
        let start = scroll as usize * row_bytes;
        let end = start + self.viewport as usize * row_bytes;
        out.extend_from_slice(&self.content[start..end]);
        for y in 0..self.footer {
            for x in 0..self.width {
                out.extend_from_slice(&demo_footer_pixel(x, y, self.width));
            }
        }
        out
    }
}

fn demo_content_pixel(x: u32, y: u32, width: u32) -> [u8; 4] {
    let section = (y / 240) % 4;
    let within = y % 240;
    let mut rgb = [250, 250, 252];
    if within < 2 {
        rgb = [236, 238, 242];
    } else if (24..220).contains(&within) && x > 40 && x + 40 < width {
        rgb = match section {
            0 => [232, 240, 255],
            1 => [235, 246, 238],
            2 => [255, 241, 230],
            _ => [244, 238, 252],
        };
        let line = (within - 24) % 26;
        if line < 7 && x > 64 && x + 64 < width && !(x / 7 + within / 26).is_multiple_of(7) {
            rgb = [60, 64, 72];
        }
        if within / 26 == 3 && x > 64 && x < width / 2 && (10..24).contains(&line) {
            rgb = [174, 198, 236];
        }
    }
    // One white landmark per row keeps a long repeated card unambiguous.
    if x == (y * 37 + 11) % width {
        rgb = [255, 255, 255];
    }
    [rgb[0], rgb[1], rgb[2], 255]
}

fn demo_header_pixel(x: u32, y: u32, width: u32) -> [u8; 4] {
    if y >= 40 {
        return [225, 227, 233, 255];
    }
    let dx = x as i64 - 26;
    let dy = y as i64 - 21;
    if dx * dx + dy * dy < 49 {
        return [0, 122, 255, 255];
    }
    if x > width - 210 && x < width - 20 && (16..24).contains(&y) && x % 22 < 10 {
        return [92, 96, 104, 255];
    }
    [248, 249, 251, 255]
}

fn demo_footer_pixel(x: u32, y: u32, width: u32) -> [u8; 4] {
    if y < 8 {
        return [232, 234, 240, 255];
    }
    if x > 16 && x + 92 < width && (12..36).contains(&y) {
        return [242, 243, 247, 255];
    }
    if x + 24 > width && (18..32).contains(&y) {
        return [7, 193, 96, 255];
    }
    [250, 250, 252, 255]
}

impl Session {
    fn tick(&self) {
        if self.busy.get() || self.shutting_down.get() {
            return;
        }
        self.advance_demo();
        if self.shutting_down.get() {
            return;
        }
        // At most three frames per tick: the UI stays responsive and a
        // temporary backlog never grows into a frame queue.
        for _ in 0..3 {
            let mut disconnected = false;
            let received = {
                let mut capture = self.capture.borrow_mut();
                match capture.as_mut() {
                    Some(feed) => match feed.rx.try_recv() {
                        Ok(result) => Some(result),
                        Err(mpsc::TryRecvError::Empty) => None,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            disconnected = true;
                            None
                        }
                    },
                    None => None,
                }
            };
            if disconnected {
                self.capture.borrow_mut().take();
            }
            let Some(result) = received else { break };
            match result {
                Ok(frame) => self.ingest(frame),
                Err(message) => {
                    log::warn!("scroll: capture stopped: {message}");
                    self.set_error(&message);
                    self.capture.borrow_mut().take();
                }
            }
        }
        self.refresh_status();
    }

    fn ingest(&self, frame: CapturedFrame) {
        let view = FrameView::rgba(frame.width, frame.height, &frame.data);
        let step = self.stitcher.borrow_mut().push_frame(view);
        match &step {
            Step::Started { total_height } => {
                log::info!(
                    "scroll: first frame {}x{} px, height {total_height}",
                    frame.width,
                    frame.height
                );
            }
            Step::Appended {
                dy,
                total_height,
                confidence,
            } => {
                log::debug!("scroll: +{dy} px -> {total_height} px (confidence {confidence:.2})");
            }
            Step::Unchanged { .. } => {}
            Step::Rejected {
                reason,
                best_dy,
                resynced,
            } => {
                log::info!(
                    "scroll: rejected ({}), best {best_dy:?}{}",
                    reason.label(),
                    if *resynced { ", resynchronised" } else { "" }
                );
            }
            Step::LimitReached => {
                log::info!("scroll: height/pixel ceiling reached; stopping capture");
                self.capture.borrow_mut().take();
            }
            Step::Failed { message } => {
                log::warn!("scroll: stitching failed: {message}");
                self.set_error(message);
                self.capture.borrow_mut().take();
            }
        }
    }

    fn refresh_status(&self) {
        // A stopped capture keeps its error until the user retries; a
        // transient notice (for example "nothing to export yet") fades.
        let stopped = self.capture.borrow().is_none() && self.demo.borrow().is_none();
        let (dot, text, caption) = {
            let error = self.error.borrow();
            if let Some((_, when)) = error.as_ref()
                && (stopped || when.elapsed() < Duration::from_secs(4))
            {
                (DANGER_RED, "无法继续截图".to_owned(), "长图预览".to_owned())
            } else {
                drop(error);
                let stitcher = self.stitcher.borrow();
                let stats = stitcher.stats();
                let caption = if stats.appends == 0 {
                    "长图预览".to_owned()
                } else {
                    screen_estimate(stats.total_height, stats.viewport_height)
                };
                let (dot, text) = if stats.limit_reached {
                    (WARNING_ORANGE, "已达长度上限".to_owned())
                } else if stats.appends == 0 {
                    (SYSTEM_BLUE, "向下滚动页面".to_owned())
                } else {
                    (WECHAT_GREEN, "正在拼接…".to_owned())
                };
                (dot, text, caption)
            }
        };
        if *self.last_status.borrow() != text {
            self.bar.set_status(dot, &text);
            *self.last_status.borrow_mut() = text;
        }
        self.refresh_preview(&caption);
    }

    /// Re-renders the preview card only when the stitcher's thumbnail moved;
    /// its height and caption still update live even for tiny scrolls.
    fn refresh_preview(&self, caption: &str) {
        let revision = self.stitcher.borrow().thumbnail_revision();
        let redraw = self.last_thumb_revision.replace(Some(revision)) != Some(revision);
        let stitcher = self.stitcher.borrow();
        self.preview.update(
            stitcher.thumbnail(),
            self.region,
            &self.screen,
            caption,
            redraw,
        );
    }

    fn set_error(&self, message: &str) {
        *self.error.borrow_mut() = Some((message.to_owned(), Instant::now()));
        self.refresh_status();
    }

    fn start_demo(&self) {
        let page = DemoPage::new();
        let now = Instant::now();
        *self.demo.borrow_mut() = Some(Demo {
            page,
            index: 0,
            next_at: now,
            stop_at: now + Duration::from_secs(5),
        });
        log::info!("scroll: preview demo started");
    }

    fn advance_demo(&self) {
        let finished = {
            let mut demo = self.demo.borrow_mut();
            let Some(demo) = demo.as_mut() else {
                return;
            };
            let now = Instant::now();
            if demo.index < PREVIEW_DEMO_FRAMES.len() {
                if now >= demo.next_at {
                    let offset = PREVIEW_DEMO_FRAMES[demo.index];
                    let frame = demo.page.frame(offset);
                    let view = FrameView::rgba(demo.page.width, demo.page.frame_height(), &frame);
                    let step = self.stitcher.borrow_mut().push_frame(view);
                    demo.index += 1;
                    demo.next_at = now + Duration::from_millis(180);
                    log::debug!("scroll: preview demo frame {} -> {step:?}", demo.index);
                    if demo.index == PREVIEW_DEMO_FRAMES.len() {
                        demo.stop_at = now + Duration::from_secs(3);
                    }
                }
                return;
            }
            now >= demo.stop_at
        };
        if finished {
            let (width, height, thumb) = {
                let stitcher = self.stitcher.borrow();
                (
                    stitcher.width(),
                    stitcher.total_height(),
                    stitcher.thumbnail_bytes(),
                )
            };
            println!(
                "scroll-preview: PASS frames={} stitched={width}x{height} thumb_bytes={thumb}",
                PREVIEW_DEMO_FRAMES.len()
            );
            self.terminate();
        }
    }

    fn start_capture(&self) {
        if self.shutting_down.get() || self.capture.borrow().is_some() {
            return;
        }
        match spawn_capture(&self.screen, self.region, self.interval) {
            Ok(feed) => {
                *self.capture.borrow_mut() = Some(feed);
                log::info!(
                    "scroll: capture started for {:.0}x{:.0} pt every {} ms",
                    self.region.w,
                    self.region.h,
                    self.interval.as_millis()
                );
            }
            Err(message) => {
                log::warn!("scroll: cannot start capture: {message}");
                self.set_error(&message);
            }
        }
    }

    fn pause_capture(&self) {
        self.capture.borrow_mut().take();
    }

    fn finish(&self, mode: Finish) {
        if self.shutting_down.get() || self.busy.replace(true) {
            return;
        }
        if self.stitcher.borrow().total_height() == 0 {
            self.busy.set(false);
            self.set_error("还没有可导出的画面");
            return;
        }
        self.pause_capture();
        match mode {
            Finish::Copy => self.finish_copy(),
            Finish::Save => self.finish_save(),
            Finish::Temp => self.finish_temp(),
        }
    }

    fn finish_copy(&self) {
        let bytes = self.stitcher.borrow().output_bytes();
        let budget = self.stitcher.borrow().config().compose_max_bytes;
        if bytes <= budget {
            let width = self.stitcher.borrow().width();
            let height = self.stitcher.borrow().total_height();
            // Bind the result so the RefMut is released before the success
            // path calls `terminate` (which borrows the stitcher again).
            let result = stitcher_to_cgimage(&mut self.stitcher.borrow_mut())
                .and_then(|image| output::copy_image(&image));
            match result {
                Ok(()) => {
                    log::info!(
                        "scroll: copied {width}x{height} px ({} MiB RGBA) and exiting",
                        bytes / (1024 * 1024)
                    );
                    self.terminate();
                    return;
                }
                Err(message) => {
                    log::warn!("scroll: copy failed: {message}");
                    self.set_error(&message);
                    self.busy.set(false);
                    return;
                }
            }
        }
        // Too large for a single in-memory CGImage: write the PNG to the
        // temp directory and copy its path, exactly like the agent shortcut.
        match self.stream_temp_png() {
            Ok(path) => {
                log::info!(
                    "scroll: image is {} MiB RGBA; copied the temp path {}",
                    bytes / (1024 * 1024),
                    path.display()
                );
                self.terminate();
            }
            Err(message) => {
                log::warn!("scroll: temp PNG failed: {message}");
                self.set_error(&message);
                self.busy.set(false);
            }
        }
    }

    fn finish_save(&self) {
        // The modal save panel sits above the chrome: hide the border, the
        // preview and the bar first so the panel can never be trapped
        // behind a status-level window.
        self.hide_chrome();
        let Some(path) = choose_save_path() else {
            log::info!("scroll: save cancelled; capture resumes");
            self.busy.set(false);
            self.restore_chrome();
            if self.demo.borrow().is_none() {
                self.start_capture();
            }
            self.refresh_status();
            return;
        };
        let bytes = self.stitcher.borrow().output_bytes();
        let budget = self.stitcher.borrow().config().compose_max_bytes;
        let result = if bytes <= budget {
            stitcher_to_cgimage(&mut self.stitcher.borrow_mut())
                .and_then(|image| output::write_capture(&image, &path).map(|_| ()))
        } else {
            self.stitcher.borrow_mut().finish_png(&path).map(|_| ())
        };
        match result {
            Ok(()) => {
                log::info!(
                    "scroll: saved {} ({} MiB RGBA, {}x{}) and exiting",
                    path.display(),
                    bytes / (1024 * 1024),
                    self.stitcher.borrow().width(),
                    self.stitcher.borrow().total_height()
                );
                self.terminate();
            }
            Err(message) => {
                log::warn!("scroll: save failed: {message}");
                self.busy.set(false);
                self.restore_chrome();
                self.set_error(&message);
            }
        }
    }

    fn hide_chrome(&self) {
        self.border.orderOut(None);
        self.preview.order_out();
        self.bar.panel.orderOut(None);
    }

    fn restore_chrome(&self) {
        self.border.orderFrontRegardless();
        self.preview.order_front();
        self.bar.panel.makeKeyAndOrderFront(None);
        self.bar.panel.makeKeyWindow();
    }

    fn finish_temp(&self) {
        match self.stream_temp_png() {
            Ok(path) => {
                log::info!(
                    "scroll: temp PNG {} and path copied; exiting",
                    path.display()
                );
                self.terminate();
            }
            Err(message) => {
                log::warn!("scroll: temp PNG failed: {message}");
                self.set_error(&message);
                self.busy.set(false);
            }
        }
    }

    /// Streams the final image to `/tmp/koma/koma-….png` and puts the path
    /// on the clipboard (the agent hand-off).
    fn stream_temp_png(&self) -> Result<PathBuf, String> {
        let dir = output::temp_dir()?;
        let path = dir.join(output::default_png_name());
        self.stitcher.borrow_mut().finish_png(&path)?;
        output::copy_text(&path.to_string_lossy())?;
        Ok(path)
    }

    fn cancel(&self) {
        if self.shutting_down.get() {
            return;
        }
        log::info!("scroll: cancelled");
        self.terminate();
    }

    fn terminate(&self) {
        if self.shutting_down.replace(true) {
            return;
        }
        self.pause_capture();
        if let Some(monitor) = self.monitor.borrow_mut().take() {
            // SAFETY: a monitor returned by addLocalMonitor… above.
            unsafe { NSEvent::removeMonitor(&monitor) };
        }
        if let Some(timer) = self.timer.borrow_mut().take() {
            timer.invalidate();
        }
        self.stitcher.borrow_mut().cleanup();
        let stats = self.stitcher.borrow().stats();
        self.preview.order_out();
        self.demo.borrow_mut().take();
        self.border.close();
        self.bar.panel.close();
        log::info!(
            "scroll: exiting with {} px ({} content, {} frames seen, {} used, {} appends, {} rejections, {} resyncs, spool {} KiB, last dy {:?} mad {:?} conf {:?})",
            stats.total_height,
            stats.content_height,
            stats.frames_seen,
            stats.frames_used,
            stats.appends,
            stats.rejections,
            stats.resyncs,
            stats.spool_bytes / 1024,
            stats.last_dy,
            stats.last_mad,
            stats.last_confidence
        );
        if let Some(mtm) = MainThreadMarker::new() {
            NSApplication::sharedApplication(mtm).terminate(None);
        } else {
            std::process::exit(0);
        }
    }

    fn cleanup_after_run(&self) {
        self.shutting_down.set(true);
        self.pause_capture();
        self.preview.order_out();
        self.demo.borrow_mut().take();
        self.stitcher.borrow_mut().cleanup();
    }
}

#[derive(Clone, Copy)]
enum Finish {
    Copy,
    Save,
    Temp,
}

// ---------------------------------------------------------------------------
// UI: border, bar, controller, key monitor
// ---------------------------------------------------------------------------

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ()]
    #[name = "KomaScrollBorderView"]
    struct ScrollBorderView;

    unsafe impl NSObjectProtocol for ScrollBorderView {}

    impl ScrollBorderView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            let bounds = self.bounds();
            // A soft, short halo outside the crisp edge: the same selection
            // blue as the main overlay (#2985FF), never a neon ring.
            let glow: [(f64, f64, f64); 3] = [(8.0, 9.0, 0.05), (5.0, 6.0, 0.09), (2.5, 3.0, 0.16)];
            for (outset, width, alpha) in glow {
                let x = GLOW - outset;
                let y = GLOW - outset;
                let rect = NSRect::new(
                    NSPoint::new(x, y),
                    NSSize::new(
                        (bounds.size.width - 2.0 * x).max(2.0),
                        (bounds.size.height - 2.0 * y).max(2.0),
                    ),
                );
                let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                    rect,
                    2.0 + outset,
                    2.0 + outset,
                );
                path.setLineWidth(width);
                ns_color(SELECT_BLUE, alpha).setStroke();
                path.stroke();
            }
            // The edge itself: 1.5 pt sharp, centred exactly on the region.
            let edge = GLOW - 0.75;
            let rect = NSRect::new(
                NSPoint::new(edge, edge),
                NSSize::new(
                    (bounds.size.width - 2.0 * edge).max(1.5),
                    (bounds.size.height - 2.0 * edge).max(1.5),
                ),
            );
            let path = NSBezierPath::bezierPathWithRect(rect);
            path.setLineWidth(1.5);
            ns_color(SELECT_BLUE, 0.98).setStroke();
            path.stroke();
        }
    }
);

impl ScrollBorderView {
    fn new(size: NSSize) -> Retained<Self> {
        let mtm = MainThreadMarker::new().expect("the border is made on the main thread");
        let view = Self::alloc(mtm).set_ivars(());
        // SAFETY: NSView's designated initializer, on the main thread.
        unsafe {
            msg_send![
                super(view),
                initWithFrame: NSRect::new(NSPoint::new(0.0, 0.0), size)
            ]
        }
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ()]
    #[name = "KomaScrollController"]
    struct Controller;

    unsafe impl NSObjectProtocol for Controller {}

    impl Controller {
        #[unsafe(method(tick:))]
        fn tick(&self, _timer: Option<&NSTimer>) {
            with_session(Session::tick);
        }

        #[unsafe(method(finishCopy:))]
        fn finish_copy(&self, _sender: Option<&NSButton>) {
            with_session(|s| s.finish(Finish::Copy));
        }

        #[unsafe(method(saveScroll:))]
        fn save(&self, _sender: Option<&NSButton>) {
            with_session(|s| s.finish(Finish::Save));
        }

        #[unsafe(method(tempScroll:))]
        fn temp(&self, _sender: Option<&NSButton>) {
            with_session(|s| s.finish(Finish::Temp));
        }

        #[unsafe(method(cancelScroll:))]
        fn cancel(&self, _sender: Option<&NSButton>) {
            with_session(Session::cancel);
        }
    }
);

impl Controller {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        // SAFETY: NSObject's initializer, on the main thread.
        unsafe { msg_send![super(Self::alloc(mtm).set_ivars(())), init] }
    }
}

// A borderless panel that may become key. A plain `NSWindow` with the
// borderless style cannot, and a titled one would draw the standard traffic
// lights over our status text; overriding the two key-window questions is
// the smallest clean way to get keyboard focus without a titlebar.
define_class!(
    #[unsafe(super(NSPanel))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ()]
    #[name = "KomaScrollBarPanel"]
    struct ScrollBarPanel;

    unsafe impl NSObjectProtocol for ScrollBarPanel {}

    impl ScrollBarPanel {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            true
        }

        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main_window(&self) -> bool {
            false
        }
    }
);

impl ScrollBarPanel {
    fn new(frame: NSRect) -> Retained<Self> {
        let mtm = MainThreadMarker::new().expect("the bar is made on the main thread");
        let panel = Self::alloc(mtm).set_ivars(());
        // SAFETY: NSPanel's designated initializer, on the main thread.
        unsafe {
            msg_send![
                super(panel),
                initWithContentRect: frame,
                styleMask: NSWindowStyleMask::Borderless,
                backing: NSBackingStoreType::Buffered,
                defer: false
            ]
        }
    }
}

fn make_border(mtm: MainThreadMarker, set: &ScreenSet, region: &Rect) -> Retained<NSPanel> {
    let primary = set.primary_height;
    let frame = Rect::new(
        region.x - GLOW,
        region.y - GLOW,
        region.w + 2.0 * GLOW,
        region.h + 2.0 * GLOW,
    );
    let appkit = NSRect::new(
        NSPoint::new(frame.x, primary - frame.y - frame.h),
        NSSize::new(frame.w, frame.h),
    );
    // SAFETY: NSPanel's designated initializer, on the main thread. A
    // borderless transparent panel is enough: it never becomes key and
    // never receives the pointer.
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(mtm),
        appkit,
        NSWindowStyleMask::Borderless,
        NSBackingStoreType::Buffered,
        false,
    );
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setHasShadow(false);
    panel.setLevel(NSStatusWindowLevel);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    panel.setIgnoresMouseEvents(true);
    panel.setHidesOnDeactivate(false);
    // SAFETY: koma keeps the panel alive for the helper's lifetime.
    unsafe { panel.setReleasedWhenClosed(false) };
    let view = ScrollBorderView::new(NSSize::new(frame.w, frame.h));
    panel.setContentView(Some(&view));
    panel
}

fn make_bar(
    mtm: MainThreadMarker,
    controller: &Controller,
    set: &ScreenSet,
    region: &Rect,
    screen: &Screen,
) -> ScrollBar {
    let origin = bar_origin(*region, screen.frame, (BAR_WIDTH, BAR_HEIGHT), BAR_GAP);
    let appkit = NSRect::new(
        NSPoint::new(origin.x, set.primary_height - origin.y - BAR_HEIGHT),
        NSSize::new(BAR_WIDTH, BAR_HEIGHT),
    );
    // A borderless panel of our key-capable subclass: no titlebar, no
    // traffic lights, but Esc/Enter still reach the local key monitor.
    let panel = ScrollBarPanel::new(appkit);
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setHasShadow(true);
    panel.setLevel(NSStatusWindowLevel);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    panel.setBecomesKeyOnlyIfNeeded(false);
    panel.setHidesOnDeactivate(false);
    if let Some(appearance) = aqua_appearance() {
        panel.setAppearance(Some(&appearance));
    }
    // SAFETY: koma keeps the panel alive for the helper's lifetime.
    unsafe { panel.setReleasedWhenClosed(false) };
    panel.setMovable(false);

    let view = NSView::initWithFrame(
        NSView::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(BAR_WIDTH, BAR_HEIGHT)),
    );
    let (effect, fill) = frosted_background(mtm, BAR_WIDTH, BAR_HEIGHT, BAR_RADIUS);
    view.addSubview(&effect);
    view.addSubview(&fill);

    let dot = NSView::initWithFrame(
        NSView::alloc(mtm),
        NSRect::new(
            NSPoint::new(12.0, (BAR_HEIGHT - 7.0) / 2.0),
            NSSize::new(7.0, 7.0),
        ),
    );
    dot.setWantsLayer(true);
    if let Some(layer) = dot.layer() {
        layer.setBackgroundColor(Some(&*cg_color(SYSTEM_BLUE, 1.0)));
        layer.setCornerRadius(3.5);
    }
    view.addSubview(&dot);

    let status = NSTextField::labelWithString(&NSString::from_str("向下滚动页面"), mtm);
    status.setFont(Some(&NSFont::systemFontOfSize(12.5)));
    status.setTextColor(Some(&ns_color(INK, 1.0)));
    status.setAlignment(NSTextAlignment::Left);
    status.setFrame(NSRect::new(
        NSPoint::new(26.0, (BAR_HEIGHT - 18.0) / 2.0),
        NSSize::new(91.0, 18.0),
    ));
    view.addSubview(&status);

    view.addSubview(&divider(mtm, 127.0));

    // The four actions, left to right, all on the pale capsule: save, the
    // agent hand-off path, cancel, and the green finish that copies.
    let button_y = (BAR_HEIGHT - 28.0) / 2.0;
    let specs: [(&str, Sel, f64, f64, u32, u32); 4] = [
        ("保存", sel!(saveScroll:), 138.0, 54.0, SECONDARY_FILL, INK),
        (
            "复制路径",
            sel!(tempScroll:),
            200.0,
            78.0,
            SECONDARY_FILL,
            INK,
        ),
        (
            "取消",
            sel!(cancelScroll:),
            286.0,
            54.0,
            SECONDARY_FILL,
            DANGER_RED,
        ),
        (
            "完成",
            sel!(finishCopy:),
            348.0,
            60.0,
            WECHAT_GREEN,
            0xFFFFFF,
        ),
    ];
    for (title, action, x, width, fill_color, ink) in specs {
        let button = make_button(
            mtm,
            controller,
            title,
            action,
            NSRect::new(NSPoint::new(x, button_y), NSSize::new(width, 28.0)),
            fill_color,
            ink,
        );
        view.addSubview(&button);
    }

    panel.setContentView(Some(&view));
    ScrollBar { panel, status, dot }
}

/// The scrolling helper's light frosted capsule: `NSVisualEffectView`
/// (Popover, behind-window blending) under a pale `rgba(248,249,251,0.94)`
/// fill with a 0.5 pt hairline. Returns the material view and the fill; the
/// caller inserts both and then adds its content above them.
fn frosted_background(
    mtm: MainThreadMarker,
    width: f64,
    height: f64,
    radius: f64,
) -> (Retained<NSVisualEffectView>, Retained<NSView>) {
    let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, height));
    let effect = NSVisualEffectView::initWithFrame(NSVisualEffectView::alloc(mtm), frame);
    effect.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    effect.setMaterial(NSVisualEffectMaterial::Popover);
    effect.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
    effect.setState(NSVisualEffectState::Active);
    effect.setWantsLayer(true);
    if let Some(appearance) = aqua_appearance() {
        effect.setAppearance(Some(&appearance));
    }
    if let Some(layer) = effect.layer() {
        layer.setCornerRadius(radius);
        layer.setMasksToBounds(true);
    }

    let fill = NSView::initWithFrame(NSView::alloc(mtm), frame);
    fill.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    fill.setWantsLayer(true);
    if let Some(layer) = fill.layer() {
        layer.setBackgroundColor(Some(&*cg_color(PANEL_BG, PANEL_ALPHA)));
        layer.setCornerRadius(radius);
        layer.setBorderWidth(0.5);
        layer.setBorderColor(Some(&*cg_color(HAIRLINE, HAIRLINE_ALPHA)));
    }
    (effect, fill)
}

fn make_button(
    mtm: MainThreadMarker,
    controller: &Controller,
    title: &str,
    action: Sel,
    frame: NSRect,
    fill: u32,
    ink: u32,
) -> Retained<NSButton> {
    // SAFETY: AppKit's button factory; the controller outlives the helper
    // and the selector is implemented above.
    let button = unsafe {
        NSButton::buttonWithTitle_target_action(
            &NSString::from_str(title),
            Some(controller as &AnyObject),
            Some(action),
            mtm,
        )
    };
    button.setBezelStyle(NSBezelStyle::Push);
    button.setControlSize(NSControlSize::Small);
    button.setBordered(false);
    button.setFocusRingType(NSFocusRingType::None);
    button.setWantsLayer(true);
    if let Some(layer) = button.layer() {
        layer.setBackgroundColor(Some(&*cg_color(fill, 1.0)));
        layer.setCornerRadius(BUTTON_RADIUS);
    }
    button.setAttributedTitle(&attributed_title(title, 12.0, ink, 1.0));
    button.setFrame(frame);
    button
}

fn attributed_title(text: &str, size: f64, ink: u32, alpha: f64) -> Retained<NSAttributedString> {
    let font = NSFont::systemFontOfSize(size);
    let color = ns_color(ink, alpha);
    // SAFETY: the attribute-name statics are immutable AppKit constants.
    let keys = unsafe { [NSFontAttributeName, NSForegroundColorAttributeName] };
    let values: [&AnyObject; 2] = [&*font as &AnyObject, &*color as &AnyObject];
    let attributes = NSDictionary::from_slices(&keys, &values);
    // SAFETY: font and colour are the documented value types for these keys.
    unsafe { NSAttributedString::new_with_attributes(&NSString::from_str(text), &attributes) }
}

fn divider(mtm: MainThreadMarker, x: f64) -> Retained<NSView> {
    let view = NSView::initWithFrame(
        NSView::alloc(mtm),
        NSRect::new(
            NSPoint::new(x, (BAR_HEIGHT - 18.0) / 2.0),
            NSSize::new(1.0, 18.0),
        ),
    );
    view.setWantsLayer(true);
    if let Some(layer) = view.layer() {
        layer.setBackgroundColor(Some(&*cg_color(HAIRLINE, HAIRLINE_ALPHA)));
    }
    view
}

fn cg_color(hex: u32, alpha: f64) -> CFRetained<CGColor> {
    CGColor::new_generic_rgb(
        ((hex >> 16) & 0xFF) as f64 / 255.0,
        ((hex >> 8) & 0xFF) as f64 / 255.0,
        (hex & 0xFF) as f64 / 255.0,
        alpha,
    )
}

fn ns_color(hex: u32, alpha: f64) -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(
        ((hex >> 16) & 0xFF) as f64 / 255.0,
        ((hex >> 8) & 0xFF) as f64 / 255.0,
        (hex & 0xFF) as f64 / 255.0,
        alpha,
    )
}

fn aqua_appearance() -> Option<Retained<NSAppearance>> {
    // SAFETY: the appearance-name statics are immutable AppKit constants.
    NSAppearance::appearanceNamed(unsafe { NSAppearanceNameAqua })
}

/// The light, frosted control capsule. Owned by [`Session`] for the helper's
/// lifetime; its dot and text carry the human status.
struct ScrollBar {
    panel: Retained<ScrollBarPanel>,
    status: Retained<NSTextField>,
    dot: Retained<NSView>,
}

impl ScrollBar {
    fn set_status(&self, color: u32, text: &str) {
        let _animations = ca::NoAnimations::new();
        if let Some(layer) = self.dot.layer() {
            layer.setBackgroundColor(Some(&*cg_color(color, 1.0)));
        }
        self.status.setStringValue(&NSString::from_str(text));
    }
}

/// The live long-image preview card: a 136 pt pale-frosted panel that grows
/// with the stitched image and always shows the newest rows at its bottom.
/// Its window is click-through and is excluded from ScreenCaptureKit by the
/// helper's own-window exclusion.
struct PreviewPanel {
    panel: Retained<NSPanel>,
    effect: Retained<NSVisualEffectView>,
    card: Retained<NSView>,
    clip: Retained<CALayer>,
    image: Retained<CALayer>,
    edge: Retained<CALayer>,
    label: Retained<NSTextField>,
    primary_height: f64,
    card_height: Cell<f64>,
    visible: Cell<bool>,
    caption: RefCell<String>,
}

impl PreviewPanel {
    fn new(mtm: MainThreadMarker, primary_height: f64) -> Self {
        let width = PREVIEW_WIDTH + 2.0 * PREVIEW_SHADOW_PAD;
        let height = PREVIEW_MIN_HEIGHT + 2.0 * PREVIEW_SHADOW_PAD;
        let appkit = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, height));
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            appkit,
            NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            false,
        );
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(false);
        panel.setLevel(NSStatusWindowLevel);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        panel.setIgnoresMouseEvents(true);
        panel.setHidesOnDeactivate(false);
        if let Some(appearance) = aqua_appearance() {
            panel.setAppearance(Some(&appearance));
        }
        // SAFETY: koma keeps the panel alive for the helper's lifetime.
        unsafe { panel.setReleasedWhenClosed(false) };

        let root = NSView::initWithFrame(
            NSView::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, height)),
        );
        let (effect, card) = frosted_background(mtm, PREVIEW_WIDTH, PREVIEW_MIN_HEIGHT, BAR_RADIUS);
        // The card needs its own soft shadow and must not clip its sublayers
        // (the thumbnail clip layer does the clipping), so the shared pale
        // fill is adjusted to a shadow-casting card here.
        if let Some(layer) = card.layer() {
            layer.setMasksToBounds(false);
            layer.setShadowColor(Some(&*cg_color(0x000000, 0.16)));
            layer.setShadowOpacity(1.0);
            layer.setShadowRadius(10.0);
            layer.setShadowOffset(CGSize::new(0.0, -2.0));
        }
        let card_origin = NSPoint::new(PREVIEW_SHADOW_PAD, PREVIEW_SHADOW_PAD);
        effect.setFrame(NSRect::new(
            card_origin,
            NSSize::new(PREVIEW_WIDTH, PREVIEW_MIN_HEIGHT),
        ));
        card.setFrame(NSRect::new(
            card_origin,
            NSSize::new(PREVIEW_WIDTH, PREVIEW_MIN_HEIGHT),
        ));

        let clip = CALayer::new();
        clip.setMasksToBounds(true);
        clip.setCornerRadius(6.0);
        clip.setBackgroundColor(Some(&*cg_color(0xFFFFFF, 0.55)));
        let image = CALayer::new();
        image.setContentsScale(PREVIEW_SCALE);
        let edge = CALayer::new();
        edge.setBackgroundColor(Some(&*cg_color(SYSTEM_BLUE, 0.85)));
        edge.setHidden(true);
        clip.addSublayer(&image);
        clip.addSublayer(&edge);
        if let Some(layer) = card.layer() {
            layer.addSublayer(&clip);
        }

        let label = NSTextField::labelWithString(&NSString::from_str("长图预览"), mtm);
        label.setFont(Some(&NSFont::systemFontOfSize(10.5)));
        label.setTextColor(Some(&ns_color(MUTED_INK, 1.0)));
        label.setAlignment(NSTextAlignment::Center);
        label.setFrame(NSRect::new(
            NSPoint::new(0.0, 3.0),
            NSSize::new(PREVIEW_WIDTH, 14.0),
        ));
        card.addSubview(&label);

        root.addSubview(&effect);
        root.addSubview(&card);
        panel.setContentView(Some(&root));

        PreviewPanel {
            panel,
            effect,
            card,
            clip,
            image,
            edge,
            label,
            primary_height,
            card_height: Cell::new(PREVIEW_MIN_HEIGHT),
            visible: Cell::new(false),
            caption: RefCell::new("长图预览".to_owned()),
        }
    }

    fn order_front(&self) {
        self.panel.orderFrontRegardless();
        self.visible.set(true);
    }

    fn order_out(&self) {
        self.panel.orderOut(None);
        self.visible.set(false);
    }

    fn show(&self) {
        if !self.visible.replace(true) {
            self.panel.orderFrontRegardless();
        }
    }

    /// Recomputes the card's height and placement and, when `redraw` is set,
    /// pushes the newest thumbnail rows into the card's clip layer.
    fn update(
        &self,
        thumb: Option<FrameView<'_>>,
        region: Rect,
        screen: &Screen,
        caption: &str,
        redraw: bool,
    ) {
        let card_height = preview_card_height(thumb.map_or(0, |view| view.height), region.h);
        self.card_height.set(card_height);

        let size = (PREVIEW_WIDTH, card_height);
        let Some(card_origin) = preview_card_origin(region, screen.frame, size, PREVIEW_GAP) else {
            self.order_out();
            return;
        };

        let panel_width = PREVIEW_WIDTH + 2.0 * PREVIEW_SHADOW_PAD;
        let panel_height = card_height + 2.0 * PREVIEW_SHADOW_PAD;
        let appkit = NSRect::new(
            NSPoint::new(
                card_origin.x - PREVIEW_SHADOW_PAD,
                self.primary_height - card_origin.y - card_height - PREVIEW_SHADOW_PAD,
            ),
            NSSize::new(panel_width, panel_height),
        );

        let _animations = ca::NoAnimations::new();
        if self.panel.frame() != appkit {
            log::debug!(
                "scroll: preview card at ({:.0}, {:.0}) {:.0}x{:.0} pt",
                card_origin.x,
                card_origin.y,
                PREVIEW_WIDTH,
                card_height
            );
            self.panel.setFrame_display(appkit, true);
        }

        let card_frame = NSRect::new(
            NSPoint::new(PREVIEW_SHADOW_PAD, PREVIEW_SHADOW_PAD),
            NSSize::new(PREVIEW_WIDTH, card_height),
        );
        self.effect.setFrame(card_frame);
        self.card.setFrame(card_frame);

        let clip_height = (card_height - 2.0 * PREVIEW_PADDING - PREVIEW_LABEL_HEIGHT).max(0.0);
        self.clip.setFrame(CGRect::new(
            CGPoint::new(PREVIEW_PADDING, PREVIEW_PADDING + PREVIEW_LABEL_HEIGHT),
            CGSize::new(PREVIEW_THUMB_WIDTH, clip_height),
        ));
        self.edge.setFrame(CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(PREVIEW_THUMB_WIDTH, 2.0),
        ));

        if *self.caption.borrow() != caption {
            *self.caption.borrow_mut() = caption.to_owned();
            self.label.setStringValue(&NSString::from_str(caption));
        }

        let Some(thumb) = thumb else {
            // SAFETY: clearing a CALayer's contents is safe.
            unsafe { self.image.setContents(None) };
            self.edge.setHidden(true);
            self.show();
            return;
        };

        let image_height = thumb.height as f64 / PREVIEW_SCALE;
        let image_y = (clip_height - image_height).max(0.0);
        self.image.setFrame(CGRect::new(
            CGPoint::new(0.0, image_y),
            CGSize::new(PREVIEW_THUMB_WIDTH, image_height),
        ));
        let overflow = thumb.height as f64 / PREVIEW_SCALE > clip_height + 0.01;
        self.edge.setHidden(!overflow);

        if redraw {
            match self.render(thumb) {
                Ok(image) => ca::set_layer_image(&self.image, &image),
                Err(message) => log::warn!("scroll: preview render failed: {message}"),
            }
        }
        self.show();
    }

    /// Freezes the retained thumbnail rows into one exact-size CGImage.
    /// The buffer itself is at most 248 × 2000 RGBA (1.9 MiB); this render
    /// is a short-lived copy the layer retains, never a second long image.
    fn render(&self, thumb: FrameView<'_>) -> Result<CFRetained<CGImage>, String> {
        rgba_to_cgimage(thumb.width, thumb.height, thumb.data)
    }
}

/// The card's height: the retained preview rows at 124 pt wide (248 px at
/// @2×), plus the padding and the caption strip, smoothly clamped between
/// 96 pt and `min(region height, 520 pt)`. Pure geometry so it is testable.
fn preview_card_height(thumb_height: u32, region_height: f64) -> f64 {
    let max_height = region_height.clamp(1.0, PREVIEW_MAX_HEIGHT);
    let min_height = PREVIEW_MIN_HEIGHT.min(max_height);
    let image_height = thumb_height as f64 / PREVIEW_SCALE;
    (image_height + 2.0 * PREVIEW_PADDING + PREVIEW_LABEL_HEIGHT).clamp(min_height, max_height)
}

/// Where the preview card's top-left corner goes: 12 pt right of the region,
/// else 12 pt left, else nowhere (the card would cover the selection). Pure
/// geometry so it is testable.
fn preview_card_origin(region: Rect, screen: Rect, size: (f64, f64), gap: f64) -> Option<Point> {
    let right_room = screen.right() - (region.right() + gap);
    let left_room = region.x - gap - screen.x;
    let x = if right_room >= size.0 {
        region.right() + gap
    } else if left_room >= size.0 {
        region.x - gap - size.0
    } else {
        return None;
    };
    let top = region
        .y
        .clamp(screen.y, (screen.bottom() - size.1).max(screen.y));
    Some(Point::new(x, top))
}

/// The preview's caption in plain language: screenfuls, never pixels or
/// frame counts. `1.8` keeps one decimal; `2` stays an integer.
fn screen_estimate(stitched_height: u32, viewport_height: u32) -> String {
    if viewport_height == 0 {
        return "长图预览".to_owned();
    }
    let ratio = stitched_height as f64 / viewport_height as f64;
    let rounded = (ratio * 10.0).round() / 10.0;
    if (rounded - rounded.round()).abs() < 1e-9 {
        format!("约 {:.0} 屏", rounded)
    } else {
        format!("约 {:.1} 屏", rounded)
    }
}

/// Where the control bar goes: below the region, else above, else to the
/// right/left, clamped inside the display. Pure geometry so it is testable.
fn bar_origin(region: Rect, screen: Rect, size: (f64, f64), gap: f64) -> Point {
    let centered_x = region.center().x - size.0 / 2.0;
    let candidates = [
        Point::new(centered_x, region.bottom() + gap),
        Point::new(centered_x, region.y - size.1 - gap),
        Point::new(region.right() + gap, region.y),
        Point::new(region.x - size.0 - gap, region.y),
    ];
    let margin = 4.0;
    let fits = |p: Point| {
        p.x >= screen.x + margin
            && p.y >= screen.y + margin
            && p.x + size.0 <= screen.right() - margin
            && p.y + size.1 <= screen.bottom() - margin
    };
    if let Some(&point) = candidates.iter().find(|point| fits(**point)) {
        return point;
    }
    let fallback = candidates[0];
    Point::new(
        fallback.x.clamp(
            screen.x + 4.0,
            (screen.right() - size.0 - 4.0).max(screen.x + 4.0),
        ),
        fallback.y.clamp(
            screen.y + 4.0,
            (screen.bottom() - size.1 - 4.0).max(screen.y + 4.0),
        ),
    )
}

fn choose_save_path() -> Option<PathBuf> {
    let mtm = MainThreadMarker::new()?;
    let panel = NSSavePanel::savePanel(mtm);
    panel.setNameFieldStringValue(&NSString::from_str(&output::default_png_name()));
    panel.setTitle(Some(&NSString::from_str("保存滚动长截图")));
    panel.setPrompt(Some(&NSString::from_str("保存")));
    if let Some(appearance) = aqua_appearance() {
        panel.setAppearance(Some(&appearance));
    }
    // The chrome is already ordered out; putting the panel at the status
    // level keeps it above any other floating window so it can never get
    // trapped behind one.
    panel.setLevel(NSStatusWindowLevel);
    panel.center();
    if panel.runModal() != 1 {
        return None;
    }
    let url = panel.URL()?;
    let path = url.path()?;
    Some(PathBuf::from(path.to_string()))
}

/// Local key monitor: Esc cancels, Enter copies, ⌘C/⌘S/⌘W are the familiar
/// shortcuts. It consumes only keys it handles; everything else continues
/// down the responder chain.
fn install_key_monitor() -> Option<Retained<AnyObject>> {
    let block = RcBlock::new(|event: NonNull<NSEvent>| -> *mut NSEvent {
        // While a save panel or a completion is in progress, let the modal
        // window handle Esc/Enter itself.
        if with_session(|s| s.busy.get() || s.shutting_down.get()) == Some(true) {
            return event.as_ptr();
        }
        // SAFETY: AppKit passes a valid event to the monitor.
        let event_ref = unsafe { event.as_ref() };
        let key = event_ref.keyCode();
        let flags = event_ref.modifierFlags();
        let command = flags.contains(NSEventModifierFlags::Command);
        let handled = match key {
            53 => {
                with_session(Session::cancel);
                true
            }
            36 | 76 if !command => {
                with_session(|s| s.finish(Finish::Copy));
                true
            }
            8 if command => {
                with_session(|s| s.finish(Finish::Copy));
                true
            }
            1 if command => {
                with_session(|s| s.finish(Finish::Save));
                true
            }
            13 if command => {
                with_session(Session::cancel);
                true
            }
            _ => false,
        };
        if handled {
            std::ptr::null_mut()
        } else {
            event.as_ptr()
        }
    });
    // SAFETY: the block returns either the same event pointer or null
    // (consumed), as AppKit requires; the monitor is removed in
    // `Session::terminate`.
    unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &block) }
}

// ---------------------------------------------------------------------------
// ScreenCaptureKit: one region, one frame at a time
// ---------------------------------------------------------------------------

struct CapturedFrame {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

struct CaptureFeed {
    stop: Arc<AtomicBool>,
    rx: Receiver<Result<CapturedFrame, String>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for CaptureFeed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_capture(screen: &Screen, region: Rect, interval: Duration) -> Result<CaptureFeed, String> {
    let (tx, rx) = mpsc::sync_channel::<Result<CapturedFrame, String>>(1);
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = stop.clone();
    let screen = screen.clone();
    let handle = std::thread::Builder::new()
        .name("koma-scroll-capture".to_owned())
        .spawn(move || capture_loop(screen, region, interval, tx, worker_stop))
        .map_err(|e| format!("cannot start the capture thread: {e}"))?;
    Ok(CaptureFeed {
        stop,
        rx,
        handle: Some(handle),
    })
}

fn capture_loop(
    screen: Screen,
    region: Rect,
    interval: Duration,
    tx: SyncSender<Result<CapturedFrame, String>>,
    stop: Arc<AtomicBool>,
) {
    let started = Instant::now();
    let capture = match RegionCapturer::connect(&screen, region) {
        Ok(capture) => capture,
        Err(message) => {
            let _ = tx.try_send(Err(message));
            return;
        }
    };
    log::info!(
        "scroll: ScreenCaptureKit region ready in {:.0} ms",
        started.elapsed().as_secs_f64() * 1000.0
    );
    let mut next = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let frame = capture.capture();
        match tx.try_send(frame) {
            Ok(()) => {}
            // A full channel means the main thread is busy; dropping this
            // frame is better than growing a frame queue.
            Err(mpsc::TrySendError::Full(_)) => {}
            Err(mpsc::TrySendError::Disconnected(_)) => break,
        }
        next += interval;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            next = now;
        }
    }
}

struct RegionCapturer {
    filter: Retained<SCContentFilter>,
    config: Retained<SCStreamConfiguration>,
    width: u32,
    height: u32,
}

impl RegionCapturer {
    fn connect(screen: &Screen, region: Rect) -> Result<Self, String> {
        let wanted = screen.id;
        let (tx, rx) = mpsc::channel::<Result<(usize, Vec<usize>), String>>();
        let block = RcBlock::new(
            move |content: *mut SCShareableContent, error: *mut NSError| {
                let result = if !error.is_null() {
                    Err(ns_error(error))
                } else if content.is_null() {
                    Err("ScreenCaptureKit returned no content".to_owned())
                } else {
                    // SAFETY: the callback owns a valid object for its
                    // duration; only ids and +1 pointers cross the channel.
                    let content = unsafe { &*content };
                    let displays = unsafe { content.displays() };
                    let mut display = None;
                    for candidate in displays.iter() {
                        // SAFETY: an object in the callback's array.
                        if unsafe { candidate.displayID() } == wanted {
                            display = Some(Retained::into_raw(candidate));
                            break;
                        }
                    }
                    match display {
                        None => Err(format!("no SCDisplay for display {wanted}")),
                        Some(display) => {
                            // Exclude koma's own windows (the glow border,
                            // the control bar and the live preview card):
                            // they must never appear in the stitched image,
                            // even if the requested region lies under them.
                            let mut excluded = Vec::new();
                            let pid = std::process::id() as i32;
                            // SAFETY: an object in the callback's content.
                            let windows = unsafe { content.windows() };
                            for window in windows.iter() {
                                // SAFETY: an object in the callback's array.
                                let ours = unsafe { window.owningApplication() }
                                    .is_some_and(|app| unsafe { app.processID() } == pid);
                                if ours {
                                    excluded.push(Retained::into_raw(window) as usize);
                                }
                            }
                            Ok((display as usize, excluded))
                        }
                    }
                };
                if let Err(mpsc::SendError(Ok((display, windows)))) = tx.send(result) {
                    // The receiver vanished between the call and the
                    // callback; reclaim every +1 reference instead of
                    // leaking them.
                    // SAFETY: both came from `Retained::into_raw` above.
                    let _ = unsafe { Retained::from_raw(display as *mut SCDisplay) };
                    for pointer in windows {
                        let _ = unsafe { Retained::from_raw(pointer as *mut SCWindow) };
                    }
                }
            },
        );
        // SAFETY: ScreenCaptureKit's documented enumeration; the block is
        // alive until the call returns and sends plain data plus ownership.
        unsafe {
            SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
                true,
                true,
                &block,
            );
        }
        let (display_raw, windows_raw) = rx
            .recv_timeout(Duration::from_secs(8))
            .map_err(|_| "ScreenCaptureKit did not answer within 8 s".to_owned())??;
        // SAFETY: `display_raw` is the +1 reference sent by the block.
        let display = unsafe {
            Retained::from_raw(display_raw as *mut SCDisplay)
                .expect("the block sent a non-null SCDisplay")
        };
        let excluded: Vec<Retained<SCWindow>> = windows_raw
            .into_iter()
            .filter_map(|pointer| {
                // SAFETY: every pointer is a +1 SCWindow reference sent by
                // the block above.
                unsafe { Retained::from_raw(pointer as *mut SCWindow) }
            })
            .collect();
        let excluded_array = NSArray::from_retained_slice(&excluded);
        // SAFETY: AppKit/CoreGraphics' documented objects. The excluded
        // list is koma's own helper windows, never the app being captured.
        let filter = unsafe {
            SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &display,
                &excluded_array,
            )
        };
        let width = (region.w * screen.scale).round().max(1.0) as u32;
        let height = (region.h * screen.scale).round().max(1.0) as u32;
        let config = unsafe { SCStreamConfiguration::new() };
        let source = CGRect::new(
            CGPoint::new(region.x - screen.frame.x, region.y - screen.frame.y),
            CGSize::new(region.w, region.h),
        );
        unsafe {
            config.setWidth(width as usize);
            config.setHeight(height as usize);
            config.setShowsCursor(false);
            config.setScalesToFit(false);
            config.setSourceRect(source);
        }
        if !excluded.is_empty() {
            log::info!(
                "scroll: excluding {} of koma's own window(s) from the capture",
                excluded.len()
            );
        }
        Ok(RegionCapturer {
            filter,
            config,
            width,
            height,
        })
    }

    fn capture(&self) -> Result<CapturedFrame, String> {
        let started = Instant::now();
        let (tx, rx) = mpsc::channel::<Result<usize, String>>();
        let block = RcBlock::new(move |image: *mut CGImage, error: *mut NSError| {
            let result = if !error.is_null() {
                Err(ns_error(error))
            } else if image.is_null() {
                Err("ScreenCaptureKit returned no image".to_owned())
            } else {
                // Take a +1 reference and send its pointer; the receiver
                // turns it back into a CFRetained. Ownership is not copied.
                let retained = unsafe { CFRetained::retain(NonNull::new_unchecked(image)) };
                Ok(CFRetained::into_raw(retained).as_ptr() as usize)
            };
            if let Err(mpsc::SendError(Ok(raw))) = tx.send(result) {
                // The receiver timed out or vanished; release the +1 image
                // instead of leaking it.
                // SAFETY: `raw` came from `CFRetained::into_raw` above.
                drop(unsafe { CFRetained::from_raw(NonNull::new_unchecked(raw as *mut CGImage)) });
            }
        });
        // SAFETY: ScreenCaptureKit's documented one-shot capture; `filter`
        // and `config` outlive the call, and the block sends an owned
        // pointer.
        unsafe {
            SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
                &self.filter,
                &self.config,
                Some(&block),
            );
        }
        let raw = rx
            .recv_timeout(Duration::from_secs(2))
            .map_err(|_| "screenshot capture did not answer within 2 s".to_owned())??;
        // SAFETY: `raw` is the +1 CF reference sent by the block.
        let image = unsafe { CFRetained::from_raw(NonNull::new_unchecked(raw as *mut CGImage)) };
        let (width, height, data) = image_to_rgba(&image)?;
        if width != self.width || height != self.height {
            log::debug!(
                "scroll: capture is {width}x{height} px, asked for {}x{}",
                self.width,
                self.height
            );
        }
        log::trace!(
            "scroll: captured {}x{} px in {:.0} ms",
            width,
            height,
            started.elapsed().as_secs_f64() * 1000.0
        );
        Ok(CapturedFrame {
            width,
            height,
            data,
        })
    }
}

fn ns_error(error: *mut NSError) -> String {
    if error.is_null() {
        return "unknown ScreenCaptureKit error".to_owned();
    }
    // SAFETY: the callback's error pointer is valid for the callback.
    let error = unsafe { &*error };
    format!(
        "ScreenCaptureKit error {}: {}",
        error.code(),
        error.localizedDescription()
    )
}

// ---------------------------------------------------------------------------
// CGImage ⇄ RGBA
// ---------------------------------------------------------------------------

/// Draws a CGImage into our own RGBA bitmap and copies the rows out. A
/// CGBitmapContext stores row 0 at the top, matching the stitcher's frame
/// format; the caller drops the image immediately.
fn image_to_rgba(image: &CGImage) -> Result<(u32, u32, Vec<u8>), String> {
    let width = CGImage::width(Some(image)) as u32;
    let height = CGImage::height(Some(image)) as u32;
    if width == 0 || height == 0 {
        return Err("the captured image is empty".to_owned());
    }
    let space = CGColorSpace::new_device_rgb().ok_or_else(|| "no RGB color space".to_owned())?;
    let info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
    let row_bytes = width as usize * 4;
    let len = row_bytes * height as usize;
    // Let CoreGraphics draw straight into the Vec we return: one frame of
    // storage, not a context plus a copy.
    let mut rgba = vec![0u8; len];
    // SAFETY: our own RGBA buffer, exactly `row_bytes * height` bytes. The
    // bitmap context borrows it for the duration of this function and does
    // not free caller-provided data.
    let ctx = unsafe {
        CGBitmapContextCreate(
            rgba.as_mut_ptr().cast(),
            width as usize,
            height as usize,
            8,
            row_bytes,
            Some(&space),
            info,
        )
    }
    .ok_or_else(|| "cannot create a frame bitmap".to_owned())?;
    CGContext::draw_image(
        Some(&ctx),
        CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(width as f64, height as f64),
        ),
        Some(image),
    );
    drop(ctx);
    Ok((width, height, rgba))
}

/// Copies RGBA rows into a CoreGraphics bitmap and freezes it as an image.
/// The context stores rows top-down, exactly like the stitcher, so the live
/// preview and the clipboard see the same orientation.
fn rgba_to_cgimage(width: u32, height: u32, rgba: &[u8]) -> Result<CFRetained<CGImage>, String> {
    let expected = width as usize * height as usize * 4;
    if rgba.len() != expected {
        return Err(format!(
            "the RGBA buffer is {} bytes, expected {expected}",
            rgba.len()
        ));
    }
    let space = CGColorSpace::new_device_rgb().ok_or_else(|| "no RGB color space".to_owned())?;
    let info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
    let row_bytes = width as usize * 4;
    // SAFETY: our own RGBA bitmap; CoreGraphics allocates the storage.
    let ctx = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            width as usize,
            height as usize,
            8,
            row_bytes,
            Some(&space),
            info,
        )
    }
    .ok_or_else(|| "cannot create the output bitmap".to_owned())?;
    // SAFETY: our own context has exactly `expected` bytes of storage.
    let data = objc2_core_graphics::CGBitmapContextGetData(Some(&ctx)) as *mut u8;
    if data.is_null() {
        return Err("the output bitmap has no storage".to_owned());
    }
    let dst = unsafe { std::slice::from_raw_parts_mut(data, expected) };
    dst.copy_from_slice(rgba);
    CGBitmapContextCreateImage(Some(&ctx))
        .ok_or_else(|| "cannot freeze the output image".to_owned())
}

/// Composes the stitcher directly into the CoreGraphics bitmap (no
/// intermediate RGBA `Vec`), then freezes it. This is the low-peak path the
/// copy/save actions use.
fn stitcher_to_cgimage(stitcher: &mut Stitcher) -> Result<CFRetained<CGImage>, String> {
    let width = stitcher.width();
    let height = stitcher.total_height();
    if width == 0 || height == 0 {
        return Err("there is no frame to compose".to_owned());
    }
    let len = width as usize * height as usize * 4;
    let space = CGColorSpace::new_device_rgb().ok_or_else(|| "no RGB color space".to_owned())?;
    let info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
    let row_bytes = width as usize * 4;
    // SAFETY: our own RGBA bitmap; CoreGraphics allocates the storage.
    let ctx = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            width as usize,
            height as usize,
            8,
            row_bytes,
            Some(&space),
            info,
        )
    }
    .ok_or_else(|| "cannot create the output bitmap".to_owned())?;
    // SAFETY: our own context has exactly `len` bytes of storage.
    let data = objc2_core_graphics::CGBitmapContextGetData(Some(&ctx)) as *mut u8;
    if data.is_null() {
        return Err("the output bitmap has no storage".to_owned());
    }
    let out = unsafe { std::slice::from_raw_parts_mut(data, len) };
    stitcher.write_rgba_into(out)?;
    CGBitmapContextCreateImage(Some(&ctx))
        .ok_or_else(|| "cannot freeze the output image".to_owned())
}

// ---------------------------------------------------------------------------
// Selftest: the full algorithm, a real PNG, no TCC or human
// ---------------------------------------------------------------------------

fn selftest() -> Result<(), String> {
    let started = Instant::now();
    let page = SyntheticPage::new(260, 28, 24, 220, 760);
    let offsets = [0u32, 40, 96, 96, 180, 310, 440, 540];
    let mut stitcher = Stitcher::new(StitchConfig::default());
    let mut appends = 0u64;
    let mut total_dy = 0u32;
    let mut previous = 0u32;
    for (i, &offset) in offsets.iter().enumerate() {
        let frame = page.frame(offset);
        let view = FrameView::rgba(page.width, page.frame_height(), &frame);
        let step = stitcher.push_frame(view);
        match step {
            Step::Started { total_height } if i == 0 => {
                if total_height != page.frame_height() {
                    return Err(format!(
                        "first frame reported {total_height}, expected {}",
                        page.frame_height()
                    ));
                }
            }
            Step::Appended { dy, .. } => {
                if dy != offset - previous {
                    return Err(format!(
                        "frame {i} matched dy={dy}, expected {}",
                        offset - previous
                    ));
                }
                appends += 1;
                total_dy += dy;
            }
            Step::Unchanged { .. } if offset == previous => {}
            other => return Err(format!("frame {i} produced {other:?}")),
        }
        previous = offset;
    }
    let stats = stitcher.stats();
    let width = stitcher.width();
    let height = stitcher.total_height();
    if height != page.total_height() {
        return Err(format!(
            "stitched height {height}, expected {}",
            page.total_height()
        ));
    }
    if stats.header_rows != page.header_height || stats.footer_rows != page.footer_height {
        return Err(format!(
            "detected chrome {} / {}, expected {} / {}",
            stats.header_rows, stats.footer_rows, page.header_height, page.footer_height
        ));
    }
    if total_dy != page.content_len() - page.viewport_height {
        return Err(format!(
            "summed dy {total_dy}, expected {}",
            page.content_len() - page.viewport_height
        ));
    }
    if stats.content_height != stitcher.content_height() {
        return Err(format!(
            "stats content {} != stitcher content {}",
            stats.content_height,
            stitcher.content_height()
        ));
    }
    if stitcher.thumbnail_bytes() > 2 * 1024 * 1024 {
        return Err(format!(
            "the live preview is {} bytes, over its 2 MiB budget",
            stitcher.thumbnail_bytes()
        ));
    }
    let expected = page.image();
    let path =
        std::env::temp_dir().join(format!("koma-scroll-selftest-{}.png", std::process::id()));
    let png_bytes = stitcher.finish_png(&path)?;
    let decoded = load_png_rgba(&path);
    let _ = std::fs::remove_file(&path);
    let (decoded_width, decoded_height, decoded) = decoded?;
    if decoded_width != width || decoded_height != height {
        return Err(format!(
            "decoded PNG is {decoded_width}x{decoded_height}, expected {width}x{height}"
        ));
    }
    let mut mismatched = 0u64;
    let mut max_delta = 0u8;
    for (&a, &b) in expected.iter().zip(decoded.iter()) {
        if a != b {
            mismatched += 1;
            max_delta = max_delta.max(a.abs_diff(b));
        }
    }
    if mismatched != 0 {
        return Err(format!(
            "{mismatched} channels differ after the PNG round trip (max delta {max_delta})"
        ));
    }
    let elapsed = started.elapsed();
    let footprint = nsh_platform_macos::perf::ProcessSampler::new()
        .sample()
        .memory
        .map(|bytes| bytes as f64 / (1024.0 * 1024.0));
    let content_h = page.viewport_height;
    let frame_bytes = page.width as u64 * page.frame_height() as u64 * 4;
    let gray_bytes = page.width as u64 * content_h as u64;
    let band_bytes = page.width as u64 * (content_h.min(384)) as u64;
    let features = content_h as u64 * 16;
    println!(
        "scroll-selftest: PASS frames={} appends={appends} stitched={width}x{height} expected={}x{} mismatches=0 max_error=0 png_bytes={png_bytes} spool_bytes={} elapsed_ms={:.1}",
        offsets.len(),
        page.width,
        page.total_height(),
        stats.spool_bytes,
        elapsed.as_secs_f64() * 1000.0
    );
    println!(
        "scroll-selftest: memory frame_rgba={frame_bytes}B gray={gray_bytes}B band={band_bytes}B features={features}B thumb={}B spool={}B footprint={}",
        stitcher.thumbnail_bytes(),
        stats.spool_bytes,
        footprint
            .map(|mb| format!("{mb:.1}MiB"))
            .unwrap_or_else(|| "unavailable".to_owned())
    );
    Ok(())
}

fn load_png_rgba(path: &Path) -> Result<(u32, u32, Vec<u8>), String> {
    let url = CFURL::from_file_path(path).ok_or_else(|| "bad PNG path".to_owned())?;
    // SAFETY: ImageIO's one-shot read of a file this helper just wrote.
    let image = unsafe {
        let source = CGImageSource::with_url(&url, None)
            .ok_or_else(|| format!("ImageIO cannot open {}", path.display()))?;
        source
            .image_at_index(0, None)
            .ok_or_else(|| format!("ImageIO cannot decode {}", path.display()))?
    };
    image_to_rgba(&image)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn the_scroll_command_line_parses_a_region() {
        let parsed = parse(&args(&[
            "--scroll",
            "--x",
            "100",
            "--y",
            "200",
            "--w",
            "400",
            "--h",
            "300",
            "--interval",
            "220",
        ]))
        .expect("valid args");
        assert_eq!(parsed.region, Some(Rect::new(100.0, 200.0, 400.0, 300.0)));
        assert_eq!(parsed.interval_ms, 220);
        assert!(!parsed.selftest);
        assert!(
            parse(&args(&["--scroll", "--selftest"]))
                .expect("selftest")
                .selftest
        );
    }

    #[test]
    fn a_scroll_needs_a_complete_positive_region() {
        assert!(parse(&args(&["--scroll"])).is_err());
        assert!(parse(&args(&["--scroll", "--x", "1", "--y", "2", "--w", "3"])).is_err());
        assert!(
            parse(&args(&[
                "--scroll", "--x", "0", "--y", "0", "--w", "0", "--h", "10"
            ]))
            .is_err()
        );
        assert!(
            parse(&args(&[
                "--scroll",
                "--x",
                "0",
                "--y",
                "0",
                "--w",
                "10",
                "--h",
                "10",
                "--interval",
                "20"
            ]))
            .is_err()
        );
    }

    #[test]
    fn the_bar_prefers_below_then_above_then_the_side() {
        let screen = Rect::new(0.0, 0.0, 1440.0, 900.0);
        let size = (400.0, 52.0);
        let region = Rect::new(200.0, 200.0, 600.0, 400.0);
        let below = bar_origin(region, screen, size, 10.0);
        assert_eq!(below, Point::new(300.0, 610.0));
        // Near the bottom: above.
        let region = Rect::new(200.0, 650.0, 600.0, 220.0);
        let above = bar_origin(region, screen, size, 10.0);
        assert_eq!(above, Point::new(300.0, 588.0));
        // Near both bottom and top edges: keep it on screen.
        let region = Rect::new(200.0, 0.0, 600.0, 900.0);
        let placed = bar_origin(region, screen, size, 10.0);
        assert!(placed.x >= 4.0 && placed.x + size.0 <= screen.right() - 4.0 + 0.001);
        assert!(placed.y >= 4.0 && placed.y + size.1 <= screen.bottom() - 4.0 + 0.001);
    }

    #[test]
    fn the_preview_sits_beside_the_selection_or_hides() {
        let screen = Rect::new(0.0, 0.0, 1440.0, 900.0);
        let size = (PREVIEW_WIDTH, 300.0);
        // Roomy right side: 12 pt from the region's right edge, top aligned.
        let region = Rect::new(200.0, 200.0, 600.0, 400.0);
        assert_eq!(
            preview_card_origin(region, screen, size, PREVIEW_GAP),
            Some(Point::new(812.0, 200.0))
        );
        // The right side is too narrow: flip to the left.
        let region = Rect::new(700.0, 200.0, 600.0, 400.0);
        assert_eq!(
            preview_card_origin(region, screen, size, PREVIEW_GAP),
            Some(Point::new(552.0, 200.0))
        );
        // Neither side leaves the 136 pt card plus its gap: hide.
        let narrow = Rect::new(0.0, 0.0, 400.0, 900.0);
        let region = Rect::new(120.0, 200.0, 160.0, 400.0);
        assert_eq!(preview_card_origin(region, narrow, size, PREVIEW_GAP), None);
    }

    #[test]
    fn the_preview_card_grows_with_the_image_and_caps() {
        // 325 preview rows are 162.5 pt at @2×, plus 12 pt of padding and
        // the 20 pt caption.
        let height = preview_card_height(325, 900.0);
        assert!((height - 194.5).abs() < 0.001, "got {height}");
        // The card never exceeds the selection or 520 pt.
        assert_eq!(preview_card_height(2000, 400.0), 400.0);
        assert_eq!(preview_card_height(2000, 900.0), 520.0);
        // ... and never drops below 96 pt for a tiny image.
        assert_eq!(preview_card_height(20, 900.0), 96.0);
    }

    #[test]
    fn the_preview_counts_screenfuls_not_pixels() {
        assert_eq!(screen_estimate(812, 812), "约 1 屏");
        assert_eq!(screen_estimate(1462, 812), "约 1.8 屏");
        assert_eq!(screen_estimate(1624, 812), "约 2 屏");
        assert_eq!(screen_estimate(1000, 0), "长图预览");
    }

    #[test]
    fn the_preview_flag_picks_its_own_region() {
        let parsed = parse(&args(&["--scroll", "--preview"])).expect("valid preview args");
        assert!(parsed.preview);
        assert_eq!(parsed.region, None);
    }

    #[test]
    fn a_region_is_clamped_to_one_display() {
        let set = ScreenSet {
            screens: vec![Screen {
                id: 1,
                frame: Rect::new(0.0, 0.0, 1000.0, 800.0),
                scale: 2.0,
            }],
            primary_height: 800.0,
        };
        let (region, screen) =
            resolve_region(Rect::new(-50.0, 700.0, 300.0, 300.0), &set).expect("clamped region");
        assert_eq!(screen.id, 1);
        assert_eq!(region, Rect::new(0.0, 700.0, 250.0, 100.0));
        assert!(resolve_region(Rect::new(2000.0, 2000.0, 100.0, 100.0), &set).is_err());
    }

    /// The capture path's row order is the stitcher's row order. A 2×2
    /// bitmap with a red top row and a blue bottom row must come back as
    /// red, then blue.
    #[cfg(target_os = "macos")]
    #[test]
    fn image_conversion_is_top_down() {
        use objc2_core_graphics::{
            CGBitmapContextCreate, CGBitmapContextCreateImage, CGColor, CGColorSpace, CGContext,
            CGImageAlphaInfo, CGImageByteOrderInfo,
        };
        let width = 2u32;
        let height = 2u32;
        let space = CGColorSpace::new_device_rgb().expect("rgb");
        let info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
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
        .expect("bitmap");
        // CG's y axis is bottom-up: red at y=1..2 (top), blue at y=0..1.
        CGContext::set_fill_color_with_color(
            Some(&ctx),
            Some(&CGColor::new_generic_rgb(1.0, 0.0, 0.0, 1.0)),
        );
        CGContext::fill_rect(
            Some(&ctx),
            CGRect::new(CGPoint::new(0.0, 1.0), CGSize::new(2.0, 1.0)),
        );
        CGContext::set_fill_color_with_color(
            Some(&ctx),
            Some(&CGColor::new_generic_rgb(0.0, 0.0, 1.0, 1.0)),
        );
        CGContext::fill_rect(
            Some(&ctx),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(2.0, 1.0)),
        );
        let image = CGBitmapContextCreateImage(Some(&ctx)).expect("image");
        let (w, h, rgba) = image_to_rgba(&image).expect("rgba");
        assert_eq!((w, h), (width, height));
        // ColorSync can slightly shift a generic RGB red; the row order is
        // what this test is about.
        assert!(
            rgba[0] > 200 && rgba[1] < 80 && rgba[2] < 80,
            "top row is red: {:?}",
            &rgba[0..4]
        );
        assert!(rgba[4] > 200 && rgba[5] < 80 && rgba[6] < 80);
        assert!(
            rgba[8] < 80 && rgba[9] < 80 && rgba[10] > 200,
            "bottom row is blue: {:?}",
            &rgba[8..12]
        );
        assert!(rgba[12] < 80 && rgba[13] < 80 && rgba[14] > 200);
    }

    /// The output bitmap and clipboard get the same top-down rows.
    #[cfg(target_os = "macos")]
    #[test]
    fn rgba_to_cgimage_keeps_the_rows() {
        let rgba = vec![
            255, 0, 0, 255, 255, 0, 0, 255, // top: red
            0, 0, 255, 255, 0, 0, 255, 255, // bottom: blue
        ];
        let image = rgba_to_cgimage(2, 2, &rgba).expect("image");
        let (_, _, back) = image_to_rgba(&image).expect("rgba");
        assert_eq!(back, rgba);
    }
}

//! `koma --scroll --x … --y … --w … --h …`: a short-lived scrolling
//! long-screenshot helper.
//!
//! The helper owns three things and nothing else:
//!
//! - a click-through, glowing border around the requested screen region
//!   (it never takes the pointer, so the wheel keeps scrolling the app
//!   below);
//! - a small floating control bar with the live stitched height, frame
//!   count and finish/save/temp/cancel actions (`Esc` cancels, `Enter`
//!   copies);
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
//! the memory gate can include it.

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
    NSAppearance, NSAppearanceNameDarkAqua, NSApplication, NSApplicationActivationPolicy,
    NSBackingStoreType, NSBezelStyle, NSBezierPath, NSButton, NSColor, NSControlSize, NSEvent,
    NSEventMask, NSEventModifierFlags, NSFont, NSPanel, NSSavePanel, NSStatusWindowLevel,
    NSTextAlignment, NSTextField, NSView, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use nsh_platform_macos::objc2_foundation::{
    NSArray, NSError, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSTimer,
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
use crate::{output, permission, screens};

/// The glow drawn outside the captured region (click-through).
const GLOW: f64 = 10.0;
/// Control-bar size in points.
const BAR_WIDTH: f64 = 568.0;
const BAR_HEIGHT: f64 = 52.0;
/// Gap between the region and the control bar.
const BAR_GAP: f64 = 10.0;
/// How often the main thread drains captured frames and updates the label.
const UI_TICK: Duration = Duration::from_millis(100);
/// Default capture cadence; the requirement's 180–250 ms band.
const DEFAULT_INTERVAL_MS: u64 = 180;

/// The parsed command line.
#[derive(Clone, Debug, PartialEq)]
struct Args {
    region: Option<Rect>,
    interval_ms: u64,
    selftest: bool,
}

fn parse(argv: &[String]) -> Result<Args, String> {
    let mut x = None;
    let mut y = None;
    let mut w = None;
    let mut h = None;
    let mut interval_ms = DEFAULT_INTERVAL_MS;
    let mut selftest = false;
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
    if !(100..=2000).contains(&interval_ms) {
        return Err("--interval must be between 100 and 2000 ms".to_owned());
    }
    Ok(Args {
        region: Some(region),
        interval_ms,
        selftest: false,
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
    let requested = args.region.expect("the parser requires a region");
    let set = screens::screen_set();
    let (region, screen) = match resolve_region(requested, &set) {
        Ok(value) => value,
        Err(message) => {
            eprintln!("koma --scroll: {message}");
            return std::process::ExitCode::FAILURE;
        }
    };

    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    if let Some(appearance) = NSAppearance::appearanceNamed(unsafe { NSAppearanceNameDarkAqua }) {
        app.setAppearance(Some(&appearance));
    }
    if !permission::granted() {
        permission::guide_and_exit();
    }

    let config = StitchConfig::default();
    let stitcher = Stitcher::new(config);
    let controller = Controller::new(mtm);
    let (bar, status) = make_bar(mtm, &controller, &set, &region, &screen);
    let border = make_border(mtm, &set, &region);
    let session = Rc::new(Session {
        region,
        screen: screen.clone(),
        interval: Duration::from_millis(args.interval_ms),
        stitcher: RefCell::new(stitcher),
        capture: RefCell::new(None),
        bar: bar.clone(),
        border: border.clone(),
        status: status.clone(),
        controller: controller.clone(),
        timer: RefCell::new(None),
        monitor: RefCell::new(None),
        busy: Cell::new(false),
        shutting_down: Cell::new(false),
        error: RefCell::new(None),
        last_status: RefCell::new(String::new()),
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
    // excludes this process' own windows, and it can only exclude windows
    // that already exist.
    border.orderFrontRegardless();
    app.activate();
    bar.makeKeyAndOrderFront(None);
    bar.makeKeyWindow();
    session.start_capture();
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
    bar: Retained<ScrollBarPanel>,
    border: Retained<NSPanel>,
    status: Retained<NSTextField>,
    #[allow(dead_code)]
    controller: Retained<Controller>,
    timer: RefCell<Option<Retained<NSTimer>>>,
    monitor: RefCell<Option<Retained<AnyObject>>>,
    busy: Cell<bool>,
    shutting_down: Cell<bool>,
    error: RefCell<Option<(String, Instant)>>,
    last_status: RefCell<String>,
}

impl Session {
    fn tick(&self) {
        if self.busy.get() || self.shutting_down.get() {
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
        let label = {
            let error = self.error.borrow();
            if let Some((message, when)) = error.as_ref()
                && when.elapsed() < Duration::from_secs(4)
            {
                format!("⚠︎ {message}")
            } else {
                drop(error);
                let stitcher = self.stitcher.borrow();
                let stats = stitcher.stats();
                if stats.total_height == 0 {
                    format!("等待第一帧… · {} 帧", stats.frames_seen)
                } else {
                    let mut text = format!(
                        "已拼接 {} px · {} 帧",
                        stats.total_height, stats.frames_seen
                    );
                    if stats.limit_reached {
                        text.push_str(" · 上限");
                    } else if stats.rejections > 0 {
                        text.push_str(" · 等待对齐…");
                    }
                    text
                }
            }
        };
        let mut last = self.last_status.borrow_mut();
        if *last != label {
            *last = label.clone();
            self.status.setStringValue(&NSString::from_str(&label));
        }
    }

    fn set_error(&self, message: &str) {
        *self.error.borrow_mut() = Some((message.to_owned(), Instant::now()));
        let text = format!("⚠︎ {message}");
        *self.last_status.borrow_mut() = text.clone();
        self.status.setStringValue(&NSString::from_str(&text));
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
        let Some(path) = choose_save_path() else {
            log::info!("scroll: save cancelled; capture resumes");
            self.busy.set(false);
            self.start_capture();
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
                self.set_error(&message);
                self.busy.set(false);
            }
        }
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
        self.border.close();
        self.bar.close();
        log::info!(
            "scroll: exiting with {} px ({} content, {} frames, {} appends, {} rejections, {} resyncs, spool {} KiB, last dy {:?} mad {:?} conf {:?})",
            stats.total_height,
            stats.content_height,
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
            // Several translucent rings outside the region: a cheap glow
            // without a compositing filter or an extra window layer.
            let rings: [(f64, f64, f64); 4] = [
                (9.0, 10.0, 0.07),
                (6.0, 7.0, 0.12),
                (3.0, 4.5, 0.22),
                (1.5, 2.0, 0.96),
            ];
            for (outset, width, alpha) in rings {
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
                    9.0 + outset,
                    9.0 + outset,
                );
                path.setLineWidth(width);
                let color = NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.20,
                    0.66,
                    1.0,
                    alpha,
                );
                color.setStroke();
                path.stroke();
            }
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
) -> (Retained<ScrollBarPanel>, Retained<NSTextField>) {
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
    // SAFETY: koma keeps the panel alive for the helper's lifetime.
    unsafe { panel.setReleasedWhenClosed(false) };
    panel.setMovable(false);

    let view = NSView::initWithFrame(
        NSView::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(BAR_WIDTH, BAR_HEIGHT)),
    );
    view.setWantsLayer(true);
    let root = CALayer::new();
    root.setFrame(CGRect::new(
        CGPoint::new(0.0, 0.0),
        CGSize::new(BAR_WIDTH, BAR_HEIGHT),
    ));
    root.setBackgroundColor(Some(&CGColor::new_generic_rgb(0.075, 0.085, 0.105, 0.985)));
    root.setCornerRadius(12.0);
    root.setBorderWidth(1.0);
    root.setBorderColor(Some(&CGColor::new_generic_rgb(1.0, 1.0, 1.0, 0.16)));
    view.setLayer(Some(&root));

    let status = NSTextField::labelWithString(&NSString::from_str("等待第一帧…"), mtm);
    status.setFont(Some(&NSFont::boldSystemFontOfSize(12.0)));
    status.setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
        0.94, 0.96, 1.0, 1.0,
    )));
    status.setAlignment(NSTextAlignment::Left);
    view.addSubview(&status);

    // Right-to-left layout: the action buttons end at the bar's right edge,
    // the live status takes the rest.
    let specs: [(&str, Sel, f64); 4] = [
        ("完成并复制", sel!(finishCopy:), 104.0),
        ("保存", sel!(saveScroll:), 62.0),
        ("临时路径", sel!(tempScroll:), 82.0),
        ("取消", sel!(cancelScroll:), 62.0),
    ];
    let pad = 12.0;
    let gap = 8.0;
    let button_y = (BAR_HEIGHT - 28.0) / 2.0;
    let mut right = BAR_WIDTH - pad;
    for (title, action, width) in specs {
        right -= width;
        // SAFETY: AppKit's button factory; the controller outlives the
        // helper and the selector is implemented above.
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
        button.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        button.setFrame(NSRect::new(
            NSPoint::new(right, button_y),
            NSSize::new(width, 28.0),
        ));
        view.addSubview(&button);
        right -= gap;
    }
    status.setFrame(NSRect::new(
        NSPoint::new(pad, button_y + 5.0),
        NSSize::new((right - pad).max(120.0), 18.0),
    ));
    panel.setContentView(Some(&view));
    // Hide after the content view is installed: with
    // `FullSizeContentView` the standard traffic lights otherwise sit on
    // top of the status text. `alphaValue` is belt and braces on macOS
    // versions that re-show them when the panel becomes key.
    (panel, status)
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
                            // Exclude koma's own windows (the glow border
                            // and the control bar): they must never appear
                            // in the stitched image, even if the requested
                            // region happens to lie under them.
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
/// The context stores rows top-down, exactly like the stitcher; the unit
/// tests use this to pin the orientation contract.
#[cfg(test)]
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
        "scroll-selftest: memory frame_rgba={frame_bytes}B gray={gray_bytes}B band={band_bytes}B features={features}B spool={}B footprint={}",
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

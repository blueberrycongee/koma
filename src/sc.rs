//! ScreenCaptureKit: one frozen frame per display, plus the Screen
//! Recording permission preflight.
//!
//! The helper asks for a single `CGImage` per display with
//! `SCScreenshotManager`; no `SCStream`, no IOSurface pool, nothing that
//! outlives the capture. The image is what the overlay's base layer shows
//! and what crop/copy/save read, so a screenshot never goes through NSH's
//! image cache or an extra decode.

use std::{
    ptr::NonNull,
    sync::mpsc,
    time::{Duration, Instant},
};

use block2::RcBlock;
use nsh_platform_macos::objc2::{AnyThread, rc::Retained};
use nsh_platform_macos::objc2_foundation::{NSArray, NSError};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColor, CGColorSpace, CGContext, CGImage,
};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCScreenshotManager, SCShareableContent, SCStreamConfiguration,
    SCWindow,
};

use crate::geometry::{Rect, Screen};

/// ScreenCaptureKit is usable and the process may read the screen.
pub fn preflight() -> bool {
    objc2_core_graphics::CGPreflightScreenCaptureAccess()
}

/// Asks the system for Screen Recording access (the user's prompt appears
/// once; later calls return the stored answer).
pub fn request() -> bool {
    objc2_core_graphics::CGRequestScreenCaptureAccess()
}

/// A connected ScreenCaptureKit session: the displays it can capture.
/// Kept in the helper only; dropping it releases the SC objects.
pub struct ScEngine {
    displays: Vec<(u32, Rect, Retained<SCDisplay>)>,
}

impl ScEngine {
    /// Enumerates displays. The first call in a process loads
    /// ScreenCaptureKit (~40–90 ms); later ones are ~15 ms.
    pub fn connect() -> Result<ScEngine, String> {
        let started = Instant::now();
        // `SCDisplay` is an Objective-C object, so ownership is moved over
        // the channel as a +1 raw pointer and rebuilt on this thread. No
        // thread-shared access ever happens.
        let (tx, rx) = mpsc::channel::<Result<Vec<(u32, Rect, usize)>, String>>();
        let block = RcBlock::new(
            move |content: *mut SCShareableContent, error: *mut NSError| {
                let result = if !error.is_null() {
                    Err(ns_error(error))
                } else if content.is_null() {
                    Err("ScreenCaptureKit returned no content".to_owned())
                } else {
                    // SAFETY: the callback owns a valid object for its
                    // duration; only ids, frames and +1 display pointers
                    // cross the channel.
                    let content = unsafe { &*content };
                    let displays = unsafe { content.displays() };
                    let mut out = Vec::with_capacity(displays.len());
                    for d in displays.iter() {
                        let f = unsafe { d.frame() };
                        let id = unsafe { d.displayID() };
                        let ptr = Retained::into_raw(d);
                        out.push((
                            id,
                            Rect::new(f.origin.x, f.origin.y, f.size.width, f.size.height),
                            ptr as usize,
                        ));
                    }
                    Ok(out)
                };
                let _ = tx.send(result);
            },
        );
        // SAFETY: ScreenCaptureKit's documented enumeration call; the block
        // is alive until the call returns and sends plain data plus owned
        // pointers.
        unsafe {
            SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
                true,
                true,
                &block,
            );
        }
        let result = rx
            .recv_timeout(Duration::from_secs(8))
            .map_err(|_| "ScreenCaptureKit did not answer within 8 s".to_owned())??;
        log::info!(
            "sc: shareable content in {:.0} ms, {} display(s)",
            started.elapsed().as_secs_f64() * 1000.0,
            result.len()
        );
        if result.is_empty() {
            return Err("ScreenCaptureKit sees no display".to_owned());
        }
        let displays = result
            .into_iter()
            .map(|(id, frame, ptr)| {
                // SAFETY: `ptr` is the +1 reference sent by the block.
                let display = unsafe {
                    Retained::from_raw(ptr as *mut SCDisplay)
                        .expect("the block sent a non-null display")
                };
                (id, frame, display)
            })
            .collect();
        Ok(ScEngine { displays })
    }

    /// Captures `screen` at its full backing resolution, no cursor.
    pub fn capture(&self, screen: &Screen) -> Result<CFRetained<CGImage>, String> {
        let Some((_, _, display)) = self.displays.iter().find(|(i, _, _)| *i == screen.id) else {
            return Err(format!("no SCDisplay for display {}", screen.id));
        };
        let started = Instant::now();
        // SAFETY: AppKit/CoreGraphics' documented objects, on the main
        // thread. The empty excluded list means "the whole display".
        let filter = unsafe {
            SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                display,
                &NSArray::<SCWindow>::array(),
            )
        };
        let config = unsafe { SCStreamConfiguration::new() };
        let width = screen.pixel_width() as usize;
        let height = screen.pixel_height() as usize;
        unsafe {
            config.setWidth(width);
            config.setHeight(height);
            config.setShowsCursor(false);
            // Do not letterbox: the output must be exactly the pixels the
            // overlay's coordinate maths expects.
            config.setScalesToFit(false);
        }
        let (tx, rx) = mpsc::channel::<Result<usize, String>>();
        let block = RcBlock::new(move |image: *mut CGImage, error: *mut NSError| {
            let result = if !error.is_null() {
                Err(ns_error(error))
            } else if image.is_null() {
                Err("ScreenCaptureKit returned no image".to_owned())
            } else {
                // Take a +1 reference and hand the raw pointer over the
                // channel; the receiver turns it back into a CFRetained.
                // CF objects are thread-safe; ownership is not duplicated.
                let retained = unsafe { CFRetained::retain(NonNull::new_unchecked(image)) };
                Ok(CFRetained::into_raw(retained).as_ptr() as usize)
            };
            let _ = tx.send(result);
        });
        // SAFETY: ScreenCaptureKit's documented one-shot capture; `filter`
        // and `config` outlive the call, the block sends only an owned
        // pointer.
        unsafe {
            SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
                &filter,
                &config,
                Some(&block),
            );
        }
        let raw = rx
            .recv_timeout(Duration::from_secs(8))
            .map_err(|_| "screenshot capture did not answer within 8 s".to_owned())??;
        // SAFETY: `raw` is the +1 CF reference sent by the block.
        let image = unsafe { CFRetained::from_raw(NonNull::new_unchecked(raw as *mut CGImage)) };
        log::info!(
            "sc: captured display {} {}x{} px in {:.0} ms",
            screen.id,
            width,
            height,
            started.elapsed().as_secs_f64() * 1000.0
        );
        Ok(image)
    }
}

fn ns_error(error: *mut NSError) -> String {
    if error.is_null() {
        return "unknown ScreenCaptureKit error".to_owned();
    }
    // SAFETY: the callback's error pointer is valid for the callback.
    let error = unsafe { &*error };
    let description = error.localizedDescription();
    format!("ScreenCaptureKit error {}: {}", error.code(), description)
}

/// Starts a background connect + capture of `screen`, returning a channel
/// with an owned CGImage raw pointer (`usize`). Running this while NSH
/// starts hides ScreenCaptureKit's ~120 ms behind the helper's own
/// initialization.
pub fn spawn_precapture(screen: Screen) -> mpsc::Receiver<Result<usize, String>> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("koma-precapture".into())
        .spawn(move || {
            let started = Instant::now();
            let result = ScEngine::connect()
                .and_then(|engine| engine.capture(&screen))
                .map(|image| {
                    let raw = CFRetained::into_raw(image);
                    raw.as_ptr() as usize
                });
            if result.is_ok() {
                log::info!(
                    "sc: precapture finished in {:.0} ms",
                    started.elapsed().as_secs_f64() * 1000.0
                );
            }
            let _ = tx.send(result);
        })
        .ok();
    rx
}

/// Rebuilds an image sent by [`spawn_precapture`].
pub fn image_from_raw(raw: usize) -> Option<CFRetained<CGImage>> {
    if raw == 0 {
        return None;
    }
    Some(unsafe { CFRetained::from_raw(NonNull::new_unchecked(raw as *mut CGImage)) })
}

/// Reads one pixel of a frozen BGRA image (the format ScreenCaptureKit
/// returns) as RGB. A 1×1 context keeps the read independent of the
/// image's provider layout.
pub fn sample_pixel(image: &CGImage, px: u32, py: u32) -> (u8, u8, u8) {
    let Some(space) = CGColorSpace::new_device_rgb() else {
        return (0, 0, 0);
    };
    let bitmap_info = objc2_core_graphics::CGImageAlphaInfo::PremultipliedLast.0
        | objc2_core_graphics::CGImageByteOrderInfo::Order32Big.0;
    let Some(ctx) = (unsafe {
        CGBitmapContextCreate(std::ptr::null_mut(), 1, 1, 8, 4, Some(&space), bitmap_info)
    }) else {
        return (0, 0, 0);
    };
    // SAFETY: our own 1×1 context and a 1×1 crop of a valid image.
    unsafe {
        let rect = objc2_core_foundation::CGRect::new(
            objc2_core_foundation::CGPoint::new(px as f64, py as f64),
            objc2_core_foundation::CGSize::new(1.0, 1.0),
        );
        if let Some(cropped) = CGImage::with_image_in_rect(Some(image), rect) {
            CGContext::draw_image(
                Some(&ctx),
                objc2_core_foundation::CGRect::new(
                    objc2_core_foundation::CGPoint::new(0.0, 0.0),
                    objc2_core_foundation::CGSize::new(1.0, 1.0),
                ),
                Some(&cropped),
            );
        }
        let data = objc2_core_graphics::CGBitmapContextGetData(Some(&ctx)) as *const u8;
        if data.is_null() {
            return (0, 0, 0);
        }
        (*data, *data.add(1), *data.add(2))
    }
}

/// Creates a frozen frame without ScreenCaptureKit, for memory/latency
/// tests that must not depend on a TCC grant or on a human.
pub fn synthetic_frame(width: u32, height: u32) -> Option<CFRetained<CGImage>> {
    let space = CGColorSpace::new_device_rgb()?;
    let bytes_per_row = width as usize * 4;
    let bitmap_info = objc2_core_graphics::CGImageAlphaInfo::PremultipliedLast.0
        | objc2_core_graphics::CGImageByteOrderInfo::Order32Big.0;
    let ctx = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            width as usize,
            height as usize,
            8,
            bytes_per_row,
            Some(&space),
            bitmap_info,
        )
    }?;
    // A dark wallpaper-ish gradient with a few bright bands, drawn once.
    // Every pixel is deterministic, so tests can sample it.
    {
        for band in 0..8 {
            let t = band as f64 / 8.0;
            let color =
                CGColor::new_generic_rgb(0.04 + 0.10 * t, 0.05 + 0.12 * t, 0.08 + 0.18 * t, 1.0);
            CGContext::set_fill_color_with_color(Some(&ctx), Some(&color));
            CGContext::fill_rect(
                Some(&ctx),
                objc2_core_foundation::CGRect::new(
                    objc2_core_foundation::CGPoint::new(0.0, height as f64 * t),
                    objc2_core_foundation::CGSize::new(width as f64, height as f64 / 8.0 + 1.0),
                ),
            );
        }
        let white = CGColor::new_generic_rgb(0.9, 0.9, 0.95, 1.0);
        CGContext::set_fill_color_with_color(Some(&ctx), Some(&white));
        CGContext::fill_rect(
            Some(&ctx),
            objc2_core_foundation::CGRect::new(
                objc2_core_foundation::CGPoint::new(width as f64 * 0.1, height as f64 * 0.2),
                objc2_core_foundation::CGSize::new(width as f64 * 0.6, 2.0),
            ),
        );
    }
    CGBitmapContextCreateImage(Some(&ctx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_calls_do_not_crash() {
        // Preflight is safe to call anywhere and answers a bool; the
        // request call is deliberately not made in tests.
        let _ = super::preflight();
    }

    /// The synthetic frame (the TCC-free path the selftest and the memory
    /// script use) must be fully opaque: a half-empty frame would silently
    /// make every composed image transparent in its empty part.
    #[test]
    fn synthetic_frames_are_opaque_everywhere() {
        let frame = synthetic_frame(40, 20).expect("synthetic frame");
        let space = CGColorSpace::new_device_rgb().expect("rgb");
        let info = objc2_core_graphics::CGImageAlphaInfo::PremultipliedLast.0
            | objc2_core_graphics::CGImageByteOrderInfo::Order32Big.0;
        let ctx = unsafe {
            CGBitmapContextCreate(std::ptr::null_mut(), 40, 20, 8, 160, Some(&space), info)
        }
        .expect("context");
        CGContext::draw_image(
            Some(&ctx),
            objc2_core_foundation::CGRect::new(
                objc2_core_foundation::CGPoint::new(0.0, 0.0),
                objc2_core_foundation::CGSize::new(40.0, 20.0),
            ),
            Some(&frame),
        );
        let data = objc2_core_graphics::CGBitmapContextGetData(Some(&ctx)) as *const u8;
        assert!(!data.is_null());
        for y in 0..20usize {
            for x in 0..40usize {
                let offset = y * 160 + x * 4;
                // SAFETY: our own 40 × 20 RGBA context.
                let alpha = unsafe { *data.add(offset + 3) };
                assert_eq!(alpha, 255, "pixel ({x}, {y}) is transparent");
            }
        }
        // The bands differ: the frame is not a single flat colour.
        let top = unsafe { (*data, *data.add(1), *data.add(2)) };
        let row = 19 * 160;
        let bottom = unsafe { (*data.add(row), *data.add(row + 1), *data.add(row + 2)) };
        assert_ne!(top, bottom);
    }
}

//! Output paths: composes the selected pixels from the frozen displays,
//! and hands them to the clipboard, a PNG file, or the AI-agent temp-file
//! shortcut.
//!
//! Everything here works in device pixels. A selection drawn at Retina 2×
//! must produce exactly `width × 2` pixels, with no half-pixel blur and no
//! second decode of the screen.

use std::{
    cell::RefCell,
    path::{Path, PathBuf},
};

use block2::RcBlock;
use nsh_platform_macos::{
    objc2::{AnyThread, MainThreadMarker, rc::Retained},
    objc2_app_kit::{
        NSApplication, NSBitmapImageFileType, NSBitmapImageRep, NSModalResponse, NSModalResponseOK,
        NSPasteboard, NSPasteboardTypePNG, NSPasteboardTypeString, NSPasteboardTypeTIFF,
        NSSavePanel, NSStatusWindowLevel,
    },
    objc2_foundation::{NSData, NSDate, NSDateFormatter, NSDictionary, NSNumber, NSString, NSURL},
};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGContext, CGImage, CGPath,
};

use crate::annotations::Shape;
use crate::config::{Config, ImageFormat};
use crate::geometry::{Rect, Screen};
use crate::render;

/// A frozen display image and the screen geometry it belongs to.
pub struct FrozenDisplay<'a> {
    pub screen: &'a Screen,
    pub image: &'a CGImage,
}

/// Composes `selection` (global top-left points) from the frozen displays,
/// then replays `shapes` on top at the same device-pixel scale. The output
/// scale is the scale of the display in the selection's centre, so a
/// single-display capture is a pure 1:1 crop and the annotations land on the
/// same pixels the overlay's layers drew them at. `corner_radius` (points)
/// clips the bitmap to a transparent, antialiased rounded rectangle; 0 keeps
/// the original square crop.
pub fn compose(
    selection: Rect,
    displays: &[FrozenDisplay<'_>],
    shapes: &[Shape],
    corner_radius: f64,
) -> Result<CFRetained<CGImage>, String> {
    if selection.is_empty() {
        return Err("the selection is empty".to_owned());
    }
    let scale = displays
        .iter()
        .find(|d| d.screen.contains(selection.center()))
        .or_else(|| displays.first())
        .map(|d| d.screen.scale)
        .unwrap_or(1.0);
    let width = (selection.w * scale).round().max(1.0) as u32;
    let height = (selection.h * scale).round().max(1.0) as u32;
    let space = CGColorSpace::new_device_rgb().ok_or_else(|| "no RGB color space".to_owned())?;
    let bitmap_info = objc2_core_graphics::CGImageAlphaInfo::PremultipliedLast.0
        | objc2_core_graphics::CGImageByteOrderInfo::Order32Big.0;
    let ctx = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            width as usize,
            height as usize,
            8,
            width as usize * 4,
            Some(&space),
            bitmap_info,
        )
    }
    .ok_or_else(|| "cannot create the output bitmap".to_owned())?;
    let full = objc2_core_foundation::CGRect::new(
        objc2_core_foundation::CGPoint::new(0.0, 0.0),
        objc2_core_foundation::CGSize::new(width as f64, height as f64),
    );
    // A fresh bitmap context is transparent; clearing makes that explicit
    // before the rounded clip below decides which pixels may be written.
    CGContext::clear_rect(Some(&ctx), full);
    if corner_radius > 0.0 {
        let radius = (corner_radius * scale).clamp(0.0, width.min(height) as f64 / 2.0);
        // SAFETY: a finite rounded-rect path inside our own bitmap.
        let clip = unsafe { CGPath::with_rounded_rect(full, radius, radius, std::ptr::null()) };
        CGContext::add_path(Some(&ctx), Some(&clip));
        CGContext::clip(Some(&ctx));
    }
    let mut drew = false;
    for d in displays {
        let Some(part) = d.screen.local_part(selection) else {
            continue;
        };
        let image_w = CGImage::width(Some(d.image)) as u32;
        let image_h = CGImage::height(Some(d.image)) as u32;
        let src = d.screen.local_pixels(part).clamped(image_w, image_h);
        let dst_x = ((d.screen.frame.x + part.x - selection.x) * scale).round();
        let dst_y = ((d.screen.frame.y + part.y - selection.y) * scale).round();
        let dst_w = (part.w * scale).round().max(1.0);
        let dst_h = (part.h * scale).round().max(1.0);
        let Some(cropped) = CGImage::with_image_in_rect(
            Some(d.image),
            objc2_core_foundation::CGRect::new(
                objc2_core_foundation::CGPoint::new(src.x as f64, src.y as f64),
                objc2_core_foundation::CGSize::new(src.w as f64, src.h as f64),
            ),
        ) else {
            continue;
        };
        drew = true;
        // The context is a valid bitmap context; the destination
        // rectangle is in its pixel coordinates.
        CGContext::draw_image(
            Some(&ctx),
            objc2_core_foundation::CGRect::new(
                objc2_core_foundation::CGPoint::new(dst_x, dst_y),
                objc2_core_foundation::CGSize::new(dst_w, dst_h),
            ),
            Some(&cropped),
        );
    }
    if !drew {
        return Err("no captured display covers the selection".to_owned());
    }
    if !shapes.is_empty() {
        // Mosaic strokes read the frozen frame they are drawn over; the
        // selection's dominant display is the one the overlay used for its
        // own preview.
        let source = displays
            .iter()
            .find(|d| d.screen.contains(selection.center()))
            .or_else(|| displays.first())
            .map(|d| render::Source {
                image: d.image,
                screen: d.screen,
                selection,
            });
        render::draw_shapes(&ctx, shapes, selection, scale, source.as_ref());
    }
    CGBitmapContextCreateImage(Some(&ctx))
        .ok_or_else(|| "cannot freeze the composed image".to_owned())
}

/// PNG bytes for `image` (an NSBitmapImageRep around the CGImage; it uses
/// ImageIO's encoder without keeping a second full-resolution buffer).
pub fn png_data(image: &CGImage) -> Option<Retained<NSData>> {
    // SAFETY: AppKit's image rep around a valid CGImage, on the main thread.
    unsafe {
        let rep = NSBitmapImageRep::initWithCGImage(NSBitmapImageRep::alloc(), image);
        rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
    }
}

/// JPEG bytes for `image`, with `quality` (1–100) as AppKit's compression
/// factor.
pub fn jpeg_data(image: &CGImage, quality: u8) -> Option<Retained<NSData>> {
    let quality = f64::from(quality.clamp(1, 100)) / 100.0;
    let value = NSNumber::numberWithDouble(quality);
    let props = NSDictionary::from_slices(
        &[unsafe { objc2_app_kit::NSImageCompressionFactor }],
        &[AsRef::<objc2::runtime::AnyObject>::as_ref(&*value)],
    );
    // SAFETY: AppKit's image rep around a valid CGImage, on the main thread;
    // the properties dictionary holds the documented compression factor.
    unsafe {
        let rep = NSBitmapImageRep::initWithCGImage(NSBitmapImageRep::alloc(), image);
        rep.representationUsingType_properties(NSBitmapImageFileType::JPEG, &props)
    }
}

pub fn tiff_data(image: &CGImage) -> Option<Retained<NSData>> {
    // SAFETY: as above.
    unsafe {
        let rep = NSBitmapImageRep::initWithCGImage(NSBitmapImageRep::alloc(), image);
        rep.representationUsingType_properties(NSBitmapImageFileType::TIFF, &NSDictionary::new())
    }
}

/// Writes `image` as PNG to `path`, creating parent directories.
pub fn write_png(image: &CGImage, path: &Path) -> Result<u64, String> {
    write_image(image, path, ImageFormat::Png, 100)
}

/// Encodes `image` as `format` (PNG, or JPEG at `quality`) and writes it to
/// `path`, creating parent directories.
pub fn write_image(
    image: &CGImage,
    path: &Path,
    format: ImageFormat,
    quality: u8,
) -> Result<u64, String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let data = match format {
        ImageFormat::Png => png_data(image),
        ImageFormat::Jpeg => jpeg_data(image, quality),
    }
    .ok_or_else(|| format!("cannot encode {format}"))?;
    let ok = data.writeToFile_atomically(&NSString::from_str(&path.to_string_lossy()), true);
    if !ok {
        return Err(format!("cannot write {}", path.display()));
    }
    Ok(data.length() as u64)
}

/// Writes a capture with the user's configured format, inferring it from
/// the file extension when one is present (a `.png` picked in the save panel
/// stays a PNG even when the default is JPEG).
pub fn write_capture(image: &CGImage, path: &Path) -> Result<u64, String> {
    let config = Config::load();
    let format = format_of(path).unwrap_or(config.image_format);
    write_image(image, path, format, config.jpeg_quality)
}

/// The format a path's extension asks for, if it is one koma writes.
fn format_of(path: &Path) -> Option<ImageFormat> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => Some(ImageFormat::Png),
        "jpg" | "jpeg" => Some(ImageFormat::Jpeg),
        _ => None,
    }
}

/// Copies `image` as PNG + TIFF, then the path as a string (all pasteboard
/// types apps ask for).
pub fn copy_image(image: &CGImage) -> Result<(), String> {
    let png = png_data(image).ok_or_else(|| "cannot encode PNG".to_owned())?;
    let tiff = tiff_data(image).ok_or_else(|| "cannot encode TIFF".to_owned())?;
    let pasteboard = NSPasteboard::generalPasteboard();
    pasteboard.clearContents();
    let png_ok = pasteboard.setData_forType(Some(&png), unsafe { NSPasteboardTypePNG });
    let tiff_ok = pasteboard.setData_forType(Some(&tiff), unsafe { NSPasteboardTypeTIFF });
    if !png_ok && !tiff_ok {
        return Err("the clipboard refused the image".to_owned());
    }
    Ok(())
}

pub fn copy_text(text: &str) -> Result<(), String> {
    let pasteboard = NSPasteboard::generalPasteboard();
    pasteboard.clearContents();
    let ok =
        pasteboard.setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString });
    if ok {
        Ok(())
    } else {
        Err("the clipboard refused the text".to_owned())
    }
}

/// The default file name: `<prefix>-YYYYMMDD-HHMMSS.<ext>` (local time),
/// using the configured prefix and image format.
pub fn default_name() -> String {
    let config = Config::load();
    default_name_for(&config.file_prefix, config.image_format)
}

/// The default name for a PNG hand-off (scrolling screenshots stream their
/// final image through ImageIO as PNG).
pub fn default_png_name() -> String {
    let config = Config::load();
    default_name_for(&config.file_prefix, ImageFormat::Png)
}

fn default_name_for(prefix: &str, format: ImageFormat) -> String {
    let formatter = NSDateFormatter::new();
    let date_format = NSString::from_str("yyyyMMdd-HHmmss");
    formatter.setDateFormat(Some(&date_format));
    let date = NSDate::now();
    let prefix = sanitized_prefix(prefix);
    format!(
        "{prefix}-{}.{}",
        formatter.stringFromDate(&date),
        format.extension()
    )
}

/// A file-name prefix safe on every file system: path separators, colons
/// and control characters become `-`, and an empty prefix falls back to
/// `koma`.
fn sanitized_prefix(prefix: &str) -> String {
    let prefix: String = prefix
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '\0') {
                '-'
            } else {
                c
            }
        })
        .collect();
    let prefix = prefix.trim();
    if prefix.is_empty() {
        "koma".to_owned()
    } else {
        prefix.to_owned()
    }
}

// The modeless save panel while it is on screen. `NSSavePanel::savePanel`
// hands back a reference the helper must hold until the completion handler
// ran; parked or not, the completion block gets a clone until it returns.
thread_local! {
    static ACTIVE_PANEL: RefCell<Option<Retained<NSSavePanel>>> = const { RefCell::new(None) };
}

/// Builds the panel both save paths share: the configured directory, the
/// configured name, Chinese title/prompt.
fn configured_panel(mtm: MainThreadMarker, default_name: &str) -> Retained<NSSavePanel> {
    let config = Config::load();
    let panel = NSSavePanel::savePanel(mtm);
    panel.setNameFieldStringValue(&NSString::from_str(default_name));
    panel.setTitle(Some(&NSString::from_str("保存截图")));
    panel.setPrompt(Some(&NSString::from_str("保存")));
    let directory = config.save_dir_path();
    if directory.is_dir() {
        let url = NSURL::fileURLWithPath(&NSString::from_str(&directory.to_string_lossy()));
        panel.setDirectoryURL(Some(&url));
    }
    panel
}

/// Puts `panel` above the app that opened it.
///
/// The overlay and a pin live at [`NSStatusWindowLevel`] (25);
/// `NSModalPanelWindowLevel` is only 8, so the system's default would let the
/// window that opened the panel bury it. Four levels above the status level
/// keeps the panel on top without going into the menu/screen-saver range.
fn present_panel(panel: &NSSavePanel) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    // SAFETY: AppKit's activation call; deprecated on recent macOS but the
    // documented way for a helper without a Dock icon to take the panel.
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    panel.setLevel(NSStatusWindowLevel + 4);
    panel.makeKeyAndOrderFront(None);
    panel.orderFrontRegardless();
}

/// Where the modeless save panel stands: `(visible, window level)`. The
/// `--save-selftest` helper asserts that the panel is on screen above every
/// koma window; `None` means no async panel was ever opened.
pub fn save_panel_state() -> Option<(bool, isize)> {
    ACTIVE_PANEL.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|panel| (panel.isVisible(), panel.level()))
    })
}

/// Cancels the open modeless panel (its completion handler still runs and
/// owns the helper's exit). The `--save-selftest` gate uses it to exercise
/// the cancel-and-quit path without a human click.
pub fn cancel_save_panel() -> bool {
    // No borrow may be held across `cancel:`: AppKit runs the completion
    // handler synchronously, and that handler takes the same slot.
    let panel = ACTIVE_PANEL.with(|slot| slot.borrow().clone());
    let Some(panel) = panel else {
        return false;
    };
    // SAFETY: AppKit's cancel action on a live panel.
    unsafe { panel.cancel(None) };
    true
}

/// Shows the native save panel for `image`, starting in the configured
/// save directory with the configured name. Blocks in the caller's runloop
/// (`runModal`); returns the saved path, or `None` when the user cancelled.
/// The capture helper uses [`save_panel_async`] instead: its overlay must
/// already be off screen when the panel appears.
pub fn save_panel(image: &CGImage, default_name: &str) -> Option<PathBuf> {
    let mtm = MainThreadMarker::new().expect("the save panel is shown on the main thread");
    let panel = configured_panel(mtm, default_name);
    present_panel(&panel);
    let response = panel.runModal();
    // NSModalResponseOK
    if response != 1 {
        return None;
    }
    let url = panel.URL()?;
    let path = url.path()?;
    let path = PathBuf::from(path.to_string());
    write_capture(image, &path).ok()?;
    Some(path)
}

/// Shows the native save panel **without blocking**: `beginWithCompletionHandler`
/// runs the visible runloop, so the overlay windows the caller ordered out
/// stay out and the panel stays interactive. `completion` runs on the main
/// thread after OK/cancel with the saved path (the image is kept alive until
/// the panel closes).
pub fn save_panel_async(
    image: CFRetained<CGImage>,
    default_name: &str,
    completion: impl Fn(Option<PathBuf>) + 'static,
) {
    let Some(mtm) = MainThreadMarker::new() else {
        log::error!("save: the panel must be presented on the main thread");
        completion(None);
        return;
    };
    let panel = configured_panel(mtm, default_name);
    ACTIVE_PANEL.with(|slot| *slot.borrow_mut() = Some(panel.clone()));
    let handler = {
        // Keep the panel alive for the whole handler, including after the
        // thread-local slot was cleared.
        let panel = panel.clone();
        RcBlock::new(move |response: NSModalResponse| {
            let _panel = panel.clone();
            ACTIVE_PANEL.with(|slot| {
                slot.borrow_mut().take();
            });
            panel.orderOut(None);
            let saved = if response == NSModalResponseOK {
                panel
                    .URL()
                    .and_then(|url| url.path())
                    .map(|path| PathBuf::from(path.to_string()))
                    .filter(|path| write_capture(&image, path).is_ok())
            } else {
                None
            };
            completion(saved);
        })
    };
    present_panel(&panel);
    panel.beginWithCompletionHandler(&handler);
    log::info!(
        "save: panel presented at level {} ({} visible)",
        panel.level(),
        panel.isVisible()
    );
}

/// The temp directory both the AI-agent shortcut and the pin hand-off use.
pub fn temp_dir() -> Result<PathBuf, String> {
    let dir = Config::load().temp_dir_path();
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    Ok(dir)
}

/// `<temp_dir>/<prefix>-YYYYMMDD-HHMMSS.<ext>`: no panel, one file in the
/// configured format, the absolute path on the clipboard, ready to paste
/// into a coding agent.
pub fn temp_png(image: &CGImage) -> Result<PathBuf, String> {
    let path = temp_dir()?.join(default_name());
    write_capture(image, &path)?;
    copy_text(&path.to_string_lossy())?;
    Ok(path)
}

/// The pin hand-off file: written by the capture helper, decoded and
/// deleted by the pin process, never left behind.
pub fn pin_png(image: &CGImage) -> Result<PathBuf, String> {
    let path = temp_dir()?.join(format!("pin-{}.png", std::process::id()));
    write_png(image, &path)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::annotations::{PRESETS, Style, Weight};
    use objc2_core_foundation::{CGPoint, CGSize};
    use objc2_core_graphics::{CGBitmapContextCreate, CGContext};

    /// One pixel of a composed image at CoreGraphics' y-up coordinates.
    fn pixel(image: &CGImage, x: usize, y: usize) -> (u8, u8, u8, u8) {
        let width = CGImage::width(Some(image));
        let height = CGImage::height(Some(image));
        let space = CGColorSpace::new_device_rgb().expect("rgb");
        let bitmap_info = objc2_core_graphics::CGImageAlphaInfo::PremultipliedLast.0
            | objc2_core_graphics::CGImageByteOrderInfo::Order32Big.0;
        // SAFETY: our own bitmap of the image's size.
        let ctx = unsafe {
            CGBitmapContextCreate(
                std::ptr::null_mut(),
                width,
                height,
                8,
                width * 4,
                Some(&space),
                bitmap_info,
            )
        }
        .expect("context");
        CGContext::draw_image(
            Some(&ctx),
            objc2_core_foundation::CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(width as f64, height as f64),
            ),
            Some(image),
        );
        // SAFETY: our own context; the first row in memory is the top row.
        let data = objc2_core_graphics::CGBitmapContextGetData(Some(&ctx)) as *const u8;
        let row = (height - 1 - y) * width + x;
        unsafe {
            (
                *data.add(row * 4),
                *data.add(row * 4 + 1),
                *data.add(row * 4 + 2),
                *data.add(row * 4 + 3),
            )
        }
    }

    #[test]
    fn compose_replays_annotations_at_device_pixels() {
        // A frozen 50 × 25 pt display at 2×: 100 × 50 pixels.
        let frozen = crate::sc::synthetic_frame(100, 50).expect("synthetic frame");
        let screen = Screen {
            id: 1,
            frame: Rect::new(0.0, 0.0, 50.0, 25.0),
            scale: 2.0,
        };
        let display = FrozenDisplay {
            screen: &screen,
            image: &frozen,
        };
        let selection = Rect::new(0.0, 0.0, 25.0, 25.0);
        let plain = compose(selection, &[display], &[], 0.0).expect("plain compose");
        // 25 pt at 2× is exactly 50 px.
        assert_eq!(CGImage::width(Some(&plain)), 50);
        assert_eq!(CGImage::height(Some(&plain)), 50);

        let style = Style {
            color: PRESETS[0],
            weight: Weight::Thick,
        };
        let shape = Shape::Rect {
            rect: Rect::new(4.0, 4.0, 10.0, 10.0),
            style,
        };
        let annotated = compose(
            selection,
            &[FrozenDisplay {
                screen: &screen,
                image: &frozen,
            }],
            &[shape],
            0.0,
        )
        .expect("annotated compose");
        // The stroke (7 pt = 14 px wide) covers the rectangle's top edge at
        // y = 50 - 2*4 = 42 px.
        let top = pixel(&annotated, 18, 42);
        assert!(top.0 > 180 && top.1 < 120 && top.2 < 120, "{top:?}");
        // The rectangle's interior keeps the frozen pixels.
        assert_eq!(pixel(&annotated, 18, 32), pixel(&plain, 18, 32));
        // And so does everything outside it: annotations never touch the
        // source frame.
        assert_eq!(pixel(&annotated, 2, 48), pixel(&plain, 2, 48));
        assert_eq!(pixel(&annotated, 48, 2), pixel(&plain, 48, 2));
    }

    #[test]
    fn compose_with_a_corner_radius_leaves_transparent_antialiased_corners() {
        let frozen = crate::sc::synthetic_frame(100, 100).expect("synthetic frame");
        let screen = Screen {
            id: 1,
            frame: Rect::new(0.0, 0.0, 100.0, 100.0),
            scale: 1.0,
        };
        let display = FrozenDisplay {
            screen: &screen,
            image: &frozen,
        };
        let selection = Rect::new(0.0, 0.0, 100.0, 100.0);
        let rounded = compose(selection, &[display], &[], 30.0).expect("rounded compose");
        assert_eq!(CGImage::width(Some(&rounded)), 100);
        assert_eq!(CGImage::height(Some(&rounded)), 100);
        // All four corners are outside the 30 pt (30 px at 1×) clip: alpha 0.
        for (x, y) in [(0, 0), (99, 0), (0, 99), (99, 99)] {
            assert_eq!(pixel(&rounded, x, y).3, 0, "corner ({x}, {y}) is opaque");
        }
        // The centre and a point just inside the straight edge stay opaque.
        assert_eq!(pixel(&rounded, 50, 50).3, 255);
        assert_eq!(pixel(&rounded, 50, 1).3, 255);
        // A 0 radius is the original square crop: every corner is opaque.
        let square = compose(
            selection,
            &[FrozenDisplay {
                screen: &screen,
                image: &frozen,
            }],
            &[],
            0.0,
        )
        .expect("square compose");
        for (x, y) in [(0, 0), (99, 0), (0, 99), (99, 99)] {
            assert_eq!(pixel(&square, x, y).3, 255);
        }
    }

    #[test]
    fn default_names_are_timestamped_pngs() {
        let name = default_name();
        assert!(name.starts_with("koma-"));
        assert!(name.ends_with(".png"));
        assert_eq!(name.len(), "koma-YYYYMMDD-HHMMSS.png".len());
    }

    #[test]
    fn default_names_follow_the_prefix_and_format() {
        let png = default_name_for("shot", ImageFormat::Png);
        assert!(png.starts_with("shot-"));
        assert!(png.ends_with(".png"));
        let jpeg = default_name_for("shot", ImageFormat::Jpeg);
        assert!(jpeg.starts_with("shot-"));
        assert!(jpeg.ends_with(".jpg"));
    }

    #[test]
    fn prefixes_are_filesystem_safe() {
        assert_eq!(sanitized_prefix("a/b:c"), "a-b-c");
        assert_eq!(sanitized_prefix("  shot  "), "shot");
        assert_eq!(sanitized_prefix("   "), "koma");
    }

    #[test]
    fn jpeg_encoding_writes_a_jpeg_file() {
        let image = crate::sc::synthetic_frame(16, 16).expect("synthetic frame");
        let path = std::env::temp_dir().join(format!("koma-jpeg-test-{}.jpg", std::process::id()));
        let bytes = write_image(&image, &path, ImageFormat::Jpeg, 80).expect("jpeg write");
        let data = std::fs::read(&path).expect("read back");
        let _ = std::fs::remove_file(&path);
        assert_eq!(bytes, data.len() as u64);
        assert!(
            data.starts_with(&[0xff, 0xd8, 0xff]),
            "not a JPEG: {data:?}"
        );
    }

    #[test]
    fn formats_are_inferred_from_extensions() {
        assert_eq!(format_of(Path::new("x.PNG")), Some(ImageFormat::Png));
        assert_eq!(format_of(Path::new("x.jpeg")), Some(ImageFormat::Jpeg));
        assert_eq!(format_of(Path::new("x.jpg")), Some(ImageFormat::Jpeg));
        assert_eq!(format_of(Path::new("x.txt")), None);
    }

    #[test]
    fn composing_without_displays_fails_cleanly() {
        let err = compose(Rect::new(0.0, 0.0, 10.0, 10.0), &[], &[], 0.0).unwrap_err();
        assert!(err.contains("display") || err.contains("empty"));
    }
}

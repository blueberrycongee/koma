//! Output paths: composes the selected pixels from the frozen displays,
//! and hands them to the clipboard, a PNG file, or the AI-agent temp-file
//! shortcut.
//!
//! Everything here works in device pixels. A selection drawn at Retina 2×
//! must produce exactly `width × 2` pixels, with no half-pixel blur and no
//! second decode of the screen.

use std::path::{Path, PathBuf};

use nsh_platform_macos::{
    objc2::{AnyThread, MainThreadMarker, rc::Retained},
    objc2_app_kit::{
        NSBitmapImageFileType, NSBitmapImageRep, NSPasteboard, NSPasteboardTypePNG,
        NSPasteboardTypeString, NSPasteboardTypeTIFF, NSSavePanel,
    },
    objc2_foundation::{NSData, NSDate, NSDateFormatter, NSDictionary, NSString},
};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGContext, CGImage,
};

use crate::annotations::Shape;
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
/// same pixels the overlay's layers drew them at.
pub fn compose(
    selection: Rect,
    displays: &[FrozenDisplay<'_>],
    shapes: &[Shape],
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

pub fn tiff_data(image: &CGImage) -> Option<Retained<NSData>> {
    // SAFETY: as above.
    unsafe {
        let rep = NSBitmapImageRep::initWithCGImage(NSBitmapImageRep::alloc(), image);
        rep.representationUsingType_properties(NSBitmapImageFileType::TIFF, &NSDictionary::new())
    }
}

/// Writes `image` as PNG to `path`, creating parent directories.
pub fn write_png(image: &CGImage, path: &Path) -> Result<u64, String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let data = png_data(image).ok_or_else(|| "cannot encode PNG".to_owned())?;
    let ok = data.writeToFile_atomically(&NSString::from_str(&path.to_string_lossy()), true);
    if !ok {
        return Err(format!("cannot write {}", path.display()));
    }
    Ok(data.length() as u64)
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

/// The default file name: `koma-YYYYMMDD-HHMMSS.png` (local time).
pub fn default_name() -> String {
    let formatter = NSDateFormatter::new();
    let format = NSString::from_str("yyyyMMdd-HHmmss");
    formatter.setDateFormat(Some(&format));
    let date = NSDate::now();
    format!("koma-{}.png", formatter.stringFromDate(&date))
}

/// Shows the native save panel for `image`. Returns the saved path, or
/// `None` when the user cancelled.
pub fn save_panel(image: &CGImage, default_name: &str) -> Option<PathBuf> {
    let mtm = MainThreadMarker::new().expect("the save panel is shown on the main thread");
    let panel = NSSavePanel::savePanel(mtm);
    panel.setNameFieldStringValue(&NSString::from_str(default_name));
    panel.setTitle(Some(&NSString::from_str("保存截图")));
    panel.setPrompt(Some(&NSString::from_str("保存")));
    let response = panel.runModal();
    // NSModalResponseOK
    if response != 1 {
        return None;
    }
    let url = panel.URL()?;
    let path = url.path()?;
    let path = PathBuf::from(path.to_string());
    write_png(image, &path).ok()?;
    Some(path)
}

/// The temp directory both the AI-agent shortcut and the pin hand-off use.
pub fn temp_dir() -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join("koma");
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    Ok(dir)
}

/// `/tmp/koma/koma-YYYYMMDD-HHMMSS.png`: no panel, one file, the absolute
/// path on the clipboard, ready to paste into a coding agent.
pub fn temp_png(image: &CGImage) -> Result<PathBuf, String> {
    let path = temp_dir()?.join(default_name());
    write_png(image, &path)?;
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
        let plain = compose(selection, &[display], &[]).expect("plain compose");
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
    fn default_names_are_timestamped_pngs() {
        let name = default_name();
        assert!(name.starts_with("koma-"));
        assert!(name.ends_with(".png"));
        assert_eq!(name.len(), "koma-YYYYMMDD-HHMMSS.png".len());
    }

    #[test]
    fn composing_without_displays_fails_cleanly() {
        let err = compose(Rect::new(0.0, 0.0, 10.0, 10.0), &[], &[]).unwrap_err();
        assert!(err.contains("display") || err.contains("empty"));
    }
}

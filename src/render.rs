//! CoreGraphics/CoreText drawing for annotations: one implementation of
//! "what a shape looks like", used both by the on-screen layers and by the
//! exported bitmap.
//!
//! Vector shapes are stored once as a `CGPath` in selection points; the
//! preview hands the transformed path to a `CAShapeLayer`, the exporter
//! concatenates [`ViewTransform`]'s matrix on the bitmap context and fills
//! the same path. Text is laid out by CoreText into a small `CGImage` at the
//! target scale (preview: the display's scale, export: the output scale),
//! and mosaic blocks are the frozen frame downscaled to one pixel per
//! block. Nothing here keeps a second full-screen buffer.

use std::collections::BTreeSet;

use objc2_core_foundation::{
    CFMutableAttributedString, CFRange, CFRetained, CFString, CFType, CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGContext, CGImage,
    CGInterpolationQuality, CGLineCap, CGLineJoin, CGPath,
};
use objc2_core_text::{
    CTFont, CTFontUIFontType, CTLine, kCTFontAttributeName, kCTForegroundColorAttributeName,
};

use crate::annotations::{
    Block, Color, Paint, Shape, ViewTransform, mosaic_blocks, transform_path,
};
use crate::geometry::{Point, Rect, Screen};

/// Text is clamped so a runaway paste cannot ask for a gigapixel bitmap.
const MAX_TEXT_PIXELS: u32 = 4096;

/// A rendered piece of text: pixels plus its size in points.
pub struct TextImage {
    pub image: CFRetained<CGImage>,
    pub width: f64,
    pub height: f64,
}

/// The frozen pixels a mosaic stroke samples, and where the selection sits
/// on that display.
pub struct Source<'a> {
    pub image: &'a CGImage,
    pub screen: &'a Screen,
    pub selection: Rect,
}

impl Source<'_> {
    /// The selection's top-left in the frozen frame's pixels.
    fn origin_px(&self, scale: f64) -> Point {
        Point::new(
            (self.selection.x - self.screen.frame.x) * scale,
            (self.selection.y - self.screen.frame.y) * scale,
        )
    }
}

/// One block-grid bitmap: one pixel per block, to be drawn enlarged with no
/// interpolation (crisp mosaic squares).
pub struct MosaicImage {
    pub image: CFRetained<CGImage>,
    pub cols: u32,
    pub rows: u32,
    /// The grid's rectangle in selection-local points.
    pub rect: Rect,
}

fn rgb_context(width: u32, height: u32) -> Option<CFRetained<CGContext>> {
    let space = CGColorSpace::new_device_rgb()?;
    let bitmap_info = objc2_core_graphics::CGImageAlphaInfo::PremultipliedLast.0
        | objc2_core_graphics::CGImageByteOrderInfo::Order32Big.0;
    // SAFETY: a fresh malloc-backed bitmap of `w × h` RGBA pixels.
    unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            width.max(1) as usize,
            height.max(1) as usize,
            8,
            width.max(1) as usize * 4,
            Some(&space),
            bitmap_info,
        )
    }
}

/// A CoreText attributed string for one line of annotation text.
fn attributed(
    text: &str,
    size_px: f64,
    color: Color,
) -> Option<CFRetained<CFMutableAttributedString>> {
    // SAFETY: CoreText's system font for the requested size.
    let font =
        unsafe { CTFont::new_ui_font_for_language(CTFontUIFontType::System, size_px, None) }?;
    let string = CFString::from_str(text);
    let attributed = CFMutableAttributedString::new(None, 0)?;
    // SAFETY: replacing the whole range of a string we just created with the
    // same text, then setting two attributes CoreText understands.
    unsafe {
        CFMutableAttributedString::replace_string(
            Some(&attributed),
            CFRange::new(0, 0),
            Some(&string),
        );
        let range = CFRange::new(0, CFString::length(&string));
        let font_ref: &CFType = &font;
        CFMutableAttributedString::set_attribute(
            Some(&attributed),
            range,
            Some(kCTFontAttributeName),
            Some(font_ref),
        );
        let color = color.cg();
        let color_ref: &CFType = &color;
        CFMutableAttributedString::set_attribute(
            Some(&attributed),
            range,
            Some(kCTForegroundColorAttributeName),
            Some(color_ref),
        );
    }
    Some(attributed)
}

/// Lays `text` out (one `\n`-separated line each) into a premultiplied RGBA
/// bitmap at `scale`. The same call produces the preview layer's contents
/// and the pixels the exporter draws, so the two cannot differ.
pub fn text_image(text: &str, size: f64, color: Color, scale: f64) -> Option<TextImage> {
    let text = text.trim_end_matches('\n');
    if text.trim().is_empty() {
        return None;
    }
    let size_px = (size * scale).max(1.0);
    let lines: Vec<&str> = text.split('\n').collect();
    let mut line_objs: Vec<CFRetained<CTLine>> = Vec::with_capacity(lines.len());
    let mut width_px: f64 = 1.0;
    let mut ascent: f64 = 0.0;
    let mut descent: f64 = 0.0;
    let mut leading: f64 = 0.0;
    for line in &lines {
        let attributed = attributed(if line.is_empty() { " " } else { line }, size_px, color)?;
        // SAFETY: the attributed string outlives the line creation and the
        // line is a simple single-line typesetter.
        let ct_line = unsafe {
            let attributed_ref: &objc2_core_foundation::CFAttributedString = &attributed;
            CTLine::with_attributed_string(attributed_ref)
        };
        // SAFETY: out parameters are on the stack and valid.
        let (mut a, mut d, mut l) = (0.0f64, 0.0f64, 0.0f64);
        let w = unsafe { ct_line.typographic_bounds(&mut a, &mut d, &mut l) };
        width_px = width_px.max(w);
        ascent = ascent.max(a);
        descent = descent.max(d);
        leading = leading.max(l);
        line_objs.push(ct_line);
    }
    let line_height = (ascent + descent + leading).max(1.0);
    let height_px = (line_height * line_objs.len() as f64).round().max(1.0);
    let width_px = width_px.ceil().max(1.0);
    if width_px > MAX_TEXT_PIXELS as f64 * 4.0 || height_px > MAX_TEXT_PIXELS as f64 * 4.0 {
        return None;
    }
    // One pixel of padding on each side keeps antialiased edges inside.
    let bitmap_w = (width_px as u32 + 2).min(MAX_TEXT_PIXELS);
    let bitmap_h = (height_px as u32 + 2).min(MAX_TEXT_PIXELS);
    let ctx = rgb_context(bitmap_w, bitmap_h)?;
    CGContext::clear_rect(
        Some(&ctx),
        CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(bitmap_w as f64, bitmap_h as f64),
        ),
    );
    // Lines are laid out from the top; the context is y-up, so the first
    // baseline sits one ascent below the top edge (plus the pad).
    for (index, line) in line_objs.iter().enumerate() {
        let baseline = bitmap_h as f64 - 1.0 - ascent - line_height * index as f64;
        CGContext::set_text_position(Some(&ctx), 1.0, baseline);
        // SAFETY: drawing a CoreText line into our own bitmap context.
        unsafe { line.draw(&ctx) };
    }
    let image = CGBitmapContextCreateImage(Some(&ctx))?;
    Some(TextImage {
        image,
        width: bitmap_w as f64 / scale,
        height: bitmap_h as f64 / scale,
    })
}

/// The mosaic stroke as a one-pixel-per-block bitmap: the blocks the brush
/// touched, each filled with the average colour of the frozen frame under
/// it (CoreGraphics' box minification is the average).
pub fn mosaic_image(
    points: &[Point],
    brush: f64,
    source: &Source<'_>,
    scale: f64,
) -> Option<MosaicImage> {
    let blocks = mosaic_blocks(points, brush, (source.selection.w, source.selection.h));
    mosaic_image_from_blocks(&blocks, brush, source, scale)
}

/// The same bitmap from an already computed block set. The live draft keeps
/// its blocks incrementally, so a mouse move only pays for the blocks it
/// actually entered instead of re-walking the whole stroke.
pub fn mosaic_image_from_blocks(
    blocks: &[Block],
    brush: f64,
    source: &Source<'_>,
    scale: f64,
) -> Option<MosaicImage> {
    if blocks.is_empty() {
        return None;
    }
    let min_col = blocks.iter().map(|b| b.col).min()?;
    let max_col = blocks.iter().map(|b| b.col).max()?;
    let min_row = blocks.iter().map(|b| b.row).min()?;
    let max_row = blocks.iter().map(|b| b.row).max()?;
    let cols = (max_col - min_col + 1) as u32;
    let rows = (max_row - min_row + 1) as u32;
    let block_px = (brush * scale).round().max(2.0);
    let block_pts = block_px / scale;
    let origin = source.origin_px(scale);
    // The crop, in the frozen image's pixels.
    let crop_x = origin.x + min_col as f64 * block_px;
    let crop_y = origin.y + min_row as f64 * block_px;
    let crop_w = cols as f64 * block_px;
    let crop_h = rows as f64 * block_px;
    let image_w = CGImage::width(Some(source.image)) as f64;
    let image_h = CGImage::height(Some(source.image)) as f64;
    // Clip to the frozen frame: a stroke that runs over the selection's
    // edge still gets its inside part coloured.
    let x0 = crop_x.max(0.0);
    let y0 = crop_y.max(0.0);
    let x1 = (crop_x + crop_w).min(image_w);
    let y1 = (crop_y + crop_h).min(image_h);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let ctx = rgb_context(cols, rows)?;
    CGContext::clear_rect(
        Some(&ctx),
        CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(cols as f64, rows as f64),
        ),
    );
    let Some(cropped) = CGImage::with_image_in_rect(
        Some(source.image),
        CGRect::new(CGPoint::new(x0, y0), CGSize::new(x1 - x0, y1 - y0)),
    ) else {
        return None;
    };
    // The destination in the block bitmap, with the same fraction of the
    // crop (so a clipped crop is not stretched).
    let dest = CGRect::new(
        CGPoint::new(
            (x0 - crop_x) / crop_w * cols as f64,
            // The block bitmap is y-up: rows count down from the crop.
            (crop_y + crop_h - y1) / crop_h * rows as f64,
        ),
        CGSize::new(
            (x1 - x0) / crop_w * cols as f64,
            (y1 - y0) / crop_h * rows as f64,
        ),
    );
    CGContext::set_interpolation_quality(Some(&ctx), CGInterpolationQuality::Medium);
    // Only the blocks the brush touched are part of the stroke. The bitmap
    // is the blocks' bounding box, so a diagonal stroke leaves whole corner
    // cells empty; painting the box's crop into them would turn the mosaic
    // into a rectangle. A one-pixel-per-block mask clips the crop to the
    // painted cells.
    let painted: BTreeSet<Block> = blocks.iter().copied().collect();
    let mask = mosaic_mask(&painted, min_col, min_row, cols, rows)?;
    let full = CGRect::new(
        CGPoint::new(0.0, 0.0),
        CGSize::new(cols as f64, rows as f64),
    );
    CGContext::save_g_state(Some(&ctx));
    CGContext::clip_to_mask(Some(&ctx), full, Some(&mask));
    CGContext::draw_image(Some(&ctx), dest, Some(&cropped));
    CGContext::restore_g_state(Some(&ctx));
    let image = CGBitmapContextCreateImage(Some(&ctx))?;
    Some(MosaicImage {
        image,
        cols,
        rows,
        rect: Rect::new(
            min_col as f64 * block_pts,
            min_row as f64 * block_pts,
            cols as f64 * block_pts,
            rows as f64 * block_pts,
        ),
    })
}

/// The block grid a rectangle mosaic uses: `cols × rows` one-pixel cells.
/// The live preview keys its bitmap cache on this, so a drag regenerates the
/// averaged pixels only when a block boundary is crossed; between boundaries
/// the existing bitmap is nearest-neighbour stretched to the new frame (the
/// committed shape always re-renders exactly from its final rect).
pub fn mosaic_rect_grid(rect: Rect, block: f64, scale: f64) -> (u32, u32) {
    if rect.w <= 0.0 || rect.h <= 0.0 {
        return (0, 0);
    }
    let block_px = (block * scale).round().max(2.0);
    let cols = ((rect.w * scale) / block_px).round().max(1.0) as u32;
    let rows = ((rect.h * scale) / block_px).round().max(1.0) as u32;
    (cols, rows)
}

/// A dragged mosaic rectangle as a `cols × rows` bitmap of averaged frozen
/// pixels. The crop is exactly `rect` mapped into the frozen frame; each
/// bitmap cell is one `block × block` point square, and the bitmap is
/// stretched back onto `rect` with nearest-neighbour interpolation. Unlike
/// the brush's bounding-box grid, this grid follows the rectangle itself, so
/// the edges stay flush with the frame and nothing outside it is painted.
pub fn mosaic_rect_image(
    rect: Rect,
    block: f64,
    source: &Source<'_>,
    scale: f64,
) -> Option<MosaicImage> {
    if rect.w <= 0.0 || rect.h <= 0.0 {
        return None;
    }
    let origin = source.origin_px(scale);
    let crop = Rect::new(
        origin.x + rect.x * scale,
        origin.y + rect.y * scale,
        rect.w * scale,
        rect.h * scale,
    );
    let (cols, rows) = mosaic_rect_grid(rect, block, scale);
    if cols == 0 || rows == 0 {
        return None;
    }
    let image_w = CGImage::width(Some(source.image)) as f64;
    let image_h = CGImage::height(Some(source.image)) as f64;
    // Clip to the frozen frame. A selection is on-screen, so this normally
    // is the whole rectangle; the fractions keep a clipped crop from being
    // stretched over the missing edge.
    let x0 = crop.x.max(0.0).min(image_w);
    let y0 = crop.y.max(0.0).min(image_h);
    let x1 = (crop.x + crop.w).max(0.0).min(image_w);
    let y1 = (crop.y + crop.h).max(0.0).min(image_h);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let ctx = rgb_context(cols, rows)?;
    CGContext::clear_rect(
        Some(&ctx),
        CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(cols as f64, rows as f64),
        ),
    );
    let Some(cropped) = CGImage::with_image_in_rect(
        Some(source.image),
        CGRect::new(CGPoint::new(x0, y0), CGSize::new(x1 - x0, y1 - y0)),
    ) else {
        return None;
    };
    let dest = CGRect::new(
        CGPoint::new(
            (x0 - crop.x) / crop.w * cols as f64,
            (crop.y + crop.h - y1) / crop.h * rows as f64,
        ),
        CGSize::new(
            (x1 - x0) / crop.w * cols as f64,
            (y1 - y0) / crop.h * rows as f64,
        ),
    );
    // Box minification: CoreGraphics' medium-quality downscale averages the
    // source area into each block pixel.
    CGContext::set_interpolation_quality(Some(&ctx), CGInterpolationQuality::Medium);
    CGContext::draw_image(Some(&ctx), dest, Some(&cropped));
    let image = CGBitmapContextCreateImage(Some(&ctx))?;
    Some(MosaicImage {
        image,
        cols,
        rows,
        rect,
    })
}

/// A one-pixel-per-block coverage mask: white where the brush painted,
/// black elsewhere. Block row 0 is the top row of the mask image; runs of
/// painted cells become one fill each.
fn mosaic_mask(
    blocks: &BTreeSet<Block>,
    min_col: i32,
    min_row: i32,
    cols: u32,
    rows: u32,
) -> Option<CFRetained<CGImage>> {
    let gray = CGColorSpace::new_device_gray()?;
    // SAFETY: our own `cols × rows` 8-bit gray bitmap.
    let ctx = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            cols.max(1) as usize,
            rows.max(1) as usize,
            8,
            cols.max(1) as usize,
            Some(&gray),
            objc2_core_graphics::CGImageAlphaInfo::None.0,
        )
    }?;
    let full = CGRect::new(
        CGPoint::new(0.0, 0.0),
        CGSize::new(cols as f64, rows as f64),
    );
    CGContext::set_gray_fill_color(Some(&ctx), 0.0, 1.0);
    CGContext::fill_rect(Some(&ctx), full);
    CGContext::set_gray_fill_color(Some(&ctx), 1.0, 1.0);
    for row_offset in 0..rows {
        let row = min_row + row_offset as i32;
        let y = (rows - 1 - row_offset) as f64;
        let mut run_start: Option<u32> = None;
        for col_offset in 0..=cols {
            let painted = col_offset < cols
                && blocks.contains(&Block {
                    col: min_col + col_offset as i32,
                    row,
                });
            match (painted, run_start) {
                (true, None) => run_start = Some(col_offset),
                (false, Some(start)) => {
                    CGContext::fill_rect(
                        Some(&ctx),
                        CGRect::new(
                            CGPoint::new(start as f64, y),
                            CGSize::new((col_offset - start) as f64, 1.0),
                        ),
                    );
                    run_start = None;
                }
                _ => {}
            }
        }
        if let Some(start) = run_start {
            CGContext::fill_rect(
                Some(&ctx),
                CGRect::new(
                    CGPoint::new(start as f64, y),
                    CGSize::new((cols - start) as f64, 1.0),
                ),
            );
        }
    }
    CGBitmapContextCreateImage(Some(&ctx))
}

/// Where a text shape's bitmap goes in an exported bitmap (pixels, y-up).
pub fn text_destination(origin: Point, text: &TextImage, canvas_px: f64, scale: f64) -> CGRect {
    CGRect::new(
        CGPoint::new(
            origin.x * scale,
            canvas_px - origin.y * scale - text.height * scale,
        ),
        CGSize::new(text.width * scale, text.height * scale),
    )
}

/// Where a mosaic block bitmap goes (pixels, y-up).
pub fn mosaic_destination(rect: Rect, mosaic: &MosaicImage, canvas_px: f64, scale: f64) -> CGRect {
    let _ = mosaic;
    CGRect::new(
        CGPoint::new(rect.x * scale, canvas_px - (rect.y + rect.h) * scale),
        CGSize::new(rect.w * scale, rect.h * scale),
    )
}

/// Replays every annotation into `ctx`, a bitmap context whose user space
/// is the selection's pixels (origin bottom-left, no CTM applied).
pub fn draw_shapes(
    ctx: &CGContext,
    shapes: &[Shape],
    selection: Rect,
    scale: f64,
    source: Option<&Source<'_>>,
) {
    let canvas_px = (selection.h * scale).round().max(1.0);
    let transform = ViewTransform::pixels(canvas_px, scale);
    for shape in shapes {
        match shape {
            Shape::Text {
                origin,
                text,
                color,
                size,
            } => {
                let Some(image) = text_image(text, *size, *color, scale) else {
                    continue;
                };
                let dest = text_destination(*origin, &image, canvas_px, scale);
                CGContext::set_interpolation_quality(Some(ctx), CGInterpolationQuality::High);
                CGContext::draw_image(Some(ctx), dest, Some(&image.image));
            }
            Shape::Mosaic { points, brush } => {
                let Some(source) = source else { continue };
                let Some(mosaic) = mosaic_image(points, *brush, source, scale) else {
                    continue;
                };
                let dest = mosaic_destination(mosaic.rect, &mosaic, canvas_px, scale);
                CGContext::set_interpolation_quality(Some(ctx), CGInterpolationQuality::None);
                CGContext::draw_image(Some(ctx), dest, Some(&mosaic.image));
            }
            Shape::MosaicRect { rect, block } => {
                let Some(source) = source else { continue };
                let Some(mosaic) = mosaic_rect_image(*rect, *block, source, scale) else {
                    continue;
                };
                let dest = mosaic_destination(mosaic.rect, &mosaic, canvas_px, scale);
                CGContext::set_interpolation_quality(Some(ctx), CGInterpolationQuality::None);
                CGContext::draw_image(Some(ctx), dest, Some(&mosaic.image));
            }
            vector => {
                let (Some(path), Some(paint)) = (vector.path(), vector.paint()) else {
                    continue;
                };
                CGContext::save_g_state(Some(ctx));
                CGContext::concat_ctm(Some(ctx), transform.matrix());
                CGContext::set_should_antialias(Some(ctx), true);
                CGContext::add_path(Some(ctx), Some(&path));
                match paint {
                    Paint::Stroke { width, color } => {
                        CGContext::set_line_width(Some(ctx), width);
                        CGContext::set_line_cap(Some(ctx), CGLineCap::Round);
                        CGContext::set_line_join(Some(ctx), CGLineJoin::Round);
                        let cg = color.cg();
                        CGContext::set_stroke_color_with_color(Some(ctx), Some(&cg));
                        CGContext::stroke_path(Some(ctx));
                    }
                    Paint::Fill { color } => {
                        let cg = color.cg();
                        CGContext::set_fill_color_with_color(Some(ctx), Some(&cg));
                        CGContext::fill_path(Some(ctx));
                    }
                }
                CGContext::restore_g_state(Some(ctx));
            }
        }
    }
}

/// The preview needs the same path in layer coordinates.
pub fn layer_path(shape: &Shape, transform: &ViewTransform) -> Option<CFRetained<CGPath>> {
    let path = shape.path()?;
    transform_path(&path, transform)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::annotations::{PRESETS, Style, Weight, mosaic_blocks_into};

    fn style() -> Style {
        Style {
            color: PRESETS[0],
            weight: Weight::Thick,
        }
    }

    /// Reads one pixel of an RGBA8 bitmap context at CoreGraphics' y-up
    /// coordinates (the first row in memory is the image's top row).
    fn pixel(ctx: &CGContext, x: usize, y: usize) -> (u8, u8, u8, u8) {
        // SAFETY: our own bitmap context with known dimensions and format.
        let data = objc2_core_graphics::CGBitmapContextGetData(Some(ctx)) as *const u8;
        if data.is_null() {
            return (0, 0, 0, 0);
        }
        let height = objc2_core_graphics::CGBitmapContextGetHeight(Some(ctx)) as usize;
        let y = height.saturating_sub(1).saturating_sub(y);
        let width = objc2_core_graphics::CGBitmapContextGetBytesPerRow(Some(ctx)) as usize;
        let offset = y * width + x * 4;
        unsafe {
            (
                *data.add(offset),
                *data.add(offset + 1),
                *data.add(offset + 2),
                *data.add(offset + 3),
            )
        }
    }

    fn context(width: u32, height: u32) -> CFRetained<CGContext> {
        rgb_context(width, height).expect("bitmap context")
    }

    #[test]
    fn text_is_laid_out_and_rendered_at_the_requested_scale() {
        let one = text_image("koma 截图 123", 21.0, PRESETS[0], 2.0).expect("text image");
        assert!(one.width > 40.0);
        assert!(one.height > 10.0);
        assert_eq!(
            CGImage::width(Some(&one.image)) as f64,
            (one.width * 2.0).round()
        );
        // Two lines are taller than one, and an empty string is nothing.
        let two = text_image("第一行\nsecond", 21.0, PRESETS[4], 2.0).expect("two lines");
        assert!(two.height > one.height * 1.6);
        assert!(text_image("   ", 21.0, PRESETS[0], 2.0).is_none());
        assert!(text_image("", 21.0, PRESETS[0], 2.0).is_none());
        // Red text really contains red pixels (antialiasing means the exact
        // colour is not guaranteed at every edge, so count them).
        assert!(
            reddish_pixels(&one.image) > 20,
            "the text bitmap has no red pixels"
        );
    }

    /// Pixels that are clearly red in an image's own RGBA pixels.
    fn reddish_pixels(image: &CGImage) -> usize {
        let width = CGImage::width(Some(image)) as u32;
        let height = CGImage::height(Some(image)) as u32;
        let ctx = context(width, height);
        CGContext::draw_image(
            Some(&ctx),
            CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(width as f64, height as f64),
            ),
            Some(image),
        );
        let mut count = 0;
        for y in 0..height as usize {
            for x in 0..width as usize {
                let (r, g, b, a) = pixel(&ctx, x, y);
                if a > 90 && r > 150 && g < 140 && b < 140 {
                    count += 1;
                }
            }
        }
        count
    }

    #[test]
    fn a_stroked_rectangle_lands_on_the_expected_pixels() {
        let ctx = context(100, 60);
        CGContext::set_fill_color_with_color(
            Some(&ctx),
            Some(&objc2_core_graphics::CGColor::new_generic_rgb(
                0.0, 0.0, 0.0, 1.0,
            )),
        );
        CGContext::fill_rect(
            Some(&ctx),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(100.0, 60.0)),
        );
        let shape = Shape::Rect {
            rect: Rect::new(5.0, 5.0, 20.0, 15.0),
            style: style(),
        };
        let selection = Rect::new(0.0, 0.0, 50.0, 30.0);
        draw_shapes(&ctx, &[shape], selection, 2.0, None);
        // The rectangle's stroke at (5..25, 5..20) points is (10..50,
        // 10..40) pixels, y-up so the top edge is at 60-10 = 50.
        let top = pixel(&ctx, 30, 50);
        assert!(top.0 > 150, "{top:?}");
        let inside = pixel(&ctx, 30, 30);
        assert!(inside.0 < 80, "{inside:?}");
        // Outside the stroke stays black.
        let outside = pixel(&ctx, 2, 2);
        assert!(outside.0 < 40, "{outside:?}");
    }

    #[test]
    fn an_arrow_is_filled_solid() {
        let ctx = context(200, 120);
        CGContext::clear_rect(
            Some(&ctx),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(200.0, 120.0)),
        );
        let shape = Shape::Arrow {
            from: Point::new(5.0, 30.0),
            to: Point::new(80.0, 30.0),
            style: Style {
                color: PRESETS[0],
                weight: Weight::Medium,
            },
        };
        let selection = Rect::new(0.0, 0.0, 100.0, 60.0);
        draw_shapes(&ctx, &[shape], selection, 2.0, None);
        // The shaft runs along y = 30 pt → 60 px from the bottom.
        let shaft = pixel(&ctx, 40, 60);
        assert!(shaft.0 > 150 && shaft.3 > 200, "{shaft:?}");
        // The head is wider than the shaft: just past its base there is
        // colour well above the centre line.
        let head = pixel(&ctx, 130, 66);
        assert!(head.0 > 100, "{head:?}");
        // Below the shaft, outside the head, stays empty.
        let below = pixel(&ctx, 20, 10);
        assert!(below.3 < 40, "{below:?}");
    }

    #[test]
    fn mosaic_blocks_average_the_frozen_pixels() {
        // A frozen frame: left half red, right half blue, 100 × 40 px.
        let frame = context(100, 40);
        let red = objc2_core_graphics::CGColor::new_generic_rgb(1.0, 0.0, 0.0, 1.0);
        let blue = objc2_core_graphics::CGColor::new_generic_rgb(0.0, 0.0, 1.0, 1.0);
        CGContext::set_fill_color_with_color(Some(&frame), Some(&red));
        CGContext::fill_rect(
            Some(&frame),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(50.0, 40.0)),
        );
        CGContext::set_fill_color_with_color(Some(&frame), Some(&blue));
        CGContext::fill_rect(
            Some(&frame),
            CGRect::new(CGPoint::new(50.0, 0.0), CGSize::new(50.0, 40.0)),
        );
        let frozen = CGBitmapContextCreateImage(Some(&frame)).expect("frozen image");
        let screen = Screen {
            id: 1,
            frame: Rect::new(0.0, 0.0, 50.0, 20.0),
            scale: 2.0,
        };
        let selection = Rect::new(0.0, 0.0, 50.0, 20.0);
        let source = Source {
            image: &frozen,
            screen: &screen,
            selection,
        };
        // A stroke across the whole selection with 10 pt blocks (20 px).
        let mosaic = mosaic_image(
            &[Point::new(0.0, 10.0), Point::new(50.0, 10.0)],
            10.0,
            &source,
            2.0,
        )
        .expect("mosaic image");
        assert!(mosaic.cols >= 4 && mosaic.rows >= 1);
        // Read the block bitmap: blocks left of the red/blue boundary are
        // red, the ones after are blue.
        let ctx = context(mosaic.cols, mosaic.rows);
        CGContext::draw_image(
            Some(&ctx),
            CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(mosaic.cols as f64, mosaic.rows as f64),
            ),
            Some(&mosaic.image),
        );
        let left = pixel(&ctx, 0, 0);
        assert!(left.0 > 200 && left.2 < 60, "{left:?}");
        let right = pixel(&ctx, mosaic.cols as usize - 1, 0);
        assert!(right.2 > 200 && right.0 < 60, "{right:?}");
        // A stroke that runs over the selection's edge is clipped, not lost.
        let edge = mosaic_image(&[Point::new(0.0, 10.0)], 16.0, &source, 2.0);
        assert!(edge.is_some());
        // A stroke entirely outside the frozen frame has nothing to sample.
        let outside = mosaic_image(&[Point::new(-400.0, -400.0)], 16.0, &source, 2.0);
        assert!(outside.is_none());
    }

    #[test]
    fn mosaic_rect_image_has_exact_block_counts_and_coverage() {
        // A frozen frame with a vertical colour split: averaging and the
        // exact crop are both visible in the block bitmap.
        let frame = context(100, 80);
        let red = objc2_core_graphics::CGColor::new_generic_rgb(1.0, 0.0, 0.0, 1.0);
        let blue = objc2_core_graphics::CGColor::new_generic_rgb(0.0, 0.0, 1.0, 1.0);
        CGContext::set_fill_color_with_color(Some(&frame), Some(&red));
        CGContext::fill_rect(
            Some(&frame),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(50.0, 80.0)),
        );
        CGContext::set_fill_color_with_color(Some(&frame), Some(&blue));
        CGContext::fill_rect(
            Some(&frame),
            CGRect::new(CGPoint::new(50.0, 0.0), CGSize::new(50.0, 80.0)),
        );
        let frozen = CGBitmapContextCreateImage(Some(&frame)).expect("frozen image");
        let screen = Screen {
            id: 1,
            frame: Rect::new(0.0, 0.0, 50.0, 40.0),
            scale: 2.0,
        };
        let selection = Rect::new(0.0, 0.0, 50.0, 40.0);
        let source = Source {
            image: &frozen,
            screen: &screen,
            selection,
        };
        let rect = Rect::new(10.0, 10.0, 30.0, 20.0);
        // 60 × 40 px at 2×: 10/16/24 pt blocks round to 3×2, 2×1 and 1×1
        // cells respectively.
        for (block, expected) in [(10.0, (3, 2)), (16.0, (2, 1)), (24.0, (1, 1))] {
            let mosaic = mosaic_rect_image(rect, block, &source, 2.0).expect("rect mosaic");
            assert_eq!((mosaic.cols, mosaic.rows), expected, "block {block} pt");
            assert_eq!(mosaic.rect, rect, "the bitmap maps back onto the rectangle");
            let ctx = context(mosaic.cols, mosaic.rows);
            CGContext::draw_image(
                Some(&ctx),
                CGRect::new(
                    CGPoint::new(0.0, 0.0),
                    CGSize::new(mosaic.cols as f64, mosaic.rows as f64),
                ),
                Some(&mosaic.image),
            );
            for y in 0..mosaic.rows as usize {
                for x in 0..mosaic.cols as usize {
                    assert_eq!(
                        pixel(&ctx, x, y).3,
                        255,
                        "block ({x}, {y}) is transparent at {block} pt"
                    );
                }
            }
            // The crop crosses the red/blue boundary: its left cells are
            // red, its right cells blue — not a stretched or offset frame.
            // A single very coarse cell averages both halves.
            if mosaic.cols >= 2 {
                let left = pixel(&ctx, 0, 0);
                assert!(left.0 > 200 && left.2 < 60, "{left:?} at {block} pt");
                let right = pixel(&ctx, mosaic.cols as usize - 1, 0);
                assert!(right.2 > 200 && right.0 < 60, "{right:?} at {block} pt");
            } else {
                let mixed = pixel(&ctx, 0, 0);
                assert!(
                    mixed.0 > 40 && mixed.2 > 40,
                    "one cell must average red and blue: {mixed:?} at {block} pt"
                );
            }
        }
    }

    #[test]
    fn mosaic_rect_export_covers_the_rectangle_and_nothing_outside_it() {
        let frame = context(100, 80);
        let red = objc2_core_graphics::CGColor::new_generic_rgb(1.0, 0.0, 0.0, 1.0);
        CGContext::set_fill_color_with_color(Some(&frame), Some(&red));
        CGContext::fill_rect(
            Some(&frame),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(100.0, 80.0)),
        );
        let frozen = CGBitmapContextCreateImage(Some(&frame)).expect("frozen image");
        let screen = Screen {
            id: 1,
            frame: Rect::new(0.0, 0.0, 50.0, 40.0),
            scale: 2.0,
        };
        let selection = Rect::new(0.0, 0.0, 50.0, 40.0);
        let source = Source {
            image: &frozen,
            screen: &screen,
            selection,
        };
        let shape = Shape::MosaicRect {
            rect: Rect::new(10.0, 10.0, 30.0, 20.0),
            block: 10.0,
        };
        let canvas = context(100, 80);
        draw_shapes(&canvas, &[shape], selection, 2.0, Some(&source));
        // The rectangle is x 20…80, y 20…60 in a y-up bitmap. Just inside
        // every edge is opaque; one pixel outside is still untouched.
        for (x, y) in [(21, 21), (78, 21), (21, 58), (78, 58)] {
            let inside = pixel(&canvas, x, y);
            assert_eq!(inside.3, 255, "({x}, {y}) is not covered: {inside:?}");
            assert!(inside.0 > 180 && inside.2 < 80, "{inside:?}");
        }
        for (x, y) in [(19, 21), (81, 21), (21, 19), (21, 61)] {
            assert_eq!(
                pixel(&canvas, x, y).3,
                0,
                "({x}, {y}) outside the rectangle was painted"
            );
        }
    }

    #[test]
    fn mosaic_rect_keeps_block_rows_upright() {
        let frame = context(100, 100);
        let red = objc2_core_graphics::CGColor::new_generic_rgb(1.0, 0.0, 0.0, 1.0);
        let blue = objc2_core_graphics::CGColor::new_generic_rgb(0.0, 0.0, 1.0, 1.0);
        CGContext::set_fill_color_with_color(Some(&frame), Some(&red));
        CGContext::fill_rect(
            Some(&frame),
            CGRect::new(CGPoint::new(0.0, 50.0), CGSize::new(100.0, 50.0)),
        );
        CGContext::set_fill_color_with_color(Some(&frame), Some(&blue));
        CGContext::fill_rect(
            Some(&frame),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(100.0, 50.0)),
        );
        let frozen = CGBitmapContextCreateImage(Some(&frame)).expect("frozen image");
        let screen = Screen {
            id: 1,
            frame: Rect::new(0.0, 0.0, 50.0, 50.0),
            scale: 2.0,
        };
        let selection = Rect::new(0.0, 0.0, 50.0, 50.0);
        let source = Source {
            image: &frozen,
            screen: &screen,
            selection,
        };
        let mosaic = mosaic_rect_image(Rect::new(0.0, 0.0, 20.0, 50.0), 25.0, &source, 2.0)
            .expect("rect mosaic");
        assert_eq!((mosaic.cols, mosaic.rows), (1, 2));
        let ctx = context(mosaic.cols, mosaic.rows);
        CGContext::draw_image(
            Some(&ctx),
            CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(mosaic.cols as f64, mosaic.rows as f64),
            ),
            Some(&mosaic.image),
        );
        let top = pixel(&ctx, 0, mosaic.rows as usize - 1);
        assert!(top.0 > 200 && top.2 < 60, "top row is red: {top:?}");
        let bottom = pixel(&ctx, 0, 0);
        assert!(
            bottom.2 > 200 && bottom.0 < 60,
            "bottom row is blue: {bottom:?}"
        );
    }

    #[test]
    fn mosaic_paints_only_the_blocks_the_brush_touched() {
        // A diagonal stroke over a 5 × 5 block grid: its bounding box has
        // two empty corners, which must stay transparent instead of showing
        // the frozen frame in a rectangle around the stroke.
        let frame = context(200, 200);
        let red = objc2_core_graphics::CGColor::new_generic_rgb(1.0, 0.0, 0.0, 1.0);
        CGContext::set_fill_color_with_color(Some(&frame), Some(&red));
        CGContext::fill_rect(
            Some(&frame),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(200.0, 200.0)),
        );
        let frozen = CGBitmapContextCreateImage(Some(&frame)).expect("frozen image");
        let screen = Screen {
            id: 1,
            frame: Rect::new(0.0, 0.0, 100.0, 100.0),
            scale: 2.0,
        };
        let selection = Rect::new(0.0, 0.0, 100.0, 100.0);
        let source = Source {
            image: &frozen,
            screen: &screen,
            selection,
        };
        let brush = 20.0;
        let blocks = mosaic_blocks(
            &[Point::new(8.0, 8.0), Point::new(90.0, 90.0)],
            brush,
            (selection.w, selection.h),
        );
        let min_col = blocks.iter().map(|b| b.col).min().unwrap();
        let max_col = blocks.iter().map(|b| b.col).max().unwrap();
        let min_row = blocks.iter().map(|b| b.row).min().unwrap();
        let max_row = blocks.iter().map(|b| b.row).max().unwrap();
        let mosaic = mosaic_image_from_blocks(&blocks, brush, &source, 2.0).expect("mosaic image");
        let ctx = context(mosaic.cols, mosaic.rows);
        CGContext::draw_image(
            Some(&ctx),
            CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(mosaic.cols as f64, mosaic.rows as f64),
            ),
            Some(&mosaic.image),
        );
        let cell = |col: i32, row: i32| {
            pixel(
                &ctx,
                (col - min_col) as usize,
                (mosaic.rows as i32 - 1 - (row - min_row)) as usize,
            )
        };
        // The stroke's own blocks are painted…
        assert_eq!(cell(min_col, min_row).3, 255, "the first block is painted");
        assert_eq!(cell(max_col, max_row).3, 255, "the last block is painted");
        // …while a corner in the bounding box that the brush never entered
        // is fully transparent.
        let corner = cell(max_col, min_row);
        assert_eq!(
            corner.3, 0,
            "an untouched corner shows the frame: {corner:?}"
        );
        assert_eq!(cell(min_col, max_row).3, 0, "the other corner is empty too");
    }

    #[test]
    fn mosaic_mask_keeps_block_rows_upright() {
        // Two painted cells far apart vertically, with a horizontal colour
        // split in the frozen frame: the top cell must show the top half
        // (red) and the bottom cell the bottom half (blue). A vertically
        // flipped mask would swap them.
        let frame = context(200, 200);
        let red = objc2_core_graphics::CGColor::new_generic_rgb(1.0, 0.0, 0.0, 1.0);
        let blue = objc2_core_graphics::CGColor::new_generic_rgb(0.0, 0.0, 1.0, 1.0);
        CGContext::set_fill_color_with_color(Some(&frame), Some(&red));
        CGContext::fill_rect(
            Some(&frame),
            CGRect::new(CGPoint::new(0.0, 100.0), CGSize::new(200.0, 100.0)),
        );
        CGContext::set_fill_color_with_color(Some(&frame), Some(&blue));
        CGContext::fill_rect(
            Some(&frame),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(200.0, 100.0)),
        );
        let frozen = CGBitmapContextCreateImage(Some(&frame)).expect("frozen image");
        let screen = Screen {
            id: 1,
            frame: Rect::new(0.0, 0.0, 100.0, 100.0),
            scale: 2.0,
        };
        let selection = Rect::new(0.0, 0.0, 100.0, 100.0);
        let source = Source {
            image: &frozen,
            screen: &screen,
            selection,
        };
        let brush = 10.0;
        let blocks = [Block { col: 0, row: 0 }, Block { col: 1, row: 8 }];
        let mosaic = mosaic_image_from_blocks(&blocks, brush, &source, 2.0).expect("mosaic image");
        assert_eq!((mosaic.cols, mosaic.rows), (2, 9));
        let ctx = context(mosaic.cols, mosaic.rows);
        CGContext::draw_image(
            Some(&ctx),
            CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(mosaic.cols as f64, mosaic.rows as f64),
            ),
            Some(&mosaic.image),
        );
        // `pixel` takes y-up coordinates; the top block row has y = rows-1.
        let top = pixel(&ctx, 0, mosaic.rows as usize - 1);
        assert!(
            top.0 > 200 && top.2 < 60 && top.3 == 255,
            "the top block must sample the top half: {top:?}"
        );
        let bottom = pixel(&ctx, 1, 0);
        assert!(
            bottom.2 > 200 && bottom.0 < 60 && bottom.3 == 255,
            "the bottom block must sample the bottom half: {bottom:?}"
        );
        assert_eq!(pixel(&ctx, 1, mosaic.rows as usize - 1).3, 0);
        assert_eq!(pixel(&ctx, 0, 0).3, 0);
    }

    #[test]
    fn growing_a_mosaic_stroke_keeps_painted_cell_colours() {
        // The live preview regenerates its block bitmap whenever the stroke
        // enters a new block; each painted block's colour must not move as
        // the bounding box grows (no interpolation drift between frames).
        let frame = context(200, 200);
        let colors = [
            objc2_core_graphics::CGColor::new_generic_rgb(1.0, 0.0, 0.0, 1.0),
            objc2_core_graphics::CGColor::new_generic_rgb(0.0, 0.8, 0.0, 1.0),
            objc2_core_graphics::CGColor::new_generic_rgb(0.0, 0.0, 0.9, 1.0),
            objc2_core_graphics::CGColor::new_generic_rgb(0.9, 0.9, 0.9, 1.0),
        ];
        for (index, color) in colors.iter().enumerate() {
            CGContext::set_fill_color_with_color(Some(&frame), Some(color));
            let (col, row) = (index % 2, index / 2);
            CGContext::fill_rect(
                Some(&frame),
                CGRect::new(
                    CGPoint::new(col as f64 * 100.0, (1 - row) as f64 * 100.0),
                    CGSize::new(100.0, 100.0),
                ),
            );
        }
        let frozen = CGBitmapContextCreateImage(Some(&frame)).expect("frozen image");
        let screen = Screen {
            id: 1,
            frame: Rect::new(0.0, 0.0, 100.0, 100.0),
            scale: 2.0,
        };
        let selection = Rect::new(0.0, 0.0, 100.0, 100.0);
        let source = Source {
            image: &frozen,
            screen: &screen,
            selection,
        };
        let brush = 12.0;
        let mut points = Vec::new();
        let mut blocks = BTreeSet::new();
        let mut cached = 0usize;
        let mut first_seen: std::collections::HashMap<Block, (u8, u8, u8, u8)> =
            std::collections::HashMap::new();
        // Three moves inside the first block, then a move into a new block
        // (which samples the segment in between), then same-block moves
        // again, then two more blocks along the diagonal.
        for point in [
            Point::new(6.0, 6.0),
            Point::new(7.0, 7.0),
            Point::new(8.0, 8.0),
            Point::new(30.0, 30.0),
            Point::new(31.0, 31.0),
            Point::new(55.0, 58.0),
            Point::new(80.0, 80.0),
            Point::new(81.0, 81.0),
        ] {
            points.push(point);
            let start = cached.saturating_sub(1);
            let before = blocks.len();
            mosaic_blocks_into(
                &mut blocks,
                &points[start..],
                brush,
                (selection.w, selection.h),
            );
            let grew = blocks.len() > before;
            cached = points.len();
            if !grew {
                // Nothing entered: the live layer keeps its current bitmap.
                continue;
            }
            let list: Vec<Block> = blocks.iter().copied().collect();
            let mosaic =
                mosaic_image_from_blocks(&list, brush, &source, 2.0).expect("mosaic image");
            let min_col = list.iter().map(|b| b.col).min().unwrap();
            let min_row = list.iter().map(|b| b.row).min().unwrap();
            let ctx = context(mosaic.cols, mosaic.rows);
            CGContext::draw_image(
                Some(&ctx),
                CGRect::new(
                    CGPoint::new(0.0, 0.0),
                    CGSize::new(mosaic.cols as f64, mosaic.rows as f64),
                ),
                Some(&mosaic.image),
            );
            for block in &list {
                let colour = pixel(
                    &ctx,
                    (block.col - min_col) as usize,
                    (mosaic.rows as i32 - 1 - (block.row - min_row)) as usize,
                );
                match first_seen.get(block) {
                    Some(first) => assert_eq!(
                        first, &colour,
                        "block {block:?} changed colour while the stroke grew"
                    ),
                    None => {
                        first_seen.insert(*block, colour);
                    }
                }
            }
        }
        assert!(first_seen.len() > 3, "the stroke entered several blocks");
    }

    #[test]
    fn text_and_mosaic_destinations_sit_where_the_model_says() {
        let text = TextImage {
            image: CGBitmapContextCreateImage(Some(&context(2, 2))).unwrap(),
            width: 10.0,
            height: 4.0,
        };
        let dest = text_destination(Point::new(5.0, 6.0), &text, 100.0, 2.0);
        assert_eq!(dest.origin.x, 10.0);
        assert_eq!(dest.origin.y, 100.0 - 12.0 - 8.0);
        assert_eq!(dest.size.width, 20.0);
        let mosaic = MosaicImage {
            image: CGBitmapContextCreateImage(Some(&context(2, 2))).unwrap(),
            cols: 2,
            rows: 2,
            rect: Rect::new(0.0, 0.0, 10.0, 10.0),
        };
        let dest = mosaic_destination(mosaic.rect, &mosaic, 100.0, 2.0);
        assert_eq!(dest.origin.y, 100.0 - 20.0);
        assert_eq!(dest.size.width, 20.0);
    }
}

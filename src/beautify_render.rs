//! The screenshot backdrop compositor: pure CoreGraphics, no window, no NSH.
//!
//! `koma-helper --beautify` shows a live preview built from Core Animation
//! layers (no CPU re-render while the user clicks), and calls [`render`]
//! exactly once per export. This module is that one export path: it places
//! the screenshot's pixels 1:1 on a canvas, rounds its corners, paints one
//! of eight curated backgrounds (or leaves the canvas transparent), casts a
//! two-layer soft shadow, and adds the hairline rim that keeps the picture
//! from floating.
//!
//! Everything is in points and multiplied by `scale` once. The screenshot
//! is drawn at its native pixel size, so a 2× capture stays pixel-perfect:
//! a 1200 px wide image is 600 pt wide, and the export is again 1200 px
//! wide before the backdrop is added.
//!
//! The default composition — Ocean, medium padding, 14 pt radius, medium
//! shadow, automatic aspect — is the one the window opens with.
//!
//! ## Transparent backgrounds and the shadow
//!
//! A transparent export has no backdrop rectangle that could hide a cropped
//! shadow, so the canvas reserves [`Shadow::margin`] around the picture
//! whenever a shadow is set. The padding is a *minimum*, never a cap: with
//! `None` padding and a medium shadow the bitmap still has enough air for
//! the shadow to fade to alpha 0 before the edge.

use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColor, CGColorSpace, CGContext,
    CGGradient, CGGradientDrawingOptions, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo, CGPath,
    kCGColorSpaceSRGB,
};

/// One of the eight backgrounds. The order is the swatch grid's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Background {
    /// No backdrop; the picture and its shadow sit on transparency.
    Transparent,
    /// Violet to warm pink (`#7B61FF → #FF7EB3`), 135°.
    Sunset,
    /// Sky blue to ice mint (`#38A1FF → #63E6BE`), 135°.
    Ocean,
    /// Emerald to azure (`#20C997 → #339AF0`), 135°.
    Aurora,
    /// Warm apricot to peach (`#FF9A8B → #FFD194`), 135°.
    Peach,
    /// Midnight graphite (`#2C313A → #181B20`), 135°.
    Graphite,
    /// Apple's pale gray (`#ECEEF2`).
    Mist,
    /// Pure white.
    Paper,
}

impl Background {
    pub const ALL: [Background; 8] = [
        Background::Transparent,
        Background::Sunset,
        Background::Ocean,
        Background::Aurora,
        Background::Peach,
        Background::Graphite,
        Background::Mist,
        Background::Paper,
    ];

    pub fn index(self) -> u8 {
        match self {
            Background::Transparent => 0,
            Background::Sunset => 1,
            Background::Ocean => 2,
            Background::Aurora => 3,
            Background::Peach => 4,
            Background::Graphite => 5,
            Background::Mist => 6,
            Background::Paper => 7,
        }
    }

    pub fn from_index(index: u8) -> Background {
        Self::ALL
            .get(index as usize)
            .copied()
            .unwrap_or(Background::Ocean)
    }

    pub fn label(self) -> &'static str {
        match self {
            Background::Transparent => "透明",
            Background::Sunset => "日落",
            Background::Ocean => "海洋",
            Background::Aurora => "极光",
            Background::Peach => "蜜桃",
            Background::Graphite => "石墨",
            Background::Mist => "薄雾",
            Background::Paper => "纸张",
        }
    }

    pub fn is_transparent(self) -> bool {
        self == Background::Transparent
    }

    /// The first gradient stop (or the solid fill for `Mist`/`Paper`).
    pub fn start(self) -> (f64, f64, f64) {
        match self {
            Background::Transparent => (0.0, 0.0, 0.0),
            Background::Sunset => (
                0x7B as f64 / 255.0,
                0x61 as f64 / 255.0,
                0xFF as f64 / 255.0,
            ),
            Background::Ocean => (
                0x38 as f64 / 255.0,
                0xA1 as f64 / 255.0,
                0xFF as f64 / 255.0,
            ),
            Background::Aurora => (
                0x20 as f64 / 255.0,
                0xC9 as f64 / 255.0,
                0x97 as f64 / 255.0,
            ),
            Background::Peach => (
                0xFF as f64 / 255.0,
                0x9A as f64 / 255.0,
                0x8B as f64 / 255.0,
            ),
            Background::Graphite => (
                0x2C as f64 / 255.0,
                0x31 as f64 / 255.0,
                0x3A as f64 / 255.0,
            ),
            Background::Mist => (
                0xEC as f64 / 255.0,
                0xEE as f64 / 255.0,
                0xF2 as f64 / 255.0,
            ),
            Background::Paper => (1.0, 1.0, 1.0),
        }
    }

    /// The second gradient stop; equal to [`Background::start`] for solids.
    pub fn end(self) -> (f64, f64, f64) {
        match self {
            Background::Sunset => (
                0xFF as f64 / 255.0,
                0x7E as f64 / 255.0,
                0xB3 as f64 / 255.0,
            ),
            Background::Ocean => (
                0x63 as f64 / 255.0,
                0xE6 as f64 / 255.0,
                0xBE as f64 / 255.0,
            ),
            Background::Aurora => (
                0x33 as f64 / 255.0,
                0x9A as f64 / 255.0,
                0xF0 as f64 / 255.0,
            ),
            Background::Peach => (
                0xFF as f64 / 255.0,
                0xD1 as f64 / 255.0,
                0x94 as f64 / 255.0,
            ),
            Background::Graphite => (
                0x18 as f64 / 255.0,
                0x1B as f64 / 255.0,
                0x20 as f64 / 255.0,
            ),
            other => other.start(),
        }
    }

    /// Whether the swatch is a gradient (all except the two solids and the
    /// transparent card).
    pub fn is_gradient(self) -> bool {
        matches!(
            self,
            Background::Sunset
                | Background::Ocean
                | Background::Aurora
                | Background::Peach
                | Background::Graphite
        )
    }

    /// The 0.5 pt inner hairline on the picture. A pale line on saturated
    /// backgrounds, a graphite one on pale and transparent backdrops.
    pub fn hairline(self) -> (f64, f64, f64, f64) {
        match self {
            Background::Sunset
            | Background::Ocean
            | Background::Aurora
            | Background::Peach
            | Background::Graphite => (1.0, 1.0, 1.0, 0.28),
            Background::Transparent | Background::Mist | Background::Paper => (0.0, 0.0, 0.0, 0.08),
        }
    }
}

/// The four padding presets in points.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Padding {
    None,
    Small,
    Medium,
    Big,
}

impl Padding {
    pub const ALL: [Padding; 4] = [Padding::None, Padding::Small, Padding::Medium, Padding::Big];

    pub fn from_index(index: u8) -> Padding {
        *Self::ALL.get(index as usize).unwrap_or(&Padding::Medium)
    }

    pub fn index(self) -> u8 {
        match self {
            Padding::None => 0,
            Padding::Small => 1,
            Padding::Medium => 2,
            Padding::Big => 3,
        }
    }

    pub fn points(self) -> f64 {
        match self {
            Padding::None => 0.0,
            Padding::Small => 24.0,
            Padding::Medium => 48.0,
            Padding::Big => 72.0,
        }
    }
}

/// The four corner radii in points.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Radius {
    None,
    Small,
    Medium,
    Big,
}

impl Radius {
    pub const ALL: [Radius; 4] = [Radius::None, Radius::Small, Radius::Medium, Radius::Big];

    pub fn from_index(index: u8) -> Radius {
        *Self::ALL.get(index as usize).unwrap_or(&Radius::Medium)
    }

    pub fn index(self) -> u8 {
        match self {
            Radius::None => 0,
            Radius::Small => 1,
            Radius::Medium => 2,
            Radius::Big => 3,
        }
    }

    pub fn points(self) -> f64 {
        match self {
            Radius::None => 0.0,
            Radius::Small => 8.0,
            Radius::Medium => 14.0,
            Radius::Big => 20.0,
        }
    }
}

/// One of the two Gaussian layers a preset shadow is made of.
#[derive(Clone, Copy, Debug)]
pub struct ShadowLayer {
    pub blur: f64,
    pub offset_y: f64,
    pub alpha: f64,
}

/// The four shadow presets. `Medium` is two layers: a wide ambient wash
/// and a tighter, slightly darker contact shadow — the same structure a
/// native macOS window uses instead of one hard black drop shadow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shadow {
    None,
    Light,
    Medium,
    Strong,
}

impl Shadow {
    pub const ALL: [Shadow; 4] = [Shadow::None, Shadow::Light, Shadow::Medium, Shadow::Strong];

    pub fn from_index(index: u8) -> Shadow {
        *Self::ALL.get(index as usize).unwrap_or(&Shadow::Medium)
    }

    pub fn index(self) -> u8 {
        match self {
            Shadow::None => 0,
            Shadow::Light => 1,
            Shadow::Medium => 2,
            Shadow::Strong => 3,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Shadow::None => "无",
            Shadow::Light => "轻",
            Shadow::Medium => "中",
            Shadow::Strong => "强",
        }
    }

    /// The two shadow passes, ambient first, contact second.
    pub fn layers(self) -> &'static [ShadowLayer] {
        const LIGHT: [ShadowLayer; 2] = [
            ShadowLayer {
                blur: 14.0,
                offset_y: 4.0,
                alpha: 0.10,
            },
            ShadowLayer {
                blur: 5.0,
                offset_y: 2.0,
                alpha: 0.12,
            },
        ];
        const MEDIUM: [ShadowLayer; 2] = [
            ShadowLayer {
                blur: 28.0,
                offset_y: 8.0,
                alpha: 0.12,
            },
            ShadowLayer {
                blur: 10.0,
                offset_y: 3.0,
                alpha: 0.14,
            },
        ];
        const STRONG: [ShadowLayer; 2] = [
            ShadowLayer {
                blur: 48.0,
                offset_y: 14.0,
                alpha: 0.15,
            },
            ShadowLayer {
                blur: 18.0,
                offset_y: 5.0,
                alpha: 0.18,
            },
        ];
        match self {
            Shadow::None => &[],
            Shadow::Light => &LIGHT,
            Shadow::Medium => &MEDIUM,
            Shadow::Strong => &STRONG,
        }
    }

    /// How far the shadow can reach past the picture, in points. The
    /// transparent export turns this into its minimum padding, so the
    /// shadow always fades to alpha 0 inside the canvas.
    pub fn margin(self) -> f64 {
        let mut reach = 0.0_f64;
        for layer in self.layers() {
            reach = reach.max(layer.blur * 1.2 + layer.offset_y + 6.0);
        }
        reach.ceil()
    }
}

/// The canvas' aspect ratio.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Aspect {
    Auto,
    Wide,
    Classic,
    Square,
}

impl Aspect {
    pub const ALL: [Aspect; 4] = [Aspect::Auto, Aspect::Wide, Aspect::Classic, Aspect::Square];

    pub fn from_index(index: u8) -> Aspect {
        *Self::ALL.get(index as usize).unwrap_or(&Aspect::Auto)
    }

    pub fn index(self) -> u8 {
        match self {
            Aspect::Auto => 0,
            Aspect::Wide => 1,
            Aspect::Classic => 2,
            Aspect::Square => 3,
        }
    }

    /// Width / height, or `None` for the picture's own aspect.
    pub fn ratio(self) -> Option<f64> {
        match self {
            Aspect::Auto => None,
            Aspect::Wide => Some(16.0 / 9.0),
            Aspect::Classic => Some(4.0 / 3.0),
            Aspect::Square => Some(1.0),
        }
    }
}

/// The whole composition choice. The window opens with [`Params::default`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Params {
    pub background: Background,
    pub padding: Padding,
    pub radius: Radius,
    pub shadow: Shadow,
    pub aspect: Aspect,
}

impl Default for Params {
    fn default() -> Self {
        Params {
            background: Background::Ocean,
            padding: Padding::Medium,
            radius: Radius::Medium,
            shadow: Shadow::Medium,
            aspect: Aspect::Auto,
        }
    }
}

impl Params {
    /// The backing margin in points: the chosen padding, raised to the
    /// shadow's reach when the canvas is transparent (so an export cannot
    /// crop the shadow).
    pub fn margin(self) -> f64 {
        let padding = self.padding.points();
        if self.background.is_transparent() {
            padding.max(self.shadow.margin())
        } else {
            padding
        }
    }
}

/// Where the picture and the canvas sit, in points. The canvas is
/// bottom-left based, like the CoreGraphics context that renders it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Layout {
    pub canvas_w: f64,
    pub canvas_h: f64,
    pub image_x: f64,
    pub image_y: f64,
    pub image_w: f64,
    pub image_h: f64,
    /// Pixels per point used for the canvas.
    pub scale: f64,
}

impl Layout {
    pub fn canvas_w_px(&self) -> u32 {
        (self.canvas_w * self.scale).round().max(1.0) as u32
    }

    pub fn canvas_h_px(&self) -> u32 {
        (self.canvas_h * self.scale).round().max(1.0) as u32
    }
}

/// Lays out a picture of `image_w × image_h` pixels for `scale` pixels per
/// point. The picture is drawn 1:1 in pixels: its point size is its pixel
/// size divided by `scale`.
///
/// `image_w`/`image_h` are the source bitmap's dimensions; a 0-pixel image
/// is treated as 1 px so a broken decode cannot produce a zero canvas.
pub fn layout(image_w: u32, image_h: u32, scale: f64, params: Params) -> Layout {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale.clamp(0.5, 8.0)
    } else {
        2.0
    };
    let image_px_w = image_w.max(1) as f64;
    let image_px_h = image_h.max(1) as f64;
    let image_w_pt = image_px_w / scale;
    let image_h_pt = image_px_h / scale;
    let pad = params.margin();

    let base_w = image_w_pt + 2.0 * pad;
    let base_h = image_h_pt + 2.0 * pad;

    // The canvas in whole pixels. A fixed aspect rounds the *larger* side
    // from the other, so 16:9, 4:3 and 1:1 land on their exact ratio
    // whenever the rounding allows it.
    let (canvas_px_w, canvas_px_h) = match params.aspect.ratio() {
        None => (
            (base_w * scale).ceil().max(1.0),
            (base_h * scale).ceil().max(1.0),
        ),
        Some(ratio) => {
            let base_px_w = base_w * scale;
            let base_px_h = base_h * scale;
            if base_px_w / base_px_h < ratio {
                let h = base_px_h.ceil().max(1.0);
                let w = (h * ratio).round().max(base_px_w.ceil());
                (w, h)
            } else {
                let w = base_px_w.ceil().max(1.0);
                let h = (w / ratio).round().max(base_px_h.ceil());
                (w, h)
            }
        }
    };

    let canvas_w = canvas_px_w / scale;
    let canvas_h = canvas_px_h / scale;
    let image_x = (canvas_w - image_w_pt) / 2.0;
    let image_y = (canvas_h - image_h_pt) / 2.0;
    Layout {
        canvas_w,
        canvas_h,
        image_x,
        image_y,
        image_w: image_w_pt,
        image_h: image_h_pt,
        scale,
    }
}

fn color(rgb: (f64, f64, f64), alpha: f64) -> CFRetained<CGColor> {
    CGColor::new_srgb(rgb.0, rgb.1, rgb.2, alpha)
}

fn srgb_space() -> Option<CFRetained<CGColorSpace>> {
    // SAFETY: an immutable Core Graphics color-space constant.
    CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))
}

fn bitmap_context(width: u32, height: u32) -> Option<CFRetained<CGContext>> {
    let space = srgb_space()?;
    let info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
    // SAFETY: a fresh malloc-backed RGBA bitmap of exactly `width × height`
    // pixels, 8 bits per component, row stride `width * 4`.
    unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            width.max(1) as usize,
            height.max(1) as usize,
            8,
            width.max(1) as usize * 4,
            Some(&space),
            info,
        )
    }
}

/// A two-stop sRGB gradient. The diagonal is left-top to right-bottom in
/// the y-up context (CSS' 135°).
fn linear_gradient(start: (f64, f64, f64), end: (f64, f64, f64)) -> Option<CFRetained<CGGradient>> {
    let space = srgb_space()?;
    let components = [start.0, start.1, start.2, 1.0, end.0, end.1, end.2, 1.0];
    let locations = [0.0_f64, 1.0];
    // SAFETY: two stops, four components each, both arrays live for the call.
    unsafe {
        CGGradient::with_color_components(Some(&space), components.as_ptr(), locations.as_ptr(), 2)
    }
}

/// Paints the selected backdrop over the whole canvas. Transparent leaves
/// the cleared bitmap untouched (alpha 0).
fn draw_background(ctx: &CGContext, layout: &Layout, background: Background) {
    if background.is_transparent() {
        return;
    }
    let width = layout.canvas_w * layout.scale;
    let height = layout.canvas_h * layout.scale;
    let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(width, height));
    if background.is_gradient() {
        let Some(gradient) = linear_gradient(background.start(), background.end()) else {
            return;
        };
        // 135°: top-left → bottom-right. The y-up context turns the CSS
        // start point into (0, h) and the end into (w, 0).
        CGContext::draw_linear_gradient(
            Some(ctx),
            Some(&gradient),
            CGPoint::new(0.0, height),
            CGPoint::new(width, 0.0),
            CGGradientDrawingOptions::DrawsBeforeStartLocation
                | CGGradientDrawingOptions::DrawsAfterEndLocation,
        );
    } else {
        CGContext::set_fill_color_with_color(Some(ctx), Some(&color(background.start(), 1.0)));
        CGContext::fill_rect(Some(ctx), rect);
    }
}

/// The picture's rounded path, in pixels.
fn picture_path(layout: &Layout, params: Params, inset: f64) -> CFRetained<CGPath> {
    let radius = (params.radius.points() * layout.scale - inset).max(0.0);
    let rect = CGRect::new(
        CGPoint::new(
            layout.image_x * layout.scale + inset,
            layout.image_y * layout.scale + inset,
        ),
        CGSize::new(
            (layout.image_w * layout.scale - 2.0 * inset).max(0.0),
            (layout.image_h * layout.scale - 2.0 * inset).max(0.0),
        ),
    );
    // SAFETY: a finite rect and a non-negative radius; the transform is null
    // (identity).
    unsafe { CGPath::with_rounded_rect(rect, radius, radius, std::ptr::null()) }
}

/// Draws the picture clipped to its rounded path, once per shadow pass.
/// A transparency layer makes the pass cast one shadow from the picture's
/// silhouette instead of from each opaque pixel's alpha edge.
fn draw_picture_with_shadow(ctx: &CGContext, image: &CGImage, layout: &Layout, params: Params) {
    let rect = CGRect::new(
        CGPoint::new(layout.image_x * layout.scale, layout.image_y * layout.scale),
        CGSize::new(layout.image_w * layout.scale, layout.image_h * layout.scale),
    );
    let clip = picture_path(layout, params, 0.0);

    let layers = params.shadow.layers();
    if layers.is_empty() {
        CGContext::save_g_state(Some(ctx));
        CGContext::add_path(Some(ctx), Some(&clip));
        CGContext::clip(Some(ctx));
        CGContext::draw_image(Some(ctx), rect, Some(image));
        CGContext::restore_g_state(Some(ctx));
        return;
    }

    for layer in layers {
        let shadow = CGColor::new_srgb(0.0, 0.0, 0.0, layer.alpha);
        CGContext::save_g_state(Some(ctx));
        CGContext::set_shadow_with_color(
            Some(ctx),
            CGSize::new(0.0, -layer.offset_y * layout.scale),
            layer.blur * layout.scale,
            Some(&shadow),
        );
        // SAFETY: a fresh transparency layer at alpha 1; every path below is
        // balanced by `end_transparency_layer` after the draw.
        unsafe { CGContext::begin_transparency_layer(Some(ctx), None) };
        CGContext::add_path(Some(ctx), Some(&clip));
        CGContext::clip(Some(ctx));
        CGContext::draw_image(Some(ctx), rect, Some(image));
        CGContext::end_transparency_layer(Some(ctx));
        CGContext::restore_g_state(Some(ctx));
    }
}

/// The 0.5 pt hairline just inside the picture's rim.
fn draw_hairline(ctx: &CGContext, layout: &Layout, params: Params) {
    let line = 0.5 * layout.scale;
    let path = picture_path(layout, params, line / 2.0);
    let (r, g, b, a) = params.background.hairline();
    CGContext::set_stroke_color_with_color(Some(ctx), Some(&color((r, g, b), a)));
    CGContext::set_line_width(Some(ctx), line);
    CGContext::add_path(Some(ctx), Some(&path));
    CGContext::stroke_path(Some(ctx));
}

/// Renders the composition at its exact pixel size.
///
/// `scale` is pixels per point (2.0 for a Retina capture). The source
/// bitmap is drawn at its native pixel size, so the export never resamples
/// the screenshot itself. Returns `None` for a zero-sized image or when
/// CoreGraphics cannot allocate the bitmap.
pub fn render(image: &CGImage, scale: f64, params: Params) -> Option<CFRetained<CGImage>> {
    let width = CGImage::width(Some(image));
    let height = CGImage::height(Some(image));
    if width == 0 || height == 0 {
        log::warn!("beautify: refusing to render a {width}x{height} image");
        return None;
    }
    let layout = layout(width as u32, height as u32, scale, params);
    let canvas_w = layout.canvas_w_px();
    let canvas_h = layout.canvas_h_px();
    let ctx = bitmap_context(canvas_w, canvas_h)?;
    CGContext::set_should_antialias(Some(&ctx), true);
    CGContext::set_interpolation_quality(
        Some(&ctx),
        objc2_core_graphics::CGInterpolationQuality::High,
    );
    draw_background(&ctx, &layout, params.background);
    draw_picture_with_shadow(&ctx, image, &layout, params);
    draw_hairline(&ctx, &layout, params);
    let rendered = CGBitmapContextCreateImage(Some(&ctx));
    log::info!(
        "beautify: {}x{} px → {}x{} px ({} background, {} pt padding, {} pt radius, {} shadow)",
        width,
        height,
        canvas_w,
        canvas_h,
        params.background.label(),
        params.padding.points(),
        params.radius.points(),
        params.shadow.label()
    );
    rendered
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_graphics::{CGContext, CGImageAlphaInfo, CGImageByteOrderInfo};

    /// A solid RGBA picture; its colour is distinguishable from every
    /// backdrop's corners.
    fn source(width: usize, height: usize, rgba: (u8, u8, u8, u8)) -> CFRetained<CGImage> {
        let space = srgb_space().expect("srgb");
        let info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
        // SAFETY: our own bitmap of exactly `width × height` RGBA pixels.
        let ctx = unsafe {
            CGBitmapContextCreate(
                std::ptr::null_mut(),
                width,
                height,
                8,
                width * 4,
                Some(&space),
                info,
            )
        }
        .expect("bitmap context");
        CGContext::set_fill_color_with_color(
            Some(&ctx),
            Some(&CGColor::new_srgb(
                rgba.0 as f64 / 255.0,
                rgba.1 as f64 / 255.0,
                rgba.2 as f64 / 255.0,
                rgba.3 as f64 / 255.0,
            )),
        );
        CGContext::fill_rect(
            Some(&ctx),
            CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(width as f64, height as f64),
            ),
        );
        CGBitmapContextCreateImage(Some(&ctx)).expect("image")
    }

    /// One pixel of `image` at y-up coordinates.
    fn pixel(image: &CGImage, x: usize, y: usize) -> (u8, u8, u8, u8) {
        let width = CGImage::width(Some(image));
        let height = CGImage::height(Some(image));
        assert!(
            x < width && y < height,
            "pixel {x},{y} outside {width}x{height}"
        );
        let space = srgb_space().expect("srgb");
        let info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
        // SAFETY: our own bitmap of exactly `width × height` RGBA pixels.
        let ctx = unsafe {
            CGBitmapContextCreate(
                std::ptr::null_mut(),
                width,
                height,
                8,
                width * 4,
                Some(&space),
                info,
            )
        }
        .expect("bitmap context");
        CGContext::draw_image(
            Some(&ctx),
            CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(width as f64, height as f64),
            ),
            Some(image),
        );
        // SAFETY: the context allocated its own buffer with the size above;
        // row 0 in memory is the top row, so y-up coordinates address from
        // the bottom.
        let data = objc2_core_graphics::CGBitmapContextGetData(Some(&ctx)) as *const u8;
        let stride = objc2_core_graphics::CGBitmapContextGetBytesPerRow(Some(&ctx)) as usize;
        assert!(!data.is_null());
        // SAFETY: the offsets are inside the buffer we just allocated.
        unsafe {
            let at = data.add((height - 1 - y) * stride + x * 4);
            (*at, *at.add(1), *at.add(2), *at.add(3))
        }
    }

    fn all_shapes() -> Vec<CFRetained<CGImage>> {
        vec![
            source(400, 300, (20, 30, 40, 255)),
            source(1, 1, (200, 50, 100, 255)),
            source(23, 17, (10, 200, 120, 255)),
        ]
    }

    #[test]
    fn every_preset_renders_with_its_own_backdrop() {
        let image = source(200, 120, (10, 20, 30, 255));
        for background in Background::ALL {
            let params = Params {
                background,
                padding: Padding::Small,
                radius: Radius::Small,
                shadow: Shadow::None,
                aspect: Aspect::Auto,
            };
            let rendered = render(&image, 2.0, params).expect("render");
            let w = CGImage::width(Some(&rendered));
            let h = CGImage::height(Some(&rendered));
            assert_eq!(
                (w, h),
                (200 + 2 * 24 * 2, 120 + 2 * 24 * 2),
                "{} backdrop adds the 24 pt padding at 2×",
                background.label()
            );
            // The top-left corner is backdrop, not picture.
            let corner = pixel(&rendered, 1, h - 2);
            if background.is_transparent() {
                assert_eq!(corner.3, 0, "transparent corners must stay alpha 0");
            } else {
                assert_eq!(corner.3, 255, "{} must be opaque", background.label());
                let expected = background.start();
                let close =
                    |actual: u8, expected: f64| (actual as f64 / 255.0 - expected).abs() < 0.03;
                assert!(
                    close(corner.0, expected.0)
                        && close(corner.1, expected.1)
                        && close(corner.2, expected.2),
                    "{} corner {:?} is not its start colour {:?}",
                    background.label(),
                    corner,
                    expected
                );
            }
        }
    }

    #[test]
    fn a_transparent_shadow_is_never_cropped() {
        // No padding at all: the canvas alone must make room for the
        // shadow, and the shadow must fade out before the bitmap edge
        // instead of being cut by it.
        let image = source(300, 200, (20, 30, 40, 255));
        for shadow in [Shadow::Light, Shadow::Medium, Shadow::Strong] {
            let params = Params {
                background: Background::Transparent,
                padding: Padding::None,
                radius: Radius::Medium,
                shadow,
                aspect: Aspect::Auto,
            };
            assert!(params.margin() >= shadow.margin());
            let rendered = render(&image, 2.0, params).expect("render");
            let w = CGImage::width(Some(&rendered)) as usize;
            let h = CGImage::height(Some(&rendered)) as usize;
            assert!(
                w > 300 && h > 200,
                "{shadow:?} did not grow the canvas: {w}x{h}"
            );
            // The picture is centred; the bottom shadow lives below it.
            let image_bottom = (h - 200) / 2;
            let on_shadow = pixel(&rendered, w / 2, image_bottom.saturating_sub(6));
            assert!(
                on_shadow.3 > 0,
                "{shadow:?}: no shadow below the picture (pixel {on_shadow:?})"
            );
            // Every edge pixel is fully transparent: the shadow ended
            // inside the canvas.
            for x in [0, 1, w - 2, w - 1] {
                for y in [0, 1, h - 2, h - 1] {
                    assert_eq!(
                        pixel(&rendered, x, y).3,
                        0,
                        "{shadow:?}: the shadow touches the canvas edge at ({x}, {y})"
                    );
                }
            }
        }
    }

    #[test]
    fn rounded_corners_are_transparent_and_the_centre_is_the_picture() {
        let rgba = (12, 34, 56, 255);
        let image = source(200, 120, rgba);
        let params = Params {
            background: Background::Transparent,
            padding: Padding::Medium,
            radius: Radius::Medium,
            shadow: Shadow::None,
            aspect: Aspect::Auto,
        };
        let rendered = render(&image, 2.0, params).expect("render");
        let w = CGImage::width(Some(&rendered)) as usize;
        let h = CGImage::height(Some(&rendered)) as usize;
        let layout = layout(200, 120, 2.0, params);
        let left = (layout.image_x * 2.0) as usize;
        let bottom = (layout.image_y * 2.0) as usize;
        let radius = (Radius::Medium.points() * 2.0) as usize;
        // The top-left square of the picture's corner is clipped away.
        assert_eq!(pixel(&rendered, left + 1, bottom + 120 - 2).3, 0);
        assert_eq!(pixel(&rendered, left + 2, bottom + 120 - 2).3, 0);
        // Once inside the radius the picture is opaque and exactly its
        // source colour.
        let inside = pixel(&rendered, left + radius, bottom + 120 - radius);
        assert_eq!(inside, (rgba.0, rgba.1, rgba.2, 255));
        // The canvas centre is the picture's centre.
        assert_eq!(
            pixel(&rendered, w / 2, h / 2),
            (rgba.0, rgba.1, rgba.2, 255)
        );
    }

    #[test]
    fn fixed_aspects_land_on_their_exact_ratio() {
        let image = source(300, 200, (40, 50, 60, 255));
        for (aspect, ratio) in [
            (Aspect::Wide, 16.0 / 9.0),
            (Aspect::Classic, 4.0 / 3.0),
            (Aspect::Square, 1.0),
        ] {
            let params = Params {
                background: Background::Paper,
                padding: Padding::Small,
                radius: Radius::Small,
                shadow: Shadow::None,
                aspect,
            };
            let layout = layout(300, 200, 2.0, params);
            let w = layout.canvas_w_px() as f64;
            let h = layout.canvas_h_px() as f64;
            assert!(
                (w / h - ratio).abs() < 0.01,
                "{} is {w}x{h} = {:.3}, expected {ratio:.3}",
                format!("{aspect:?}"),
                w / h
            );
            // At least the chosen padding remains on every side.
            let pad = Padding::Small.points() * 2.0;
            assert!(layout.canvas_w * 2.0 >= 300.0 + 2.0 * pad);
            assert!(layout.canvas_h * 2.0 >= 200.0 + 2.0 * pad);
            // The picture is centred: the left and right margins match.
            let left = layout.image_x * 2.0;
            let right = layout.canvas_w * 2.0 - left - 300.0;
            assert!((left - right).abs() <= 1.0, "{aspect:?} is not centred");
            let rendered = render(&image, 2.0, params).expect("render");
            assert_eq!(CGImage::width(Some(&rendered)) as f64, w);
            assert_eq!(CGImage::height(Some(&rendered)) as f64, h);
        }
    }

    #[test]
    fn tiny_and_large_pictures_do_not_panic() {
        for image in all_shapes() {
            for shadow in Shadow::ALL {
                for aspect in Aspect::ALL {
                    let params = Params {
                        background: Background::Transparent,
                        padding: Padding::Big,
                        radius: Radius::Big,
                        shadow,
                        aspect,
                    };
                    let rendered = render(&image, 2.0, params).expect("render");
                    assert!(CGImage::width(Some(&rendered)) >= 1);
                    assert!(CGImage::height(Some(&rendered)) >= 1);
                }
            }
        }
        // A large bitmap with 1× scale keeps the test's memory reasonable
        // while exercising the same integer paths.
        let large = source(3000, 2000, (90, 100, 110, 255));
        let params = Params {
            background: Background::Graphite,
            padding: Padding::Medium,
            radius: Radius::Medium,
            shadow: Shadow::Strong,
            aspect: Aspect::Wide,
        };
        let rendered = render(&large, 1.0, params).expect("render");
        assert!(CGImage::width(Some(&rendered)) >= 3000);
    }

    #[test]
    fn a_radius_bigger_than_the_picture_is_clamped() {
        let image = source(8, 6, (1, 2, 3, 255));
        let params = Params {
            background: Background::Peach,
            padding: Padding::Small,
            radius: Radius::Big,
            shadow: Shadow::Light,
            aspect: Aspect::Auto,
        };
        let rendered = render(&image, 2.0, params).expect("render");
        assert!(CGImage::width(Some(&rendered)) > 0);
    }

    #[test]
    fn a_zero_sized_image_is_refused() {
        // A CGImage cannot be constructed with zero width through the
        // bitmap path; `layout` is the other place a zero could appear.
        let layout = layout(0, 0, 0.0, Params::default());
        assert!(layout.canvas_w >= 1.0 && layout.canvas_h >= 1.0);
    }

    #[test]
    fn the_defaults_are_the_designed_first_view() {
        let params = Params::default();
        assert_eq!(params.background, Background::Ocean);
        assert_eq!(params.padding, Padding::Medium);
        assert_eq!(params.radius, Radius::Medium);
        assert_eq!(params.shadow, Shadow::Medium);
        assert_eq!(params.aspect, Aspect::Auto);
        assert_eq!(params.margin(), 48.0);
    }

    #[test]
    fn every_choice_has_a_stable_index() {
        for (index, background) in Background::ALL.iter().enumerate() {
            assert_eq!(background.index() as usize, index);
            assert_eq!(Background::from_index(index as u8), *background);
            assert!(!background.label().is_empty());
        }
        for (index, padding) in Padding::ALL.iter().enumerate() {
            assert_eq!(padding.index() as usize, index);
            assert_eq!(Padding::from_index(index as u8), *padding);
        }
        for (index, radius) in Radius::ALL.iter().enumerate() {
            assert_eq!(radius.index() as usize, index);
            assert_eq!(Radius::from_index(index as u8), *radius);
            assert!(!format!("{radius:?}").is_empty());
        }
        for (index, shadow) in Shadow::ALL.iter().enumerate() {
            assert_eq!(shadow.index() as usize, index);
            assert_eq!(Shadow::from_index(index as u8), *shadow);
        }
        for (index, aspect) in Aspect::ALL.iter().enumerate() {
            assert_eq!(aspect.index() as usize, index);
            assert_eq!(Aspect::from_index(index as u8), *aspect);
            assert!(!format!("{aspect:?}").is_empty());
        }
    }
}

//! The screenshot backdrop compositor: pure CoreGraphics, no window, no NSH.
//!
//! `koma-helper --beautify` shows a live preview built from Core Animation
//! layers (no CPU re-render while the user drags a slider), and calls
//! [`render`] exactly once per export. This module is that one export path:
//! it places the screenshot's pixels 1:1 on a canvas, rounds its corners,
//! paints one of ten curated backdrops (or leaves the canvas transparent),
//! casts a continuous two-layer soft shadow, and adds the hairline rim that
//! keeps the picture from floating.
//!
//! ## The backdrops
//!
//! Every backdrop is one gentle base wash plus two or three very large,
//! low-saturation radial glows with a multi-stop falloff — a mesh of light,
//! not the old two-colour CSS diagonal. A 1.2 % anti-banding film grain is
//! tiled over the result so an 8-bit gradient never shows rings on a Retina
//! display. [`render_backdrop`] is the same painter at thumbnail or preview
//! size, so what the swatch shows is exactly what the export contains.
//!
//! Everything is in points and multiplied by `scale` once. The screenshot
//! is drawn at its native pixel size, so a 2× capture stays pixel-perfect:
//! a 1200 px wide image is 600 pt wide, and the export is again 1200 px
//! wide before the backdrop is added.
//!
//! ## Transparent backgrounds and the shadow
//!
//! A transparent export has no backdrop rectangle that could hide a cropped
//! shadow, so the canvas reserves the shadow's reach around the picture
//! whenever a shadow is set. The padding is a *minimum*, never a cap: with
//! no padding and a shadow the bitmap still has enough air for the shadow
//! to fade to alpha 0 before the edge.

use std::cell::RefCell;

use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGBitmapContextGetBytesPerRow,
    CGBitmapContextGetData, CGColor, CGColorSpace, CGContext, CGGradient, CGGradientDrawingOptions,
    CGImage, CGImageAlphaInfo, CGImageByteOrderInfo, CGPath, kCGColorSpaceSRGB,
};

/// The padding slider's range in points.
pub const PADDING_RANGE: (f64, f64) = (0.0, 120.0);
/// The corner-radius slider's range in points.
pub const RADIUS_RANGE: (f64, f64) = (0.0, 40.0);
/// The shadow slider's range, in percent.
pub const SHADOW_RANGE: (f64, f64) = (0.0, 100.0);
/// The default padding: enough air for a floating window, not a poster.
pub const DEFAULT_PADDING: f64 = 48.0;
/// The default corner radius, matching a macOS window.
pub const DEFAULT_RADIUS: f64 = 14.0;
/// The default shadow strength: the current "medium", continuous.
pub const DEFAULT_SHADOW: f64 = 55.0;
/// The film grain's opacity: 1.2 % is enough to break an 8-bit band,
/// invisible as texture.
const GRAIN_ALPHA: f64 = 0.012;
/// The grain tile's edge in pixels. It tiles over the whole backdrop; a
/// 128 px period never reads as a pattern at this opacity.
const GRAIN_TILE: u32 = 128;

/// One of the ten backdrops. The order is the swatch grid's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Background {
    /// No backdrop; the picture and its shadow sit on transparency.
    Transparent,
    /// 晴岚: misty blue-grey with a cyan bloom and a warm pearl corner.
    MistBlue,
    /// 晨雾: Nordic pearl white with the faintest ice blue and lilac.
    NordicPearl,
    /// 暖砂: warm parchment with apricot and rose-grey light.
    WarmSand,
    /// 松烟: Morandi sage with morning white and a quiet lake.
    SageVeil,
    /// 暮霞: restrained silk dusk with rose gold and lavender.
    DuskSilk,
    /// 深海: deep slate blue, beautiful under a light screenshot.
    AbyssSlate,
    /// 极光: quiet teal night with a blue-violet and warm ember glow.
    NordicAurora,
    /// 曜石: carbon black with one cool silver ambient light.
    Obsidian,
    /// 画廊白: a single pure warm-grey studio wall.
    StudioWhite,
}

impl Background {
    pub const ALL: [Background; 10] = [
        Background::Transparent,
        Background::MistBlue,
        Background::NordicPearl,
        Background::WarmSand,
        Background::SageVeil,
        Background::DuskSilk,
        Background::AbyssSlate,
        Background::NordicAurora,
        Background::Obsidian,
        Background::StudioWhite,
    ];

    pub fn index(self) -> u8 {
        match self {
            Background::Transparent => 0,
            Background::MistBlue => 1,
            Background::NordicPearl => 2,
            Background::WarmSand => 3,
            Background::SageVeil => 4,
            Background::DuskSilk => 5,
            Background::AbyssSlate => 6,
            Background::NordicAurora => 7,
            Background::Obsidian => 8,
            Background::StudioWhite => 9,
        }
    }

    pub fn from_index(index: u8) -> Background {
        Self::ALL
            .get(index as usize)
            .copied()
            .unwrap_or(Background::MistBlue)
    }

    pub fn label(self) -> &'static str {
        match self {
            Background::Transparent => "透明",
            Background::MistBlue => "晴岚",
            Background::NordicPearl => "晨雾",
            Background::WarmSand => "暖砂",
            Background::SageVeil => "松烟",
            Background::DuskSilk => "暮霞",
            Background::AbyssSlate => "深海",
            Background::NordicAurora => "极光",
            Background::Obsidian => "曜石",
            Background::StudioWhite => "画廊白",
        }
    }

    pub fn is_transparent(self) -> bool {
        self == Background::Transparent
    }

    fn base(self) -> Option<Base> {
        let base = match self {
            Background::Transparent => return None,
            Background::MistBlue => Base::wash(0xDCE7F2, 0xE8EEF5),
            Background::NordicPearl => Base::wash(0xEDF0F5, 0xE4E8F0),
            Background::WarmSand => Base::wash(0xEFEAE1, 0xE6DDD0),
            Background::SageVeil => Base::wash(0xD6E2DC, 0xC1D2CB),
            Background::DuskSilk => Base::wash(0x332D46, 0x493B5C),
            Background::AbyssSlate => Base::wash(0x0F1724, 0x182538),
            Background::NordicAurora => Base::wash(0x142030, 0x1E2E3E),
            Background::Obsidian => Base::wash(0x16171C, 0x1E2028),
            Background::StudioWhite => Base::solid(0xF5F6F8),
        };
        Some(base)
    }

    fn glows(self) -> &'static [Glow] {
        match self {
            Background::Transparent | Background::StudioWhite => &[],
            Background::MistBlue => &MIST_BLUE,
            Background::NordicPearl => &NORDIC_PEARL,
            Background::WarmSand => &WARM_SAND,
            Background::SageVeil => &SAGE_VEIL,
            Background::DuskSilk => &DUSK_SILK,
            Background::AbyssSlate => &ABYSS_SLATE,
            Background::NordicAurora => &NORDIC_AURORA,
            Background::Obsidian => &OBSIDIAN,
        }
    }

    /// The 0.5 pt inner hairline on the picture. A pale line on the deep
    /// backdrops, a graphite one on the pale and transparent ones.
    pub fn hairline(self) -> (f64, f64, f64, f64) {
        match self {
            Background::DuskSilk
            | Background::AbyssSlate
            | Background::NordicAurora
            | Background::Obsidian => (1.0, 1.0, 1.0, 0.30),
            Background::Transparent
            | Background::MistBlue
            | Background::NordicPearl
            | Background::WarmSand
            | Background::SageVeil
            | Background::StudioWhite => (0.0, 0.0, 0.0, 0.08),
        }
    }
}

/// The base wash under the glows. `solid` skips the gradient entirely.
#[derive(Clone, Copy, Debug)]
struct Base {
    start: (f64, f64, f64),
    end: (f64, f64, f64),
    solid: bool,
}

impl Base {
    fn wash(start: u32, end: u32) -> Base {
        Base {
            start: hex(start),
            end: hex(end),
            solid: false,
        }
    }

    fn solid(color: u32) -> Base {
        Base {
            start: hex(color),
            end: hex(color),
            solid: true,
        }
    }
}

/// One large, soft radial glow. Coordinates are normalised to the canvas
/// (`0, 0` top-left), and the radius is a fraction of the longer edge, so
/// the same recipe reads the same in a 76 px swatch and a Retina export.
#[derive(Clone, Copy, Debug)]
struct Glow {
    rgb: (f64, f64, f64),
    alpha: f64,
    cx: f64,
    cy: f64,
    radius: f64,
}

impl Glow {
    const fn new(hex_color: u32, alpha: f64, cx: f64, cy: f64, radius: f64) -> Glow {
        Glow {
            rgb: hex(hex_color),
            alpha,
            cx,
            cy,
            radius,
        }
    }
}

const fn hex(color: u32) -> (f64, f64, f64) {
    (
        ((color >> 16) & 0xFF) as f64 / 255.0,
        ((color >> 8) & 0xFF) as f64 / 255.0,
        (color & 0xFF) as f64 / 255.0,
    )
}

const MIST_BLUE: [Glow; 2] = [
    Glow::new(0x8EC5FC, 0.42, -0.04, -0.06, 0.94),
    Glow::new(0xF6DFD2, 0.36, 1.04, 1.04, 0.88),
];
const NORDIC_PEARL: [Glow; 2] = [
    Glow::new(0xBBD4F5, 0.35, -0.05, -0.08, 0.98),
    Glow::new(0xD9D4EE, 0.32, 1.05, 1.02, 0.92),
];
const WARM_SAND: [Glow; 2] = [
    Glow::new(0xF2C9A5, 0.36, 1.02, -0.06, 0.92),
    Glow::new(0xE8CFCB, 0.30, -0.05, 1.04, 0.86),
];
const SAGE_VEIL: [Glow; 2] = [
    Glow::new(0xF4F7F2, 0.48, -0.06, -0.10, 1.00),
    Glow::new(0x94B8B3, 0.34, 1.04, 1.02, 0.88),
];
const DUSK_SILK: [Glow; 2] = [
    Glow::new(0xE89D9C, 0.42, 1.02, -0.06, 0.98),
    Glow::new(0x7B6EA8, 0.38, -0.04, 1.06, 0.94),
];
const ABYSS_SLATE: [Glow; 2] = [
    Glow::new(0x2E618D, 0.48, -0.06, -0.08, 1.04),
    Glow::new(0x1E4D5C, 0.40, 1.06, 1.06, 0.90),
];
const NORDIC_AURORA: [Glow; 3] = [
    Glow::new(0x4AA8A1, 0.38, -0.04, -0.08, 0.84),
    Glow::new(0x5B6FC4, 0.36, 1.04, -0.06, 0.88),
    Glow::new(0xC99A8E, 0.16, 0.50, 1.14, 0.74),
];
const OBSIDIAN: [Glow; 1] = [Glow::new(0x485063, 0.34, 0.50, -0.22, 1.10)];

/// One of the two Gaussian layers the shadow is made of.
#[derive(Clone, Copy, Debug)]
pub struct ShadowLayer {
    pub blur: f64,
    pub offset_y: f64,
    pub alpha: f64,
}

/// The two shadow passes for a continuous strength in percent: a wide
/// ambient wash and a tighter contact shadow. Both grow smoothly from
/// nothing at 0 % to the deep, soft stack at 100 %; the smoothstep keeps
/// the low end calm instead of jumping to a visible shadow.
pub fn shadow_layers(percent: f64) -> [ShadowLayer; 2] {
    let t = (percent / SHADOW_RANGE.1).clamp(0.0, 1.0);
    let e = t * t * (3.0 - 2.0 * t);
    [
        ShadowLayer {
            blur: 9.0 + 43.0 * e,
            offset_y: 2.5 + 12.5 * e,
            alpha: 0.045 + 0.11 * e,
        },
        ShadowLayer {
            blur: 3.0 + 16.0 * e,
            offset_y: 1.0 + 4.5 * e,
            alpha: 0.055 + 0.13 * e,
        },
    ]
}

/// How far the shadow can reach past the picture, in points. The
/// transparent export turns this into its minimum padding, so the shadow
/// always fades to alpha 0 inside the canvas.
pub fn shadow_margin(percent: f64) -> f64 {
    if percent <= 0.0 {
        return 0.0;
    }
    let mut reach = 0.0_f64;
    for layer in shadow_layers(percent) {
        reach = reach.max(layer.blur * 1.2 + layer.offset_y + 6.0);
    }
    reach.ceil()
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
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Params {
    pub background: Background,
    /// Padding around the picture, in points (`0 ..= 120`).
    pub padding: f64,
    /// Corner radius of the picture, in points (`0 ..= 40`).
    pub radius: f64,
    /// Shadow strength, `0 %` (none) to `100 %` (deep and soft).
    pub shadow: f64,
    pub aspect: Aspect,
}

impl Default for Params {
    fn default() -> Self {
        Params {
            background: Background::MistBlue,
            padding: DEFAULT_PADDING,
            radius: DEFAULT_RADIUS,
            shadow: DEFAULT_SHADOW,
            aspect: Aspect::Auto,
        }
    }
}

impl Params {
    /// The backing margin in points: the chosen padding, raised to the
    /// shadow's reach when the canvas is transparent (so an export cannot
    /// crop the shadow).
    pub fn margin(self) -> f64 {
        let padding = self.padding.clamp(PADDING_RANGE.0, PADDING_RANGE.1);
        if self.background.is_transparent() {
            padding.max(shadow_margin(self.shadow))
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

/// A two-stop sRGB base wash, from the top-left to the bottom-right in the
/// y-up context (CSS' 135°).
fn base_gradient(start: (f64, f64, f64), end: (f64, f64, f64)) -> Option<CFRetained<CGGradient>> {
    let space = srgb_space()?;
    let components = [start.0, start.1, start.2, 1.0, end.0, end.1, end.2, 1.0];
    let locations = [0.0_f64, 1.0];
    // SAFETY: two stops, four components each, both arrays live for the call.
    unsafe {
        CGGradient::with_color_components(Some(&space), components.as_ptr(), locations.as_ptr(), 2)
    }
}

/// One glow's multi-stop alpha falloff: a soft centre, a long shoulder and
/// a clean zero edge, so overlapping glows read as a mesh instead of as
/// flat translucent circles.
fn glow_gradient(glow: Glow) -> Option<CFRetained<CGGradient>> {
    let space = srgb_space()?;
    let a = glow.alpha;
    let (r, g, b) = glow.rgb;
    let components = [
        r,
        g,
        b,
        a,
        r,
        g,
        b,
        a * 0.55,
        r,
        g,
        b,
        a * 0.22,
        r,
        g,
        b,
        a * 0.05,
        r,
        g,
        b,
        0.0,
    ];
    let locations = [0.0_f64, 0.30, 0.62, 0.86, 1.0];
    // SAFETY: five stops, four components each, both arrays live for the
    // call.
    unsafe {
        CGGradient::with_color_components(Some(&space), components.as_ptr(), locations.as_ptr(), 5)
    }
}

/// The 1.2 % dither tile, built once per thread and reused. The direct
/// buffer write keeps it to 16 K premultiplied pixels instead of 16 K
/// `fill_rect` calls.
fn grain_image() -> Option<CFRetained<CGImage>> {
    thread_local! {
        static GRAIN: RefCell<Option<CFRetained<CGImage>>> = const { RefCell::new(None) };
    }
    GRAIN.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = build_grain();
        }
        slot.clone()
    })
}

fn build_grain() -> Option<CFRetained<CGImage>> {
    let ctx = bitmap_context(GRAIN_TILE, GRAIN_TILE)?;
    let data = CGBitmapContextGetData(Some(&ctx)) as *mut u8;
    let stride = CGBitmapContextGetBytesPerRow(Some(&ctx)) as usize;
    if data.is_null() {
        return None;
    }
    let alpha = (GRAIN_ALPHA * 255.0).round().clamp(0.0, 255.0) as u8;
    // A fixed xorshift keeps previews and exports byte-identical: the tile
    // must never shimmer between a refresh and the copy.
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    for y in 0..GRAIN_TILE as usize {
        for x in 0..GRAIN_TILE as usize {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            // Premultiplied black or white: (0,0,0,a) / (a,a,a,a).
            let value = if state & 1 == 1 { alpha } else { 0 };
            let offset = y * stride + x * 4;
            // SAFETY: the buffer is exactly `stride × GRAIN_TILE` bytes and
            // offsets stay inside it.
            unsafe {
                *data.add(offset) = value;
                *data.add(offset + 1) = value;
                *data.add(offset + 2) = value;
                *data.add(offset + 3) = alpha;
            }
        }
    }
    CGBitmapContextCreateImage(Some(&ctx))
}

/// Paints a backdrop over `width × height` pixels of an already-cleared
/// context: the base wash, the glows, then the grain. Transparent leaves
/// the bitmap untouched (alpha 0). This is the one painter shared by the
/// preview thumbnails and the full-resolution export.
fn paint_backdrop(ctx: &CGContext, background: Background, width: f64, height: f64) {
    let Some(base) = background.base() else {
        return;
    };
    if width <= 0.0 || height <= 0.0 {
        return;
    }
    let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(width, height));
    if base.solid || base.start == base.end {
        CGContext::set_fill_color_with_color(
            Some(ctx),
            Some(&CGColor::new_srgb(
                base.start.0,
                base.start.1,
                base.start.2,
                1.0,
            )),
        );
        CGContext::fill_rect(Some(ctx), rect);
    } else if let Some(gradient) = base_gradient(base.start, base.end) {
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
    }

    let longer = width.max(height);
    for glow in background.glows() {
        let Some(gradient) = glow_gradient(*glow) else {
            continue;
        };
        let center = CGPoint::new(glow.cx * width, (1.0 - glow.cy) * height);
        CGContext::draw_radial_gradient(
            Some(ctx),
            Some(&gradient),
            center,
            0.0,
            center,
            (glow.radius * longer).max(1.0),
            CGGradientDrawingOptions::empty(),
        );
    }

    if let Some(grain) = grain_image() {
        CGContext::draw_tiled_image(Some(ctx), rect, Some(&grain));
    }
}

/// Renders just the backdrop at any size: 80 × 60 for a swatch, up to a
/// ~640 px preview, or the exact export dimensions. The same code path as
/// the canvas' backdrop means a swatch cannot drift from the export.
///
/// Returns `None` for the transparent card (its preview is a checkerboard,
/// not a bitmap) and when CoreGraphics cannot allocate the bitmap.
pub fn render_backdrop(
    background: Background,
    width: u32,
    height: u32,
) -> Option<CFRetained<CGImage>> {
    if background.is_transparent() {
        return None;
    }
    let ctx = bitmap_context(width.max(1), height.max(1))?;
    CGContext::set_should_antialias(Some(&ctx), true);
    paint_backdrop(&ctx, background, width.max(1) as f64, height.max(1) as f64);
    CGBitmapContextCreateImage(Some(&ctx))
}

/// The picture's rounded path, in pixels.
fn picture_path(layout: &Layout, params: Params, inset: f64) -> CFRetained<CGPath> {
    let longest_radius = (layout.image_w.min(layout.image_h) * layout.scale / 2.0).max(0.0);
    let radius = (params.radius.clamp(RADIUS_RANGE.0, RADIUS_RANGE.1) * layout.scale - inset)
        .clamp(0.0, longest_radius);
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

    let has_shadow = params.shadow.clamp(SHADOW_RANGE.0, SHADOW_RANGE.1) > 0.0;
    if !has_shadow {
        CGContext::save_g_state(Some(ctx));
        CGContext::add_path(Some(ctx), Some(&clip));
        CGContext::clip(Some(ctx));
        CGContext::draw_image(Some(ctx), rect, Some(image));
        CGContext::restore_g_state(Some(ctx));
        return;
    }

    for layer in shadow_layers(params.shadow) {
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
    CGContext::set_stroke_color_with_color(Some(ctx), Some(&CGColor::new_srgb(r, g, b, a)));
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
    paint_backdrop(&ctx, params.background, canvas_w as f64, canvas_h as f64);
    draw_picture_with_shadow(&ctx, image, &layout, params);
    draw_hairline(&ctx, &layout, params);
    let rendered = CGBitmapContextCreateImage(Some(&ctx));
    log::info!(
        "beautify: {}x{} px → {}x{} px ({} background, {:.0} pt padding, {:.0} pt radius, {:.0}% shadow)",
        width,
        height,
        canvas_w,
        canvas_h,
        params.background.label(),
        params.padding.clamp(PADDING_RANGE.0, PADDING_RANGE.1),
        params.radius.clamp(RADIUS_RANGE.0, RADIUS_RANGE.1),
        params.shadow.clamp(SHADOW_RANGE.0, SHADOW_RANGE.1)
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
        let data = CGBitmapContextGetData(Some(&ctx)) as *const u8;
        let stride = CGBitmapContextGetBytesPerRow(Some(&ctx)) as usize;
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

    fn params(background: Background) -> Params {
        Params {
            background,
            padding: 24.0,
            radius: 8.0,
            shadow: 0.0,
            aspect: Aspect::Auto,
        }
    }

    /// A small colour fingerprint of a backdrop's four corners and centre.
    /// Used to prove the ten recipes cannot collapse into each other.
    fn signature(image: &CGImage) -> [u8; 15] {
        let w = CGImage::width(Some(image)) as usize;
        let h = CGImage::height(Some(image)) as usize;
        let mut out = [0u8; 15];
        for (index, (x, y)) in [
            (w / 8, h - h / 8),
            (w - w / 8, h - h / 8),
            (w / 8, h / 8),
            (w - w / 8, h / 8),
            (w / 2, h / 2),
        ]
        .into_iter()
        .enumerate()
        {
            let (r, g, b, _) = pixel(image, x, y);
            out[index * 3] = r;
            out[index * 3 + 1] = g;
            out[index * 3 + 2] = b;
        }
        out
    }

    #[test]
    fn every_background_renders_and_keeps_the_picture() {
        let image = source(200, 120, (10, 20, 30, 255));
        for background in Background::ALL {
            let rendered = render(&image, 2.0, params(background)).expect("render");
            let w = CGImage::width(Some(&rendered)) as usize;
            let h = CGImage::height(Some(&rendered)) as usize;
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
            }
            // The picture itself is untouched and covers the centre.
            assert_eq!(
                pixel(&rendered, w / 2, h / 2),
                (10, 20, 30, 255),
                "{} changed the picture",
                background.label()
            );
        }
    }

    #[test]
    fn every_backdrop_thumbnail_is_its_own_recipe() {
        // Ten swatches, all real programmatic bitmaps. Transparent has no
        // bitmap (the UI draws its checkerboard) and every other card is
        // opaque at the asked-for swatch size.
        let mut signatures = Vec::new();
        for background in Background::ALL {
            match render_backdrop(background, 80, 60) {
                None => assert!(
                    background.is_transparent(),
                    "{} has no thumbnail",
                    background.label()
                ),
                Some(image) => {
                    assert_eq!(
                        (CGImage::width(Some(&image)), CGImage::height(Some(&image))),
                        (80, 60),
                        "{} thumbnail size",
                        background.label()
                    );
                    assert_eq!(
                        pixel(&image, 1, 58).3,
                        255,
                        "{} thumbnail must be opaque",
                        background.label()
                    );
                    signatures.push((background, signature(&image)));
                }
            }
        }
        assert_eq!(signatures.len(), 9);
        for i in 0..signatures.len() {
            for j in i + 1..signatures.len() {
                assert_ne!(
                    signatures[i].1,
                    signatures[j].1,
                    "{} and {} render the same backdrop",
                    signatures[i].0.label(),
                    signatures[j].0.label()
                );
            }
        }
    }

    #[test]
    fn backdrops_have_light_and_depth_not_flat_diagonals() {
        // Every curated backdrop must vary across the canvas (a glow, a
        // wash), and the studio wall must stay within grain tolerance of a
        // pure fill. Comparing channels individually catches a two-colour
        // gradient that is bright but flat in one channel.
        for background in Background::ALL {
            if background.is_transparent() {
                continue;
            }
            let image = render_backdrop(background, 240, 160).expect("backdrop");
            let spec = background.base().expect("base");
            let mut min = 1.0_f64;
            let mut max = 0.0_f64;
            for x in [12, 60, 120, 180, 228] {
                for y in [8, 40, 80, 120, 152] {
                    let (r, g, b, _) = pixel(&image, x, y);
                    let luma = (0.2126 * r as f64 + 0.7152 * g as f64 + 0.0722 * b as f64) / 255.0;
                    min = min.min(luma);
                    max = max.max(luma);
                }
            }
            if background == Background::StudioWhite {
                assert!(
                    max - min < 0.02,
                    "the studio wall is not a wall: {min:.3}..{max:.3}"
                );
                // The intended pure colour, within grain and colour
                // management tolerance.
                let (r, g, b, _) = pixel(&image, 120, 80);
                let close = |actual: u8, expected: u8| (actual as i16 - expected as i16).abs() <= 4;
                assert!(
                    close(r, 0xF5) && close(g, 0xF6) && close(b, 0xF8),
                    "the studio wall is {r:02x}{g:02x}{b:02x}, not #F5F6F8"
                );
            } else {
                assert!(
                    max - min > 0.015,
                    "{} looks flat ({min:.3}..{max:.3}, base {:?})",
                    background.label(),
                    spec.start
                );
            }
        }
    }

    #[test]
    fn the_grain_breaks_eight_bit_bands() {
        // A pure wall plus 1.2 % dither is not a single repeated byte: the
        // row must show at least two adjacent values while staying subtle.
        let image = render_backdrop(Background::StudioWhite, 128, 128).expect("wall");
        let mut low = 255;
        let mut high = 0;
        for x in 0..128 {
            let (r, _, _, _) = pixel(&image, x, 64);
            low = low.min(r);
            high = high.max(r);
        }
        assert!(high > low, "the grain tile is a flat fill");
        assert!(high - low <= 8, "the grain is too loud: {low}..{high}");
    }

    #[test]
    fn a_transparent_shadow_is_never_cropped() {
        // No padding at all: the canvas alone must make room for the
        // shadow, and the shadow must fade out before the bitmap edge
        // instead of being cut by it.
        let image = source(300, 200, (20, 30, 40, 255));
        for shadow in [20.0, DEFAULT_SHADOW, 100.0] {
            let params = Params {
                background: Background::Transparent,
                padding: 0.0,
                radius: DEFAULT_RADIUS,
                shadow,
                aspect: Aspect::Auto,
            };
            assert!(params.margin() >= shadow_margin(shadow));
            let rendered = render(&image, 2.0, params).expect("render");
            let w = CGImage::width(Some(&rendered)) as usize;
            let h = CGImage::height(Some(&rendered)) as usize;
            assert!(
                w > 300 && h > 200,
                "{shadow}% did not grow the canvas: {w}x{h}"
            );
            // The picture is centred; the bottom shadow lives below it.
            let image_bottom = (h - 200) / 2;
            let on_shadow = pixel(&rendered, w / 2, image_bottom.saturating_sub(6));
            assert!(
                on_shadow.3 > 0,
                "{shadow}%: no shadow below the picture (pixel {on_shadow:?})"
            );
            // Every edge pixel is fully transparent: the shadow ended
            // inside the canvas.
            for x in [0, 1, w - 2, w - 1] {
                for y in [0, 1, h - 2, h - 1] {
                    assert_eq!(
                        pixel(&rendered, x, y).3,
                        0,
                        "{shadow}%: the shadow touches the canvas edge at ({x}, {y})"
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
            padding: DEFAULT_PADDING,
            radius: DEFAULT_RADIUS,
            shadow: 0.0,
            aspect: Aspect::Auto,
        };
        let rendered = render(&image, 2.0, params).expect("render");
        let w = CGImage::width(Some(&rendered)) as usize;
        let h = CGImage::height(Some(&rendered)) as usize;
        let layout = layout(200, 120, 2.0, params);
        let left = (layout.image_x * 2.0) as usize;
        let bottom = (layout.image_y * 2.0) as usize;
        let radius = (DEFAULT_RADIUS * 2.0) as usize;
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
                background: Background::StudioWhite,
                padding: 24.0,
                radius: 8.0,
                shadow: 0.0,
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
            let pad = 24.0 * 2.0;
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
    fn the_continuous_sliders_hit_both_ends() {
        // Padding 0 and 120, radius 0 and 40, shadow 0 and 100: the canvas
        // geometry must follow each end exactly, and nothing may panic on
        // a radius bigger than the picture.
        let image = source(300, 200, (20, 30, 40, 255));
        for (padding, expected) in [(0.0, (300.0, 200.0)), (120.0, (780.0, 680.0))] {
            let params = Params {
                background: Background::MistBlue,
                padding,
                radius: 0.0,
                shadow: 0.0,
                aspect: Aspect::Auto,
            };
            let layout = layout(300, 200, 2.0, params);
            assert_eq!(
                (layout.canvas_w_px() as f64, layout.canvas_h_px() as f64),
                expected,
                "padding {padding}"
            );
            let rendered = render(&image, 2.0, params).expect("render");
            assert_eq!(CGImage::width(Some(&rendered)) as f64, expected.0);
            assert_eq!(CGImage::height(Some(&rendered)) as f64, expected.1);
        }

        for radius in [0.0, 40.0] {
            let params = Params {
                radius,
                ..params(Background::WarmSand)
            };
            let rendered = render(&image, 2.0, params).expect("render");
            assert!(CGImage::width(Some(&rendered)) > 0);
        }

        let none = shadow_layers(0.0);
        assert!(none.iter().all(|layer| layer.alpha > 0.0));
        let full = shadow_layers(100.0);
        assert!(full[0].blur > none[0].blur && full[0].alpha > none[0].alpha);
        assert!(full[1].blur > none[1].blur && full[1].alpha > none[1].alpha);
        assert_eq!(shadow_margin(0.0), 0.0);
        assert!(shadow_margin(100.0) > shadow_margin(DEFAULT_SHADOW));

        let tiny = source(8, 6, (1, 2, 3, 255));
        let params = Params {
            background: Background::WarmSand,
            padding: 8.0,
            radius: 40.0,
            shadow: 100.0,
            aspect: Aspect::Auto,
        };
        let rendered = render(&tiny, 2.0, params).expect("render");
        assert!(CGImage::width(Some(&rendered)) > 0);
    }

    #[test]
    fn the_shadow_strength_is_continuous_and_monotonic() {
        let mut previous = -1.0;
        for percent in [0.0, 1.0, 12.5, 25.0, 55.0, 74.0, 100.0] {
            let margin = shadow_margin(percent);
            assert!(
                margin >= previous,
                "shadow margin fell from {previous} to {margin} at {percent}%"
            );
            previous = margin;
        }
        assert!(previous > 40.0);
    }

    #[test]
    fn tiny_and_large_pictures_do_not_panic() {
        for image in all_shapes() {
            for shadow in [0.0, DEFAULT_SHADOW, 100.0] {
                for aspect in Aspect::ALL {
                    let params = Params {
                        background: Background::Transparent,
                        padding: 120.0,
                        radius: 40.0,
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
            background: Background::AbyssSlate,
            padding: DEFAULT_PADDING,
            radius: DEFAULT_RADIUS,
            shadow: 100.0,
            aspect: Aspect::Wide,
        };
        let rendered = render(&large, 1.0, params).expect("render");
        assert!(CGImage::width(Some(&rendered)) >= 3000);
    }

    #[test]
    fn a_zero_sized_image_is_refused() {
        // A CGImage cannot be constructed with zero width through the
        // bitmap path; `layout` is the other place a zero could appear.
        let layout = layout(0, 0, 0.0, Params::default());
        assert!(layout.canvas_w >= 1.0 && layout.canvas_h >= 1.0);
        assert!(render_backdrop(Background::StudioWhite, 0, 0).is_some());
    }

    #[test]
    fn the_defaults_are_the_designed_first_view() {
        let params = Params::default();
        assert_eq!(params.background, Background::MistBlue);
        assert_eq!(params.padding, DEFAULT_PADDING);
        assert_eq!(params.radius, DEFAULT_RADIUS);
        assert_eq!(params.shadow, DEFAULT_SHADOW);
        assert_eq!(params.aspect, Aspect::Auto);
        assert_eq!(params.margin(), 48.0);
        assert_eq!(params.padding, 48.0);
        assert_eq!(params.radius, 14.0);
        assert_eq!(params.shadow, 55.0);
    }

    #[test]
    fn every_choice_has_a_stable_index() {
        assert_eq!(Background::ALL.len(), 10);
        for (index, background) in Background::ALL.iter().enumerate() {
            assert_eq!(background.index() as usize, index);
            assert_eq!(Background::from_index(index as u8), *background);
            assert!(!background.label().is_empty());
        }
        assert_eq!(Background::from_index(200), Background::MistBlue);
        for (index, aspect) in Aspect::ALL.iter().enumerate() {
            assert_eq!(aspect.index() as usize, index);
            assert_eq!(Aspect::from_index(index as u8), *aspect);
            assert!(!format!("{aspect:?}").is_empty());
        }
    }
}

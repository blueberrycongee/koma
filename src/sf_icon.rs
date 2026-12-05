//! The toolbar's icons: AppKit's own SF Symbols, one `NSImageView` each.
//!
//! A screenshot tool's chrome is where SF Symbols earn their keep. Every
//! button asks for `native("koma-sf-icon")` with a symbol name, a hint and
//! the tint its state calls for; the view draws the template symbol into
//! the same 30 pt canvas at 14.5 pt, tints it with `contentTintColor` and
//! shows the system's own tooltip (`setToolTip:`) — the same rounded bubble
//! every Mac app shows, with the Chinese name and the key that runs it. No
//! image assets: a symbol is vector, sharp at every Retina scale, and an
//! `NSImage` of one is a few KB of shared system glyphs.
//!
//! The views are transparent to the pointer twice over, because the two
//! picking paths are different: `pointer_events: none` keeps NSH's own
//! picking (which reads layout geometry) from choosing the icon node, and
//! `hitTest:` answering nil keeps AppKit's dispatch from landing on the
//! view. The button around it then owns the press, the hover and the active
//! look, while AppKit's tooltip tracking (which does not use `hitTest:`)
//! still sees the pointer. Nothing here runs on the engine thread; the
//! component is made and updated on the main thread like every native view.

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use block2::RcBlock;
use nsh_core::{JsonValue, element::IntoElement, prelude::*};
use nsh_platform_macos::{
    Components, NativeComponent,
    objc2::{
        MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained, runtime::Bool,
    },
    objc2_app_kit::{
        NSColor, NSFontWeightMedium, NSFontWeightRegular, NSImage, NSImageAlignment,
        NSImageScaling, NSImageSymbolConfiguration, NSImageSymbolScale, NSImageView, NSView,
    },
    objc2_foundation::{NSObjectProtocol, NSPoint, NSRect, NSSize, NSString},
};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo,
};

/// The component's registered name.
pub const COMPONENT: &str = "koma-sf-icon";

/// The size a symbol's view fills (the button around it is the hit target).
const VIEW_SIZE: f32 = 30.0;
/// The square every symbol is drawn into: the same 30 pt frame for all of
/// them, so their centres can never drift apart.
const CANVAS: f64 = 30.0;
/// The symbol's point size: 14.5 pt is AppKit's toolbar size at this height.
const SYMBOL_SIZE: f64 = 14.5;

/// The optical nudge a symbol takes inside the shared frame, in points,
/// positive = up. SF Symbols share a 10 pt alignment box, but the ink inside
/// it is not symmetric: the tray under `square.and.arrow.down`'s arrow
/// weights the glyph low, `xmark` sits half a pixel under the centre, and
/// centring the *alignment box* (`symbol.size()`) therefore leaves every
/// icon on its own line. Instead of guessing per name, the offset is read
/// from the symbol's own ink: the image is rasterized, its alpha bbox is
/// measured, and the glyph is shifted so that bbox' centre lands exactly on
/// the canvas centre. Every toolbar button then shares one true centre line
/// (verified by `--preview` at 2×: all 15 icons within half a pixel).
fn ink_offset(name: &str, weight: Weight, symbol: &NSImage) -> f64 {
    thread_local! {
        static OFFSETS: RefCell<HashMap<String, f64>> = RefCell::new(HashMap::new());
    }
    let key = format!("{name}/{}", weight.name());
    if let Some(offset) = OFFSETS.with(|offsets| offsets.borrow().get(&key).copied()) {
        return offset;
    }
    let offset = measure_ink_offset(symbol);
    OFFSETS.with(|offsets| {
        offsets.borrow_mut().insert(key, offset);
    });
    offset
}

/// The offset that puts `symbol`'s ink bbox centre on its canvas centre.
///
/// The image is drawn once into a square RGBA bitmap (the vertical axis is
/// what matters; the stretch is harmless because both mappings are linear),
/// then the first and last rows with non-transparent pixels give the ink
/// centre as a fraction of the image height. If the ink centre is `f` down
/// the image, `(f - 0.5) * height` points of upward shift centre it.
fn measure_ink_offset(symbol: &NSImage) -> f64 {
    const RASTER: usize = 192;
    let size = symbol.size();
    if size.height <= 0.0 {
        return 0.0;
    }
    let mut proposed = NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(RASTER as f64, RASTER as f64),
    );
    // SAFETY: `proposed` is a valid rect and the image is a live symbol;
    // AppKit rasterizes it into a CGImage we own.
    let Some(image) =
        (unsafe { symbol.CGImageForProposedRect_context_hints(&mut proposed, None, None) })
    else {
        return 0.0;
    };
    let width = CGImage::width(Some(&image));
    let height = CGImage::height(Some(&image));
    if width == 0 || height == 0 {
        return 0.0;
    }
    let Some(space) = CGColorSpace::new_device_rgb() else {
        return 0.0;
    };
    let info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
    // SAFETY: our own RGBA bitmap of exactly `width × height` pixels.
    let Some(ctx) = (unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            width,
            height,
            8,
            width * 4,
            Some(&space),
            info,
        )
    }) else {
        return 0.0;
    };
    CGContext::draw_image(
        Some(&ctx),
        objc2_core_foundation::CGRect::new(
            objc2_core_foundation::CGPoint::new(0.0, 0.0),
            objc2_core_foundation::CGSize::new(width as f64, height as f64),
        ),
        Some(&image),
    );
    // SAFETY: the context allocated its own buffer with the size above; row
    // 0 is the top of the image.
    let data = objc2_core_graphics::CGBitmapContextGetData(Some(&ctx)) as *const u8;
    let stride = objc2_core_graphics::CGBitmapContextGetBytesPerRow(Some(&ctx)) as usize;
    if data.is_null() {
        return 0.0;
    }
    let (mut top, mut bottom) = (height, 0usize);
    for row in 0..height {
        let mut ink = false;
        for col in 0..width {
            // Alpha byte of the premultiplied RGBA pixel.
            let alpha = unsafe { *data.add(row * stride + col * 4 + 3) };
            if alpha > 8 {
                ink = true;
                break;
            }
        }
        if ink {
            top = top.min(row);
            bottom = bottom.max(row);
        }
    }
    if bottom < top {
        return 0.0;
    }
    let centre = (top as f64 + bottom as f64 + 1.0) / 2.0 / height as f64;
    (centre - 0.5) * size.height
}

/// An SF Symbol's weight, as AppKit names cuts of the system font.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Weight {
    Regular,
    Medium,
}

impl Weight {
    fn name(self) -> &'static str {
        match self {
            Weight::Regular => "regular",
            Weight::Medium => "medium",
        }
    }
}

/// Registers the icon component on `components` (the registry of the app
/// whose windows show the toolbar).
pub fn register(components: &Components) {
    components.register(
        COMPONENT,
        Rc::new(|_context| Box::new(SymbolIcon::new()) as Box<dyn NativeComponent>),
    );
}

/// A toolbar icon: `symbol` (names separated by `|`, the first one this Mac
/// knows wins), with `tooltip` on hover, tinted `tint` (`0xRRGGBBAA`, the
/// spelling NSH's `rgba()` takes, bound so the button's state can recolour
/// it) and drawn at `weight`.
pub fn icon(
    symbol: &'static str,
    tooltip: &'static str,
    tint: impl IntoReactive<u32>,
    weight: Weight,
) -> AnyElement {
    let tint = tint.into_reactive().map(JsonValue::from);
    native(COMPONENT)
        .w(px(VIEW_SIZE))
        .h(px(VIEW_SIZE))
        // The button around it owns the press, its hover and its tooltip;
        // a native that takes the pointer would swallow all three (NSH's
        // picking reads the view's geometry, not `hitTest:`).
        .pointer_events(PointerEvents::None)
        .prop("symbol", JsonValue::from(symbol))
        .prop("weight", JsonValue::from(weight.name()))
        .prop("tint", tint)
        .prop("tooltip", JsonValue::from(tooltip))
        .into_element()
}

define_class!(
    /// A transparent-to-the-pointer `NSImageView` for one SF Symbol.
    #[unsafe(super(NSImageView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ()]
    #[name = "KomaSymbolView"]
    struct SymbolView;

    unsafe impl NSObjectProtocol for SymbolView {}

    impl SymbolView {
        /// The press belongs to the button around it: NSH's root pick must
        /// never land on this view.
        #[unsafe(method_id(hitTest:))]
        fn hit_test(&self, _point: NSPoint) -> Option<Retained<NSView>> {
            None
        }
    }
);

/// The component: the view plus the props last handed to it.
struct SymbolIcon {
    view: Retained<SymbolView>,
    symbol: String,
    weight: Weight,
    tint: u32,
}

impl SymbolIcon {
    fn new() -> SymbolIcon {
        let mtm = MainThreadMarker::new().expect("a native icon is made on the main thread");
        let frame = NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(VIEW_SIZE as f64, VIEW_SIZE as f64),
        );
        let view = SymbolView::alloc(mtm).set_ivars(());
        // SAFETY: NSView's designated initializer, on the main thread.
        let view: Retained<SymbolView> = unsafe { msg_send![super(view), initWithFrame: frame] };
        view.setEditable(false);
        // Every icon sits dead centre of its identical frame, and a symbol
        // smaller than it is never blown up.
        view.setImageAlignment(NSImageAlignment::AlignCenter);
        view.setImageScaling(NSImageScaling::ScaleProportionallyDown);
        let mut icon = SymbolIcon {
            view,
            symbol: "square".to_owned(),
            weight: Weight::Regular,
            tint: 0x2C2E33FF,
        };
        icon.draw();
        icon
    }

    /// Resolves the symbol and its configuration into the view. A name this
    /// Mac does not know falls through to the next one; a name none know
    /// leaves the view empty (logged once per prop change).
    fn draw(&mut self) {
        let config = NSImageSymbolConfiguration::configurationWithPointSize_weight_scale(
            SYMBOL_SIZE,
            // SAFETY: AppKit's exported font-weight constants, read only.
            unsafe {
                match self.weight {
                    Weight::Medium => NSFontWeightMedium,
                    Weight::Regular => NSFontWeightRegular,
                }
            },
            NSImageSymbolScale::Medium,
        );
        let mut symbol = None;
        let mut resolved = "";
        for name in self.symbol.split('|') {
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            if let Some(found) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                &NSString::from_str(name),
                None,
            ) {
                symbol = found.imageWithSymbolConfiguration(&config);
                if symbol.is_some() {
                    resolved = name;
                    break;
                }
            }
        }
        let Some(symbol) = symbol else {
            log::warn!("sf-icon: no SF Symbol among `{}`", self.symbol);
            self.view.setImage(None);
            return;
        };
        // One canvas for every icon: each symbol is shifted by its own
        // measured ink offset, so all of them share the canvas' centre line.
        // The drawing handler keeps the vector, so it rasterizes at the
        // display's scale (Retina sharp).
        let dy = ink_offset(resolved, self.weight, &symbol);
        let block = RcBlock::new(move |rect: NSRect| -> Bool {
            let size = symbol.size();
            let origin = NSPoint::new(
                (rect.size.width - size.width) / 2.0,
                (rect.size.height - size.height) / 2.0 + dy,
            );
            symbol.drawInRect(NSRect::new(origin, size));
            Bool::YES
        });
        let canvas = NSImage::imageWithSize_flipped_drawingHandler(
            NSSize::new(CANVAS, CANVAS),
            false,
            &block,
        );
        // A template: `contentTintColor` paints it in the button's state.
        canvas.setTemplate(true);
        self.view.setImage(Some(&canvas));
        self.tint_view();
    }

    fn tint_view(&self) {
        // The prop is NSH's `#RRGGBBAA` (the spelling `.bg(rgba(..))` takes).
        let channel = |shift: u32| ((self.tint >> shift) & 0xFF) as f64 / 255.0;
        let color = NSColor::colorWithSRGBRed_green_blue_alpha(
            channel(24),
            channel(16),
            channel(8),
            channel(0),
        );
        self.view.setContentTintColor(Some(&color));
    }
}

impl NativeComponent for SymbolIcon {
    fn view(&self) -> Retained<NSView> {
        // SymbolView → NSImageView → NSControl → NSView.
        Retained::into_super(Retained::into_super(Retained::into_super(
            self.view.clone(),
        )))
    }

    fn set_prop(&mut self, name: &str, value: Option<&JsonValue>) {
        match name {
            "symbol" => {
                let Some(symbol) = value.and_then(JsonValue::as_str) else {
                    return;
                };
                self.symbol = symbol.to_owned();
                self.draw();
            }
            "weight" => {
                self.weight = match value.and_then(JsonValue::as_str) {
                    Some("medium") => Weight::Medium,
                    _ => Weight::Regular,
                };
                self.draw();
            }
            "tint" => {
                let Some(tint) = value.and_then(JsonValue::as_u64) else {
                    return;
                };
                self.tint = tint as u32;
                self.tint_view();
            }
            "tooltip" => {
                let Some(tooltip) = value.and_then(JsonValue::as_str) else {
                    return;
                };
                self.view.setToolTip(Some(&NSString::from_str(tooltip)));
            }
            _ => {}
        }
    }
}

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

use std::rc::Rc;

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
/// positive = up. SF Symbols share a 10 pt alignment box, but a glyph whose
/// ink is weighted low (the tray under `square.and.arrow.down`'s arrow)
/// reads half a point low even when that box is centred; `--preview` at 2×
/// measured each icon's ink centre, and only this one needed the nudge.
fn optical_offset(symbol: &str) -> f64 {
    match symbol {
        "square.and.arrow.down" => 0.5,
        _ => 0.0,
    }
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
                    break;
                }
            }
        }
        let Some(symbol) = symbol else {
            log::warn!("sf-icon: no SF Symbol among `{}`", self.symbol);
            self.view.setImage(None);
            return;
        };
        // One canvas for every icon: the symbol is drawn at the same
        // 30 pt frame centre, so no two buttons can disagree by a pixel.
        // The drawing handler keeps the vector, so it rasterizes at the
        // display's scale (Retina sharp).
        let dy = optical_offset(self.symbol.split('|').next().unwrap_or_default().trim());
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

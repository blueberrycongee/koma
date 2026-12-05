//! Core Animation helpers for the interactive hot path.
//!
//! Every layer koma moves is a plain, non-view-backed `CALayer` sublayer.
//! Core Animation gives those layers a 0.25 s implicit animation for
//! `position`, `bounds`, `contents`, `path`, `hidden`, ... unless actions
//! are disabled. For a screenshot overlay that is exactly the wrong
//! default: the crosshair, magnifier, handles and draft strokes would trail
//! the pointer by a quarter of a second.
//!
//! Two independent guards prevent that:
//!
//! - [`NoAnimations`] wraps a batch of updates in a `CATransaction` with
//!   actions disabled, and commits on drop (so an early return cannot leak
//!   an open transaction);
//! - [`disable_implicit_actions`] installs an `NSNull` action for every
//!   property koma animates, so even a layer touched outside a guarded
//!   batch has no implicit animation at all.

use nsh_platform_macos::objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::CGImage;
use objc2_foundation::{NSDictionary, NSNull, NSString};
use objc2_quartz_core::{CAAction, CALayer, CATransaction};

/// A `CATransaction` with implicit animations disabled, committed on drop.
///
/// Nested guards piggy-back on the outer transaction: [`CATransaction`]
/// exposes the current transaction's `disableActions` flag, so re-entering
/// a guarded function (a refresh that syncs annotations and the magnifier)
/// costs no extra begin/commit pair.
pub struct NoAnimations {
    owns_transaction: bool,
}

impl NoAnimations {
    pub fn new() -> Self {
        if CATransaction::disableActions() {
            return Self {
                owns_transaction: false,
            };
        }
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        Self {
            owns_transaction: true,
        }
    }
}

impl Default for NoAnimations {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for NoAnimations {
    fn drop(&mut self) {
        if self.owns_transaction {
            CATransaction::commit();
        }
    }
}

/// The properties koma changes on an interactive layer. Anything not listed
/// keeps Core Animation's defaults, but nothing in the overlay touches it.
const ANIMATED_KEYS: [&str; 19] = [
    "position",
    "bounds",
    "frame",
    "transform",
    "contents",
    "contentsRect",
    "contentsScale",
    "hidden",
    "opacity",
    "sublayers",
    "path",
    "string",
    "fillColor",
    "strokeColor",
    "lineWidth",
    "backgroundColor",
    "borderWidth",
    "cornerRadius",
    "shadowOpacity",
];

/// Makes every animatable property of `layer` use `NSNull` as its action:
/// Core Animation's documented "do not animate this property" value.
/// This is the physical guarantee, independent of transaction nesting.
pub fn disable_implicit_actions(layer: &CALayer) {
    let null = NSNull::null();
    let action: &ProtocolObject<dyn CAAction> = ProtocolObject::from_ref(&*null);
    let keys: [Retained<NSString>; ANIMATED_KEYS.len()] = ANIMATED_KEYS.map(NSString::from_str);
    let key_refs: [&NSString; ANIMATED_KEYS.len()] = std::array::from_fn(|i| &*keys[i]);
    let actions: [&ProtocolObject<dyn CAAction>; ANIMATED_KEYS.len()] =
        [action; ANIMATED_KEYS.len()];
    let dictionary = NSDictionary::from_slices(&key_refs, &actions);
    layer.setActions(Some(&dictionary));
}

/// Points a layer's `contents` at a `CGImage`; the layer retains it.
pub fn set_layer_image(layer: &CALayer, image: &CFRetained<CGImage>) {
    // SAFETY: CGImage is a CF object, CALayer.contents accepts one and
    // retains it for as long as it is set.
    let raw = CFRetained::as_ptr(image).as_ptr();
    let object: &nsh_platform_macos::objc2::runtime::AnyObject = unsafe { &*(raw as *const _) };
    unsafe { layer.setContents(Some(object)) };
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_overlay_keys_cover_every_animated_property() {
        // A regression guard for the list itself: these are the properties
        // the crosshair/magnifier/handles/draft layers set.
        for key in [
            "position", "bounds", "frame", "contents", "hidden", "path", "string",
        ] {
            assert!(super::ANIMATED_KEYS.contains(&key), "missing {key}");
        }
    }
}

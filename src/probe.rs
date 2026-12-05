//! The M0 native probe: an AppKit view mounted inside an NSH panel.
//!
//! The point of the probe is to prove the integration path the capture
//! layer will use from M1 on: an NSH element (`native("…")`) whose box is a
//! real `NSView` koma owns. It also proves the lifetime: the view's `Drop`
//! runs when the panel closes, before the window is gone.

use std::{
    rc::Rc,
    sync::atomic::{AtomicUsize, Ordering},
};

use nsh_core::JsonValue;
use nsh_platform_macos::{
    ComponentContext, Components, NativeComponent,
    objc2::{MainThreadMarker, rc::Retained},
    objc2_app_kit::{
        NSAutoresizingMaskOptions, NSColor, NSFont, NSTextAlignment, NSTextField, NSView,
    },
    objc2_foundation::NSString,
};

/// The name the panel's element asks for.
pub const NAME: &str = "koma-probe";

/// Live probes in the process: one per open panel, zero when all closed.
static LIVE: AtomicUsize = AtomicUsize::new(0);

/// How many probe views are alive now (for tests and the M0 log line).
pub fn live() -> usize {
    LIVE.load(Ordering::Relaxed)
}

/// Registers the probe in the app's component registry.
pub fn register(components: &Components) {
    components.register(
        NAME,
        Rc::new(|_context: ComponentContext| Box::new(Probe::new()) as Box<dyn NativeComponent>),
    );
}

/// A label in a native `NSView`: enough to see that AppKit drawing works,
/// and to watch its deallocation in the log.
struct Probe {
    label: Retained<NSTextField>,
    number: usize,
}

impl Probe {
    fn new() -> Probe {
        let mtm = MainThreadMarker::new().expect("a native component is made on the main thread");
        let number = LIVE.fetch_add(1, Ordering::Relaxed) + 1;
        let label = NSTextField::labelWithString(
            &NSString::from_str(&format!(
                "native NSView probe #{number} · AppKit is mounted inside NSH"
            )),
            mtm,
        );
        label.setAlignment(NSTextAlignment::Center);
        label.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        label.setTextColor(Some(&NSColor::secondaryLabelColor()));
        label.setDrawsBackground(true);
        label.setBackgroundColor(Some(&NSColor::controlBackgroundColor()));
        // The NSH container resizes the component's view; keep the text
        // centered when it does.
        label.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        log::info!(
            "probe #{number} created ({} live)",
            LIVE.load(Ordering::Relaxed)
        );
        Probe { label, number }
    }
}

impl NativeComponent for Probe {
    fn view(&self) -> Retained<NSView> {
        Retained::into_super(Retained::into_super(self.label.clone()))
    }

    fn set_prop(&mut self, _name: &str, _value: Option<&JsonValue>) {}
}

impl Drop for Probe {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, Ordering::Relaxed);
        log::info!(
            "probe #{} dropped ({} live)",
            self.number,
            LIVE.load(Ordering::Relaxed)
        );
    }
}

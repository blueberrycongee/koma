//! The in-place text editor of the text annotation tool.
//!
//! A borderless, transparent native `NSTextView` is added as a subview of
//! the overlay's `CaptureView` at the click point. Being a real AppKit text
//! view is what makes the Chinese IME work: marked (pre-edit) text, the
//! candidate window, dead keys and multi-character composition are handled
//! by AppKit, not by koma. The helper's local key monitor steps aside while
//! the editor is open (see `Session::handle_key`), so nothing swallows the
//! keys that belong to the input method.
//!
//! Commit = `⌘Enter`, a click outside, or switching tools; `Esc` cancels.

use std::cell::RefCell;

use block2::RcBlock;
use nsh_platform_macos::objc2::{
    MainThreadMarker, MainThreadOnly,
    rc::Retained,
    runtime::{AnyObject, ProtocolObject},
};
use nsh_platform_macos::objc2_app_kit::{
    NSColor, NSFont, NSTextDidChangeNotification, NSTextView, NSView,
};
use nsh_platform_macos::objc2_foundation::{
    NSNotificationCenter, NSObjectProtocol, NSPoint, NSRect, NSSize,
};
use objc2_core_graphics::CGColor;

use crate::annotations::Style;
use crate::geometry::Point;

/// The editing box: wide enough for a sentence, one line high to start.
const BOX_WIDTH: f64 = 180.0;
const BOX_HEIGHT: f64 = 26.0;
/// The longest line the editor grows to before it scrolls instead.
const MAX_WIDTH: f64 = 900.0;

/// One open text editor.
pub struct Editor {
    view: Retained<NSTextView>,
    /// The overlay view the editor was added to (kept so `close` can give
    /// it the keyboard back without a parameter through every caller).
    host: Retained<NSView>,
    /// The annotation's insertion point in selection-local points.
    pub origin: Point,
    pub style: Style,
    /// The notification token; kept so the observer dies with the editor.
    observer: RefCell<Option<Retained<ProtocolObject<dyn NSObjectProtocol>>>>,
}

impl Editor {
    /// Adds the editor to `host` with its top-left at `local` (the host
    /// view's top-left points).
    pub fn open(host: &NSView, local: Point, origin: Point, style: Style) -> Option<Editor> {
        let mtm = MainThreadMarker::new()?;
        let host_height = host.bounds().size.height;
        let frame = NSRect::new(
            NSPoint::new(local.x, host_height - local.y - BOX_HEIGHT),
            NSSize::new(BOX_WIDTH, BOX_HEIGHT),
        );
        let view = NSTextView::initWithFrame(NSTextView::alloc(mtm), frame);
        view.setDrawsBackground(false);
        view.setRichText(false);
        view.setImportsGraphics(false);
        view.setFieldEditor(false);
        view.setUsesFontPanel(false);
        view.setAllowsUndo(false);
        view.setEditable(true);
        view.setSelectable(true);
        view.setHorizontallyResizable(true);
        view.setVerticallyResizable(true);
        view.setFont(Some(&NSFont::systemFontOfSize(style.weight.text_size())));
        let (r, g, b) = style.color.components();
        view.setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
            r, g, b, 1.0,
        )));
        view.setInsertionPointColor(Some(&NSColor::whiteColor()));
        view.setTextContainerInset(NSSize::new(2.0, 2.0));
        // SAFETY: AppKit's documented accessor on a text view we own.
        if let Some(container) = unsafe { view.textContainer() } {
            container.setWidthTracksTextView(false);
            container.setContainerSize(NSSize::new(MAX_WIDTH, f64::MAX / 4.0));
            container.setLineFragmentPadding(2.0);
        }
        // A dashed outline tells the user where the text will land; the
        // text itself is drawn by the text view, not the layer.
        view.setWantsLayer(true);
        if let Some(layer) = view.layer() {
            let border = CGColor::new_generic_rgb(1.0, 1.0, 1.0, 0.55);
            layer.setBorderColor(Some(&border));
            layer.setBorderWidth(1.0);
            layer.setCornerRadius(3.0);
        }
        host.addSubview(&view);
        if let Some(window) = host.window() {
            window.makeFirstResponder(Some(&view));
        }
        // Grow with the text, so a long sentence stays visible while typing.
        let editor_view: Retained<NSTextView> = view.clone();
        let block = RcBlock::new(
            move |_notification: std::ptr::NonNull<
                nsh_platform_macos::objc2_foundation::NSNotification,
            >| {
                grow(&editor_view);
            },
        );
        // SAFETY: AppKit's notification centre; the observer is removed when
        // the editor is dropped (`Editor::close`), and the block captures a
        // retained text view so it can never outlive it.
        let observer = unsafe {
            NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
                Some(NSTextDidChangeNotification),
                Some(AsRef::<AnyObject>::as_ref(&view)),
                None,
                &block,
            )
        };
        Some(Editor {
            view,
            host: Retained::from(host),
            origin,
            style,
            observer: RefCell::new(Some(observer)),
        })
    }

    /// The text typed so far.
    pub fn text(&self) -> String {
        self.view.string().to_string()
    }

    /// Commits the input method's marked text (makes the overlay the first
    /// responder again) and removes the editor.
    pub fn close(&self) {
        if let Some(observer) = self.observer.borrow_mut().take() {
            // SAFETY: removing a live observer token is always allowed.
            unsafe {
                // SAFETY: the token is a live Objective-C object; removing
                // an observer takes its identity, nothing more.
                let observer: &AnyObject = &*(&*observer
                    as *const ProtocolObject<dyn NSObjectProtocol>
                    as *const AnyObject);
                NSNotificationCenter::defaultCenter().removeObserver(observer);
            }
        }
        if let Some(window) = self.host.window() {
            window.makeFirstResponder(Some(&self.host));
        }
        self.view.removeFromSuperview();
    }
}

/// Resizes the editor to its content, clamped to the screen.
fn grow(view: &NSTextView) {
    view.sizeToFit();
    let size = view.frame().size;
    let width = size.width.clamp(BOX_WIDTH, MAX_WIDTH);
    let height = size.height.max(BOX_HEIGHT);
    if (width - size.width).abs() > 0.5 || (height - size.height).abs() > 0.5 {
        let frame = view.frame();
        view.setFrame(NSRect::new(frame.origin, NSSize::new(width, height)));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_editor_constants_are_sane() {
        assert!(super::BOX_WIDTH >= 100.0);
        assert!(super::MAX_WIDTH > super::BOX_WIDTH);
    }
}

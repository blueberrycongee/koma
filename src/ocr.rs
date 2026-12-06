//! Apple Vision, offline: `VNRecognizeTextRequest` on a cropped screenshot.
//!
//! Vision is a system framework, so recognition is free, local and needs no
//! network or API key. The request runs inside one `autoreleasepool` on a
//! caller-supplied (background) thread; the handler, the request and its
//! observations are dropped before the pool drains, so the model's
//! intermediate buffers are returned as soon as the text is copied out.
//!
//! `scripts/measure-memory.sh` runs `koma --ocr <png> --selftest` and
//! records the peak: Vision's working set lives in that short-lived helper,
//! never in the resident agent.

use std::time::Instant;

use nsh_platform_macos::objc2::{
    AnyThread,
    rc::{Retained, autoreleasepool},
};
use objc2_core_graphics::CGImage;
use objc2_foundation::{NSArray, NSDictionary, NSString};
use objc2_vision::{
    VNDetectedObjectObservation, VNImageRequestHandler, VNRecognizeTextRequest,
    VNRecognizedTextObservation, VNRequest, VNRequestTextRecognitionLevel,
};

/// The languages koma asks Vision for: simplified and traditional Chinese
/// first, then English. Chinese-language resources ship with macOS; when a
/// language is unavailable Vision silently ignores it, so the request never
/// fails because of this list.
pub const LANGUAGES: [&str; 3] = ["zh-Hans", "zh-Hant", "en-US"];

/// One recognised line.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub text: String,
    pub confidence: f32,
    /// Normalised Vision box: `(x, y, w, h)`, origin bottom-left.
    pub bounding_box: (f64, f64, f64, f64),
}

/// The recognition result, ready for the panel and the clipboard.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ocr {
    /// The lines joined with `\n`, top to bottom, left to right.
    pub text: String,
    pub lines: Vec<Line>,
    /// Wall-clock time of the Vision call (model load included).
    pub elapsed_ms: f64,
    /// Whether the image was asked about at all (false for an empty crop).
    pub empty: bool,
}

impl Ocr {
    pub fn char_count(&self) -> usize {
        self.text.chars().filter(|c| !c.is_whitespace()).count()
    }
}

/// Recognises the text in `image`. Runs synchronously; call it on a
/// background thread (the OCR helper does) so the UI thread stays free.
pub fn recognize(image: &CGImage) -> Result<Ocr, String> {
    let started = Instant::now();
    // One pool for the whole request: every Vision object created here is
    // released when the block returns.
    let recognised = autoreleasepool(|_pool| -> Result<(Vec<Line>, bool), String> {
        let request = VNRecognizeTextRequest::new();
        request.setRecognitionLevel(VNRequestTextRecognitionLevel::Accurate);
        request.setUsesLanguageCorrection(true);
        // Ask Vision to work out the script itself as well; with an explicit
        // language list this only widens what is accepted.
        request.setAutomaticallyDetectsLanguage(true);
        let languages: Vec<Retained<NSString>> =
            LANGUAGES.iter().map(|l| NSString::from_str(l)).collect();
        let languages = NSArray::from_retained_slice(&languages);
        request.setRecognitionLanguages(&languages);

        // SAFETY: the handler retains the immutable CGImage for its own
        // lifetime and both are dropped inside this pool.
        let handler = unsafe {
            VNImageRequestHandler::initWithCGImage_options(
                VNImageRequestHandler::alloc(),
                image,
                &NSDictionary::new(),
            )
        };
        let base: Retained<VNRequest> = {
            let image_based: Retained<objc2_vision::VNImageBasedRequest> =
                Retained::into_super(request.clone());
            Retained::into_super(image_based)
        };
        let requests: Retained<NSArray<VNRequest>> = NSArray::from_retained_slice(&[base]);
        // SAFETY: a valid array of one request; the call blocks until the
        // request finished, so the results are complete when it returns.
        handler
            .performRequests_error(&requests)
            .map_err(|error| format!("Vision: {}", error.localizedDescription()))?;
        let Some(observations) = request.results() else {
            return Ok((Vec::new(), true));
        };
        let mut lines: Vec<Line> = Vec::with_capacity(observations.len());
        for observation in observations.iter() {
            let observation: &VNRecognizedTextObservation = &observation;
            let candidates = observation.topCandidates(1);
            let Some(candidate) = candidates.firstObject() else {
                continue;
            };
            let text = candidate.string().to_string();
            if text.trim().is_empty() {
                continue;
            }
            // SAFETY: every text observation is a detected-object
            // observation; the bounding box is its geometry in the image's
            // normalised coordinates.
            let detected: &VNDetectedObjectObservation = unsafe {
                &*(observation as *const VNRecognizedTextObservation
                    as *const VNDetectedObjectObservation)
            };
            let bounding = unsafe { detected.boundingBox() };
            lines.push(Line {
                text,
                confidence: candidate.confidence(),
                bounding_box: (
                    bounding.origin.x,
                    bounding.origin.y,
                    bounding.size.width,
                    bounding.size.height,
                ),
            });
        }
        // Vision returns observations in no promise of order: sort by
        // reading order, top row first (normalised boxes have y up).
        sort_reading_order(&mut lines);
        Ok((lines, false))
    })?;
    let (lines, empty) = recognised;
    let text = lines
        .iter()
        .map(|l| l.text.trim_end())
        .collect::<Vec<_>>()
        .join("\n");
    Ok(Ocr {
        text,
        lines,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        empty,
    })
}

/// Top-to-bottom then left-to-right, tolerant of lines that are a few
/// points apart vertically (Vision's boxes jitter).
///
/// Rows are found in one pass, anchored on each row's topmost line: a
/// pairwise tolerance is not transitive (A ~ B and B ~ C, but A !~ C), and
/// the standard library's sort panics when a comparator cycles. The row
/// index is a per-line key, so the comparison is a strict total order.
fn sort_reading_order(lines: &mut [Line]) {
    if lines.len() < 2 {
        return;
    }
    let top_edge = |line: &Line| line.bounding_box.1 + line.bounding_box.3;
    // Vision's observations come in no promised order: start top-down.
    let mut order: Vec<usize> = (0..lines.len()).collect();
    order.sort_by(|&a, &b| {
        top_edge(&lines[b])
            .total_cmp(&top_edge(&lines[a]))
            .then_with(|| lines[a].bounding_box.0.total_cmp(&lines[b].bounding_box.0))
    });
    let mut row_of = vec![0usize; lines.len()];
    let mut row = 0usize;
    let mut anchor = 0.0f64;
    let mut tolerance = 0.0f64;
    for (position, &index) in order.iter().enumerate() {
        let top = top_edge(&lines[index]);
        if position == 0 || (anchor - top).abs() > tolerance {
            if position > 0 {
                row += 1;
            }
            anchor = top;
            tolerance = (lines[index].bounding_box.3 * 0.5).max(0.004);
        }
        row_of[index] = row;
    }
    // Every row reads left to right, and the rows keep their top-down order.
    order.sort_by(|&a, &b| {
        row_of[a]
            .cmp(&row_of[b])
            .then_with(|| lines[a].bounding_box.0.total_cmp(&lines[b].bounding_box.0))
    });
    let sorted: Vec<Line> = order.iter().map(|&index| lines[index].clone()).collect();
    for (line, sorted) in lines.iter_mut().zip(sorted) {
        *line = sorted;
    }
}

/// Renders text into an image for tests: white
/// background, dark text, at `scale`, using the same CoreText path the
/// annotations use.
#[cfg(test)]
pub fn text_fixture(
    lines: &[&str],
    size: f64,
    scale: f64,
) -> Option<objc2_core_foundation::CFRetained<CGImage>> {
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_core_graphics::{
        CGBitmapContextCreate, CGBitmapContextCreateImage, CGColor, CGColorSpace, CGContext,
    };
    let width = 640u32;
    let height = (lines.len() as f64 * size * 1.8 + size).max(size * 2.0);
    let width_px = (width as f64 * scale) as usize;
    let height_px = (height * scale) as usize;
    let space = CGColorSpace::new_device_rgb()?;
    let bitmap_info = objc2_core_graphics::CGImageAlphaInfo::PremultipliedLast.0
        | objc2_core_graphics::CGImageByteOrderInfo::Order32Big.0;
    // SAFETY: a fresh RGBA bitmap and plain CoreGraphics drawing.
    let ctx = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            width_px,
            height_px,
            8,
            width_px * 4,
            Some(&space),
            bitmap_info,
        )
    }?;
    CGContext::set_fill_color_with_color(
        Some(&ctx),
        Some(&CGColor::new_generic_rgb(1.0, 1.0, 1.0, 1.0)),
    );
    CGContext::fill_rect(
        Some(&ctx),
        CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(width_px as f64, height_px as f64),
        ),
    );
    let text = lines.join("\n");
    if !text.is_empty()
        && let Some(image) = crate::render::text_image(
            &text,
            size,
            crate::annotations::Color::rgb(0x11, 0x11, 0x11),
            scale,
        )
    {
        CGContext::draw_image(
            Some(&ctx),
            CGRect::new(
                CGPoint::new(
                    24.0 * scale,
                    height_px as f64 - 24.0 * scale - image.height * scale,
                ),
                CGSize::new(image.width * scale, image.height * scale),
            ),
            Some(&image.image),
        );
    }
    CGBitmapContextCreateImage(Some(&ctx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_order_is_top_to_bottom_then_left_to_right() {
        let mut lines = vec![
            Line {
                text: "bottom".into(),
                confidence: 1.0,
                bounding_box: (0.1, 0.1, 0.2, 0.05),
            },
            Line {
                text: "top-right".into(),
                confidence: 1.0,
                bounding_box: (0.5, 0.8, 0.2, 0.05),
            },
            Line {
                text: "top-left".into(),
                confidence: 1.0,
                bounding_box: (0.1, 0.8, 0.2, 0.05),
            },
        ];
        sort_reading_order(&mut lines);
        let order: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(order, vec!["top-left", "top-right", "bottom"]);
    }

    #[test]
    fn reading_order_handles_jittered_rows_without_cycling() {
        // Top edges 0.800, 0.815 and 0.830 with a 0.02 tolerance: each
        // neighbour is within half a line height, but the outer pair is
        // not. Comparing the pairs independently produced
        // A < B < C < A; the pass anchors the row on C, so B and C share
        // a row and A follows it.
        let line = |text: &str, x: f64, y: f64| Line {
            text: text.into(),
            confidence: 1.0,
            bounding_box: (x, y, 0.2, 0.04),
        };
        let mut lines = vec![
            line("a", 0.1, 0.760),
            line("b", 0.2, 0.775),
            line("c", 0.3, 0.790),
        ];
        sort_reading_order(&mut lines);
        let order: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(order, vec!["b", "c", "a"]);
    }

    /// The real thing: render text with CoreGraphics, ask Vision, assert the
    /// words came back. This is the end-to-end gate for M2's OCR.
    #[test]
    fn vision_reads_rendered_chinese_and_english_offline() {
        let image = text_fixture(&["koma screenshot 123", "截图工具"], 30.0, 2.0)
            .expect("rendered fixture");
        let started = Instant::now();
        let result = recognize(&image).expect("Vision recognises the fixture");
        let elapsed = started.elapsed();
        assert!(!result.empty);
        assert!(
            result.text.contains("koma") || result.text.to_lowercase().contains("screenshot"),
            "recognised: {:?}",
            result.text
        );
        assert!(result.text.contains("123"), "recognised: {:?}", result.text);
        assert!(
            result.text.contains("截图") || result.text.contains("工具"),
            "recognised: {:?}",
            result.text
        );
        assert!(result.char_count() > 8);
        // A screenshot is a few hundred milliseconds of Vision work; a
        // multi-second run would mean the model is being reloaded per call.
        assert!(elapsed.as_secs_f64() < 10.0, "took {elapsed:?}");
        assert!(result.elapsed_ms > 0.0);
    }

    #[test]
    fn a_blank_image_recognises_nothing_without_failing() {
        let image = text_fixture(&[], 20.0, 1.0).expect("blank fixture");
        let result = recognize(&image).expect("no error on blank input");
        assert!(result.text.trim().is_empty(), "{:?}", result.text);
        assert_eq!(result.char_count(), 0);
    }
}

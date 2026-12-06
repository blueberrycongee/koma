//! The scrolling-long-screenshot stitcher: a low-memory, high-precision
//! image engine that turns a stream of overlapping viewport frames into one
//! tall image.
//!
//! ## Why this is not "keep every frame and paste them"
//!
//! A Retina viewport frame is tens of megabytes of RGBA. A long page can
//! need hundreds of frames, so the naive implementation is hundreds of
//! megabytes plus a full-height canvas. This module keeps only:
//!
//! - **one** incoming frame (owned by the capture flow, borrowed here for
//!   the duration of [`Stitcher::push_frame`]),
//! - a full-width grayscale **reference band** of at most
//!   [`StitchConfig::reference_band`] rows (384 px by default) from the
//!   previous frame, plus a tiny 16-column row-feature thumbnail,
//! - the confirmed **content rows** in a disk-backed strip spool
//!   (`std::env::temp_dir()/koma-scroll-*.rgba`), and
//! - a copy of the sticky header/footer rows (only once).
//!
//! The spool is written incrementally and read back only for the final
//! composition, so peak resident memory is independent of the page height.
//!
//! ## Matching
//!
//! 1. The fixed top/bottom chrome is detected by comparing the first two
//!    frames that show a confident scroll, row by row; sticky navigation
//!    bars and input boxes are excluded, so they never pollute the
//!    displacement search. A localized animation (a caret, a video) or a
//!    one-row sub-scroll is not enough evidence: the first frame is held
//!    until the changed region and a trial content match agree on a real
//!    displacement.
//! 2. A 16-bin row-feature thumbnail finds the candidate displacements
//!    (coarse match), then a full-width grayscale band is compared with a
//!    mean absolute difference (MAD) around each candidate (fine match).
//! 3. A match is accepted only with a MAD below the tolerance, an overlap
//!    of at least [`StitchConfig::min_overlap`] rows and a margin over the
//!    runner-up. Identical frames (the user paused, or the page reached
//!    its end) are reported as unchanged; a jump larger than the overlap
//!    never appends garbage — it is rejected and, after a few frames, the
//!    reference is resynchronised.
//!
//! The module is pure Rust on purpose: no AppKit, no CoreGraphics. The
//! `--scroll` helper converts a captured `CGImage` to RGBA once, feeds it
//! here and drops it immediately.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Rows of full-resolution grayscale kept as the matching reference.
pub const DEFAULT_REFERENCE_BAND: u32 = 384;
/// The smallest overlap a displacement needs before it can be trusted.
pub const DEFAULT_MIN_OVERLAP: u32 = 32;
/// Width of the row-feature thumbnail (the coarse match).
pub const DEFAULT_COARSE_COLUMNS: u32 = 16;
/// Rows sampled by the coarse match per candidate displacement.
pub const DEFAULT_COARSE_SAMPLES: u32 = 28;
/// How many pixels around a coarse candidate the fine match searches.
pub const DEFAULT_REFINE_RADIUS: u32 = 4;
/// Absolute height ceiling in rows (30 000 px is well past any page).
pub const DEFAULT_MAX_HEIGHT: u32 = 30_000;
/// Total-pixel ceiling, protecting both the spool and the final image.
pub const DEFAULT_MAX_PIXELS: u64 = 96_000_000;
/// The largest RGBA image an in-memory composition will materialise
/// (128 MiB); larger images use the streaming PNG path.
pub const DEFAULT_COMPOSE_MAX_BYTES: u64 = 128 * 1024 * 1024;
/// The live preview's fixed width in pixels (124 pt at 2×).
pub const DEFAULT_THUMBNAIL_WIDTH: u32 = 248;
/// The live preview only keeps the newest rows: 248 × 2000 RGBA is 1.89 MiB.
pub const DEFAULT_THUMBNAIL_MAX_HEIGHT: u32 = 2000;
/// Per-row mean channel difference under which a row is "sticky chrome".
pub const DEFAULT_CHROME_TOLERANCE: f64 = 2.5;
/// Fine-match MAD ceiling (0–255 scale).
pub const DEFAULT_MATCH_TOLERANCE: f64 = 9.0;
/// The bottom band MAD under which a frame is considered not to have moved.
pub const DEFAULT_UNCHANGED_TOLERANCE: f64 = 0.9;
/// How much better the winner must be than the runner-up.
pub const DEFAULT_SEPARATION: f64 = 0.9;
/// Consecutive rejections before the reference is resynchronised.
pub const DEFAULT_MAX_REJECTIONS: u32 = 3;

/// Tuning for [`Stitcher`]. [`Default`] is the production configuration;
/// tests and `--scroll --selftest` use the same numbers so they measure the
/// real algorithm.
#[derive(Clone, Debug)]
pub struct StitchConfig {
    /// Full-width grayscale rows kept from the previous content frame.
    pub reference_band: u32,
    /// Minimum trustworthy overlap in rows.
    pub min_overlap: u32,
    /// Bins per row in the coarse thumbnail.
    pub coarse_columns: u32,
    /// Rows sampled by the first coarse pass.
    pub coarse_samples: u32,
    /// Fine-search radius around each coarse candidate.
    pub refine_radius: u32,
    /// Absolute output height ceiling.
    pub max_height: u32,
    /// Output pixel ceiling (`width * height`).
    pub max_pixels: u64,
    /// `finish_rgba`/`compose_rgba` memory ceiling in bytes.
    pub compose_max_bytes: u64,
    /// Row MAD under which a sticky header/footer row is unchanged.
    pub chrome_tolerance: f64,
    /// Fine match MAD ceiling.
    pub match_tolerance: f64,
    /// Bottom-band MAD under which a frame counts as unchanged.
    pub unchanged_tolerance: f64,
    /// Required gap between the best and the runner-up MAD.
    pub separation: f64,
    /// Rejections before resynchronising the reference.
    pub max_rejections: u32,
}

impl Default for StitchConfig {
    fn default() -> Self {
        StitchConfig {
            reference_band: DEFAULT_REFERENCE_BAND,
            min_overlap: DEFAULT_MIN_OVERLAP,
            coarse_columns: DEFAULT_COARSE_COLUMNS,
            coarse_samples: DEFAULT_COARSE_SAMPLES,
            refine_radius: DEFAULT_REFINE_RADIUS,
            max_height: DEFAULT_MAX_HEIGHT,
            max_pixels: DEFAULT_MAX_PIXELS,
            compose_max_bytes: DEFAULT_COMPOSE_MAX_BYTES,
            chrome_tolerance: DEFAULT_CHROME_TOLERANCE,
            match_tolerance: DEFAULT_MATCH_TOLERANCE,
            unchanged_tolerance: DEFAULT_UNCHANGED_TOLERANCE,
            separation: DEFAULT_SEPARATION,
            max_rejections: DEFAULT_MAX_REJECTIONS,
        }
    }
}

/// An RGBA8, top-down frame. `stride` is in bytes and includes any padding.
#[derive(Clone, Copy, Debug)]
pub struct FrameView<'a> {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub data: &'a [u8],
}

impl<'a> FrameView<'a> {
    /// Builds a tightly packed RGBA frame.
    pub fn rgba(width: u32, height: u32, data: &'a [u8]) -> Self {
        FrameView {
            width,
            height,
            stride: width as usize * 4,
            data,
        }
    }

    /// Checks the buffer before any indexing; a malformed frame must never
    /// panic a capture helper.
    pub fn validate(&self) -> Result<(), String> {
        if self.width == 0 || self.height == 0 {
            return Err("frame has a zero dimension".to_owned());
        }
        if self.stride < self.width as usize * 4 {
            return Err("frame stride is smaller than its width".to_owned());
        }
        let need = (self.height as usize - 1)
            .saturating_mul(self.stride)
            .saturating_add(self.width as usize * 4);
        if self.data.len() < need {
            return Err(format!(
                "frame buffer is {} bytes, needs {need}",
                self.data.len()
            ));
        }
        Ok(())
    }

    #[inline]
    fn row(&self, y: u32) -> &'a [u8] {
        let start = y as usize * self.stride;
        &self.data[start..start + self.width as usize * 4]
    }

    #[inline]
    fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let i = y as usize * self.stride + x as usize * 4;
        [
            self.data[i],
            self.data[i + 1],
            self.data[i + 2],
            self.data[i + 3],
        ]
    }
}

#[inline]
fn luma(r: u8, g: u8, b: u8) -> u8 {
    // Rec. 601 integer approximation; one multiply-add per channel.
    ((77u32 * r as u32 + 150u32 * g as u32 + 29u32 * b as u32) >> 8) as u8
}

/// Where the fixed chrome sits in a frame: both counts are rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Chrome {
    /// Sticky rows at the top (title bar, navigation bar).
    pub header: u32,
    /// Sticky rows at the bottom (status bar, chat input box).
    pub footer: u32,
}

impl Chrome {
    pub fn content_height(self, frame_height: u32) -> u32 {
        frame_height
            .saturating_sub(self.header)
            .saturating_sub(self.footer)
    }
}

/// Why a frame could not be appended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RejectReason {
    /// The frame dimensions differ from the capture the stitcher started.
    FrameSizeChanged,
    /// Less than `min_overlap` rows overlap — the scroll jumped too far.
    TooLittleOverlap,
    /// The best band match was not good enough, or was ambiguous.
    NoConfidentMatch,
}

impl RejectReason {
    pub fn label(self) -> &'static str {
        match self {
            RejectReason::FrameSizeChanged => "frame size changed",
            RejectReason::TooLittleOverlap => "scroll jumped beyond the overlap",
            RejectReason::NoConfidentMatch => "no confident match",
        }
    }
}

/// The outcome of one [`Stitcher::push_frame`].
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// The first frame is held until a second frame reveals the chrome.
    Started { total_height: u32 },
    /// `dy` new content rows were confirmed at the bottom.
    Appended {
        dy: u32,
        total_height: u32,
        confidence: f32,
    },
    /// The frame did not move (paused, or already at the end).
    Unchanged { total_height: u32 },
    /// The displacement was not trusted; nothing was appended.
    Rejected {
        reason: RejectReason,
        best_dy: Option<u32>,
        /// The reference was moved to this frame (after too many misses).
        resynced: bool,
    },
    /// The configured height/pixel ceiling was reached.
    LimitReached,
    /// A fatal problem (a malformed buffer or a failed spool write).
    Failed { message: String },
}

/// Counters for the status bar and the memory gate.
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub frames_seen: u64,
    pub frames_used: u64,
    pub appends: u64,
    pub rejections: u32,
    pub resyncs: u32,
    pub content_height: u32,
    pub total_height: u32,
    /// One viewport's height in pixels (the first frame's height).
    pub viewport_height: u32,
    pub header_rows: u32,
    pub footer_rows: u32,
    pub last_dy: Option<u32>,
    pub last_mad: Option<f64>,
    pub last_confidence: Option<f32>,
    pub spool_bytes: u64,
    pub limit_reached: bool,
}

/// The full-width grayscale tail plus the tiny row thumbnail kept from the
/// previous content frame.
struct Reference {
    content_height: u32,
    /// `band_height * width` grayscale bytes (the last rows of the frame).
    band: Vec<u8>,
    band_height: u32,
    /// `content_height * coarse_columns` grayscale bin means.
    features: Vec<u8>,
}

impl Reference {
    fn new(gray: &[u8], width: u32, content_height: u32, columns: u32, band_limit: u32) -> Self {
        let band_height = band_limit.min(content_height);
        let start = (content_height - band_height) as usize * width as usize;
        let band = gray[start..].to_vec();
        let features = row_features(gray, width, content_height, columns);
        Reference {
            content_height,
            band,
            band_height,
            features,
        }
    }
}

/// A confirmed content-row spool. Rows are RGBA and written in final order;
/// only the file handle (not the pixels) stays resident.
struct Spool {
    path: PathBuf,
    file: Option<File>,
    rows: u32,
    width: u32,
    bytes: u64,
}

impl Spool {
    fn new(width: u32) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "koma-scroll-{}-{}-{}.rgba",
            std::process::id(),
            n,
            nanos
        ));
        Spool {
            path,
            file: None,
            rows: 0,
            width,
            bytes: 0,
        }
    }

    fn file(&mut self) -> Result<&mut File, String> {
        if self.file.is_none() {
            let file = OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .open(&self.path)
                .map_err(|e| format!("cannot create {}: {e}", self.path.display()))?;
            self.file = Some(file);
        }
        Ok(self.file.as_mut().expect("just opened"))
    }

    fn append(&mut self, data: &[u8]) -> Result<(), String> {
        let row_bytes = self.width as usize * 4;
        debug_assert_eq!(data.len() % row_bytes, 0);
        let file = self.file()?;
        file.write_all(data)
            .map_err(|e| format!("cannot write {}: {e}", self.path.display()))?;
        self.rows += (data.len() / row_bytes) as u32;
        self.bytes += data.len() as u64;
        Ok(())
    }

    fn rewind_for_read(&mut self) -> Result<File, String> {
        let path = self.path.clone();
        let file = self.file()?;
        file.seek(SeekFrom::Start(0))
            .map_err(|e| format!("cannot rewind {}: {e}", path.display()))?;
        file.try_clone()
            .map_err(|e| format!("cannot read {}: {e}", path.display()))
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        if self.file.take().is_some() || self.path.exists() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// The live preview's tiny copy of the confirmed rows.
///
/// It is deliberately unrelated to the output spool: every confirmed strip
/// is box-downscaled to a fixed 248 px width and appended here, and once the
/// buffer is taller than its cap the oldest rows are dropped. A long page can
/// grow to megabytes of spool, while this preview can never exceed
/// `DEFAULT_THUMBNAIL_WIDTH * DEFAULT_THUMBNAIL_MAX_HEIGHT * 4` bytes
/// (≈1.9 MiB), so drawing it costs the UI nothing close to a second image.
#[derive(Debug)]
pub struct Thumbnail {
    width: u32,
    max_height: u32,
    rows: Vec<u8>,
    revision: u64,
}

impl Thumbnail {
    fn new(width: u32, max_height: u32) -> Self {
        // Reserve the whole budget once: the preview then grows into this
        // exact buffer and can never make `Vec` double past its memory cap.
        let capacity = width as usize * max_height as usize * 4;
        Thumbnail {
            width,
            max_height,
            rows: Vec::with_capacity(capacity),
            revision: 0,
        }
    }

    /// Rows currently retained (never more than `max_height`).
    pub fn height(&self) -> u32 {
        if self.width == 0 {
            return 0;
        }
        (self.rows.len() / (self.width as usize * 4)) as u32
    }

    pub fn bytes(&self) -> usize {
        self.rows.len()
    }

    /// Bumps on every content change so the UI can skip redundant renders.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Drops the retained rows but keeps the reserved budget for the next
    /// first frame.
    pub fn clear(&mut self) {
        if !self.rows.is_empty() {
            self.rows.clear();
            self.revision += 1;
        }
    }

    /// Frees the buffer itself when the helper is done.
    fn release(&mut self) {
        if !self.rows.is_empty() || self.rows.capacity() > 0 {
            self.rows = Vec::new();
            self.revision += 1;
        }
    }

    /// The retained rows as a tightly packed RGBA frame.
    pub fn view(&self) -> Option<FrameView<'_>> {
        let height = self.height();
        (height > 0).then(|| FrameView::rgba(self.width, height, &self.rows))
    }

    /// Box-downscales `frame[start..end]` to the preview width and appends
    /// it, dropping the oldest rows beyond the cap. Returns the number of
    /// preview rows produced (0 for an empty strip).
    fn push_strip(&mut self, frame: FrameView<'_>, start: u32, end: u32) -> u32 {
        if self.width == 0 || frame.width == 0 {
            return 0;
        }
        let end = end.min(frame.height);
        let start = start.min(end);
        let src_rows = end - start;
        if src_rows == 0 {
            return 0;
        }
        let tw = self.width as usize;
        let src_w = frame.width as usize;
        let src_h = src_rows as usize;
        // Round to the nearest row so the preview's aspect tracks the page
        // instead of accumulating a half-row bias on every append.
        let total_out_h = ((src_rows as u64 * self.width as u64 + frame.width as u64 / 2)
            / frame.width as u64)
            .max(1) as usize;
        // Only the newest rows survive the cap: skip the top rows before
        // allocating, so a narrow strip cannot even transiently exceed it.
        let out_h = total_out_h.min(self.max_height as usize).max(1);
        let skipped = total_out_h - out_h;
        let row_bytes = tw * 4;
        let mut out = vec![0u8; row_bytes * out_h];

        // Each output pixel averages at most 4 × 4 source pixels. That is
        // enough to keep a downscaled text page from shimmering, while the
        // total work stays proportional to the preview, not the frame.
        let x_samples: Vec<(usize, usize)> = (0..tw)
            .map(|ox| {
                let x0 = ox * src_w / tw;
                let x1 = (((ox + 1) * src_w / tw).max(x0 + 1)).min(src_w);
                (x0, x1)
            })
            .collect();
        for oy in 0..out_h {
            let out_y = skipped + oy;
            let y0 = start as usize + out_y * src_h / total_out_h;
            let y1 = (start as usize + (out_y + 1) * src_h / total_out_h)
                .max(y0 + 1)
                .min(end as usize);
            let ys = samples(y0, y1, 4);
            let dst = &mut out[oy * row_bytes..(oy + 1) * row_bytes];
            for (ox, &(x0, x1)) in x_samples.iter().enumerate() {
                let xs = samples(x0, x1, 4);
                let mut sum = [0u32; 4];
                for &y in &ys {
                    let row = &frame.data[y * frame.stride..y * frame.stride + src_w * 4];
                    for &x in &xs {
                        let i = x * 4;
                        sum[0] += row[i] as u32;
                        sum[1] += row[i + 1] as u32;
                        sum[2] += row[i + 2] as u32;
                        sum[3] += row[i + 3] as u32;
                    }
                }
                let count = (ys.len() * xs.len()) as u32;
                let i = ox * 4;
                dst[i] = (sum[0] / count) as u8;
                dst[i + 1] = (sum[1] / count) as u8;
                dst[i + 2] = (sum[2] / count) as u8;
                dst[i + 3] = (sum[3] / count) as u8;
            }
        }
        let cap = self.width as usize * self.max_height as usize * 4;
        if self.rows.capacity() < cap {
            self.rows.reserve_exact(cap - self.rows.len());
        }
        // `out_h` is already clipped to `max_height`, so this strip fits the
        // budget; drop just enough old rows to make room and append it.
        if self.rows.len() + out.len() > cap {
            let drop = (self.rows.len() + out.len() - cap).div_ceil(row_bytes) * row_bytes;
            self.rows.drain(..drop.min(self.rows.len()));
        }
        self.rows.extend_from_slice(&out);
        self.revision += 1;
        out_h as u32
    }
}

/// Up to `n` evenly distributed positions in `[a, b)`.
fn samples(a: usize, b: usize, n: usize) -> Vec<usize> {
    let span = b.saturating_sub(a).max(1);
    let n = n.min(span);
    (0..n)
        .map(|i| a + if n <= 1 { 0 } else { i * (span - 1) / (n - 1) })
        .collect()
}

/// The running stitcher. It is deliberately `!Send`: the capture flow owns
/// it on one thread, so the spool's file offset needs no locking.
pub struct Stitcher {
    config: StitchConfig,
    width: u32,
    frame_height: u32,
    layout: Option<Chrome>,
    /// The first frame is held until a second frame shows which rows are
    /// sticky; this is the only full-color copy the stitcher makes.
    pending_first: Option<Vec<u8>>,
    header: Vec<u8>,
    footer: Vec<u8>,
    spool: Spool,
    reference: Option<Reference>,
    thumbnail: Thumbnail,
    finished: bool,
    limit_reached: bool,
    seen: u64,
    used: u64,
    appends: u64,
    rejections: u32,
    resyncs: u32,
    last_dy: Option<u32>,
    last_mad: Option<f64>,
    last_confidence: Option<f32>,
}

impl Stitcher {
    pub fn new(config: StitchConfig) -> Self {
        Stitcher {
            config,
            width: 0,
            frame_height: 0,
            layout: None,
            pending_first: None,
            header: Vec::new(),
            footer: Vec::new(),
            spool: Spool::new(1),
            reference: None,
            thumbnail: Thumbnail::new(DEFAULT_THUMBNAIL_WIDTH, DEFAULT_THUMBNAIL_MAX_HEIGHT),
            finished: false,
            limit_reached: false,
            seen: 0,
            used: 0,
            appends: 0,
            rejections: 0,
            resyncs: 0,
            last_dy: None,
            last_mad: None,
            last_confidence: None,
        }
    }

    pub fn config(&self) -> &StitchConfig {
        &self.config
    }

    /// The frame width in pixels (0 before the first frame).
    pub fn width(&self) -> u32 {
        self.width
    }

    /// The composed height: full frame while the first frame is still
    /// pending, then chrome + confirmed content.
    pub fn total_height(&self) -> u32 {
        match self.layout {
            Some(layout) => layout.header + self.spool.rows + layout.footer,
            None => {
                if self.pending_first.is_some() {
                    self.frame_height
                } else {
                    0
                }
            }
        }
    }

    /// Confirmed content rows (without header/footer).
    pub fn content_height(&self) -> u32 {
        self.spool.rows
    }

    /// The detected sticky chrome, once two different frames have arrived.
    /// Used by the unit tests and diagnostic callers.
    #[cfg(test)]
    pub fn chrome(&self) -> Option<Chrome> {
        self.layout
    }

    /// The spool path, for tests. The file is removed when the stitcher (or
    /// [`Stitcher::cleanup`]) is dropped.
    #[cfg(test)]
    pub fn spool_path(&self) -> &Path {
        &self.spool.path
    }

    /// The live preview buffer (None until the first frame is held). The
    /// caller borrows it for one render and must not keep it.
    pub fn thumbnail(&self) -> Option<FrameView<'_>> {
        self.thumbnail.view()
    }

    pub fn thumbnail_revision(&self) -> u64 {
        self.thumbnail.revision()
    }

    pub fn thumbnail_bytes(&self) -> usize {
        self.thumbnail.bytes()
    }

    pub fn stats(&self) -> Stats {
        Stats {
            frames_seen: self.seen,
            frames_used: self.used,
            appends: self.appends,
            rejections: self.rejections,
            resyncs: self.resyncs,
            content_height: self.spool.rows,
            total_height: self.total_height(),
            viewport_height: self.frame_height,
            header_rows: self.layout.map(|l| l.header).unwrap_or(0),
            footer_rows: self.layout.map(|l| l.footer).unwrap_or(0),
            last_dy: self.last_dy,
            last_mad: self.last_mad,
            last_confidence: self.last_confidence,
            spool_bytes: self.spool.bytes,
            limit_reached: self.limit_reached,
        }
    }

    /// Deletes the spool now instead of waiting for `Drop` (the helper calls
    /// this before `NSApplication::terminate`, which does not run Rust
    /// destructors).
    pub fn cleanup(&mut self) {
        let _ = std::fs::remove_file(&self.spool.path);
        self.spool.file.take();
        self.thumbnail.release();
    }

    /// Feeds one frame. The caller drops its RGBA buffer immediately after
    /// this returns; the stitcher only retains the reference band, the
    /// confirmed rows on disk and the chrome strips.
    pub fn push_frame(&mut self, frame: FrameView<'_>) -> Step {
        if self.finished {
            return Step::Failed {
                message: "the stitcher is already finished".to_owned(),
            };
        }
        if self.limit_reached {
            return Step::LimitReached;
        }
        self.seen += 1;
        if let Err(message) = frame.validate() {
            return Step::Failed { message };
        }

        // The first frame: keep it until the next one tells us what is
        // sticky. A static second frame must not be mistaken for chrome.
        if let Some(first) = self.pending_first.take() {
            if self.width != frame.width || self.frame_height != frame.height {
                self.pending_first = Some(first);
                return Step::Rejected {
                    reason: RejectReason::FrameSizeChanged,
                    best_dy: None,
                    resynced: false,
                };
            }
            let first_view = FrameView::rgba(self.width, self.frame_height, &first);
            if frames_identical(first_view, frame) {
                self.pending_first = Some(first);
                return Step::Unchanged {
                    total_height: self.frame_height,
                };
            }
            // A small animated region (a caret, a video, a typing row) is
            // not a scroll. Do not let it masquerade as sticky chrome: hold
            // the first frame until a substantial part of the viewport
            // actually moved.
            if !has_scroll_evidence(first_view, frame, &self.config) {
                self.pending_first = Some(first);
                return Step::Unchanged {
                    total_height: self.frame_height,
                };
            }
            let layout = detect_chrome(first_view, frame, &self.config);
            if !layout_is_plausible(first_view, frame, layout, &self.config) {
                // The difference was not a trustworthy displacement inside
                // the proposed content area (a local animation, a tiny
                // sub-scroll, or a bad chrome estimate). Keep the first
                // frame and wait for stronger evidence.
                self.pending_first = Some(first);
                return Step::Unchanged {
                    total_height: self.frame_height,
                };
            }
            if let Err(step) = self.establish(first_view, layout) {
                return step;
            }
            return self.process(frame);
        }

        if self.layout.is_none() {
            // Very first frame.
            self.width = frame.width;
            self.frame_height = frame.height;
            self.spool = Spool::new(frame.width);
            let row_bytes = frame.width as usize * 4;
            let mut first = Vec::with_capacity(row_bytes * frame.height as usize);
            for y in 0..frame.height {
                first.extend_from_slice(&frame.row(y)[..row_bytes]);
            }
            self.pending_first = Some(first);
            // The pending first frame is already part of the image the
            // user sees; count it in the status bar and show it in the
            // preview card immediately.
            self.used = 1;
            self.thumbnail.clear();
            self.thumbnail.push_strip(frame, 0, frame.height);
            return Step::Started {
                total_height: self.frame_height,
            };
        }

        if self.width != frame.width || self.frame_height != frame.height {
            return Step::Rejected {
                reason: RejectReason::FrameSizeChanged,
                best_dy: None,
                resynced: false,
            };
        }
        self.process(frame)
    }

    /// Commits the first frame with the detected chrome and builds the
    /// reference the second frame will be matched against.
    fn establish(&mut self, first: FrameView<'_>, layout: Chrome) -> Result<(), Step> {
        let content_h = layout.content_height(self.frame_height);
        if content_h < min_content_height(self.frame_height, &self.config) {
            return Err(Step::Rejected {
                reason: RejectReason::NoConfidentMatch,
                best_dy: None,
                resynced: false,
            });
        }
        let content = rows_rgba(first, layout.header, layout.header + content_h);
        self.spool
            .append(&content)
            .map_err(|message| Step::Failed { message })?;
        self.header = rows_rgba(first, 0, layout.header);
        self.footer = rows_rgba(first, layout.header + content_h, self.frame_height);
        let gray = content_grayscale(first, layout);
        self.reference = Some(Reference::new(
            &gray,
            self.width,
            content_h,
            self.config.coarse_columns,
            self.config.reference_band,
        ));
        self.layout = Some(layout);
        self.used = 1;
        // The footer is sticky chrome, not content: the preview shows the
        // header plus the real content, exactly the part that scrolls.
        self.thumbnail.clear();
        self.thumbnail
            .push_strip(first, 0, layout.header + content_h);
        Ok(())
    }

    /// Matches one non-first frame and appends the newly revealed rows.
    fn process(&mut self, frame: FrameView<'_>) -> Step {
        let Some(layout) = self.layout else {
            return Step::Failed {
                message: "the stitcher has no layout".to_owned(),
            };
        };
        let content_h = layout.content_height(self.frame_height);
        if content_h < min_content_height(self.frame_height, &self.config) {
            return Step::Rejected {
                reason: RejectReason::NoConfidentMatch,
                best_dy: None,
                resynced: false,
            };
        }
        let gray = content_grayscale(frame, layout);
        let features = row_features(&gray, self.width, content_h, self.config.coarse_columns);
        let Some(reference) = &self.reference else {
            return Step::Failed {
                message: "the stitcher has no reference".to_owned(),
            };
        };

        // A truly static frame: the bottom band and every coarse feature
        // row agree. Do not manufacture a 0-pixel append.
        let static_band = band_mad(reference, &gray, content_h, 0, &self.config);
        let static_feature = sampled_feature_sad(
            &reference.features,
            &features,
            0,
            reference.content_height,
            self.config.coarse_columns,
            64,
        );
        if static_band.is_some_and(|m| m <= self.config.unchanged_tolerance)
            && static_feature <= self.config.unchanged_tolerance
        {
            self.commit_reference(gray, features, content_h);
            self.footer = rows_rgba(frame, layout.header + content_h, self.frame_height);
            return Step::Unchanged {
                total_height: self.total_height(),
            };
        }

        match find_match(reference, &gray, &features, content_h, &self.config) {
            Match::Dy {
                dy,
                confidence,
                mad,
            } => {
                let projected_content = self.spool.rows.saturating_add(dy);
                let projected_total = layout
                    .header
                    .saturating_add(projected_content)
                    .saturating_add(layout.footer);
                let pixels = self.width as u64 * projected_total as u64;
                if projected_total > self.config.max_height || pixels > self.config.max_pixels {
                    self.limit_reached = true;
                    return Step::LimitReached;
                }
                let start = layout.header + content_h - dy;
                let end = layout.header + content_h;
                let new_rows = rows_rgba(frame, start, end);
                if let Err(message) = self.spool.append(&new_rows) {
                    return Step::Failed { message };
                }
                self.thumbnail.push_strip(frame, start, end);
                self.footer = rows_rgba(frame, layout.header + content_h, self.frame_height);
                self.commit_reference(gray, features, content_h);
                self.used += 1;
                self.appends += 1;
                self.rejections = 0;
                self.last_dy = Some(dy);
                self.last_mad = Some(mad);
                self.last_confidence = Some(confidence);
                Step::Appended {
                    dy,
                    total_height: self.total_height(),
                    confidence,
                }
            }
            Match::Rejected { reason, best_dy } => {
                self.rejections += 1;
                let resynced = self.rejections >= self.config.max_rejections;
                if resynced {
                    self.resyncs += 1;
                    self.rejections = 0;
                    self.commit_reference(gray, features, content_h);
                    self.footer = rows_rgba(frame, layout.header + content_h, self.frame_height);
                }
                Step::Rejected {
                    reason,
                    best_dy,
                    resynced,
                }
            }
        }
    }

    fn commit_reference(&mut self, gray: Vec<u8>, features: Vec<u8>, content_h: u32) {
        let band_height = self.config.reference_band.min(content_h);
        let start = (content_h - band_height) as usize * self.width as usize;
        self.reference = Some(Reference {
            content_height: content_h,
            band: gray[start..].to_vec(),
            band_height,
            features,
        });
    }

    /// Assembles the full image as RGBA. This is the one place the whole
    /// image is materialised, bounded by `compose_max_bytes`; the `--scroll`
    /// helper uses [`Stitcher::write_rgba_into`] (directly into a
    /// CoreGraphics bitmap) or [`Stitcher::finish_png`] for larger saves.
    #[allow(dead_code)] // the tests and future non-CG callers use it
    pub fn finish_rgba(&mut self) -> Result<Vec<u8>, String> {
        let bytes = self.output_bytes();
        if self.finished {
            return Err("the stitcher is already finished".to_owned());
        }
        if bytes > self.config.compose_max_bytes {
            return Err(format!(
                "the image is {bytes} bytes, over the {} byte composition budget",
                self.config.compose_max_bytes
            ));
        }
        let mut out = vec![0u8; bytes as usize];
        self.write_rgba_into(&mut out)?;
        Ok(out)
    }

    /// Fills `out` with the composed RGBA image, in top-down row order. This
    /// lets the caller own the destination buffer (for example a
    /// `CGBitmapContext`'s storage) so the pixels are never copied twice.
    pub fn write_rgba_into(&mut self, out: &mut [u8]) -> Result<(), String> {
        if self.finished {
            return Err("the stitcher is already finished".to_owned());
        }
        let total = self.total_height();
        let expected = self.width as usize * total as usize * 4;
        if out.len() != expected {
            return Err(format!(
                "the output buffer is {} bytes, expected {expected}",
                out.len()
            ));
        }
        let row_bytes = self.width as usize * 4;
        let mut at = 0usize;
        if let Some(first) = &self.pending_first {
            out.copy_from_slice(first);
            self.finished = true;
            return Ok(());
        }
        out[at..at + self.header.len()].copy_from_slice(&self.header);
        at += self.header.len();
        if self.spool.rows > 0 {
            let mut file = self.spool.rewind_for_read()?;
            let mut remaining = self.spool.rows as usize;
            while remaining > 0 {
                let rows = remaining.min(64);
                let len = rows * row_bytes;
                file.read_exact(&mut out[at..at + len])
                    .map_err(|e| format!("cannot read the spool: {e}"))?;
                at += len;
                remaining -= rows;
            }
        }
        out[at..at + self.footer.len()].copy_from_slice(&self.footer);
        at += self.footer.len();
        debug_assert_eq!(at, expected);
        self.finished = true;
        Ok(())
    }

    /// Streams the image to a PNG without ever materialising the whole
    /// bitmap: header rows, the spool row by row, footer rows. The encoder
    /// uses zlib stored blocks (lossless, constant memory) so the file can
    /// be written at any height the spool holds.
    pub fn finish_png(&mut self, path: &Path) -> Result<u64, String> {
        if self.finished {
            return Err("the stitcher is already finished".to_owned());
        }
        let total = self.total_height();
        if total == 0 {
            return Err("there is no image to encode".to_owned());
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
        let file =
            File::create(path).map_err(|e| format!("cannot create {}: {e}", path.display()))?;
        let mut png = PngStream::new(BufWriter::new(file), self.width, total)?;
        self.finished = true;
        let row_bytes = self.width as usize * 4;

        if let Some(first) = &self.pending_first {
            for row in first.chunks_exact(row_bytes) {
                png.write_row(row)?;
            }
        } else {
            for row in self.header.chunks_exact(row_bytes) {
                png.write_row(row)?;
            }
            if self.spool.rows > 0 {
                let mut spool = self.spool.rewind_for_read()?;
                let mut row = vec![0u8; row_bytes];
                for _ in 0..self.spool.rows {
                    spool
                        .read_exact(&mut row)
                        .map_err(|e| format!("cannot read the spool: {e}"))?;
                    png.write_row(&row)?;
                }
            }
            for row in self.footer.chunks_exact(row_bytes) {
                png.write_row(row)?;
            }
        }
        let written = png.finish()?;
        log::info!(
            "scroll: wrote {}x{} PNG to {} ({} bytes)",
            self.width,
            total,
            path.display(),
            written
        );
        Ok(written)
    }

    /// The projected RGBA bytes of the final image.
    pub fn output_bytes(&self) -> u64 {
        self.width as u64 * self.total_height() as u64 * 4
    }
}

fn rows_rgba(frame: FrameView<'_>, start: u32, end: u32) -> Vec<u8> {
    let row_bytes = frame.width as usize * 4;
    let mut out = Vec::with_capacity(row_bytes * (end.saturating_sub(start)) as usize);
    for y in start..end {
        out.extend_from_slice(&frame.row(y)[..row_bytes]);
    }
    out
}

fn content_grayscale(frame: FrameView<'_>, layout: Chrome) -> Vec<u8> {
    let width = frame.width as usize;
    let content_h = layout.content_height(frame.height);
    let mut gray = vec![0u8; width * content_h as usize];
    for cy in 0..content_h {
        let y = layout.header + cy;
        let row = frame.row(y);
        let out = &mut gray[cy as usize * width..(cy as usize + 1) * width];
        for x in 0..width {
            out[x] = luma(row[x * 4], row[x * 4 + 1], row[x * 4 + 2]);
        }
    }
    gray
}

/// A coarse per-row feature: `columns` horizontal bin means of luminance.
fn row_features(gray: &[u8], width: u32, height: u32, columns: u32) -> Vec<u8> {
    let columns = columns.max(1) as usize;
    let width = width as usize;
    let mut out = vec![0u8; height as usize * columns];
    let samples_per_bin = 8usize;
    for y in 0..height as usize {
        let row = &gray[y * width..(y + 1) * width];
        for c in 0..columns {
            let x0 = c * width / columns;
            let x1 = ((c + 1) * width / columns).max(x0 + 1).min(width);
            let span = x1 - x0;
            let n = samples_per_bin.min(span);
            let mut sum = 0u32;
            for i in 0..n {
                let x = x0 + if n == 1 { 0 } else { i * (span - 1) / (n - 1) };
                sum += row[x] as u32;
            }
            out[y * columns + c] = (sum / n as u32) as u8;
        }
    }
    out
}

/// Mean absolute feature difference over evenly sampled overlap rows.
fn sampled_feature_sad(
    previous: &[u8],
    current: &[u8],
    dy: u32,
    content_h: u32,
    columns: u32,
    samples: u32,
) -> f64 {
    if dy >= content_h {
        return f64::INFINITY;
    }
    let overlap = content_h - dy;
    let columns = columns.max(1) as usize;
    let samples = samples.min(overlap).max(1) as usize;
    let mut sum = 0u64;
    for i in 0..samples {
        let row = if samples == 1 {
            0
        } else {
            i * (overlap as usize - 1) / (samples - 1)
        };
        let a = (dy as usize + row) * columns;
        let b = row * columns;
        for c in 0..columns {
            sum += previous[a + c].abs_diff(current[b + c]) as u64;
        }
    }
    sum as f64 / (samples * columns * 255) as f64
}

/// Full-width grayscale band MAD for one displacement. Returns `None` when
/// there is not enough overlap to trust the measurement.
fn band_mad(
    reference: &Reference,
    current: &[u8],
    content_h: u32,
    dy: u32,
    config: &StitchConfig,
) -> Option<f64> {
    if dy >= content_h {
        return None;
    }
    let overlap = content_h - dy;
    if overlap < config.min_overlap {
        return None;
    }
    let band = reference.band_height.min(overlap);
    if band < config.min_overlap {
        return None;
    }
    let width = (reference.band.len() / reference.band_height.max(1) as usize) as u32;
    if width == 0 {
        return None;
    }
    let prev_start = reference.band_height - band;
    let cur_start = content_h - band - dy;
    let width_usize = width as usize;
    let stride = (width / 256).max(1) as usize;
    let mut sum = 0u64;
    let mut count = 0u64;
    for r in 0..band as usize {
        let p = &reference.band
            [(prev_start as usize + r) * width_usize..(prev_start as usize + r + 1) * width_usize];
        let c = &current
            [(cur_start as usize + r) * width_usize..(cur_start as usize + r + 1) * width_usize];
        let mut x = 0;
        while x < width_usize {
            sum += p[x].abs_diff(c[x]) as u64;
            count += 1;
            x += stride;
        }
    }
    if count == 0 {
        None
    } else {
        Some(sum as f64 / count as f64)
    }
}

enum Match {
    Dy {
        dy: u32,
        confidence: f32,
        mad: f64,
    },
    Rejected {
        reason: RejectReason,
        best_dy: Option<u32>,
    },
}

fn find_match(
    reference: &Reference,
    gray: &[u8],
    features: &[u8],
    content_h: u32,
    config: &StitchConfig,
) -> Match {
    if content_h != reference.content_height {
        return Match::Rejected {
            reason: RejectReason::FrameSizeChanged,
            best_dy: None,
        };
    }
    if content_h <= config.min_overlap {
        return Match::Rejected {
            reason: RejectReason::TooLittleOverlap,
            best_dy: None,
        };
    }
    let max_dy = content_h - config.min_overlap;
    if max_dy == 0 {
        return Match::Rejected {
            reason: RejectReason::TooLittleOverlap,
            best_dy: None,
        };
    }

    // Coarse pass: cheap row-feature SAD for every possible displacement.
    let mut scores: Vec<(f64, u32)> = Vec::with_capacity(max_dy as usize);
    for dy in 1..=max_dy {
        let score = sampled_feature_sad(
            &reference.features,
            features,
            dy,
            content_h,
            config.coarse_columns,
            config.coarse_samples,
        );
        scores.push((score, dy));
    }
    scores.sort_by(|a, b| a.0.total_cmp(&b.0));

    // Re-rank the top coarse candidates with many more sampled rows.
    let mut reranked: Vec<(f64, u32)> = scores
        .iter()
        .take(8)
        .map(|&(_, dy)| {
            let score = sampled_feature_sad(
                &reference.features,
                features,
                dy,
                content_h,
                config.coarse_columns,
                256,
            );
            (score, dy)
        })
        .collect();
    reranked.sort_by(|a, b| a.0.total_cmp(&b.0));
    if reranked.first().is_some_and(|(score, _)| *score > 0.25) {
        return Match::Rejected {
            reason: RejectReason::NoConfidentMatch,
            best_dy: reranked.first().map(|&(_, dy)| dy),
        };
    }

    // Fine pass: full-width grayscale band MAD around each candidate.
    let mut candidates: Vec<u32> = Vec::new();
    for &(_, dy) in reranked.iter().take(6) {
        let lo = dy.saturating_sub(config.refine_radius).max(1);
        let hi = (dy + config.refine_radius).min(max_dy);
        for d in lo..=hi {
            if !candidates.contains(&d) {
                candidates.push(d);
            }
        }
    }
    let mut measured: Vec<(f64, u32)> = Vec::with_capacity(candidates.len());
    for dy in candidates {
        if let Some(mad) = band_mad(reference, gray, content_h, dy, config) {
            measured.push((mad, dy));
        }
    }
    if measured.is_empty() {
        return Match::Rejected {
            reason: RejectReason::TooLittleOverlap,
            best_dy: None,
        };
    }
    measured.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (best_mad, best_dy) = measured[0];
    if best_mad > config.match_tolerance {
        return Match::Rejected {
            reason: RejectReason::NoConfidentMatch,
            best_dy: Some(best_dy),
        };
    }
    // The runner-up must be a genuinely different displacement; adjacent
    // shifts on smooth content are not evidence of ambiguity.
    let runner_up = measured
        .iter()
        .find(|&&(_, dy)| dy.abs_diff(best_dy) > 2)
        .map(|&(mad, _)| mad)
        .unwrap_or(f64::INFINITY);
    let separated = runner_up - best_mad >= config.separation
        || runner_up >= best_mad * 2.0 + config.separation;
    if !separated {
        return Match::Rejected {
            reason: RejectReason::NoConfidentMatch,
            best_dy: Some(best_dy),
        };
    }
    let confidence = (1.0 - best_mad / config.match_tolerance).clamp(0.0, 1.0) as f32;
    Match::Dy {
        dy: best_dy,
        confidence,
        mad: best_mad,
    }
}

/// The smallest content viewport a scrolling capture will trust: enough
/// overlap for matching, and at least a third of the frame so a localized
/// animation cannot masquerade as two huge sticky bars.
fn min_content_height(frame_height: u32, config: &StitchConfig) -> u32 {
    (config.min_overlap * 2).max(64).max(frame_height / 3)
}

/// The first layout needs a real, confident displacement, not a one-row
/// local change. A real scroll of only a few rows is not worth capturing;
/// waiting for the next frame keeps the first-frame reference intact.
const LAYOUT_MIN_DY: u32 = 3;

/// Validates a proposed chrome layout by matching the content area between
/// the first two frames. A small animated region or a bad chrome estimate
/// produces no confident displacement and is rejected, so the caller keeps
/// waiting instead of committing a corrupt layout.
fn layout_is_plausible(
    first: FrameView<'_>,
    second: FrameView<'_>,
    layout: Chrome,
    config: &StitchConfig,
) -> bool {
    let content_h = layout.content_height(first.height);
    if content_h < min_content_height(first.height, config) {
        return false;
    }
    let first_gray = content_grayscale(first, layout);
    let second_gray = content_grayscale(second, layout);
    let reference = Reference::new(
        &first_gray,
        first.width,
        content_h,
        config.coarse_columns,
        config.reference_band,
    );
    let features = row_features(&second_gray, first.width, content_h, config.coarse_columns);
    let tolerance = (config.match_tolerance * 0.6).clamp(3.0, 6.0);
    match find_match(&reference, &second_gray, &features, content_h, config) {
        Match::Dy { dy, mad, .. } => {
            let plausible = dy >= LAYOUT_MIN_DY && mad <= tolerance;
            log::debug!(
                "stitch: layout candidate {} / {} (content {content_h}), dy {dy}, mad {mad:.2}, plausible {plausible}",
                layout.header,
                layout.footer
            );
            plausible
        }
        Match::Rejected { reason, best_dy } => {
            log::debug!(
                "stitch: layout candidate {} / {} rejected: {} (best {best_dy:?})",
                layout.header,
                layout.footer,
                reason.label()
            );
            false
        }
    }
}

/// Whether two frames differ across enough rows to be a scroll rather than
/// a local animation. A real vertical scroll displaces the whole content
/// area (most rows change); a blinking caret or a small video changes only
/// a band. Without this gate a mostly static frame would be classified as a
/// huge sticky header/footer around the one changed row.
fn has_scroll_evidence(first: FrameView<'_>, second: FrameView<'_>, config: &StitchConfig) -> bool {
    let height = first.height.min(second.height);
    let threshold = (height / 8).max(8);
    let mut changed = 0u32;
    for y in 0..height {
        if !row_unchanged(first, second, y, config) {
            changed += 1;
            if changed >= threshold {
                return true;
            }
        }
    }
    false
}

/// Detects sticky top/bottom rows by comparing the first two different
/// frames. Only runs where *every* sampled column agrees count, so a
/// scrolling row ends the run immediately.
fn detect_chrome(first: FrameView<'_>, second: FrameView<'_>, config: &StitchConfig) -> Chrome {
    let height = first.height.min(second.height);
    let mut header = 0;
    while header < height && row_unchanged(first, second, header, config) {
        header += 1;
    }
    let mut footer = 0;
    while footer < height.saturating_sub(header)
        && row_unchanged(first, second, height - 1 - footer, config)
    {
        footer += 1;
    }
    let min_content = min_content_height(height, config);
    let max_chrome = height.saturating_sub(min_content);
    if header + footer > max_chrome {
        let total = header + footer;
        if total == 0 || max_chrome == 0 {
            return Chrome::default();
        }
        header = (header as u64 * max_chrome as u64 / total as u64) as u32;
        footer = max_chrome - header;
    }
    Chrome { header, footer }
}

fn row_unchanged(
    first: FrameView<'_>,
    second: FrameView<'_>,
    y: u32,
    config: &StitchConfig,
) -> bool {
    let width = first.width.min(second.width);
    if width == 0 {
        return true;
    }
    let step = (width / 128).max(1);
    let mut sum = 0u64;
    let mut count = 0u64;
    let mut x = 0;
    while x < width {
        let a = first.pixel(x, y);
        let b = second.pixel(x, y);
        sum +=
            (a[0].abs_diff(b[0]) as u64 + a[1].abs_diff(b[1]) as u64 + a[2].abs_diff(b[2]) as u64)
                / 3;
        count += 1;
        x += step;
    }
    count > 0 && sum as f64 / count as f64 <= config.chrome_tolerance
}

/// Whether two frames are the same picture (used to delay chrome detection
/// while the user has not scrolled yet). Samples a grid; exact screen
/// captures compare as zero.
fn frames_identical(first: FrameView<'_>, second: FrameView<'_>) -> bool {
    if first.width != second.width || first.height != second.height {
        return false;
    }
    let x_step = (first.width / 96).max(1);
    let y_step = (first.height / 48).max(1);
    let mut sum = 0u64;
    let mut count = 0u64;
    let mut y = 0;
    while y < first.height {
        let mut x = 0;
        while x < first.width {
            let a = first.pixel(x, y);
            let b = second.pixel(x, y);
            sum += (a[0].abs_diff(b[0]) as u64
                + a[1].abs_diff(b[1]) as u64
                + a[2].abs_diff(b[2]) as u64)
                / 3;
            count += 1;
            x += x_step;
        }
        y += y_step;
    }
    count == 0 || sum as f64 / count as f64 <= 0.35
}

// ---------------------------------------------------------------------------
// Streaming PNG encoder (zlib stored blocks)
// ---------------------------------------------------------------------------

const CRC_TABLE: [u32; 256] = crc_table();

const fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        crc = CRC_TABLE[((crc ^ byte as u32) & 0xff) as usize] ^ (crc >> 8);
    }
    crc
}

fn adler32_update(adler: u32, data: &[u8]) -> u32 {
    let mut a = adler & 0xffff;
    let mut b = adler >> 16;
    for chunk in data.chunks(5552) {
        for &byte in chunk {
            a += byte as u32;
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

struct PngStream<W: Write> {
    out: W,
    width: u32,
    height: u32,
    rows: u32,
    block: Vec<u8>,
    adler: u32,
    written: u64,
}

impl<W: Write> PngStream<W> {
    fn new(out: W, width: u32, height: u32) -> Result<Self, String> {
        let mut png = PngStream {
            out,
            width,
            height,
            rows: 0,
            block: Vec::with_capacity(DEFLATE_STORED_MAX),
            adler: 1,
            written: 8,
        };
        png.out
            .write_all(b"\x89PNG\r\n\x1a\n")
            .map_err(|e| format!("cannot write the PNG signature: {e}"))?;
        let mut ihdr = [0u8; 13];
        ihdr[0..4].copy_from_slice(&width.to_be_bytes());
        ihdr[4..8].copy_from_slice(&height.to_be_bytes());
        ihdr[8] = 8; // bit depth
        ihdr[9] = 6; // RGBA
        ihdr[10] = 0; // deflate
        ihdr[11] = 0; // adaptive filtering (we use filter 0)
        ihdr[12] = 0; // no interlace
        png.write_chunk(b"IHDR", &[&ihdr])?;
        // zlib header: 32K window, default compression, no dictionary.
        png.write_chunk(b"IDAT", &[&[0x78, 0x01]])?;
        Ok(png)
    }

    fn write_row(&mut self, rgba: &[u8]) -> Result<(), String> {
        if rgba.len() != self.width as usize * 4 {
            return Err("a PNG row has the wrong length".to_owned());
        }
        if self.rows >= self.height {
            return Err("too many PNG rows".to_owned());
        }
        self.push(&[0u8])?; // filter: None
        self.push(rgba)?;
        self.rows += 1;
        Ok(())
    }

    fn push(&mut self, data: &[u8]) -> Result<(), String> {
        self.adler = adler32_update(self.adler, data);
        let mut rest = data;
        while !rest.is_empty() {
            let space = DEFLATE_STORED_MAX - self.block.len();
            let take = space.min(rest.len());
            self.block.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.block.len() == DEFLATE_STORED_MAX {
                self.flush_block(false)?;
            }
        }
        Ok(())
    }

    fn flush_block(&mut self, final_block: bool) -> Result<(), String> {
        let len = self.block.len() as u16;
        let nlen = !len;
        let header = [
            if final_block { 1 } else { 0 },
            (len & 0xff) as u8,
            (len >> 8) as u8,
            (nlen & 0xff) as u8,
            (nlen >> 8) as u8,
        ];
        // Move the buffer out so `write_chunk` can borrow `self` mutably;
        // its capacity is kept for the next block.
        let block = std::mem::take(&mut self.block);
        self.write_chunk(b"IDAT", &[&header, &block])?;
        let mut block = block;
        block.clear();
        self.block = block;
        Ok(())
    }

    fn write_chunk(&mut self, kind: &[u8; 4], parts: &[&[u8]]) -> Result<(), String> {
        let mut len = 0u32;
        let mut crc = 0xFFFF_FFFFu32;
        crc = crc32_update(crc, kind);
        for part in parts {
            len = len.saturating_add(part.len() as u32);
            crc = crc32_update(crc, part);
        }
        let crc = !crc;
        let mut write = |bytes: &[u8]| -> Result<(), String> {
            self.out
                .write_all(bytes)
                .map_err(|e| format!("cannot write the PNG: {e}"))?;
            self.written += bytes.len() as u64;
            Ok(())
        };
        write(&len.to_be_bytes())?;
        write(kind)?;
        for part in parts {
            write(part)?;
        }
        write(&crc.to_be_bytes())?;
        Ok(())
    }

    fn finish(mut self) -> Result<u64, String> {
        if self.rows != self.height {
            return Err(format!("PNG has {} of {} rows", self.rows, self.height));
        }
        // A full 64 KiB block is flushed immediately; the final (possibly
        // empty) stored block closes the deflate stream.
        self.flush_block(true)?;
        let adler = self.adler.to_be_bytes();
        self.write_chunk(b"IDAT", &[&adler])?;
        self.write_chunk(b"IEND", &[])?;
        self.out
            .flush()
            .map_err(|e| format!("cannot flush the PNG: {e}"))?;
        Ok(self.written)
    }
}

const DEFLATE_STORED_MAX: usize = 65_535;

// ---------------------------------------------------------------------------
// Deterministic fixture used by the unit tests and `--scroll --selftest`
// ---------------------------------------------------------------------------

/// A deterministic long page with a fixed top navigation bar, rich content
/// and a fixed bottom bar. Both the tests and the user-facing selftest use
/// it, so the selftest exercises exactly the production code path.
pub struct SyntheticPage {
    pub width: u32,
    pub header_height: u32,
    pub footer_height: u32,
    /// Visible content height (the viewport between the chrome).
    pub viewport_height: u32,
    content: Vec<u8>,
}

impl SyntheticPage {
    pub fn new(
        width: u32,
        header_height: u32,
        footer_height: u32,
        viewport_height: u32,
        content_height: u32,
    ) -> Self {
        let mut content = Vec::with_capacity(width as usize * content_height as usize * 4);
        for y in 0..content_height {
            for x in 0..width {
                content.extend_from_slice(&content_pixel(x, y, width));
            }
        }
        SyntheticPage {
            width,
            header_height,
            footer_height,
            viewport_height,
            content,
        }
    }

    pub fn content_len(&self) -> u32 {
        (self.content.len() / (self.width as usize * 4)) as u32
    }

    pub fn frame_height(&self) -> u32 {
        self.header_height + self.viewport_height + self.footer_height
    }

    pub fn total_height(&self) -> u32 {
        self.header_height + self.content_len() + self.footer_height
    }

    pub fn max_scroll(&self) -> u32 {
        self.content_len().saturating_sub(self.viewport_height)
    }

    /// One viewport frame at `scroll` (clamped to the page end).
    pub fn frame(&self, scroll: u32) -> Vec<u8> {
        let scroll = scroll.min(self.max_scroll());
        let row_bytes = self.width as usize * 4;
        let mut out = Vec::with_capacity(row_bytes * self.frame_height() as usize);
        for y in 0..self.header_height {
            for x in 0..self.width {
                out.extend_from_slice(&header_pixel(x, y, self.width));
            }
        }
        let start = scroll as usize * row_bytes;
        let end = start + self.viewport_height as usize * row_bytes;
        out.extend_from_slice(&self.content[start..end]);
        for y in 0..self.footer_height {
            for x in 0..self.width {
                out.extend_from_slice(&footer_pixel(x, y, self.width));
            }
        }
        out
    }

    /// The expected final long image (header + all content + footer).
    pub fn image(&self) -> Vec<u8> {
        let row_bytes = self.width as usize * 4;
        let mut out = Vec::with_capacity(row_bytes * self.total_height() as usize);
        for y in 0..self.header_height {
            for x in 0..self.width {
                out.extend_from_slice(&header_pixel(x, y, self.width));
            }
        }
        out.extend_from_slice(&self.content);
        for y in 0..self.footer_height {
            for x in 0..self.width {
                out.extend_from_slice(&footer_pixel(x, y, self.width));
            }
        }
        out
    }
}

fn hash(x: u32, y: u32) -> u32 {
    let mut h = x
        .wrapping_mul(0x9E37_79B1)
        .wrapping_add(y.wrapping_mul(0x85EB_CA77));
    h ^= h >> 13;
    h = h.wrapping_mul(0xC2B2_AE3D);
    h ^= h >> 15;
    h
}

fn content_pixel(x: u32, y: u32, width: u32) -> [u8; 4] {
    let h = hash(x, y);
    let mut r = (y.wrapping_mul(5).wrapping_add(h & 0x1f) & 0xff) as u8;
    let mut g = (x
        .wrapping_mul(3)
        .wrapping_add(y.wrapping_mul(7))
        .wrapping_add((h >> 8) & 0x1f)
        & 0xff) as u8;
    let mut b = (x
        .wrapping_mul(2)
        .wrapping_add(y.wrapping_mul(11))
        .wrapping_add((h >> 16) & 0x3f)
        & 0xff) as u8;
    // A bright circle that moves with the page: a strong vertical landmark.
    let cx = (y.wrapping_mul(37) % width.max(1)) as i32;
    let dx = x as i32 - cx;
    let dy = (y % 67) as i32 - 33;
    if dx * dx + dy * dy < 90 {
        return [246, 206, 92, 255];
    }
    // Text-like dark dashes, phase-shifted by row.
    if y % 29 < 9 && !(x / 8 + y / 29).is_multiple_of(3) {
        r = r.saturating_sub(60);
        g = g.saturating_sub(60);
        b = b.saturating_sub(50);
    }
    // A white one-pixel landmark per row makes every row unique.
    if x == (h % width.max(1)) {
        r = 255;
        g = 255;
        b = 255;
    }
    [r, g, b, 255]
}

fn header_pixel(x: u32, y: u32, width: u32) -> [u8; 4] {
    let line = if y + 3 >= 28 { 18 } else { 0 };
    let cx = 18i32;
    let cy = 14i32;
    let dx = x as i32 - cx;
    let dy = y as i32 - cy;
    let logo = dx * dx + dy * dy < 36;
    let menu = x + 24 > width && y > 10 && y < 18;
    if logo {
        [246, 184, 62, 255]
    } else if menu {
        [
            80u8.saturating_add(line),
            86u8.saturating_add(line),
            98u8.saturating_add(line),
            255,
        ]
    } else {
        [
            28u8.saturating_add(line),
            32u8.saturating_add(line),
            40u8.saturating_add(line),
            255,
        ]
    }
}

fn footer_pixel(x: u32, y: u32, width: u32) -> [u8; 4] {
    let field = y >= 5 && y + 5 < 26 && x > 12 && x + 12 < width;
    let cursor = x == 20 && y >= 8 && y + 8 < 23;
    if cursor {
        [90, 180, 255, 255]
    } else if field {
        [44, 48, 56, 255]
    } else {
        [22, 24, 29, 255]
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> StitchConfig {
        StitchConfig {
            // Small enough for the synthetic page, identical to production
            // everywhere else.
            ..StitchConfig::default()
        }
    }

    fn feed(stitcher: &mut Stitcher, page: &SyntheticPage, scroll: u32) -> Step {
        let frame = page.frame(scroll);
        let view = FrameView::rgba(page.width, page.frame_height(), &frame);
        stitcher.push_frame(view)
    }

    fn mismatch_report(expected: &[u8], actual: &[u8]) -> Option<String> {
        if expected == actual {
            return None;
        }
        let mut mismatched = 0u64;
        let mut max_delta = 0u8;
        let mut first = None;
        for (i, (&a, &b)) in expected.iter().zip(actual).enumerate() {
            if a != b {
                mismatched += 1;
                max_delta = max_delta.max(a.abs_diff(b));
                if first.is_none() {
                    first = Some(i);
                }
            }
        }
        Some(format!(
            "{} pixels/channels differ (max delta {max_delta}), first at byte {first:?}, lengths {} vs {}",
            mismatched,
            expected.len(),
            actual.len()
        ))
    }

    /// The headline test: sticky navigation + rich content + sticky input
    /// bar, scrolled in small steps, a repeated static frame, a big step and
    /// finally the page end. The reconstructed image must be pixel-exact.
    #[test]
    fn reconstructs_a_long_page_pixel_for_pixel() {
        let page = SyntheticPage::new(180, 28, 22, 220, 760);
        let offsets = [0u32, 44, 96, 96, 170, 300, 420, 540];
        let mut stitcher = Stitcher::new(config());
        let mut previous = 0u32;
        for (i, &offset) in offsets.iter().enumerate() {
            let step = feed(&mut stitcher, &page, offset);
            match step {
                Step::Started { total_height } => {
                    assert_eq!(i, 0, "only the first frame starts");
                    assert_eq!(total_height, page.frame_height());
                }
                Step::Appended {
                    dy,
                    total_height,
                    confidence,
                } => {
                    assert!(i > 0);
                    assert_eq!(dy, offset - previous, "frame {i}");
                    assert_eq!(
                        total_height,
                        stitcher.total_height(),
                        "the reported height is live"
                    );
                    assert!(confidence > 0.9, "confidence {confidence} on frame {i}");
                }
                Step::Unchanged { total_height } => {
                    assert_eq!(offset, previous, "only a repeated frame is unchanged");
                    assert_eq!(total_height, stitcher.total_height());
                }
                other => panic!("frame {i} failed: {other:?}"),
            }
            previous = offset;
        }
        assert_eq!(
            stitcher.chrome(),
            Some(Chrome {
                header: 28,
                footer: 22
            })
        );
        assert_eq!(stitcher.stats().header_rows, 28);
        assert_eq!(stitcher.stats().footer_rows, 22);
        assert_eq!(stitcher.stats().appends, 6);
        assert_eq!(stitcher.total_height(), page.total_height());
        assert_eq!(stitcher.content_height(), page.content_len());

        let actual = stitcher.finish_rgba().expect("compose");
        let expected = page.image();
        if let Some(report) = mismatch_report(&expected, &actual) {
            panic!("the stitched page is not pixel-exact: {report}");
        }
    }

    /// The largest step the overlap rule allows (one row more than
    /// `min_overlap`) must still match, and the page end must close the
    /// image exactly.
    #[test]
    fn the_largest_trustworthy_step_still_matches() {
        let page = SyntheticPage::new(120, 20, 18, 300, 900);
        let mut stitcher = Stitcher::new(config());
        let max_step = 300 - DEFAULT_MIN_OVERLAP - 1;
        assert!(matches!(
            feed(&mut stitcher, &page, 0),
            Step::Started { .. }
        ));
        match feed(&mut stitcher, &page, max_step) {
            Step::Appended { dy, .. } => assert_eq!(dy, max_step),
            other => panic!("the max overlap-limited step failed: {other:?}"),
        }
        match feed(&mut stitcher, &page, max_step * 2) {
            Step::Appended { dy, .. } => assert_eq!(dy, max_step),
            other => panic!("the second large step failed: {other:?}"),
        }
        let bottom = page.max_scroll();
        let remaining = bottom - max_step * 2;
        match feed(&mut stitcher, &page, bottom) {
            Step::Appended { dy, .. } => assert_eq!(dy, remaining),
            other => panic!("the bottom step failed: {other:?}"),
        }
        assert_eq!(stitcher.content_height(), page.content_len());
        let actual = stitcher.finish_rgba().expect("compose");
        if let Some(report) = mismatch_report(&page.image(), &actual) {
            panic!("large-step reconstruction is not exact: {report}");
        }
    }

    /// A Retina-sized page (640 × 3000 content, 800 px viewport) exercises
    /// the production scale: the per-frame cost must stay linear in the
    /// frame area, never in the page height times the frame area.
    #[test]
    fn a_retina_sized_page_reconstructs_exactly() {
        let page = SyntheticPage::new(640, 48, 40, 800, 3000);
        let offsets = [0u32, 250, 520, 800, 1100, 1450, 1800, 2200];
        let mut stitcher = Stitcher::new(config());
        for (i, &offset) in offsets.iter().enumerate() {
            match feed(&mut stitcher, &page, offset) {
                Step::Started { .. } if i == 0 => {}
                Step::Appended { .. } if i > 0 => {}
                other => panic!("retina frame {i}: {other:?}"),
            }
        }
        assert_eq!(stitcher.content_height(), page.content_len());
        assert_eq!(stitcher.total_height(), page.total_height());
        let actual = stitcher.finish_rgba().expect("compose");
        if let Some(report) = mismatch_report(&page.image(), &actual) {
            panic!("retina reconstruction is not exact: {report}");
        }
    }

    /// A larger localized animation (a video, an updating transcript) can
    /// pass the row-count gate; the content match gate must still reject it.
    #[test]
    fn a_large_local_animation_is_not_chrome() {
        let page = SyntheticPage::new(120, 20, 18, 200, 500);
        let mut stitcher = Stitcher::new(config());
        let first = page.frame(0);
        assert!(matches!(
            stitcher.push_frame(FrameView::rgba(page.width, page.frame_height(), &first)),
            Step::Started { .. }
        ));
        let mut animated = page.frame(0);
        let row_bytes = page.width as usize * 4;
        // Repaint 120 rows: more than height / 8, and leaving a proposed
        // content area of 120 rows (also above the one-third minimum).
        for y in page.header_height + 40..page.header_height + 160 {
            for x in 0..page.width {
                let at = y as usize * row_bytes + x as usize * 4;
                animated[at] = 255 - animated[at];
                animated[at + 1] = 255 - animated[at + 1];
                animated[at + 2] = 255 - animated[at + 2];
            }
        }
        assert!(matches!(
            stitcher.push_frame(FrameView::rgba(page.width, page.frame_height(), &animated)),
            Step::Unchanged { .. }
        ));
        assert_eq!(stitcher.chrome(), None);
        match feed(&mut stitcher, &page, 50) {
            Step::Appended { dy, .. } => assert_eq!(dy, 50),
            other => panic!("a real scroll after the animation: {other:?}"),
        }
    }

    /// A blinking cursor or a small video must not be mistaken for a
    /// sticky header/footer around one changed row. It stays unresolved
    /// until the user actually scrolls.
    #[test]
    fn a_small_animation_is_not_chrome() {
        let page = SyntheticPage::new(120, 20, 18, 200, 500);
        let mut stitcher = Stitcher::new(config());
        let first = page.frame(0);
        assert!(matches!(
            stitcher.push_frame(FrameView::rgba(page.width, page.frame_height(), &first)),
            Step::Started { .. }
        ));
        let mut animated = page.frame(0);
        let row_bytes = page.width as usize * 4;
        // Repaint a ten-row band in the middle of the content.
        for y in page.header_height + 80..page.header_height + 90 {
            for x in 0..page.width {
                let at = y as usize * row_bytes + x as usize * 4;
                animated[at] = 255 - animated[at];
                animated[at + 1] = 255 - animated[at + 1];
                animated[at + 2] = 255 - animated[at + 2];
            }
        }
        assert!(matches!(
            stitcher.push_frame(FrameView::rgba(page.width, page.frame_height(), &animated)),
            Step::Unchanged { .. }
        ));
        assert_eq!(stitcher.chrome(), None);
        assert_eq!(stitcher.total_height(), page.frame_height());
        // The first real scroll establishes the layout.
        match feed(&mut stitcher, &page, 37) {
            Step::Appended { dy, .. } => assert_eq!(dy, 37),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            stitcher.chrome(),
            Some(Chrome {
                header: 20,
                footer: 18
            })
        );
    }

    /// A page that has not started scrolling yet: the first two frames are
    /// identical, so no chrome may be "detected" from them.
    #[test]
    fn a_static_first_frame_does_not_look_like_chrome() {
        let page = SyntheticPage::new(120, 20, 18, 140, 400);
        let mut stitcher = Stitcher::new(config());
        assert!(matches!(
            feed(&mut stitcher, &page, 0),
            Step::Started { .. }
        ));
        assert!(matches!(
            feed(&mut stitcher, &page, 0),
            Step::Unchanged { .. }
        ));
        assert_eq!(stitcher.chrome(), None);
        assert_eq!(stitcher.total_height(), page.frame_height());
        // Now the first real scroll establishes the layout and appends.
        match feed(&mut stitcher, &page, 37) {
            Step::Appended { dy, .. } => assert_eq!(dy, 37),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            stitcher.chrome(),
            Some(Chrome {
                header: 20,
                footer: 18
            })
        );
    }

    /// A jump beyond the overlap cannot be trusted: it is rejected, and
    /// after a few consecutive misses the reference resynchronises so later,
    /// gentler scrolling can continue without a corrupted seam.
    #[test]
    fn a_jump_beyond_the_overlap_is_rejected_then_resynced() {
        let page = SyntheticPage::new(140, 22, 18, 200, 900);
        let mut stitcher = Stitcher::new(config());
        feed(&mut stitcher, &page, 0);
        feed(&mut stitcher, &page, 40);
        feed(&mut stitcher, &page, 90);
        let height_before = stitcher.total_height();
        let content_before = stitcher.content_height();

        // content 200 - min_overlap 32 = 168; jump by 190 rows.
        let mut resynced = false;
        for offset in [280, 281, 282] {
            match feed(&mut stitcher, &page, offset) {
                Step::Rejected {
                    reason,
                    resynced: r,
                    ..
                } => {
                    assert!(matches!(
                        reason,
                        RejectReason::TooLittleOverlap | RejectReason::NoConfidentMatch
                    ));
                    resynced |= r;
                }
                other => panic!("a jump must not append: {other:?}"),
            }
            assert_eq!(stitcher.total_height(), height_before);
        }
        assert!(resynced);
        assert_eq!(stitcher.content_height(), content_before);

        match feed(&mut stitcher, &page, 322) {
            Step::Appended { dy, .. } => assert_eq!(dy, 40),
            other => panic!("scrolling resumed: {other:?}"),
        }
        assert_eq!(stitcher.content_height(), content_before + 40);
    }

    /// The height/pixel ceiling stops appends but keeps the confirmed image
    /// intact and immediately encodable.
    #[test]
    fn the_height_ceiling_stops_appending() {
        let page = SyntheticPage::new(100, 20, 16, 180, 600);
        let mut cfg = config();
        cfg.max_height = 20 + 180 + 60 + 16; // room for only two steps
        let mut stitcher = Stitcher::new(cfg);
        feed(&mut stitcher, &page, 0);
        feed(&mut stitcher, &page, 40);
        feed(&mut stitcher, &page, 90);
        let mut limited = false;
        for offset in [140, 190, 240] {
            if let Step::LimitReached = feed(&mut stitcher, &page, offset) {
                limited = true;
            }
        }
        assert!(limited, "the ceiling must eventually stop the capture");
        assert!(stitcher.total_height() <= stitcher.config().max_height);
        let image = stitcher.finish_rgba().expect("the partial image is valid");
        assert_eq!(
            image.len(),
            stitcher.width as usize * stitcher.total_height() as usize * 4
        );
    }

    /// The streaming PNG encoder must be lossless and readable by ImageIO
    /// (the same decoder copy/save uses).
    #[cfg(target_os = "macos")]
    #[test]
    fn the_streaming_png_round_trips_through_imageio() {
        let page = SyntheticPage::new(150, 24, 20, 190, 520);
        let mut stitcher = Stitcher::new(config());
        for offset in [0, 35, 80, 80, 150, 260, 330] {
            feed(&mut stitcher, &page, offset);
        }
        let expected = page.image();
        let height = stitcher.total_height();
        let width = stitcher.width;
        let path = std::env::temp_dir().join(format!(
            "koma-scroll-test-{}-{}.png",
            std::process::id(),
            height
        ));
        let written = stitcher.finish_png(&path).expect("encode png");
        assert!(written > 0);
        let (w, h, decoded) = decode_png(&path).expect("decode png");
        assert_eq!((w, h), (width, height));
        if let Some(report) = mismatch_report(&expected, &decoded) {
            panic!("the PNG round trip changed pixels: {report}");
        }
        let _ = std::fs::remove_file(&path);
    }

    /// Real captures are not byte-identical: a blinking caret in the
    /// footer and a little capture noise in the content must not break the
    /// chrome detection or the displacement match.
    #[test]
    fn a_blinking_footer_and_capture_noise_still_stitch() {
        let page = SyntheticPage::new(150, 24, 22, 180, 560);
        let mut stitcher = Stitcher::new(config());
        let offsets = [0u32, 36, 88, 88, 150, 260, 320, 380];
        let mut previous = 0;
        for (i, &offset) in offsets.iter().enumerate() {
            let mut frame = page.frame(offset);
            let row_bytes = page.width as usize * 4;
            // One-pixel caret in the sticky footer, blinking per frame.
            let caret_y = page.header_height + page.viewport_height + 10;
            let caret = caret_y as usize * row_bytes + 20 * 4;
            frame[caret + 2] = if i % 2 == 0 { 120 } else { 220 };
            // ±1 deterministic channel noise over the scrolling content.
            for y in page.header_height..page.header_height + page.viewport_height {
                for x in 0..page.width {
                    let h = hash(x ^ (i as u32).wrapping_mul(17), y + i as u32);
                    let at = y as usize * row_bytes + x as usize * 4;
                    frame[at] = frame[at].saturating_add((h & 1) as u8);
                    frame[at + 1] = frame[at + 1].saturating_sub((h >> 1 & 1) as u8);
                }
            }
            let step =
                stitcher.push_frame(FrameView::rgba(page.width, page.frame_height(), &frame));
            match step {
                Step::Started { .. } if i == 0 => {}
                Step::Appended { dy, .. } if i > 0 => assert_eq!(dy, offset - previous),
                Step::Unchanged { .. } if offset == previous => {}
                other => panic!("frame {i} failed with noise: {other:?}"),
            }
            previous = offset;
        }
        assert_eq!(
            stitcher.chrome(),
            Some(Chrome {
                header: 24,
                footer: 22
            })
        );
        assert_eq!(stitcher.total_height(), page.total_height());
        // The stitched content is the page content (noise was added to the
        // frames, not to the expected page; the height and every dy above
        // prove alignment).
        assert_eq!(stitcher.content_height(), page.content_len());
    }

    /// The disk spool is not leaked when the helper exits.
    #[test]
    fn the_spool_is_removed_with_the_stitcher() {
        let page = SyntheticPage::new(100, 20, 16, 160, 400);
        let mut stitcher = Stitcher::new(config());
        feed(&mut stitcher, &page, 0);
        feed(&mut stitcher, &page, 30);
        let path = stitcher.spool_path().to_path_buf();
        assert!(path.exists(), "the spool exists after the first append");
        drop(stitcher);
        assert!(!path.exists(), "the spool must be deleted on drop");
    }

    fn stripe_frame(width: u32, height: u32, phase: u8) -> Vec<u8> {
        let mut data = vec![0u8; width as usize * height as usize * 4];
        for y in 0..height {
            for x in 0..width {
                let i = (y as usize * width as usize + x as usize) * 4;
                data[i] = (y % 256) as u8;
                data[i + 1] = phase;
                data[i + 2] = (x % 256) as u8;
                data[i + 3] = 255;
            }
        }
        data
    }

    /// The preview buffer downscales to its fixed width, grows with each
    /// confirmed strip, and once it hits the cap it keeps the newest rows.
    #[test]
    fn the_thumbnail_scales_appends_and_keeps_only_the_newest_rows() {
        let mut thumb = Thumbnail::new(DEFAULT_THUMBNAIL_WIDTH, DEFAULT_THUMBNAIL_MAX_HEIGHT);
        let frame = stripe_frame(100, 50, 7);
        let rows = thumb.push_strip(FrameView::rgba(100, 50, &frame), 0, 50);
        assert_eq!(rows, 124, "50 source rows at 100 px wide scale to 124");
        assert_eq!(thumb.height(), 124);
        assert!(thumb.bytes() <= 2 * 1024 * 1024, "preview stays tiny");
        let first = thumb.view().expect("preview rows");
        assert_eq!((first.width, first.height), (248, 124));

        let tall = stripe_frame(100, 1000, 9);
        let rows = thumb.push_strip(FrameView::rgba(100, 1000, &tall), 0, 1000);
        assert_eq!(rows, DEFAULT_THUMBNAIL_MAX_HEIGHT);
        assert_eq!(thumb.height(), DEFAULT_THUMBNAIL_MAX_HEIGHT);
        assert!(
            thumb.bytes() <= 2 * 1024 * 1024,
            "even a long strip cannot exceed the 2 MiB cap"
        );
        assert!(
            thumb.rows.capacity() <= 2 * 1024 * 1024,
            "the reserved buffer itself stays under the cap"
        );
        let view = thumb.view().expect("preview rows");
        // Rows are top-down and the oldest ones were dropped: the first
        // retained row is the newest strip, the last row is its bottom row.
        assert_eq!(view.data[1], 9);
        let last = &view.data[view.data.len() - 4..];
        assert_eq!(last[1], 9);
        assert_eq!(last[0], (999 % 256) as u8);
        assert_eq!(last[3], 255);
    }

    /// The stitcher keeps the preview in step with the spool and frees it on
    /// cleanup, so the helper leaves no preview bytes behind.
    #[test]
    fn the_stitcher_preview_tracks_content_and_stays_bounded() {
        let page = SyntheticPage::new(120, 20, 18, 200, 900);
        let mut stitcher = Stitcher::new(config());
        for offset in [0u32, 60, 150, 260, 380] {
            feed(&mut stitcher, &page, offset);
        }
        assert!(stitcher.stats().appends >= 3);
        let thumb = stitcher.thumbnail().expect("preview is available");
        assert_eq!(thumb.width, DEFAULT_THUMBNAIL_WIDTH);
        assert!(thumb.height > 0);
        assert!((stitcher.thumbnail_bytes() as u64) <= 2 * 1024 * 1024);

        let revision = stitcher.thumbnail_revision();
        feed(&mut stitcher, &page, 380);
        assert_eq!(
            stitcher.thumbnail_revision(),
            revision,
            "a static frame does not touch the preview"
        );
        feed(&mut stitcher, &page, 460);
        assert!(stitcher.thumbnail_revision() > revision);

        stitcher.cleanup();
        assert!(stitcher.thumbnail().is_none());
        assert_eq!(stitcher.thumbnail_bytes(), 0);
    }

    /// Small helper for the ImageIO round trip.
    #[cfg(target_os = "macos")]
    fn decode_png(path: &Path) -> Result<(u32, u32, Vec<u8>), String> {
        use objc2_core_foundation::CFURL;
        use objc2_core_graphics::{
            CGBitmapContextCreate, CGColorSpace, CGContext, CGImage, CGImageAlphaInfo,
            CGImageByteOrderInfo,
        };
        use objc2_image_io::CGImageSource;

        let url = CFURL::from_file_path(path).ok_or_else(|| "bad PNG path".to_owned())?;
        // SAFETY: ImageIO's one-shot read of a file this test just wrote.
        let image = unsafe {
            let source = CGImageSource::with_url(&url, None)
                .ok_or_else(|| "ImageIO cannot open the PNG".to_owned())?;
            source
                .image_at_index(0, None)
                .ok_or_else(|| "ImageIO cannot decode the PNG".to_owned())?
        };
        let width = CGImage::width(Some(&image)) as u32;
        let height = CGImage::height(Some(&image)) as u32;
        let space = CGColorSpace::new_device_rgb().ok_or_else(|| "no RGB".to_owned())?;
        let info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
        // SAFETY: our own RGBA context, drawn 1:1 from a valid image.
        let ctx = unsafe {
            CGBitmapContextCreate(
                std::ptr::null_mut(),
                width as usize,
                height as usize,
                8,
                width as usize * 4,
                Some(&space),
                info,
            )
        }
        .ok_or_else(|| "cannot make a decode context".to_owned())?;
        CGContext::draw_image(
            Some(&ctx),
            objc2_core_foundation::CGRect::new(
                objc2_core_foundation::CGPoint::new(0.0, 0.0),
                objc2_core_foundation::CGSize::new(width as f64, height as f64),
            ),
            Some(&image),
        );
        // SAFETY: our own context; Graphics stores rows top-down.
        let data = objc2_core_graphics::CGBitmapContextGetData(Some(&ctx)) as *const u8;
        if data.is_null() {
            return Err("the decode context has no data".to_owned());
        }
        let len = width as usize * height as usize * 4;
        let rgba = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
        Ok((width, height, rgba))
    }
}

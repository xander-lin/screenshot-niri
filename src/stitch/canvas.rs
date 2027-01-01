use std::error::Error;

use wayland_client::protocol::wl_shm::Format;

use crate::image::Image;

use super::parallel::helper_threads;
use super::rgb::{crop_rgb_frame, validate_rgb_frame, RgbSource};
use super::store::CanvasStore;
use super::{
    ComposeCrop, FixedBands, FrameMatch, RgbFrame, RowCoverage, StitchedFrame, ViewportRect,
};

impl StitchedFrame {
    #[allow(dead_code)]
    pub fn from_first_frame(frame: &RgbFrame) -> Self {
        let fixed_bands = FixedBands::default();
        let active_crop = fixed_bands
            .active_crop(frame.width, frame.height)
            .expect("valid first frame layout");
        Self::from_first_frame_with_layout(frame, active_crop, fixed_bands)
    }

    pub fn from_first_frame_with_layout(
        frame: &RgbFrame,
        active_crop: ComposeCrop,
        fixed_bands: FixedBands,
    ) -> Self {
        Self {
            width: frame.width,
            height: frame.height,
            stride: frame.width * 3,
            store: first_frame_store(frame),
            current_origin_x: 0,
            current_origin_y: 0,
            anchor_origin_x: 0,
            anchor_origin_y: 0,
            compose_width: frame.width,
            compose_height: frame.height,
            active_crop,
            fixed_bands,
            row_coverage: vec![RowCoverage::Full; frame.height as usize],
        }
    }

    /// Whether the canvas actually captured this pixel.
    ///
    /// The coverage map is `Full` on every row of a rectangular canvas, so this
    /// is the cheap common case. On a ragged one it is what separates content
    /// from the zero bytes of a region that was never captured.
    #[allow(dead_code)] // used by the legacy scan (feature-gated) and by tests
    pub fn captured(&self, x: u32, y: u32) -> bool {
        match self.row_coverage.get(y as usize) {
            Some(row) => row.contains(x),
            // An empty map is a rectangular canvas: every pixel is captured.
            None => self.row_coverage.is_empty(),
        }
    }
}

/// Inserts `[start, end)` into a sorted, disjoint interval list, merging any
/// overlapping *or adjacent* intervals.
///
/// Merging adjacency is what lets "is this interval covered" be answered by a
/// single containment test: a contiguous captured run is always one entry.
pub(super) fn merge_interval(intervals: &mut Vec<(u32, u32)>, start: u32, end: u32) {
    if end <= start {
        return;
    }
    let mut start = start;
    let mut end = end;
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(intervals.len() + 1);
    let mut inserted = false;
    for &(s, e) in intervals.iter() {
        if e < start {
            merged.push((s, e));
        } else if s > end {
            if !inserted {
                merged.push((start, end));
                inserted = true;
            }
            merged.push((s, e));
        } else {
            start = start.min(s);
            end = end.max(e);
        }
    }
    if !inserted {
        merged.push((start, end));
    }
    *intervals = merged;
}

/// Parts of `[start, end)` that `covered` (sorted, disjoint) does not cover.
fn uncovered_spans(start: u32, end: u32, covered: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut spans = Vec::new();
    let mut cursor = start;
    for &(s, e) in covered {
        if e <= cursor {
            continue;
        }
        if s >= end {
            break;
        }
        if s > cursor {
            spans.push((cursor, s.min(end)));
        }
        cursor = cursor.max(e);
        if cursor >= end {
            break;
        }
    }
    if cursor < end {
        spans.push((cursor, end));
    }
    spans
}

/// The part of a canvas the overlay can actually display.
///
/// A live preview used to be the whole canvas as RGBA: 22 MB at the end of
/// `real-1` and 45 MB on `real-long`, rebuilt on every accepted frame, while the
/// overlay samples at most one screenful of it (everything outside the selection
/// box, mapped through the capture's own density). This is that screenful.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanvasWindow {
    /// Canvas pixel of the window's own pixel (0, 0).
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl CanvasWindow {
    /// The whole canvas: what a caller that needs every pixel wants.
    pub fn full(frame: &StitchedFrame) -> Self {
        Self { x: 0, y: 0, width: frame.width, height: frame.height }
    }

    /// Clips `(x, y, width, height)` to the canvas, returning `None` when it
    /// misses it entirely.
    pub fn clipped(frame: &StitchedFrame, x: i32, y: i32, width: i32, height: i32) -> Option<Self> {
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x.saturating_add(width)).min(frame.width as i32);
        let y1 = (y.saturating_add(height)).min(frame.height as i32);
        (x0 < x1 && y0 < y1).then_some(Self {
            x: x0,
            y: y0,
            width: (x1 - x0) as u32,
            height: (y1 - y0) as u32,
        })
    }
}

pub fn image_from_stitched_frame(frame: &StitchedFrame) -> Result<Image, Box<dyn Error>> {
    Ok(image_from_stitched_window_reusing(frame, CanvasWindow::full(frame), Vec::new())?.image)
}

/// A window of the canvas as RGBA, plus whether it is fully opaque.
///
/// `opaque` is exact, not a guess: it is true only when every pixel of the
/// window was captured, which is what lets the overlay copy contiguous runs
/// instead of testing each pixel's alpha. It is false for a ragged (T/L/arch)
/// canvas and for a window that includes rows the capture never wrote.
pub struct WindowImage {
    pub image: Image,
    pub opaque: bool,
}

/// One region of the canvas, as RGBA.
///
/// Reuses `buffer`'s allocation when it is large enough.
///
/// The overlay asks for one window per accepted frame and the window is almost
/// always the same size, so a caller that keeps the previous image's buffer
/// turns an 8.3 MB allocation (1080p) into a no-op after the first frame. The
/// fresh pages were also the largest remaining source of page faults in a long
/// capture.
pub fn image_from_stitched_window_reusing(
    frame: &StitchedFrame,
    window: CanvasWindow,
    mut buffer: Vec<u8>,
) -> Result<WindowImage, Box<dyn Error>> {
    if window.width == 0 || window.height == 0 {
        return Err("empty canvas window".into());
    }
    if window.x < 0
        || window.y < 0
        || window.x as u32 + window.width > frame.width
        || window.y as u32 + window.height > frame.height
    {
        return Err("canvas window exceeds the canvas".into());
    }
    validate_stitched_frame(frame)?;
    let stride = window.width.checked_mul(4).ok_or("output stride overflow")?;
    let size = (stride as usize)
        .checked_mul(window.height as usize)
        .ok_or("output image size overflow")?;
    // The caller's buffer is a high-water mark, not an exact fit: the overlay's
    // window grows as the canvas grows and shrinks when a selection-box edit
    // narrows it, and reallocating on every change would defeat the point.
    // Only the first `size` bytes are used; the rest stays allocated for the
    // next frame.
    if buffer.len() < size {
        buffer.resize(size, 0);
    }
    // A per-pixel accessor would put a borrow check and a working-set lookup on
    // every pixel (measured: 3× the cost of the whole rest of the frame), so
    // the window is converted a row at a time. Rows are independent and read
    // only the canvas, so a large window splits them across helpers; a window
    // that cannot be made resident falls back to the serial reader.
    let mut data = buffer;
    let stride_usize = stride as usize;
    let opaque = match convert_window_parallel(frame, &window, &mut data, stride_usize) {
        Some(opaque) => opaque,
        None => convert_window_serial(frame, &window, &mut data, stride_usize),
    };
    Ok(WindowImage {
        image: Image {
            width: window.width,
            height: window.height,
            stride,
            format: Format::Argb8888,
            data,
        },
        opaque,
    })
}


/// Minimum conversion work per thread, including the calling thread.
const WINDOW_MIN_PIXELS_PER_THREAD: u64 = 250_000;

/// One window row: a whole-window expansion or an expansion per captured span
/// for a ragged row (T/L/arch).
///
/// `row` is the whole canvas row when it was written and is resident; `None`
/// leaves the row transparent. Returns whether the row is fully opaque, which
/// is exact: the overlay copies contiguous runs when it is.
fn convert_window_row(
    dst: &mut [u8],
    row: Option<&[u8]>,
    window: &CanvasWindow,
    covered: Option<&RowCoverage>,
) -> bool {
    let first = window.x as u32;
    let last = first + window.width;
    // Coverage is decided per row, not per pixel. The common canvas is
    // rectangular and every row is `Full`, so this branch settles the whole
    // row at once instead of asking `contains` once per column — the per-pixel
    // form was 18% of a 1080p frame's cost.
    let whole_row = match covered {
        None | Some(RowCoverage::Full) => true,
        Some(RowCoverage::Empty) => false,
        Some(RowCoverage::Spans(_)) => covered.is_some_and(|row| row.covers(first, last)),
    };
    if whole_row {
        let Some(row) = row else {
            dst.fill(0);
            return false;
        };
        let source_start = window.x as usize * 3;
        let Some(source) = row.get(source_start..source_start + window.width as usize * 3) else {
            dst.fill(0);
            return false;
        };
        expand_row(dst, source);
        return true;
    }
    // Ragged row (T/L/arch shapes): only the captured extents are opaque, so
    // the gaps stay transparent rather than being filled with black. Clearing
    // first is what makes that true for a recycled buffer.
    dst.fill(0);
    let (Some(row), Some(RowCoverage::Spans(spans))) = (row, covered) else {
        return false;
    };
    let first_span = spans.partition_point(|&(_, end)| end <= first);
    let first = first as usize;
    // Ignore an incomplete RGB pixel at the end of a short source row.
    let last = (last as usize).min(row.len() / 3);
    for &(start, end) in &spans[first_span..] {
        let start = (start as usize).max(first);
        if start >= last {
            break;
        }
        let end = (end as usize).min(last);
        expand_row(
            &mut dst[(start - first) * 4..(end - first) * 4],
            &row[start * 3..end * 3],
        );
    }
    false
}

fn convert_window_serial(
    frame: &StitchedFrame,
    window: &CanvasWindow,
    data: &mut [u8],
    stride: usize,
) -> bool {
    let mut opaque = true;
    for row in 0..window.height {
        let canvas_y = window.y as u32 + row;
        let dst = &mut data[row as usize * stride..(row as usize + 1) * stride];
        let covered = frame.row_coverage.get(canvas_y as usize);
        let row_opaque = match frame.store.with_row(canvas_y as i32, |line| {
            convert_window_row(dst, Some(line), window, covered)
        }) {
            Some(value) => value,
            None => convert_window_row(dst, None, window, covered),
        };
        opaque &= row_opaque;
    }
    opaque
}

/// Splits the window's rows across helpers, reading the canvas without a copy.
///
/// Returns `None` when the range cannot be made resident (a window larger than
/// the working-set budget), in which case the caller uses the serial reader.
fn convert_window_parallel(
    frame: &StitchedFrame,
    window: &CanvasWindow,
    data: &mut [u8],
    stride: usize,
) -> Option<bool> {
    let pixels = u64::from(window.width) * u64::from(window.height);
    let threads = helper_threads(pixels, WINDOW_MIN_PIXELS_PER_THREAD);
    if threads <= 1 || window.height < 32 {
        return None;
    }
    convert_window_with_threads(frame, window, data, stride, threads)
}

fn convert_window_with_threads(
    frame: &StitchedFrame,
    window: &CanvasWindow,
    data: &mut [u8],
    stride: usize,
    threads: usize,
) -> Option<bool> {
    let y0 = window.y;
    let y1 = y0 + window.height as i32;
    let coverage = &frame.row_coverage[..];
    frame.store.with_resident_rows(y0, y1, |view| {
        let convert = |first_row: usize, chunk: &mut [u8]| {
            let mut opaque = true;
            for (offset, dst) in chunk.chunks_exact_mut(stride).enumerate() {
                let canvas_y = y0 + (first_row + offset) as i32;
                let covered = coverage.get(canvas_y as usize);
                opaque &= convert_window_row(dst, view.row(canvas_y), window, covered);
            }
            opaque
        };
        let rows = window.height as usize;
        let rows_per_thread = rows.div_ceil(threads);
        let bytes_per_thread = rows_per_thread * stride;
        let (first, rest) = data[..rows * stride].split_at_mut(bytes_per_thread);
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(threads - 1);
            for (index, chunk) in rest.chunks_mut(bytes_per_thread).enumerate() {
                let first_row = (index + 1) * rows_per_thread;
                handles.push(scope.spawn(move || convert(first_row, chunk)));
            }
            let mut opaque = convert(0, first);
            for handle in handles {
                opaque &= handle.join().expect("preview helper panicked");
            }
            opaque
        })
    })
}

/// Expands one packed-RGB row into the overlay's ARGB8888 pixels.
///
/// Four pixels at a time, 12 source bytes to one 16-byte store. The obvious
/// `as_chunks::<3>` / `as_chunks_mut::<4>` zip is a per-pixel shuffle that LLVM
/// does not vectorise; grouping the writes gives it a 16-byte store per four
/// pixels, which is what the preview's cost is made of.
fn expand_row(dst: &mut [u8], src: &[u8]) {
    let pixels = src.len() / 3;
    let dst = &mut dst[..pixels * 4];
    let mut x = 0;
    while x + 4 <= pixels {
        let s = &src[x * 3..x * 3 + 12];
        let d = &mut dst[x * 4..x * 4 + 16];
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = 255;
        d[4] = s[5];
        d[5] = s[4];
        d[6] = s[3];
        d[7] = 255;
        d[8] = s[8];
        d[9] = s[7];
        d[10] = s[6];
        d[11] = 255;
        d[12] = s[11];
        d[13] = s[10];
        d[14] = s[9];
        d[15] = 255;
        x += 4;
    }
    while x < pixels {
        let s = &src[x * 3..x * 3 + 3];
        let d = &mut dst[x * 4..x * 4 + 4];
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = 255;
        x += 1;
    }
}

/// `crop_rgb_frame` unless the crop is the whole frame, in which case the
/// caller can keep borrowing the original.
///
/// The shipped fixed-band detector never crops (it is trace-only, so its
/// `top`/`bottom` stay zero), which made the unconditional copy a full-frame
/// duplicate: 6.2 MB of allocation and a memcpy per push on 1080p.
pub(super) fn crop_rgb_frame_if_needed(
    frame: &RgbFrame,
    crop: ComposeCrop,
) -> Result<Option<RgbFrame>, Box<dyn Error>> {
    if crop.x == 0 && crop.y == 0 && crop.width == frame.width && crop.height == frame.height {
        return Ok(None);
    }
    crop_rgb_frame(frame, crop).map(Some)
}

pub(super) fn append_frame_at_position(
    stitched: &mut StitchedFrame,
    previous_rect: ViewportRect,
    frame: &RgbFrame,
    match_info: FrameMatch,
) -> Result<ViewportRect, Box<dyn Error>> {
    append_frame_at_position_with_overlap_mode(
        stitched,
        previous_rect,
        frame,
        match_info,
        OverlapWriteMode::Preserve,
    )
}

pub(super) fn append_frame_at_position_overwriting_overlap_rows(
    stitched: &mut StitchedFrame,
    previous_rect: ViewportRect,
    frame: &RgbFrame,
    match_info: FrameMatch,
    overwrite_frame_y: u32,
    overwrite_rows: u32,
) -> Result<ViewportRect, Box<dyn Error>> {
    append_frame_at_position_with_overlap_mode(
        stitched,
        previous_rect,
        frame,
        match_info,
        OverlapWriteMode::Rows {
            frame_y: overwrite_frame_y,
            rows: overwrite_rows,
        },
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverlapWriteMode {
    Preserve,
    Rows { frame_y: u32, rows: u32 },
}

fn append_frame_at_position_with_overlap_mode(
    stitched: &mut StitchedFrame,
    previous_rect: ViewportRect,
    frame: &RgbFrame,
    match_info: FrameMatch,
    overlap_write_mode: OverlapWriteMode,
) -> Result<ViewportRect, Box<dyn Error>> {
    validate_stitched_frame(stitched)?;
    validate_rgb_frame(frame)?;
    if stitched.width > i32::MAX as u32
        || stitched.height > i32::MAX as u32
        || frame.width > i32::MAX as u32
        || frame.height > i32::MAX as u32
    {
        return Err("frame dimensions exceed supported coordinate range".into());
    }
    let frame_x = previous_rect
        .x
        .checked_add(match_info.delta_x)
        .ok_or("frame x overflow")?;
    let frame_y = previous_rect
        .y
        .checked_add(match_info.delta_y)
        .ok_or("frame y overflow")?;
    let min_x = 0.min(frame_x);
    let min_y = 0.min(frame_y);
    let max_x = (stitched.width as i32).max(
        frame_x
            .checked_add(frame.width as i32)
            .ok_or("frame max x overflow")?,
    );
    let max_y = (stitched.height as i32).max(
        frame_y
            .checked_add(frame.height as i32)
            .ok_or("frame max y overflow")?,
    );
    let output_width = u32::try_from(max_x - min_x)?;
    let output_height = u32::try_from(max_y - min_y)?;
    let output_stride = output_width
        .checked_mul(3)
        .ok_or("stitched stride overflow")?;

    let stitched_dst_x = (-min_x) as u32;
    let stitched_dst_y = (-min_y) as u32;
    let frame_dst_x = (frame_x - min_x) as u32;
    let frame_dst_y = (frame_y - min_y) as u32;
    // Fast path for the overwhelmingly common frame: a pure vertical scroll,
    // where the canvas keeps its width and x offset and the frame is full
    // width. Coverage then only moves vertically, so it is copied instead of
    // rebuilt row by row (the general path below costs ~0.1 ms per accepted
    // frame on an 8 500-row canvas).
    let vertical_only = !stitched.row_coverage.is_empty()
        && stitched_dst_x == 0
        && output_width == stitched.width
        && frame_dst_x == 0
        && frame.width == output_width;
    let mut row_coverage: Vec<RowCoverage> = if vertical_only {
        let mut coverage = vec![RowCoverage::Empty; output_height as usize];
        let dst = stitched_dst_y as usize;
        let rows = (stitched.height as usize).min(output_height as usize - dst);
        coverage[dst..dst + rows].clone_from_slice(&stitched.row_coverage[..rows]);
        let frame_lo = frame_dst_y as usize;
        let frame_hi = (frame_dst_y as usize + frame.height as usize).min(output_height as usize);
        for row in coverage.iter_mut().take(frame_hi).skip(frame_lo) {
            *row = RowCoverage::Full;
        }
        coverage
    } else {
        vec![RowCoverage::Empty; output_height as usize]
    };
    let mut spans: Vec<(u32, u32)> = Vec::with_capacity(4);
    #[allow(clippy::needless_range_loop)] // `row` is also the canvas row
    for row in 0..output_height as usize {
        if vertical_only {
            break;
        }

        spans.clear();
        // The old row index, not the new one: the canvas may have moved down
        // (prepend) or right (selection moved left) as well as grown.
        let old_row = row.checked_sub(stitched_dst_y as usize);
        match old_row.and_then(|old| stitched.row_coverage.get(old)) {
            Some(existing) => existing.push_into(
                &mut spans,
                stitched_dst_x,
                stitched.width,
                output_width,
            ),
            None if stitched.row_coverage.is_empty() => {
                // Empty map: the old canvas was rectangular, so every row it
                // held was fully covered.
                if old_row.is_some_and(|old| old < stitched.height as usize) {
                    merge_interval(
                        &mut spans,
                        stitched_dst_x.min(output_width),
                        stitched_dst_x.saturating_add(stitched.width).min(output_width),
                    );
                }
            }
            None => {}
        }
        // The frame's own extent on this row.
        if row >= frame_dst_y as usize && row < frame_dst_y as usize + frame.height as usize {
            let frame_end = frame_dst_x.saturating_add(frame.width).min(output_width);
            merge_interval(&mut spans, frame_dst_x, frame_end);
        }
        row_coverage[row] = RowCoverage::from_spans(&spans, output_width);
    }

    // The canvas now grows in place instead of being rebuilt.
    //
    // Growing *downward* appends bands; growing *upward* relabels the whole
    // grid by `stitched_dst_y` rows, which moves band headers rather than
    // pixels. A width change is the one case that cannot be done in place: the
    // row length changes, so every band is re-cut — and that is rare (a
    // horizontal step or a selection-box width edit), not the per-frame cost it
    // used to be.
    if output_width == stitched.width {
        if stitched_dst_y > 0 {
            stitched.store.relabel(stitched_dst_y as i32);
        }
        stitched.store.ensure_top(0);
        stitched.store.ensure_bottom(output_height as i32);
    } else {
        // A wider frame is a wider working set: the store's budget was decided
        // from the first frame, and packing a 4x wider canvas against it costs
        // more than the memory it saves (measured on `real-5-4k`).
        stitched.store.raise_budget_for(frame.width, frame.height);
        reflow_store(
            stitched,
            output_width,
            output_stride,
            output_height,
            stitched_dst_x,
            stitched_dst_y,
        );
    }

    // The frame's own rows, row by row, written only where the canvas has no
    // pixels yet — or over the proven-overlap rows of a recovery.
    let overlap_rect = intersect_rects(
        stitched_dst_x,
        stitched_dst_y,
        stitched.width,
        stitched.height,
        frame_dst_x,
        frame_dst_y,
        frame.width,
        frame.height,
    );
    let mut covered: Vec<(u32, u32)> = Vec::with_capacity(4);
    let mut targets: Vec<(u32, u32)> = Vec::with_capacity(4);
    for y in 0..frame.height {
        let dst_y = frame_dst_y + y;
        // Two independent reasons to write a span of this row, and a recovery
        // frame can need both at once: the canvas has no pixels there yet, or
        // the frame proved the pixels it has are stale.
        covered.clear();
        let old_row = dst_y.checked_sub(stitched_dst_y);
        match old_row.and_then(|row| stitched.row_coverage.get(row as usize)) {
            Some(existing) => existing.push_into(
                &mut covered,
                stitched_dst_x,
                stitched.width,
                output_width,
            ),
            None if stitched.row_coverage.is_empty() => {
                // Empty map: the old canvas was rectangular, so every row it
                // held was fully covered.
                if old_row.is_some_and(|row| row < stitched.height) {
                    merge_interval(
                        &mut covered,
                        stitched_dst_x.min(output_width),
                        stitched_dst_x
                            .saturating_add(stitched.width)
                            .min(output_width),
                    );
                }
            }
            None => {}
        }
        // Preserve captured pixels, not the entire canvas bounding box.
        // Widening after a narrow scroll must fill previously transparent
        // strips even though they lie inside that bounding box, and the frame
        // is written only where the canvas has no pixels yet — which on a
        // ragged canvas is a *set* of strips per row, not one.
        let frame_end = frame_dst_x + frame.width;
        targets.clear();
        for (start, end) in uncovered_spans(frame_dst_x, frame_end, &covered) {
            if start < end {
                targets.push((start, end));
            }
        }
        if let OverlapWriteMode::Rows { frame_y, rows } = overlap_write_mode {
            // A recovery also rewrites the rows whose content it proved stale,
            // inside the overlap it validated.
            if y >= frame_y && y < frame_y.saturating_add(rows) {
                if let Some((x0, y0, x1, y1)) = overlap_rect {
                    if dst_y >= y0 && dst_y < y1 {
                        let start = frame_dst_x.max(x0);
                        let end = frame_end.min(x1);
                        if start < end {
                            merge_interval(&mut targets, start, end);
                        }
                    }
                }
            }
        }
        if targets.is_empty() {
            continue;
        }
        stitched
            .store
            .write_spans(dst_y as i32, &targets, &frame.data, frame.stride, frame_dst_x, y);
    }

    stitched.width = output_width;
    stitched.height = output_height;
    stitched.stride = output_stride;
    stitched.row_coverage = row_coverage;
    stitched.current_origin_x = frame_x - min_x;
    stitched.current_origin_y = frame_y - min_y;
    stitched.anchor_origin_x -= min_x;
    stitched.anchor_origin_y -= min_y;
    Ok(ViewportRect {
        x: frame_x - min_x,
        y: frame_y - min_y,
        width: frame.width,
        height: frame.height,
    })
}

/// Re-cuts every band for a canvas whose *width* changed.
///
/// The only case the store cannot absorb in place: a tile is a run of rows at a
/// fixed row length, so a new width means new tiles. It happens on a horizontal
/// step and on a selection-box width edit, not on the vertical scrolls that
/// make up almost all of a long capture.
fn reflow_store(
    stitched: &mut StitchedFrame,
    width: u32,
    stride: u32,
    height: u32,
    dst_x: u32,
    dst_y: u32,
) {
    let old_width = stitched.width;
    let old_height = stitched.height;
    let mut rows: Vec<Vec<u8>> = Vec::with_capacity(old_height as usize);
    let mut row = vec![0u8; old_width as usize * 3];
    for y in 0..old_height as i32 {
        if stitched.store.row_into(0, y, &mut row) {
            rows.push(row.clone());
        } else {
            rows.push(Vec::new());
        }
    }
    let origin = stitched.store.origin_row() + dst_y as i32;
    let store = &mut stitched.store;
    store.rebuild(width, stride, origin);
    store.ensure_top(0);
    store.ensure_bottom(height as i32);
    for (y, bytes) in rows.iter().enumerate() {
        if bytes.is_empty() {
            continue;
        }
        // `src_x` is the canvas column the copy's own column 0 lands in: the
        // canvas may have grown leftward, so the old rows start at `dst_x`, not
        // at 0.
        store.write_spans(
            y as i32 + dst_y as i32,
            &[(dst_x, dst_x + old_width)],
            bytes,
            old_width * 3,
            dst_x,
            0,
        );
    }
}

pub(super) fn translate_viewport_rect(
    rect: ViewportRect,
    match_info: FrameMatch,
) -> Result<Option<ViewportRect>, Box<dyn Error>> {
    let x = rect
        .x
        .checked_add(match_info.delta_x)
        .ok_or("viewport x overflow")?;
    let y = rect
        .y
        .checked_add(match_info.delta_y)
        .ok_or("viewport y overflow")?;
    Ok(Some(ViewportRect {
        x,
        y,
        width: rect.width,
        height: rect.height,
    }))
}

pub(super) fn viewport_rect_within_stitched(
    stitched: &StitchedFrame,
    rect: ViewportRect,
) -> Result<bool, Box<dyn Error>> {
    let right = rect
        .x
        .checked_add(i32::try_from(rect.width)?)
        .ok_or("viewport right overflow")?;
    let bottom = rect
        .y
        .checked_add(i32::try_from(rect.height)?)
        .ok_or("viewport bottom overflow")?;
    Ok(rect.x >= 0
        && rect.y >= 0
        && right <= i32::try_from(stitched.width)?
        && bottom <= i32::try_from(stitched.height)?)
}

/// Whether every pixel of `rect` has already been captured, not merely whether
/// the rect fits inside the canvas bounding box.
///
/// The two are the same only for a rectangular canvas. A ragged one — after a
/// selection resize or move — has never-captured regions *inside* its bounding
/// box: the leg of an L, the space between the legs of an arch. Treating those
/// as captured makes the caller skip the append, so the frame that would fill
/// them is dropped while still being reported as accepted, and every later
/// frame then fails the colour check because the canvas there is still empty.
pub(super) fn viewport_rect_covered_by_stitched(
    stitched: &StitchedFrame,
    rect: ViewportRect,
) -> Result<bool, Box<dyn Error>> {
    if !viewport_rect_within_stitched(stitched, rect)? {
        return Ok(false);
    }
    if stitched.row_coverage.is_empty() {
        // An empty coverage map means every row is fully covered.
        return Ok(true);
    }
    let x = u32::try_from(rect.x)?;
    let right = x + rect.width;
    let first_row = u32::try_from(rect.y)?;
    for row in first_row..first_row + rect.height {
        match stitched.row_coverage.get(row as usize) {
            Some(coverage) if coverage.covers(x, right) => {}
            Some(_) => return Ok(false),
            // No per-row map: rectangular canvas, every row covered.
            None if stitched.row_coverage.is_empty() => {}
            None => return Ok(false),
        }
    }
    Ok(true)
}

pub(super) fn canvas_overlap_rect(
    stitched: &StitchedFrame,
    frame: &(impl RgbSource + ?Sized),
    frame_x: i32,
    frame_y: i32,
) -> Option<(u32, u32, u32, u32)> {
    let frame_right = frame_x.checked_add(frame.width() as i32)?;
    let frame_bottom = frame_y.checked_add(frame.height() as i32)?;
    let x0 = 0.max(frame_x);
    let y0 = 0.max(frame_y);
    let x1 = (stitched.width as i32).min(frame_right);
    let y1 = (stitched.height as i32).min(frame_bottom);
    (x0 < x1 && y0 < y1).then_some((
        u32::try_from(x0).ok()?,
        u32::try_from(y0).ok()?,
        u32::try_from(x1).ok()?,
        u32::try_from(y1).ok()?,
    ))
}

#[allow(clippy::too_many_arguments)]
fn intersect_rects(
    ax: u32,
    ay: u32,
    aw: u32,
    ah: u32,
    bx: u32,
    by: u32,
    bw: u32,
    bh: u32,
) -> Option<(u32, u32, u32, u32)> {
    let x0 = ax.max(bx);
    let y0 = ay.max(by);
    let x1 = ax.checked_add(aw)?.min(bx.checked_add(bw)?);
    let y1 = ay.checked_add(ah)?.min(by.checked_add(bh)?);
    (x0 < x1 && y0 < y1).then_some((x0, y0, x1, y1))
}

pub(super) fn validate_stitched_frame(frame: &StitchedFrame) -> Result<(), Box<dyn Error>> {
    if frame.width == 0 || frame.height == 0 || frame.stride < frame.width.saturating_mul(3) {
        return Err("invalid stitched frame geometry".into());
    }
    if frame.store.width() != frame.width || frame.store.stride() != frame.stride {
        return Err("stitched canvas store does not match the frame geometry".into());
    }
    // The store's grid is cut in whole bands and only ever grows, so it may
    // legitimately extend past the frame's height; it must never fall short of
    // row 0. The rows *below* the height are simply never written, which is what
    // `is_written` reports.
    if frame.store.grid_end_row() < frame.height as i32 {
        return Err("stitched canvas store is shorter than the frame".into());
    }
    Ok(())
}

/// A store holding one frame, which is what a fresh canvas is.
fn first_frame_store(frame: &RgbFrame) -> CanvasStore {
    let frame_bytes = frame.stride as usize * frame.height as usize;
    let mut store = CanvasStore::new(
        frame.width,
        frame.width * 3,
        0,
        CanvasStore::default_budget(frame_bytes),
    );
    store.ensure_bottom(frame.height as i32);
    let spans = [(0u32, frame.width)];
    for y in 0..frame.height {
        store.write_spans(y as i32, &spans, &frame.data, frame.stride, 0, y);
    }
    store
}

#[cfg(test)]
mod tests {
    use super::{
        convert_window_parallel, convert_window_row, convert_window_serial,
        convert_window_with_threads, expand_row, CanvasWindow, RowCoverage, StitchedFrame,
    };
    use crate::stitch::RgbFrame;

    fn test_frame(width: u32, height: u32) -> RgbFrame {
        let stride = width * 3;
        let mut data = vec![0u8; (stride * height) as usize];
        for y in 0..height {
            for x in 0..width {
                let offset = (y * stride + x * 3) as usize;
                data[offset] = (x * 7 + y * 3) as u8;
                data[offset + 1] = (x * 5 + y * 11) as u8;
                data[offset + 2] = (x * 13 + y * 2) as u8;
            }
        }
        RgbFrame { width, height, stride, data }
    }

    /// The preview's expansion is written four pixels at a time for speed. It
    /// must produce exactly the ARGB8888 the per-pixel form did, including for
    /// widths that are not a multiple of four.
    /// The window conversion splits its rows across helpers when the window is
    /// large; a split row range must produce exactly the serial pixels, for
    /// full rows, ragged rows and rows the capture never wrote.
    #[test]
    fn split_window_conversion_matches_the_serial_pixels() {
        let width = 640;
        let height = 900;
        let mut frame = StitchedFrame::from_first_frame(&test_frame(width, height));
        let window = CanvasWindow { x: 7, y: 9, width: width - 11, height: 801 };
        let stride = window.width as usize * 4;
        let len = stride * window.height as usize + 32;
        for opaque in [true, false] {
            if !opaque {
                // Leave the calling thread's rows opaque; holes in helper
                // chunks still have to make the entire converted window ragged.
                frame.row_coverage[411] = RowCoverage::from_spans(&[(0, 300)], width);
                frame.row_coverage[809] = RowCoverage::Empty;
            }
            let mut serial = vec![123; len];
            assert_eq!(convert_window_serial(&frame, &window, &mut serial, stride), opaque);
            for threads in [2, 4] {
                let mut split = vec![123; len];
                let split_opaque = convert_window_with_threads(
                    &frame, &window, &mut split, stride, threads,
                );
                assert_eq!(split_opaque, Some(opaque), "{threads} threads");
                assert_eq!(serial, split, "{threads} threads");
            }
        }

        // A small window stays serial: the spawn would cost more than the rows.
        let small = CanvasWindow { x: 0, y: 0, width: 100, height: 100 };
        assert!(convert_window_parallel(
            &frame,
            &small,
            &mut vec![0u8; 100 * 4 * 100],
            400
        )
        .is_none());
    }

    #[test]
    fn window_row_matches_the_per_pixel_conversion() {
        let window = CanvasWindow { x: 4, y: 0, width: 14, height: 1 };
        let row = test_frame(24, 1).data;
        let ragged = RowCoverage::Spans(vec![(0, 2), (3, 9), (11, 16), (17, 21), (23, 24)]);
        let outside = RowCoverage::Spans(vec![(0, 4), (18, 24)]);
        let covers_window = RowCoverage::Spans(vec![(3, 20)]);
        let width = window.width as usize;
        let full_row = Some(row.as_slice());
        let mut dst = vec![123; width * 4 + 8];

        for (case, source, coverage) in [
            ("implicit full", full_row, None),
            ("disjoint spans", full_row, Some(&ragged)),
            ("span covers window", full_row, Some(&covers_window)),
            ("short ragged row", Some(&row[..14 * 3 + 2]), Some(&ragged)),
            ("row ends before window", Some(&row[..3 * 3]), Some(&ragged)),
            ("spans outside window", full_row, Some(&outside)),
            ("explicit full", full_row, Some(&RowCoverage::Full)),
            ("empty coverage", full_row, Some(&RowCoverage::Empty)),
            ("missing row", None, Some(&ragged)),
        ] {
            dst.fill(123);
            let mut expected = vec![0; width * 4];
            for (column, pixel) in expected.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let x = window.x as usize + column;
                if coverage.is_none_or(|coverage| coverage.contains(x as u32)) {
                    if let Some(rgb) = source.and_then(|row| row.get(x * 3..x * 3 + 3)) {
                        pixel.copy_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
                    }
                }
            }
            let opaque = expected.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 255);
            assert_eq!(
                convert_window_row(&mut dst[..width * 4], source, &window, coverage),
                opaque,
                "{case}"
            );
            assert_eq!(&dst[..width * 4], expected.as_slice(), "{case}");
            assert_eq!(&dst[width * 4..], &[123; 8], "{case}");
        }
    }

    #[test]
    fn short_fully_covered_window_row_is_transparent() {
        let window = CanvasWindow { x: 2, y: 0, width: 4, height: 1 };
        let row = [42; 17];
        let covers_window = RowCoverage::Spans(vec![(1, 6)]);
        for coverage in [None, Some(&RowCoverage::Full), Some(&covers_window)] {
            let mut dst = [123; 16];
            assert!(!convert_window_row(&mut dst, Some(&row), &window, coverage));
            assert_eq!(dst, [0; 16]);
        }
    }

    #[test]
    fn expand_row_matches_the_per_pixel_conversion() {
        for width in [1usize, 2, 3, 4, 5, 7, 8, 9, 16, 3839] {
            let src: Vec<u8> = (0..width * 3).map(|i| (i * 37 % 251) as u8).collect();
            let mut dst = vec![0u8; width * 4];
            expand_row(&mut dst, &src);
            for x in 0..width {
                assert_eq!(
                    &dst[x * 4..x * 4 + 4],
                    &[src[x * 3 + 2], src[x * 3 + 1], src[x * 3], 255],
                    "width {width}, pixel {x}"
                );
            }
        }
    }
}

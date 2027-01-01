//! Snapshot construction shared by the live long capture and `stitch-bench`.

use std::error::Error;

use crate::geometry::LogicalRect;
use crate::stitch::{image_from_stitched_window_reusing, FrameScreenOffset, StitchedFrame};
use crate::wayland::selection::{LivePaint, LongPreviewSnapshot};

pub(super) fn snapshot(
    canvas: &StitchedFrame,
    width: u32,
    height: u32,
    viewport: LogicalRect,
    output: LogicalRect,
    recycled: Vec<u8>,
) -> Result<LongPreviewSnapshot, Box<dyn Error>> {
    let window = super::preview_window(
        canvas,
        canvas.current_origin_x,
        canvas.current_origin_y,
        width,
        height,
        viewport,
        output,
    );
    let rendered = image_from_stitched_window_reusing(canvas, window, recycled)?;
    Ok(LongPreviewSnapshot {
        image: rendered.image,
        opaque: rendered.opaque,
        current_origin_x: canvas.current_origin_x - window.x,
        current_origin_y: canvas.current_origin_y - window.y,
        viewport_rect: viewport,
        capture_width: width.max(1),
        capture_height: height.max(1),
    })
}

/// A 1:1 output model for offline measurements. Keep the displayed snapshot
/// alive while producing its replacement, just as `SelectionSession` does.
#[derive(Default)]
pub struct BenchmarkPreview {
    displayed: Option<LongPreviewSnapshot>,
    spare: Vec<u8>,
    overlay: Option<ReplayOverlay>,
}

struct ReplayOverlay {
    output: LogicalRect,
    offset: FrameScreenOffset,
    buffers: [(LivePaint, Vec<u8>); 2],
    next: usize,
}

impl BenchmarkPreview {
    pub fn new(
        output: Option<(u32, u32)>,
        frames: &[(FrameScreenOffset, u32, u32)],
    ) -> Result<Self, Box<dyn Error>> {
        let Some((width, height)) = output else {
            return Ok(Self::default());
        };
        let output = LogicalRect {
            x: 0,
            y: 0,
            width: width.try_into()?,
            height: height.try_into()?,
        };
        if output.is_empty() || frames.is_empty() {
            return Err("empty overlay or frame list".into());
        }
        let mut right = 0;
        let mut bottom = 0;
        for &(origin, w, h) in frames {
            let x = i64::from(origin.x) + i64::from(w);
            let y = i64::from(origin.y) + i64::from(h);
            if origin.x < 0 || origin.y < 0 || x > i64::from(width) || y > i64::from(height) {
                return Err("capture exceeds --overlay dimensions; use output pixels".into());
            }
            right = right.max(x as i32);
            bottom = bottom.max(y as i32);
        }
        // Synthetic inputs have no location. Center them so both scroll
        // directions have room to draw. Keep nonzero recorded offsets intact.
        let mut offset = FrameScreenOffset::default();
        if frames.iter().all(|&(pos, _, _)| pos == offset) {
            offset.x = (output.width - right) / 2;
            offset.y = (output.height - bottom) / 2;
        }
        let bytes = usize::try_from(output.area())?
            .checked_mul(4)
            .ok_or("overlay size overflow")?;
        let mut buffers: [(LivePaint, Vec<u8>); 2] = Default::default();
        for (_, pixels) in &mut buffers {
            pixels.try_reserve_exact(bytes)?;
            pixels.resize(bytes, 0);
        }
        Ok(Self {
            overlay: Some(ReplayOverlay {
                output,
                offset,
                buffers,
                next: 0,
            }),
            ..Self::default()
        })
    }

    pub fn update(
        &mut self,
        canvas: &StitchedFrame,
        offset: FrameScreenOffset,
        width: u32,
        height: u32,
    ) -> Result<(), Box<dyn Error>> {
        let mut viewport = LogicalRect {
            x: 0,
            y: 0,
            width: width.try_into()?,
            height: height.try_into()?,
        };
        let output = match &self.overlay {
            Some(overlay) => {
                viewport.x = offset.x + overlay.offset.x;
                viewport.y = offset.y + overlay.offset.y;
                overlay.output
            }
            None => viewport,
        };
        let next = snapshot(
            canvas,
            width,
            height,
            viewport,
            output,
            std::mem::take(&mut self.spare),
        )?;
        if let Some(old) = self.displayed.replace(next) {
            self.spare = old.image.data;
        }
        Ok(())
    }

    pub fn draw(&mut self, warning: bool) {
        if let (Some(overlay), Some(preview)) = (&mut self.overlay, &self.displayed) {
            let (state, data) = &mut overlay.buffers[overlay.next];
            state.replay(data, overlay.output, preview, warning);
            overlay.next ^= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stitch::RgbFrame;

    #[test]
    fn horizontal_scroll_paints_the_exposed_margin_and_recycles_displaced_snapshots() {
        let mut canvas = StitchedFrame::from_first_frame(&RgbFrame {
            width: 120,
            height: 80,
            stride: 360,
            data: vec![64; 120 * 80 * 3],
        });
        canvas.current_origin_x = 40;
        let pos = FrameScreenOffset::default();
        let mut replay = BenchmarkPreview::new(Some((120, 80)), &[(pos, 40, 80)]).unwrap();
        replay.update(&canvas, pos, 40, 80).unwrap();
        let first = replay.displayed.as_ref().unwrap();
        assert_eq!((first.image.width, first.current_origin_x), (120, 40));
        let ptr = first.image.data.as_ptr();
        replay.draw(false);
        let pixels = &replay.overlay.as_ref().unwrap().buffers[0].1;
        assert_eq!(&pixels[..4], &[64, 64, 64, 255]);
        assert_eq!(&pixels[60 * 4..61 * 4], &[0; 4]);
        assert_eq!(&pixels[38 * 4..39 * 4], &[255; 4]);
        replay.draw(true);
        let pixels = &replay.overlay.as_ref().unwrap().buffers[1].1;
        assert_eq!(&pixels[38 * 4..39 * 4], &[128, 128, 255, 255]);
        assert_eq!(&pixels[..4], &[64, 64, 64, 255]);
        replay.update(&canvas, pos, 40, 80).unwrap();
        assert_eq!(replay.spare.as_ptr(), ptr);
        replay.update(&canvas, pos, 40, 80).unwrap();
        assert_eq!(replay.displayed.unwrap().image.data.as_ptr(), ptr);
    }

    #[test]
    fn overlay_validates_every_recorded_placement() {
        let frames = [
            (FrameScreenOffset { x: 10, y: 20 }, 10, 10),
            (FrameScreenOffset { x: 11, y: 20 }, 10, 10),
        ];
        assert!(BenchmarkPreview::new(Some((20, 30)), &frames).is_err());
        let replay = BenchmarkPreview::new(Some((50, 30)), &frames).unwrap();
        assert_eq!(replay.overlay.unwrap().offset, FrameScreenOffset::default());
    }
}

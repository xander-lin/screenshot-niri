//! wlr-screencopy uses output-local logical coordinates for the request but
//! returns pixels in native mode orientation. Normalize once, before any crop,
//! cursor comparison, frame offset calculation or stitching.

use super::{BufferSpec, Cow, Image, Transform};

pub(crate) fn swaps_axes(transform: Transform) -> bool {
    matches!(
        transform,
        Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270
    )
}

/// `YInvert` describes raw row order, so it acts on the source Y axis even
/// when the output transform will turn that axis into desktop X. Combining
/// the two reflections also handles a flipped output with inverted storage.
pub(super) fn normalize(
    spec: BufferSpec,
    source: Cow<'_, [u8]>,
    transform: Transform,
    y_inverted: bool,
) -> Image {
    let reverse_x = matches!(
        transform,
        Transform::_180 | Transform::_270 | Transform::Flipped | Transform::Flipped270
    );
    let reverse_y = y_inverted
        ^ matches!(
            transform,
            Transform::_90 | Transform::_180 | Transform::Flipped180 | Transform::Flipped270
        );
    if swaps_axes(transform) {
        return transpose(spec, &source, reverse_x, reverse_y);
    }

    // File reads already own the allocation. A persistent session borrows its
    // mapping, so copy the rows directly into their destination order.
    let stride = spec.stride as usize;
    let mut data = match (source, reverse_y) {
        (bytes, false) => bytes.into_owned(),
        (Cow::Borrowed(bytes), true) => {
            let mut data = Vec::with_capacity(bytes.len());
            for row in bytes.rchunks_exact(stride) {
                data.extend_from_slice(row);
            }
            data
        }
        (Cow::Owned(mut bytes), true) => {
            let (top, bottom) = bytes.split_at_mut(spec.height as usize / 2 * stride);
            for (a, b) in top
                .chunks_exact_mut(stride)
                .zip(bottom.rchunks_exact_mut(stride))
            {
                a.swap_with_slice(b);
            }
            bytes
        }
    };
    if reverse_x {
        for row in data.chunks_exact_mut(stride) {
            row[..spec.width as usize * 4]
                .as_chunks_mut::<4>()
                .0
                .reverse();
        }
    }
    spec.into_image(data)
}

fn transpose(spec: BufferSpec, src: &[u8], reverse_x: bool, reverse_y: bool) -> Image {
    let (w, h) = (spec.width as usize, spec.height as usize);
    let stride = spec.stride as usize;
    // The parent has checked the raw SHM size (including padding) fits i32.
    // A tightly packed transposed image can only be smaller or equal in size.
    let mut data = vec![0; w * h * 4];
    // Keep a small band of destination rows hot while traversing source rows.
    const BAND: usize = 32;
    for x0 in (0..w).step_by(BAND) {
        let x1 = (x0 + BAND).min(w);
        for (y, row) in src.chunks_exact(stride).enumerate() {
            let dx = if reverse_y { h - 1 - y } else { y };
            for (i, pixel) in row[x0 * 4..x1 * 4].as_chunks::<4>().0.iter().enumerate() {
                let x = x0 + i;
                let dy = if reverse_x { w - 1 - x } else { x };
                let at = (dy * h + dx) * 4;
                data[at..at + 4].copy_from_slice(pixel);
            }
        }
    }
    Image {
        width: spec.height,
        height: spec.width,
        stride: spec.height * 4,
        format: spec.format,
        data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wayland::screencopy::read_shm_image;
    use std::io::Write;
    use wayland_client::protocol::wl_shm::Format;

    #[test]
    fn frozen_and_mapped_frames_match_all_output_transforms_and_row_orders() {
        use Transform::*;
        // Three distinct pixels per row, plus non-pixel-aligned padding.
        // The table is the expected desktop raster for the native image 123/456.
        for (transform, width, expected) in [
            (Normal, 3, [1, 2, 3, 4, 5, 6]),
            (_90, 2, [4, 1, 5, 2, 6, 3]),
            (_180, 3, [6, 5, 4, 3, 2, 1]),
            (_270, 2, [3, 6, 2, 5, 1, 4]),
            (Flipped, 3, [3, 2, 1, 6, 5, 4]),
            (Flipped90, 2, [1, 4, 2, 5, 3, 6]),
            (Flipped180, 3, [4, 5, 6, 1, 2, 3]),
            (Flipped270, 2, [6, 3, 5, 2, 4, 1]),
        ] {
            let pixel = |id: u8| [id, id + 10, id + 20, 200 - id];
            for inverted in [false, true] {
                let mut bytes = Vec::new();
                for start in if inverted { [4, 1] } else { [1, 4] } {
                    bytes.extend((start..start + 3).flat_map(pixel));
                    bytes.extend([254, 253]);
                }
                let mut file = tempfile::tempfile().unwrap();
                file.write_all(&bytes).unwrap();
                for format in [Format::Argb8888, Format::Xrgb8888] {
                    let spec = BufferSpec {
                        width: 3,
                        height: 2,
                        stride: 14,
                        format,
                    };
                    let frozen =
                        read_shm_image(&file, spec, bytes.len(), transform, inverted).unwrap();
                    let live = normalize(spec, Cow::Borrowed(&bytes), transform, inverted);
                    for image in [frozen, live] {
                        assert_eq!(
                            (image.width, image.height, image.format),
                            (width, 6 / width, format)
                        );
                        let visible: Vec<_> = image
                            .data
                            .chunks_exact(image.stride as usize)
                            .flat_map(|row| &row[..width as usize * 4])
                            .copied()
                            .collect();
                        assert_eq!(
                            visible,
                            expected.map(pixel).as_flattened(),
                            "{transform:?}, YInvert={inverted}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn cross_band_rotation_round_trips_odd_sizes() {
        let spec = BufferSpec {
            width: 67,
            height: 35,
            stride: 268,
            format: Format::Argb8888,
        };
        let original: Vec<u8> = (0..spec.height * spec.stride)
            .map(|v| (v % 251) as u8)
            .collect();
        let rotated = normalize(spec, Cow::Borrowed(&original), Transform::_90, false);
        let rotated_spec = BufferSpec {
            width: rotated.width,
            height: rotated.height,
            stride: rotated.stride,
            format: rotated.format,
        };
        let restored = normalize(
            rotated_spec,
            Cow::Owned(rotated.data),
            Transform::_270,
            false,
        );
        assert_eq!(restored.data, original);
    }
}

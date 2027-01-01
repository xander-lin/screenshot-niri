use std::collections::HashMap;
use std::error::Error;
use std::fs;
#[cfg(any(test, feature = "window-ipc-capture"))]
use std::io::BufReader;
use std::path::Path;

use wayland_client::protocol::wl_shm::Format;

use crate::wayland::screencopy::{CapturedOutput, CaptureOutputRegion, Region};

#[derive(Debug, Clone)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: Format,
    /// Pixel bytes.
    ///
    /// May be *longer* than `stride * height`: the preview path recycles a
    /// buffer across frames, and the allocation is a high-water mark so a
    /// window that shrinks does not have to reallocate. Readers must bound
    /// themselves by `stride * height`, which is what every one of them
    /// already does; nothing may assume the two lengths are equal.
    pub data: Vec<u8>,
}

pub fn write_png(path: &Path, image: &Image) -> Result<(), Box<dyn Error>> {
    write_png_rgba(path, image.width, image.height, &to_rgba(image)?)
}

pub(crate) fn write_png_owned(path: &Path, image: Image) -> Result<(), Box<dyn Error>> {
    let (width, height) = (image.width, image.height);
    write_png_rgba(path, width, height, &into_rgba(image)?)
}

fn write_png_rgba(path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<(), Box<dyn Error>> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    // Write to a sibling temp file and rename into place: the final path must
    // never hold a partial PNG. The clipboard provider is armed while the
    // encode may still be running (see app.rs), and a paste inside that
    // window has to fail cleanly on a missing file instead of reading a
    // half-written image. Writing through `&File` (no BufWriter) keeps write
    // errors on the `?` path — a buffered writer would flush its remainder
    // silently on drop.
    let temp = tempfile::NamedTempFile::new_in(dir)?;
    let mut encoder = png::Encoder::new(temp.as_file(), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    // The pair `capture-frames` measured at 27 ms per 4K frame against 84 ms
    // for the encoder's default profile. The encode runs on a background
    // thread after the UI has closed; this keeps even that exit tail short
    // for multi-screen composites.
    encoder.set_compression(png::Compression::Fast);
    encoder.set_filter(png::Filter::Sub);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(rgba)?;
    writer.finish()?;
    temp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Niri's native window screenshots are RGBA8. Keep the alpha channel, including
/// transparent corners, when converting to the app's BGRA layout.
#[cfg(any(test, feature = "window-ipc-capture"))]
pub(crate) fn read_rgba_png(path: &Path) -> Result<Image, Box<dyn Error>> {
    let decoder = png::Decoder::new(BufReader::new(fs::File::open(path)?));
    let mut reader = decoder.read_info()?;
    let mut data = vec![0; reader.output_buffer_size().ok_or("invalid window PNG size")?];
    let info = reader.next_frame(&mut data)?;
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return Err("niri window PNG is not RGBA8".into());
    }
    data.truncate(info.buffer_size());
    for pixel in data.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Ok(Image {
        width: info.width,
        height: info.height,
        stride: info.width.checked_mul(4).ok_or("window image stride overflow")?,
        format: Format::Argb8888,
        data,
    })
}

#[derive(Debug, PartialEq)]
pub(crate) enum WindowCollage {
    Window(u64),
    Row(Vec<Self>),
    Column(Vec<Self>),
    /// Multi-window layout with body geometry, including layouts on one screen.
    Screens { layout: Box<Self>, pixels: HashMap<u64, WindowPixels> },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WindowPixels {
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// Niri renders its window PNG at this output's fractional scale.
    pub(crate) scale: f64,
}

impl WindowCollage {
    pub(crate) fn ids(&self) -> Vec<u64> {
        match self {
            Self::Window(id) => vec![*id],
            Self::Row(groups) | Self::Column(groups) => groups.iter().flat_map(Self::ids).collect(),
            Self::Screens { layout, .. } => layout.ids(),
        }
    }

    fn place(
        &self,
        images: &mut HashMap<u64, Image>,
        x: u32,
        y: u32,
        positioned: &mut Vec<(Image, u32, u32)>,
    ) -> Result<(u32, u32), Box<dyn Error>> {
        let groups = match self {
            Self::Window(id) => {
                let image = images.remove(id).ok_or("missing window screenshot")?;
                let size = (image.width, image.height);
                positioned.push((image, x, y));
                return Ok(size);
            }
            Self::Row(groups) | Self::Column(groups) => groups,
            Self::Screens { .. } => return Err("a screen layout must be the whole collage".into()),
        };
        let horizontal = matches!(self, Self::Row(_));
        let (mut width, mut height) = (0u32, 0u32);
        for group in groups {
            let (child_x, child_y) = if horizontal {
                (x.checked_add(width).ok_or("window x offset overflow")?, y)
            } else {
                (x, y.checked_add(height).ok_or("window y offset overflow")?)
            };
            let (child_width, child_height) = group.place(images, child_x, child_y, positioned)?;
            if horizontal {
                width = width.checked_add(child_width).ok_or("window composite width overflow")?;
                height = height.max(child_height);
            } else {
                width = width.max(child_width);
                height = height.checked_add(child_height).ok_or("window composite height overflow")?;
            }
        }
        Ok((width, height))
    }
}

/// Pack captures edge to edge after trimming confirmed shadows. Use the highest
/// selected output density when scales differ; equal scales keep native pixels.
/// A single window keeps its native dimensions.
pub(crate) fn compose_windows(plan: &WindowCollage, mut images: HashMap<u64, Image>) -> Result<Image, Box<dyn Error>> {
    let layout = if let WindowCollage::Screens { layout, pixels } = plan {
        let density = pixels.values().map(|p| p.scale).fold(0.0, f64::max);
        for (id, image) in &mut images {
            let geometry = pixels.get(id).ok_or("missing window geometry")?;
            normalize_window(image, *geometry, density)?;
        }
        layout.as_ref()
    } else { plan };
    let mut positioned = Vec::with_capacity(images.len());
    let (width, height) = layout.place(&mut images, 0, 0, &mut positioned)?;
    if positioned.len() == 1 {
        return Ok(positioned.pop().unwrap().0);
    }
    let mut joined = window_canvas(width, height)?;
    for (frame, dst_x, dst_y) in positioned {
        blit_window(&frame, &mut joined, [dst_x, dst_y])?;
    }
    Ok(joined)
}

fn window_canvas(width: u32, height: u32) -> Result<Image, Box<dyn Error>> {
    if width == 0 || height == 0 {
        return Err("no windows to stitch".into());
    }
    let stride = width.checked_mul(4).ok_or("window composite stride overflow")?;
    let len = (stride as usize).checked_mul(height as usize).ok_or("window composite size overflow")?;
    let mut data = Vec::new();
    data.try_reserve_exact(len)?;
    data.resize(len, 0);
    Ok(Image { width, height, stride, format: Format::Argb8888, data })
}

fn blit_window(frame: &Image, dest: &mut Image, [dst_x, dst_y]: [u32; 2]) -> Result<(), Box<dyn Error>> {
    let region = CaptureOutputRegion {
        output_name: 0,
        region: Region { x: 0, y: 0, width: i32::try_from(frame.width)?, height: i32::try_from(frame.height)? },
        dst_x,
        dst_y,
    };
    blit_image_region(frame, &region, dest)
}

fn normalize_window(image: &mut Image, geometry: WindowPixels, density: f64) -> Result<(), Box<dyn Error>> {
    validate_image(image)?;
    if !geometry.scale.is_finite() || geometry.scale <= 0.0 {
        return Err("invalid niri output scale".into());
    }
    let pixels = |logical: u32, scale: f64| (f64::from(logical) * scale).round() as u32;
    let width = pixels(geometry.width, geometry.scale);
    let height = pixels(geometry.height, geometry.scale);
    trim_window_shadow(image, width, height);
    if density == geometry.scale {
        return Ok(());
    }
    let target = |actual, body, logical| {
        if actual == body {
            pixels(logical, density)
        } else {
            pixels(actual, density / geometry.scale)
        }.max(1)
    };
    let size = [target(image.width, width, geometry.width), target(image.height, height, geometry.height)];
    if size != [image.width, image.height] {
        let mut scaled = window_canvas(size[0], size[1])?;
        resample_window(image, &mut scaled, [0, 0], size);
        *image = scaled;
    }
    Ok(())
}

fn trim_window_shadow(image: &mut Image, width: u32, height: u32) {
    if (image.width, image.height) == (width, height) {
        return;
    }
    let Some([left, top]) = window_body_origin(image, width, height) else {
        return;
    };
    let stride = image.stride as usize;
    let row_bytes = width as usize * 4;
    for y in 0..height as usize {
        let start = (top + y) * stride + left * 4;
        image.data.copy_within(start..start + row_bytes, y * row_bytes);
    }
    image.data.truncate(row_bytes * height as usize);
    image.width = width;
    image.height = height;
    image.stride = width * 4;
}

/// Find the reported body inside the native PNG. An extra area with substantial
/// opacity may be a popup or decoration, so its body origin remains unknown.
fn window_body_origin(image: &Image, width: u32, height: u32) -> Option<[usize; 2]> {
    if image.format != Format::Argb8888 || width == 0 || height == 0
        || width > image.width || height > image.height
    {
        return None;
    }
    if (image.width, image.height) == (width, height) {
        return Some([0, 0]);
    }
    let (w, h, stride) = (image.width as usize, image.height as usize, image.stride as usize);
    let (width, height) = (width as usize, height as usize);
    let peak = image.data.chunks_exact(stride).take(h)
        .flat_map(|row| row.chunks_exact(4).take(w))
        .map(|pixel| pixel[3]).max()?;
    if peak == 0 {
        return None;
    }
    // Locate the extent of sufficiently opaque pixels. Summed alpha can put a
    // shadowed row inside the body when large rounded corners reduce edge alpha.
    let (mut left, mut top, mut right, mut bottom) = (w, h, 0, 0);
    let body_alpha = peak.div_ceil(2);
    for (y, row) in image.data.chunks_exact(stride).take(h).enumerate() {
        for (x, pixel) in row.chunks_exact(4).take(w).enumerate() {
            if pixel[3] >= body_alpha {
                left = left.min(x);
                top = top.min(y);
                right = right.max(x + 1);
                bottom = bottom.max(y + 1);
            }
        }
    }
    // A larger extent could contain a popup. A smaller one leaves the body
    // position ambiguous unless that axis already has the reported size.
    if (w != width && right - left != width) || (h != height && bottom - top != height) {
        return None;
    }
    Some([if w == width { 0 } else { left }, if h == height { 0 } else { top }])
}

pub(crate) fn clip_window_corners(image: &mut Image, geometry: WindowPixels, radii: [f32; 4]) -> Result<(), Box<dyn Error>> {
    use crate::niri_appearance::{fit_radii, rounded_coverage};
    if radii == [0.; 4] {
        return Ok(());
    }
    validate_image(image)?;
    let width = (f64::from(geometry.width) * geometry.scale).round() as u32;
    let height = (f64::from(geometry.height) * geometry.scale).round() as u32;
    // Mask only the body. The PNG bounds stay native until multi-window packing.
    let Some([left, top]) = window_body_origin(image, width, height) else {
        return Ok(());
    };
    let size = [width as f32, height as f32];
    let radii = fit_radii(radii.map(|radius| radius * geometry.scale as f32), size[0], size[1]);
    let reach = radii.into_iter().fold(0., f32::max).ceil() as u32;
    let edges = |length: u32| {
        let start = reach.min(length);
        (0..start).chain(length.saturating_sub(reach).max(start)..length)
    };
    for y in edges(height) {
        for x in edges(width) {
            let alpha = (255. * rounded_coverage([x as f32 + 0.5, y as f32 + 0.5], size, radii)).round() as u8;
            let offset = (top + y as usize) * image.stride as usize + (left + x as usize) * 4 + 3;
            // An app may already have antialiased corners in its own buffer.
            // Intersect the shapes without applying the same mask twice.
            image.data[offset] = image.data[offset].min(alpha);
        }
    }
    Ok(())
}

fn resample_window(source: &Image, dest: &mut Image, origin: [u32; 2], size: [u32; 2]) {
    let samples = |length, original: u32| {
        (0..length).map(move |pixel| {
            let at = ((f64::from(pixel) + 0.5) * f64::from(original) / f64::from(length) - 0.5)
                .clamp(0.0, f64::from(original - 1));
            let first = at as usize;
            ([first, (first + 1).min(original as usize - 1)], at.fract())
        })
    };
    let columns: Vec<_> = samples(size[0], source.width).collect();
    let opaque_format = source.format == Format::Xrgb8888;
    for (y, ([top, bottom], fy)) in samples(size[1], source.height).enumerate() {
        let top = top * source.stride as usize;
        let bottom = bottom * source.stride as usize;
        let row = (origin[1] as usize + y) * dest.stride as usize + origin[0] as usize * 4;
        for (x, &([left, right], fx)) in columns.iter().enumerate() {
            let offsets = [top + left * 4, top + right * 4, bottom + left * 4, bottom + right * 4];
            let weights = [(1.0 - fy) * (1.0 - fx), (1.0 - fy) * fx, fy * (1.0 - fx), fy * fx];
            let mut colour = [0.0; 3];
            let mut alpha = 0.0;
            for (offset, weight) in offsets.into_iter().zip(weights) {
                let pixel = &source.data[offset..offset + 4];
                let contribution = weight * if opaque_format { 255.0 } else { f64::from(pixel[3]) };
                for channel in 0..3 {
                    colour[channel] += f64::from(pixel[channel]) * contribution;
                }
                alpha += contribution;
            }
            if alpha > 0.0 {
                let offset = row + x * 4;
                for channel in 0..3 {
                    dest.data[offset + channel] = (colour[channel] / alpha).round() as u8;
                }
                dest.data[offset + 3] = alpha.round() as u8;
            }
        }
    }
}

pub fn composite_captured_region(
    regions: &[CaptureOutputRegion],
    width: u32,
    height: u32,
    outputs: &[CapturedOutput],
) -> Result<Image, Box<dyn Error>> {
    if width == 0 || height == 0 {
        return Err("composite capture size must be non-zero".into());
    }
    let stride = width.checked_mul(4).ok_or("composite stride overflow")?;
    let mut composite = Image {
        width,
        height,
        stride,
        format: Format::Xrgb8888,
        data: vec![0; stride as usize * height as usize],
    };
    for region in regions {
        let source = outputs
            .iter()
            .find(|output| output.output_name == region.output_name)
            .ok_or("selected output was not captured before selection")?;
        blit_image_region(&source.image, region, &mut composite)?;
    }
    Ok(composite)
}

pub(crate) fn composite_owned_region(
    regions: &[CaptureOutputRegion],
    width: u32,
    height: u32,
    mut outputs: Vec<CapturedOutput>,
) -> Result<Image, Box<dyn Error>> {
    if let ([region], [source]) = (regions, outputs.as_slice()) {
        if region.output_name == source.output_name
            && (region.region.x, region.region.y, region.dst_x, region.dst_y) == (0, 0, 0, 0)
            && u32::try_from(region.region.width).ok() == Some(width)
            && u32::try_from(region.region.height).ok() == Some(height)
            && (source.image.width, source.image.height) == (width, height)
            && matches!(source.image.format, Format::Argb8888 | Format::Xrgb8888)
        {
            let mut image = outputs.pop().unwrap().image;
            validate_image(&image)?;
            // Match the allocated compositor's tight stride and opaque format.
            compact_rows(&mut image);
            image.format = Format::Xrgb8888;
            return Ok(image);
        }
    }
    composite_captured_region(regions, width, height, &outputs)
}

pub fn to_rgba(image: &Image) -> Result<Vec<u8>, Box<dyn Error>> {
    validate_image(image)?;
    if image.format != Format::Argb8888 && image.format != Format::Xrgb8888 {
        return Err(format!("unsupported shm format: {:?}", image.format).into());
    }
    let mut out = vec![0; image.width as usize * image.height as usize * 4];
    for y in 0..image.height as usize {
        let src_row = y * image.stride as usize;
        let dst_row = y * image.width as usize * 4;
        for x in 0..image.width as usize {
            let src = src_row + x * 4;
            let dst = dst_row + x * 4;
            out[dst] = image.data[src + 2];
            out[dst + 1] = image.data[src + 1];
            out[dst + 2] = image.data[src];
            out[dst + 3] = if image.format == Format::Argb8888 { image.data[src + 3] } else { 255 };
        }
    }
    Ok(out)
}

fn into_rgba(mut image: Image) -> Result<Vec<u8>, Box<dyn Error>> {
    validate_image(&image)?;
    compact_rows(&mut image);
    let (pixels, _) = image.data.as_chunks_mut::<4>();
    match image.format {
        Format::Argb8888 => {
            for pixel in pixels {
                pixel.swap(0, 2);
            }
        }
        Format::Xrgb8888 => {
            for pixel in pixels {
                pixel.swap(0, 2);
                pixel[3] = 255;
            }
        }
        format => return Err(format!("unsupported shm format: {format:?}").into()),
    }
    Ok(image.data)
}

/// Remove stride padding and unused trailing bytes without changing allocation.
fn compact_rows(image: &mut Image) {
    let row_bytes = image.width as usize * 4;
    let stride = image.stride as usize;
    let rows = image.height as usize;
    if stride != row_bytes {
        for y in 1..rows {
            let start = y * stride;
            image.data.copy_within(start..start + row_bytes, y * row_bytes);
        }
        image.stride = image.width * 4;
    }
    image.data.truncate(row_bytes * rows);
}

fn blit_image_region(source: &Image, region: &CaptureOutputRegion, dest: &mut Image) -> Result<(), Box<dyn Error>> {
    validate_image(source)?;
    validate_image(dest)?;
    if source.format != Format::Argb8888 && source.format != Format::Xrgb8888 {
        return Err(format!("unsupported source shm format: {:?}", source.format).into());
    }
    let sx = u32::try_from(region.region.x).map_err(|_| "capture region has negative x")?;
    let sy = u32::try_from(region.region.y).map_err(|_| "capture region has negative y")?;
    let width = u32::try_from(region.region.width).map_err(|_| "capture region has negative width")?;
    let height = u32::try_from(region.region.height).map_err(|_| "capture region has negative height")?;
    if sx.checked_add(width).ok_or("source x overflow")? > source.width
        || sy.checked_add(height).ok_or("source y overflow")? > source.height
        || region.dst_x.checked_add(width).ok_or("destination x overflow")? > dest.width
        || region.dst_y.checked_add(height).ok_or("destination y overflow")? > dest.height
    {
        return Err("capture region exceeds image bounds".into());
    }

    for row in 0..height as usize {
        let src = (sy as usize + row) * source.stride as usize + sx as usize * 4;
        let dst = (region.dst_y as usize + row) * dest.stride as usize + region.dst_x as usize * 4;
        let bytes = width as usize * 4;
        dest.data[dst..dst + bytes].copy_from_slice(&source.data[src..src + bytes]);
    }
    Ok(())
}

fn validate_image(image: &Image) -> Result<(), Box<dyn Error>> {
    if image.width == 0 || image.height == 0 || image.width > image.stride / 4 {
        return Err(format!("invalid image geometry {}x{} stride {}", image.width, image.height, image.stride).into());
    }
    let required_len = (image.stride as usize).checked_mul(image.height as usize).ok_or("image size overflow")?;
    if image.data.len() < required_len {
        return Err("image data is shorter than geometry requires".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    #[test]
    fn xrgb8888_to_rgba_sets_alpha_to_255() {
        let image = Image {
            width: 2,
            height: 1,
            stride: 8,
            format: Format::Xrgb8888,
            data: vec![3, 2, 1, 0, 6, 5, 4, 7],
        };

        assert_eq!(to_rgba(&image).unwrap(), vec![1, 2, 3, 255, 4, 5, 6, 255]);
    }

    #[test]
    fn argb8888_to_rgba_preserves_source_alpha() {
        let image = Image { width: 1, height: 1, stride: 4, format: Format::Argb8888, data: vec![30, 20, 10, 40] };

        assert_eq!(to_rgba(&image).unwrap(), vec![10, 20, 30, 40]);
    }

    /// `write_png` uses the fast encode profile (`Compression::Fast` +
    /// `Filter::Sub`); this pins that its output still decodes to exactly the
    /// source pixels — speed settings must never change a byte of content.
    #[test]
    fn written_png_round_trips_pixel_for_pixel() {
        let image = Image {
            width: 5,
            height: 3,
            stride: 20,
            format: Format::Xrgb8888,
            data: (0..15)
                .flat_map(|i| [(i * 7) as u8, (i * 13 + 1) as u8, (i * 29 + 2) as u8, 0])
                .collect(),
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("round-trip.png");

        write_png(&path, &image).unwrap();

        let decoder = png::Decoder::new(std::io::BufReader::new(File::open(&path).unwrap()));
        let mut reader = decoder.read_info().unwrap();
        let mut bytes = vec![0; reader.output_buffer_size().expect("decoder info")];
        let info = reader.next_frame(&mut bytes).unwrap();
        assert_eq!((info.width, info.height), (5, 3));
        assert_eq!(info.color_type, png::ColorType::Rgba);
        assert_eq!(&bytes[..info.buffer_size()], &to_rgba(&image).unwrap());
    }

    #[test]
    fn owned_png_matches_borrowed_png_and_reuses_pixel_storage() {
        let dir = tempfile::tempdir().unwrap();
        let borrowed_path = dir.path().join("borrowed.png");
        let owned_path = dir.path().join("owned.png");
        for format in [Format::Argb8888, Format::Xrgb8888] {
            for stride in [8, 11] {
                let data: Vec<_> = (0..(2 * stride + 5) as u8).collect();
                let image = Image {
                    width: 2,
                    height: 2,
                    stride,
                    format,
                    data: data.clone(),
                };
                let expected = to_rgba(&image).unwrap();
                write_png(&borrowed_path, &image).unwrap();
                assert_eq!(image.data, data);
                write_png_owned(&owned_path, image.clone()).unwrap();
                assert_eq!(fs::read(&owned_path).unwrap(), fs::read(&borrowed_path).unwrap());

                let ptr = image.data.as_ptr();
                let rgba = into_rgba(image).unwrap();
                assert_eq!(rgba.as_ptr(), ptr);
                assert_eq!(rgba, expected);
            }
        }

        let previous_png = fs::read(&owned_path).unwrap();
        let mut invalid = solid_window(2, 2, 77);
        invalid.data.pop();
        assert!(write_png_owned(&owned_path, invalid).is_err());
        assert_eq!(fs::read(&owned_path).unwrap(), previous_png);
        assert!(write_png_owned(dir.path(), solid_window(2, 2, 77)).is_err());
    }

    #[test]
    fn owned_full_screen_composite_reuses_source_and_keeps_opaque_output() {
        let region = CaptureOutputRegion {
            output_name: 5,
            region: Region { x: 0, y: 0, width: 2, height: 2 },
            dst_x: 0,
            dst_y: 0,
        };
        for stride in [8, 11] {
            let source = CapturedOutput {
                output_name: 5,
                image: Image {
                    width: 2,
                    height: 2,
                    stride,
                    format: Format::Argb8888,
                    data: (0..(2 * stride + 5) as u8).collect(),
                },
            };
            let ptr = source.image.data.as_ptr();
            let expected = composite_captured_region(&[region], 2, 2, std::slice::from_ref(&source)).unwrap();
            let actual = composite_owned_region(&[region], 2, 2, vec![source]).unwrap();
            assert_eq!(actual.data.as_ptr(), ptr);
            assert_eq!(actual.data, expected.data);
            assert_eq!(actual.stride, 8);
            assert_eq!(actual.format, Format::Xrgb8888);
        }

        let other_output = CapturedOutput { output_name: 9, image: solid_window(2, 2, 77) };
        assert!(composite_owned_region(&[region], 2, 2, vec![other_output]).is_err());
        let mut short = CapturedOutput { output_name: 5, image: solid_window(2, 2, 77) };
        short.image.data.pop();
        assert!(composite_owned_region(&[region], 2, 2, vec![short]).is_err());
    }

    #[test]
    fn window_pngs_pack_edge_to_edge_and_keep_transparency() {
        let dir = tempfile::tempdir().unwrap();
        let left = Image {
            width: 1, height: 2, stride: 4, format: Format::Argb8888,
            data: vec![10, 20, 30, 40, 50, 60, 70, 255],
        };
        let right = Image {
            width: 2, height: 1, stride: 8, format: Format::Argb8888,
            data: vec![80, 90, 100, 255, 120, 130, 140, 150],
        };
        let images = [left, right].into_iter().enumerate().map(|(index, image)| {
            let path = dir.path().join(format!("{index}.png"));
            write_png(&path, &image).unwrap();
            (index as u64, read_rgba_png(&path).unwrap())
        }).collect();
        let plan = WindowCollage::Row(vec![WindowCollage::Window(0), WindowCollage::Window(1)]);
        let joined = compose_windows(&plan, images).unwrap();
        assert_eq!((joined.width, joined.height), (3, 2));
        assert_eq!(to_rgba(&joined).unwrap(), [
            30, 20, 10, 40, 100, 90, 80, 255, 140, 130, 120, 150,
            70, 60, 50, 255, 0, 0, 0, 0, 0, 0, 0, 0,
        ]);
    }

    #[test]
    fn a_window_shadow_does_not_change_cross_screen_content_size() {
        use WindowCollage::{Column, Row, Screens, Window};
        let body = WindowPixels { width: 4, height: 3, scale: 1.0 };
        let plan = Screens {
            layout: Box::new(Row(vec![Column(vec![Window(1)]), Row(vec![Window(2), Window(3)])])),
            pixels: HashMap::from([(1, body), (2, body), (3, body)]),
        };
        // Same two-output arrangement as the report: one window with a CSD
        // shadow and two opaque windows of exactly the same logical size.
        let mut shadowed = window_canvas(7, 6).unwrap();
        for pixel in shadowed.data.chunks_exact_mut(4) {
            pixel[3] = 38;
        }
        blit_window(&solid_window(4, 3, 20), &mut shadowed, [1, 2]).unwrap();
        let images = HashMap::from([(1, shadowed), (2, solid_window(4, 3, 40)), (3, solid_window(4, 3, 60))]);
        let joined = compose_windows(&plan, images).unwrap();
        assert_eq!((joined.width, joined.height), (12, 3));
        for row in joined.data.chunks_exact(joined.stride as usize) {
            for (x, pixel) in row.chunks_exact(4).enumerate() {
                assert_eq!(pixel, [[20, 40, 60][x / 4], 0, 0, 255], "column {x}");
            }
        }
    }

    #[test]
    fn same_screen_windows_trim_shadows_without_resampling_body_pixels() {
        use WindowCollage::{Column, Row, Screens, Window};
        // Both native captures are 545×784 with 12 px of shadow around a
        // 521×760 body, as in the 1090×784 same-screen collage report.
        let geometry = WindowPixels {
            width: 417,
            height: 608,
            scale: 1.25,
        };
        let plan = Screens {
            layout: Box::new(Column(vec![Row(vec![Window(1), Window(2)])])),
            pixels: HashMap::from([(1, geometry), (2, geometry)]),
        };
        let mut left = solid_window(521, 760, 20);
        let mut right = solid_window(521, 760, 60);
        for body in [&mut left, &mut right] {
            for (index, pixel) in body.data.chunks_exact_mut(4).enumerate() {
                pixel[1] = if index % 2 == 0 { 0 } else { 255 };
            }
        }
        for radius in [0., 8., 256.] {
            let mut left_capture = window_with_shadow(&left, 12);
            clip_window_corners(&mut left_capture, geometry, [radius; 4]).unwrap();
            let mut expected_left = left.clone();
            clip_window_corners(&mut expected_left, geometry, [radius; 4]).unwrap();
            let right_capture = window_with_shadow(&right, 12);
            let images = HashMap::from([(1, left_capture), (2, right_capture)]);
            let joined = compose_windows(&plan, images).unwrap();
            assert_eq!((joined.width, joined.height), (1042, 760));
            let body_stride = left.stride as usize;
            for (y, row) in joined.data.chunks_exact(joined.stride as usize).enumerate() {
                let start = y * body_stride;
                let end = start + body_stride;
                assert_eq!(&row[..body_stride], &expected_left.data[start..end]);
                assert_eq!(&row[body_stride..], &right.data[start..end]);
            }
        }
    }

    #[test]
    fn single_window_retains_native_shadow_with_or_without_corner_clipping() {
        let geometry = WindowPixels {
            width: 24,
            height: 20,
            scale: 1.0,
        };
        let plan = WindowCollage::Column(vec![WindowCollage::Window(1)]);
        let body = solid_window(24, 20, 77);
        let original = window_with_shadow(&body, 12);

        for radius in [0., 8.] {
            let mut capture = original.clone();
            clip_window_corners(&mut capture, geometry, [radius; 4]).unwrap();
            let joined = compose_windows(&plan, HashMap::from([(1, capture)])).unwrap();
            assert_eq!((joined.width, joined.height, joined.stride), (48, 44, 48 * 4));

            let mut expected = original.clone();
            let mut clipped_body = body.clone();
            clip_window_corners(&mut clipped_body, geometry, [radius; 4]).unwrap();
            blit_window(&clipped_body, &mut expected, [12, 12]).unwrap();
            assert_eq!(joined.data, expected.data);
        }
    }

    #[test]
    fn mixed_output_densities_align_equal_logical_window_sizes() {
        use WindowCollage::{Column, Screens, Window};
        let body = WindowPixels { width: 3, height: 3, scale: 1.25 };
        let plan = Screens {
            layout: Box::new(Column(vec![Window(1), Window(2)])),
            pixels: HashMap::from([(1, body), (2, WindowPixels { scale: 1.5, ..body })]),
        };
        let images = HashMap::from([(1, solid_window(4, 4, 30)), (2, solid_window(5, 5, 50))]);
        let joined = compose_windows(&plan, images).unwrap();
        assert_eq!((joined.width, joined.height), (5, 10));
        for (y, row) in joined.data.chunks_exact(joined.stride as usize).enumerate() {
            let value = if y < 5 { 30 } else { 50 };
            assert!(row.chunks_exact(4).all(|pixel| pixel == [value, 0, 0, 255]));
        }
    }

    #[test]
    fn opaque_content_outside_the_reported_body_is_kept() {
        let mut image = window_canvas(5, 5).unwrap();
        blit_window(&solid_window(3, 3, 20), &mut image, [1, 1]).unwrap();
        image.data[..4].copy_from_slice(&[50, 0, 0, 255]);
        let original = image.data.clone();
        trim_window_shadow(&mut image, 3, 3);
        let geometry = WindowPixels { width: 3, height: 3, scale: 1.0 };
        clip_window_corners(&mut image, geometry, [1.; 4]).unwrap();
        assert_eq!((image.width, image.height), (5, 5));
        assert_eq!(image.data, original);
    }

    #[test]
    fn configured_window_corners_are_antialiased_and_do_not_change_body_pixels() {
        let mut image = solid_window(24, 20, 77);
        clip_window_corners(&mut image, WindowPixels { width: 24, height: 20, scale: 1. }, [8., 0., 6., 0.]).unwrap();
        assert_eq!(image.data[3], 0);
        assert_eq!(image.data[23 * 4 + 3], 255);
        assert_eq!(image.data[(19 * 24 + 23) * 4 + 3], 0);
        assert_eq!(&image.data[(7 * 24 + 9) * 4..][..4], &[77, 0, 0, 255]);
        assert!(image.data.chunks_exact(4).any(|pixel| pixel[3] > 0 && pixel[3] < 255));

        let mut narrow = solid_window(2, 30, 77);
        clip_window_corners(&mut narrow, WindowPixels { width: 2, height: 30, scale: 1. }, [0., 0., 0., 10.]).unwrap();
        assert_eq!(narrow.data.len(), 2 * 30 * 4);
    }

    #[test]
    fn zero_corner_radius_preserves_native_pixels_and_margins() {
        let mut image = window_canvas(8, 8).unwrap();
        blit_window(&solid_window(6, 6, 77), &mut image, [1, 1]).unwrap();
        let original = image.data.clone();
        clip_window_corners(&mut image, WindowPixels { width: 6, height: 6, scale: 1. }, [0.; 4]).unwrap();
        assert_eq!((image.width, image.height), (8, 8));
        assert_eq!(image.data, original);
    }

    fn solid_window(width: u32, height: u32, blue: u8) -> Image {
        Image { width, height, stride: width * 4, format: Format::Argb8888,
            data: [blue, 0, 0, 255].repeat((width * height) as usize) }
    }

    fn window_with_shadow(body: &Image, margin: u32) -> Image {
        let mut capture = window_canvas(body.width + 2 * margin, body.height + 2 * margin).unwrap();
        for (y, row) in capture.data.chunks_exact_mut(capture.stride as usize).enumerate() {
            for (x, pixel) in row.chunks_exact_mut(4).enumerate() {
                let edge = x
                    .min(y)
                    .min(capture.width as usize - 1 - x)
                    .min(capture.height as usize - 1 - y);
                pixel[3] = (3 * (edge + 1).min(margin as usize)) as u8;
            }
        }
        blit_window(body, &mut capture, [margin, margin]).unwrap();
        capture
    }

    #[test]
    fn validation_rejects_short_buffers_and_invalid_geometry() {
        let short = Image { width: 2, height: 2, stride: 8, format: Format::Xrgb8888, data: vec![0; 15] };
        let zero_width = Image { width: 0, height: 1, stride: 4, format: Format::Xrgb8888, data: vec![0; 4] };
        let short_stride = Image { width: 2, height: 1, stride: 4, format: Format::Xrgb8888, data: vec![0; 4] };

        assert!(validate_image(&short).is_err());
        assert!(validate_image(&zero_width).is_err());
        assert!(validate_image(&short_stride).is_err());
    }

    #[test]
    fn composite_captured_region_blits_subregion_to_destination() {
        let source = CapturedOutput {
            output_name: 7,
            image: Image {
                width: 3,
                height: 2,
                stride: 12,
                format: Format::Xrgb8888,
                data: vec![
                    1, 1, 1, 255, 2, 2, 2, 255, 3, 3, 3, 255,
                    4, 4, 4, 255, 5, 5, 5, 255, 6, 6, 6, 255,
                ],
            },
        };
        let region = CaptureOutputRegion { output_name: 7, region: Region { x: 1, y: 0, width: 2, height: 2 }, dst_x: 1, dst_y: 1 };

        let image = composite_captured_region(&[region], 4, 4, std::slice::from_ref(&source)).unwrap();
        let owned = composite_owned_region(&[region], 4, 4, vec![source]).unwrap();

        let mut expected = vec![0; 4 * 4 * 4];
        expected[20..28].copy_from_slice(&[2, 2, 2, 255, 3, 3, 3, 255]);
        expected[36..44].copy_from_slice(&[5, 5, 5, 255, 6, 6, 6, 255]);
        assert_eq!(image.data, expected);
        assert_eq!(owned.data, expected);
    }
}

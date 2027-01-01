use csscolorparser::Color;

use super::NativeHighlight;
use crate::geometry::LogicalRect;
use crate::niri_appearance::{fit_radii, rounded_coverage, ColorSpace, Hue, Paint};

/// Draw the active decorations in the output's native overlay buffer. We can
/// replace the outer parts of the inactive decoration but cannot paint the
/// portions that niri puts *behind* the window's own semitransparent surface.
pub(super) fn draw(
    data: &mut [u8],
    width: i32,
    height: i32,
    highlight: &NativeHighlight,
    footprint: &mut Vec<LogicalRect>,
) {
    let target = LogicalRect {
        x: 0,
        y: 0,
        width,
        height,
    };
    for decoration in decorations(width, height, highlight).into_iter().flatten() {
        let regions = frame_strips(decoration.bounds, decoration.cutout);
        if decoration.draw(
            data,
            target,
            regions.into_iter().filter(|rect| !rect.is_empty()),
            highlight.urgent,
        ) {
            footprint.extend(regions.into_iter().filter(|rect| !rect.is_empty()));
        }
    }
}

/// Split the visible decorations into disjoint, output-local logical strips.
pub(super) fn strips(width: i32, height: i32, highlight: &NativeHighlight) -> Vec<LogicalRect> {
    let mut decorations = decorations(width, height, highlight).into_iter().flatten();
    let Some(first) = decorations.next() else {
        return Vec::new();
    };
    let mut bounds = first.bounds;
    let mut cutout = first.visible_cutout();
    for decoration in decorations {
        let x = bounds.x.min(decoration.bounds.x);
        let y = bounds.y.min(decoration.bounds.y);
        bounds = LogicalRect {
            x,
            y,
            width: bounds.right().max(decoration.bounds.right()) - x,
            height: bounds.bottom().max(decoration.bounds.bottom()) - y,
        };
        // A pixel is safe to leave out only if both decorations skip it.
        let [left, top, right, bottom] = decoration.visible_cutout();
        cutout = [
            cutout[0].max(left),
            cutout[1].max(top),
            cutout[2].min(right),
            cutout[3].min(bottom),
        ];
    }

    // When mapped back by rounded edges, the logical strips must cover every
    // original raster pixel. Enlarge the outside and shrink the excluded area.
    let logical_edge = |pixel, logical, extent, ceil: bool| {
        let offset = if ceil { i64::from(extent) - 1 } else { 0 };
        ((i64::from(pixel) * i64::from(logical) + offset) / i64::from(extent)) as i32
    };
    let x = |pixel, ceil| logical_edge(pixel, highlight.output.width, width, ceil);
    let y = |pixel, ceil| logical_edge(pixel, highlight.output.height, height, ceil);
    let left = x(bounds.x, false);
    let top = y(bounds.y, false);
    let bounds = LogicalRect {
        x: left,
        y: top,
        width: x(bounds.right(), true) - left,
        height: y(bounds.bottom(), true) - top,
    };
    frame_strips(
        bounds,
        [
            x(cutout[0], true),
            y(cutout[1], true),
            x(cutout[2], false),
            y(cutout[3], false),
        ],
    )
    .into_iter()
    .filter(|rect| !rect.is_empty())
    .collect()
}

/// Paint a tightly packed strip, sampling in the full output's pixel space.
pub(super) fn draw_strip(
    data: &mut [u8],
    width: i32,
    height: i32,
    highlight: &NativeHighlight,
    pixels: LogicalRect,
) {
    for decoration in decorations(width, height, highlight).into_iter().flatten() {
        let regions = frame_strips(decoration.bounds, decoration.cutout)
            .into_iter()
            .filter_map(|region| region.intersection(pixels));
        decoration.draw(data, pixels, regions, highlight.urgent);
    }
}

fn frame_strips(bounds: LogicalRect, [left, top, right, bottom]: [i32; 4]) -> [LogicalRect; 4] {
    let left = left.clamp(bounds.x, bounds.right());
    let right = right.clamp(left, bounds.right());
    let top = top.clamp(bounds.y, bounds.bottom());
    let bottom = bottom.clamp(top, bounds.bottom());
    [
        (bounds.x, bounds.y, bounds.right(), top),
        (bounds.x, top, left, bottom),
        (right, top, bounds.right(), bottom),
        (bounds.x, bottom, bounds.right(), bounds.bottom()),
    ]
    .map(|(x, y, right, bottom)| LogicalRect {
        x,
        y,
        width: right - x,
        height: bottom - y,
    })
}

struct RasterDecoration<'a> {
    bounds: LogicalRect,
    cutout: [i32; 4],
    outer: [f32; 4],
    outer_size: [f32; 2],
    outer_radii: [f32; 4],
    inner_size: [f32; 2],
    inner_radii: [f32; 4],
    thickness: f32,
    backdrop: Option<[f32; 3]>,
    safe_left: f32,
    paint: &'a Paint,
    area: [f32; 4],
}

fn first_pixel(mut low: i32, mut high: i32, before_edge: impl Fn(i32) -> bool) -> i32 {
    while low < high {
        let mid = low + (high - low) / 2;
        if before_edge(mid) {
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    low
}

fn decorations(
    width: i32,
    height: i32,
    highlight: &NativeHighlight,
) -> [Option<RasterDecoration<'_>>; 2] {
    let output = highlight.output;
    if width <= 0 || height <= 0 || output.is_empty() {
        return [None, None];
    }
    let scale_x = width as f32 / output.width as f32;
    let scale_y = height as f32 / output.height as f32;
    let [x, y, w, h] = highlight.tile;
    let [left, top, right, bottom] = [
        (x * scale_x).round(),
        (y * scale_y).round(),
        ((x + w) * scale_x).round(),
        ((y + h) * scale_y).round(),
    ];
    let pixels = |logical: f32| {
        (logical * scale_x)
            .round()
            .max(if logical > 0. { 1. } else { 0. })
    };
    let appearance = &highlight.appearance;
    let border = pixels(if appearance.border.enabled {
        appearance.border.width
    } else {
        0.
    });
    let radius = |extra| {
        appearance.radii.map(|radius| {
            if radius > 0. {
                radius * scale_x + extra
            } else {
                0.
            }
        })
    };
    // Niri draws the CSS-style focus ring around the whole tile, and its
    // optional border around the window body inside that tile.
    [
        (&appearance.border, 0., -border),
        (&appearance.ring, pixels(appearance.ring.width), 0.),
    ]
    .map(|(decoration, outset, inner_outset)| {
        let thickness = outset - inner_outset;
        if !decoration.enabled || thickness <= 0. {
            return None;
        }
        let outer = [left - outset, top - outset, right + outset, bottom + outset];
        let outer_size = [outer[2] - outer[0], outer[3] - outer[1]];
        if outer_size[0] <= 0. || outer_size[1] <= 0. {
            return None;
        }
        let outer_radii = fit_radii(radius(border + outset), outer_size[0], outer_size[1]);
        let backdrop = appearance.workspace_background.filter(|_| outset > 0.);
        // A column can be toggled to tabbed mode without an IPC flag. The
        // default indicator is to the left with a 5 logical pixel gap. A
        // wide ring only needs the conservative blend beyond that gap.
        let safe_left = left - pixels(5.);
        let inner_size = [
            outer_size[0] - 2. * thickness,
            outer_size[1] - 2. * thickness,
        ];
        let extra = if appearance.background == Some(true) && border == 0. {
            0.
        } else {
            0.5 * scale_x
        };
        let inner_radii = outer_radii.map(|radius| (radius - thickness - extra).max(0.));
        let paint = if highlight.urgent {
            &decoration.urgent
        } else {
            &decoration.active
        };
        let area = if paint.workspace_relative {
            [0., 0., width as f32, height as f32]
        } else {
            outer
        };
        let inner_margin = thickness + inner_radii.into_iter().fold(0., f32::max);
        let [start, top, end, bottom] = [
            (outer[0] as i32).clamp(0, width),
            (outer[1] as i32).clamp(0, height),
            (outer[2] as i32).clamp(0, width),
            (outer[3] as i32).clamp(0, height),
        ];
        if start >= end || top >= bottom {
            return None;
        }
        let inner_left = ((outer[0] + inner_margin).ceil() as i32).clamp(start, end);
        let inner_right = ((outer[2] - inner_margin).floor() as i32).clamp(inner_left, end);
        // Find the same middle rows as the pixel-centre test without walking
        // through the rest of the output for every strip.
        let first_row =
            |threshold| first_pixel(top, bottom, |y| y as f32 + 0.5 - outer[1] < threshold);
        let mut middle_top = first_row(thickness);
        let mut middle_bottom = first_row(outer_size[1] - thickness);
        if inner_size[1] <= 0. || middle_top >= middle_bottom {
            (middle_top, middle_bottom) = (bottom, bottom);
        }
        Some(RasterDecoration {
            bounds: LogicalRect {
                x: start,
                y: top,
                width: end - start,
                height: bottom - top,
            },
            cutout: [inner_left, middle_top, inner_right, middle_bottom],
            outer,
            outer_size,
            outer_radii,
            inner_size,
            inner_radii,
            thickness,
            backdrop,
            safe_left,
            paint,
            area,
        })
    })
}

impl RasterDecoration<'_> {
    fn visible_cutout(&self) -> [i32; 4] {
        let [_, top, _, bottom] = self.cutout;
        if top == bottom || self.inner_size[0] <= 0. {
            return self.cutout;
        }

        // A corner outside the visible middle rows cannot cut into them.
        // Test the nearest pixel to each corner just as rounded_coverage does.
        let inner_y = |y: i32| y as f32 + 0.5 - self.outer[1] - self.thickness;
        if inner_y(top) < 0. || inner_y(bottom - 1) >= self.inner_size[1] {
            return self.cutout;
        }
        let top_distance = inner_y(top) - 0.5;
        let bottom_distance = self.inner_size[1] - inner_y(bottom - 1) - 0.5;
        let [tl, tr, br, bl] = self.inner_radii;
        let visible_radius = |radius, distance| if distance < radius { radius } else { 0. };
        let left_radius = visible_radius(tl, top_distance).max(visible_radius(bl, bottom_distance));
        let right_radius =
            visible_radius(tr, top_distance).max(visible_radius(br, bottom_distance));
        let inner_x = |x: i32| x as f32 + 0.5 - self.outer[0] - self.thickness;
        let left = first_pixel(self.bounds.x, self.bounds.right(), |x| {
            let x = inner_x(x);
            x < 0. || (left_radius > 0. && x - 0.5 < left_radius)
        });
        let right = first_pixel(left, self.bounds.right(), |x| {
            let x = inner_x(x);
            x < self.inner_size[0]
                && (right_radius == 0. || self.inner_size[0] - x - 0.5 >= right_radius)
        });
        [left, top, right, bottom]
    }

    fn draw(
        &self,
        data: &mut [u8],
        target: LogicalRect,
        regions: impl Iterator<Item = LogicalRect>,
        urgent: bool,
    ) -> bool {
        let mut regions = regions.peekable();
        if regions.peek().is_none() {
            return false;
        }
        let sample = gradient(self.paint, self.area);
        let corner_margin = self.outer_radii.into_iter().fold(0., f32::max).ceil();
        let mut painted = false;
        for region in regions {
            for y in region.y..region.bottom() {
                let fy = y as f32 + 0.5 - self.outer[1];
                for x in region.x..region.right() {
                    let fx = x as f32 + 0.5 - self.outer[0];
                    let coverage = (rounded_coverage([fx, fy], self.outer_size, self.outer_radii)
                        - rounded_coverage(
                            [fx - self.thickness, fy - self.thickness],
                            self.inner_size,
                            self.inner_radii,
                        ))
                    .max(0.);
                    if coverage == 0. {
                        continue;
                    }
                    let [r, g, b, alpha] = sample(x as f32 + 0.5, y as f32 + 0.5);
                    // Urgent paint is already used by niri even when the picker
                    // owns the keyboard. Drawing it again increases its opacity.
                    if urgent && alpha < 1. {
                        continue;
                    }
                    let straight_edge = coverage == 1.
                        && ((corner_margin <= fx && fx < self.outer_size[0] - corner_margin)
                            || (corner_margin <= fy && fy < self.outer_size[1] - corner_margin));
                    let bgra = if let Some([bg_r, bg_g, bg_b]) = self
                        .backdrop
                        .filter(|_| straight_edge && x as f32 >= self.safe_left)
                    {
                        // Replace the inactive pixel with the result of drawing
                        // the active color directly over the known workspace fill.
                        let remaining = 1. - alpha;
                        [
                            b * alpha + bg_b * remaining,
                            g * alpha + bg_g * remaining,
                            r * alpha + bg_r * remaining,
                            1.,
                        ]
                    } else {
                        let alpha = coverage * alpha;
                        if alpha == 0. {
                            continue;
                        }
                        [b * alpha, g * alpha, r * alpha, alpha]
                    };
                    let offset = ((y - target.y) as usize * target.width as usize
                        + (x - target.x) as usize)
                        * 4;
                    data[offset..offset + 4]
                        .copy_from_slice(&bgra.map(|part| (255. * part).round() as u8));
                    painted = true;
                }
            }
        }
        painted
    }
}

fn gradient(
    paint: &Paint,
    [left, top, right, bottom]: [f32; 4],
) -> impl Fn(f32, f32) -> [f32; 4] + '_ {
    // Project over the full gradient area like niri's CSS-angle shader.
    let (sin, cos) = paint.angle.to_radians().sin_cos();
    let direction = [sin, -cos];
    let corner_x = if direction[0] >= 0. { left } else { right };
    let corner_y = if direction[1] >= 0. { top } else { bottom };
    let length = direction[0].abs() * (right - left) + direction[1].abs() * (bottom - top);

    let convert = |color: &Color| match paint.space {
        ColorSpace::Srgb => color.to_array(),
        ColorSpace::Linear => color.to_linear_rgba(),
        ColorSpace::Oklab => color.to_oklaba(),
        ColorSpace::Oklch(_) => color.to_oklcha(),
    };
    let from = convert(&paint.from);
    let to = convert(&paint.to);
    let hue_delta = if let ColorSpace::Oklch(hue) = paint.space {
        let increasing = (to[2] - from[2]).rem_euclid(std::f32::consts::TAU);
        let decreasing = increasing - std::f32::consts::TAU;
        match hue {
            Hue::Increasing => increasing,
            Hue::Decreasing => {
                if increasing == 0. {
                    0.
                } else {
                    decreasing
                }
            }
            Hue::Shorter => {
                if increasing <= std::f32::consts::PI {
                    increasing
                } else {
                    decreasing
                }
            }
            Hue::Longer => {
                if increasing <= std::f32::consts::PI {
                    decreasing
                } else {
                    increasing
                }
            }
        }
    } else {
        0.
    };
    move |x, y| {
        let t = (((x - corner_x) * direction[0] + (y - corner_y) * direction[1]) / length)
            .clamp(0., 1.);
        let a = (1. - t) * from[3];
        let b = t * to[3];
        let alpha = a + b;
        if alpha <= 0. {
            return [0.; 4];
        }
        let mix = |index: usize| (from[index] * a + to[index] * b) / alpha;
        let [p, q, r] = [mix(0), mix(1), mix(2)];
        let color = match paint.space {
            ColorSpace::Srgb => Color::new(p, q, r, alpha),
            ColorSpace::Linear => Color::from_linear_rgba(p, q, r, alpha),
            ColorSpace::Oklab => Color::from_oklaba(p, q, r, alpha),
            ColorSpace::Oklch(_) => Color::from_oklcha(p, q, from[2] + hue_delta * t, alpha),
        };
        color.clamp().to_array()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::niri_appearance::Appearance;

    fn draw_small_highlight(appearance: Appearance, urgent: bool) -> Vec<u8> {
        let highlight = NativeHighlight {
            output: LogicalRect {
                x: 0,
                y: 0,
                width: 32,
                height: 24,
            },
            tile: [8., 6., 16., 12.],
            appearance,
            urgent,
        };
        let mut data = vec![0; 32 * 24 * 4];
        draw(&mut data, 32, 24, &highlight, &mut Vec::new());
        data
    }

    fn pixel(data: &[u8], x: usize, y: usize) -> &[u8] {
        &data[(y * 32 + x) * 4..][..4]
    }

    fn rect(x: i32, y: i32, width: i32, height: i32) -> LogicalRect {
        LogicalRect {
            x,
            y,
            width,
            height,
        }
    }

    fn assert_strip_pixels(width: i32, height: i32, highlight: &NativeHighlight) {
        let logical_size = rect(0, 0, highlight.output.width, highlight.output.height);
        let buffer_size = rect(0, 0, width, height);
        let logical_strips = strips(width, height, highlight);
        let mut full = vec![0; width as usize * height as usize * 4];
        let mut combined = full.clone();
        draw(&mut full, width, height, highlight, &mut Vec::new());
        let map = |edge, extent, logical| {
            (f64::from(edge) * f64::from(extent) / f64::from(logical)).round() as i32
        };
        for (index, &strip) in logical_strips.iter().enumerate() {
            assert_eq!(strip.intersection(logical_size), Some(strip));
            assert!(logical_strips[..index]
                .iter()
                .all(|other| other.intersection(strip).is_none()));
            let x = map(strip.x, width, logical_size.width);
            let y = map(strip.y, height, logical_size.height);
            let pixels = rect(
                x,
                y,
                map(strip.right(), width, logical_size.width) - x,
                map(strip.bottom(), height, logical_size.height) - y,
            );
            if pixels.is_empty() {
                continue;
            }
            assert_eq!(pixels.intersection(buffer_size), Some(pixels));
            let mut data = vec![0; pixels.area() as usize * 4];
            draw_strip(&mut data, width, height, highlight, pixels);
            for (row, data) in data.chunks_exact(pixels.width as usize * 4).enumerate() {
                let offset = ((y as usize + row) * width as usize + x as usize) * 4;
                combined[offset..offset + data.len()].copy_from_slice(data);
            }
        }
        assert_eq!(
            full.as_chunks::<4>()
                .0
                .iter()
                .zip(combined.as_chunks::<4>().0)
                .position(|(a, b)| a != b),
            None,
            "pixel index differs for tile {:?} in {width}x{height}, urgent={}",
            highlight.tile,
            highlight.urgent,
        );
    }

    #[test]
    fn strips_reassemble_the_native_pixels_at_integer_and_fractional_scales() {
        let mut appearance = Appearance::default();
        appearance.radii = [2.4, 17.5, 0., 10.1];
        appearance.workspace_background = Some([0.24, 0.37, 0.48]);
        appearance.ring.width = 6.25;
        appearance.ring.active.workspace_relative = true;
        appearance.ring.active.angle = 71.;
        appearance.ring.active.from = Color::from_rgba8(255, 0, 0, 64);
        appearance.ring.active.to = Color::from_rgba8(0, 0, 255, 192);
        appearance.ring.urgent = appearance.ring.active.clone();
        appearance.border.enabled = true;
        appearance.border.width = 2.;
        appearance.border.active.angle = 145.;
        appearance.border.active.to = Color::from_rgba8(12, 100, 255, 204);
        let mut highlight = NativeHighlight {
            output: rect(-1240, 150, 80, 60),
            tile: [0.; 4],
            appearance,
            urgent: false,
        };
        for tile in [
            [12.5, 8.25, 49.75, 38.5],   // offset, with all four strips
            [-8.25, 20.25, 49.5, 50.],   // clipped left and bottom
            [20.25, -8.25, 65.5, 50.],   // clipped top and right
            [25.25, 31.25, 0.125, 0.25], // tile can vanish after rounding
            [-2.25, -0.75, 4.25, 1.5],   // narrow border, overlapping corner bounds
            [39.25, -7.5, 1.5, 70.5],    // only part of very thin window visible
            [-120., -100., 8., 7.],      // wholly outside
        ] {
            highlight.tile = tile;
            for (width, height) in [(80, 60), (160, 120), (120, 90), (121, 89)] {
                highlight.urgent = false;
                assert_strip_pixels(width, height, &highlight);
                highlight.urgent = true;
                assert_strip_pixels(width, height, &highlight);
            }
        }
    }

    #[test]
    fn large_window_strips_stay_small_even_when_only_one_edge_is_visible() {
        let mut highlight = NativeHighlight {
            output: rect(-1920, 10, 3840, 2160),
            tile: [20., 20., 3800., 2120.],
            appearance: Appearance::default(),
            urgent: false,
        };
        highlight.appearance.radii = [6., 12., 0., 3.];
        highlight.appearance.border.enabled = true;
        highlight.appearance.border.width = 2.;
        for width in [2., 6.] {
            highlight.appearance.ring.width = width;
            let strips = strips(3840, 2160, &highlight);
            assert_eq!(strips.len(), 4);
            assert!(strips.iter().map(|strip| strip.area()).sum::<i64>() < 3840 * 2160 / 40);
            assert_strip_pixels(3840, 2160, &highlight);
        }

        highlight.output.width = 80;
        highlight.output.height = 60;
        highlight.tile = [3., -6000., 18000., 12000.];
        highlight.appearance.radii = [5000., 0., 0., 0.];
        highlight.appearance.ring.width = 2.;
        assert_eq!(strips(120, 90, &highlight), [rect(1, 0, 5, 60)]);
        assert_strip_pixels(120, 90, &highlight);
        highlight.tile[0] = -2000.;
        assert!(strips(120, 90, &highlight).is_empty());
        assert_strip_pixels(120, 90, &highlight);
    }

    #[test]
    fn full_draw_keeps_separate_pixel_footprints_for_ring_and_border() {
        let mut highlight = NativeHighlight {
            output: rect(-64, 10, 32, 24),
            tile: [8., 6., 16., 12.],
            appearance: Appearance::default(),
            urgent: false,
        };
        highlight.appearance.ring.width = 2.;
        highlight.appearance.border.enabled = true;
        highlight.appearance.border.width = 1.;
        let mut footprint = Vec::new();
        draw(&mut [0; 32 * 24 * 4], 32, 24, &highlight, &mut footprint);
        assert_eq!(
            footprint,
            [
                rect(8, 6, 16, 1),
                rect(8, 7, 1, 10),
                rect(23, 7, 1, 10),
                rect(8, 17, 16, 1),
                rect(6, 4, 20, 2),
                rect(6, 6, 2, 12),
                rect(24, 6, 2, 12),
                rect(6, 18, 20, 2),
            ]
        );
    }

    #[test]
    fn translucent_straight_ring_replaces_an_inactive_pixel_with_native_active_color() {
        let mut style = Appearance::default();
        style.workspace_background = Some([64. / 255.; 3]);
        style.ring.width = 2.;
        let paint = Color::from_rgba8(255, 0, 0, 128);
        style.ring.active.from = paint.clone();
        style.ring.active.to = paint.clone();
        style.radii = [2.; 4];
        let data = draw_small_highlight(style.clone(), false);
        // Native active red over #404040 is RGB(160, 32, 32). As an
        // opaque overlay pixel it fully covers the inactive blue ring.
        assert_eq!(pixel(&data, 16, 4), [32, 32, 160, 255]);
        assert_eq!(pixel(&data, 6, 12), [32, 32, 160, 255]);
        assert_eq!(pixel(&data, 16, 6), [0; 4]);

        style.workspace_background = None;
        let fallback = draw_small_highlight(style, false);
        assert_eq!(pixel(&fallback, 16, 4), [0, 0, 128, 128]);
        let corner = pixel(&data, 8, 4);
        assert_eq!(corner, pixel(&fallback, 8, 4));
        assert!((1..128).contains(&corner[3]));
    }

    #[test]
    fn wide_ring_only_reserves_the_possible_left_tab_strip() {
        let mut style = Appearance::default();
        style.workspace_background = Some([64. / 255.; 3]);
        style.ring.width = 6.;
        style.ring.active.from = Color::from_rgba8(255, 0, 0, 128);
        style.ring.active.to = style.ring.active.from.clone();
        let data = draw_small_highlight(style, false);
        assert_eq!(pixel(&data, 16, 3), [32, 32, 160, 255]);
        assert_eq!(pixel(&data, 3, 12), [32, 32, 160, 255]);
        assert_eq!(pixel(&data, 2, 12), [0, 0, 128, 128]);
    }

    #[test]
    fn transparent_active_paint_clears_an_inactive_straight_ring_only_with_known_fill() {
        let mut style = Appearance::default();
        style.workspace_background = Some([64. / 255.; 3]);
        let transparent = Color::from_rgba8(255, 0, 0, 0);
        style.ring.active.from = transparent.clone();
        style.ring.active.to = transparent;
        let data = draw_small_highlight(style.clone(), false);
        assert_eq!(pixel(&data, 16, 4), [64, 64, 64, 255]);
        assert_eq!(pixel(&data, 16, 6), [0; 4]);

        style.ring.enabled = false;
        assert!(draw_small_highlight(style.clone(), false)
            .iter()
            .all(|&part| part == 0));
        style.ring.enabled = true;
        style.workspace_background = None;
        assert!(draw_small_highlight(style, false)
            .iter()
            .all(|&part| part == 0));
    }

    #[test]
    fn gradient_composites_sampled_color_and_alpha_without_flattening_body_border() {
        let mut style = Appearance::default();
        style.workspace_background = Some([64. / 255.; 3]);
        style.ring.width = 2.;
        style.ring.active.from = Color::from_rgba8(255, 0, 0, 64);
        style.ring.active.to = Color::from_rgba8(0, 0, 255, 192);
        style.ring.active.angle = 90.;
        style.border.enabled = true;
        let green = Color::from_rgba8(0, 255, 0, 128);
        style.border.active.from = green.clone();
        style.border.active.to = green;
        let data = draw_small_highlight(style, false);
        assert_eq!(pixel(&data, 10, 4), [84, 41, 90, 255]);
        assert_eq!(pixel(&data, 21, 4), [172, 23, 37, 255]);
        assert_eq!(pixel(&data, 16, 6), [0, 128, 0, 128]);
    }

    #[test]
    fn translucent_urgent_paint_is_left_to_the_compositor() {
        let mut style = Appearance::default();
        let urgent = Color::from_rgba8(155, 0, 0, 128);
        style.ring.urgent.from = urgent.clone();
        style.ring.urgent.to = urgent;
        assert!(draw_small_highlight(style, true)
            .iter()
            .all(|&part| part == 0));
    }

    #[test]
    fn focus_uses_configured_gradient_and_native_pixel_width() {
        let mut style = Appearance::default();
        style.ring.width = 2.;
        style.ring.active.from = Color::from_rgba8(255, 0, 0, 255);
        style.ring.active.to = Color::from_rgba8(0, 0, 255, 255);
        style.ring.active.angle = 90.;
        style.radii = [6.; 4];
        let highlight = NativeHighlight {
            output: LogicalRect {
                x: 0,
                y: 0,
                width: 48,
                height: 40,
            },
            tile: [8., 8., 32., 24.],
            appearance: style,
            urgent: false,
        };
        let mut data = vec![0; 96 * 80 * 4];
        draw(&mut data, 96, 80, &highlight, &mut Vec::new());
        let pixel = |x: usize, y: usize| &data[(y * 96 + x) * 4..][..4];
        assert_eq!(pixel(48, 11), [0; 4]);
        assert_eq!(pixel(48, 12)[3], 255);
        assert_eq!(pixel(48, 15)[3], 255);
        assert_eq!(pixel(48, 16), [0; 4]);
        assert_eq!(pixel(12, 12), [0; 4]);
        assert!(pixel(27, 14)[2] > pixel(27, 14)[0]);
        assert!(pixel(69, 14)[0] > pixel(69, 14)[2]);
    }
}

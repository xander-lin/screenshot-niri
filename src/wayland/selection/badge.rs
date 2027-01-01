use crate::geometry::LogicalRect;

pub(crate) fn diameter(bounds: LogicalRect) -> i32 {
    (bounds.width.min(bounds.height) / 24).clamp(34, 96)
}

pub(super) fn contains(rect: LogicalRect, x: i32, y: i32) -> bool {
    let dx = (f64::from(x - rect.x) + 0.5) / f64::from(rect.width) - 0.5;
    let dy = (f64::from(y - rect.y) + 0.5) / f64::from(rect.height) - 0.5;
    dx * dx + dy * dy <= 0.25
}

#[derive(Clone, Copy)]
pub(super) enum Label {
    Window,
    Screen(usize),
}

pub(super) fn draw(
    data: &mut [u8],
    stride: usize,
    rect: LogicalRect,
    label: Label,
    selected: bool,
) {
    const W: &[(f64, f64)] = &[
        (0.23, 0.32),
        (0.35, 0.68),
        (0.5, 0.43),
        (0.65, 0.68),
        (0.77, 0.32),
    ];
    const CHECK: &[(f64, f64)] = &[(0.27, 0.53), (0.43, 0.69), (0.74, 0.34)];
    let mut segments = Vec::new();
    let mut stroke = |path: &[(f64, f64)], x: f64, y: f64, width: f64, height: f64| {
        segments.extend(path.windows(2).map(|p| {
            let (ax, ay) = (x + p[0].0 * width, y + p[0].1 * height);
            let (dx, dy) = ((p[1].0 - p[0].0) * width, (p[1].1 - p[0].1) * height);
            (ax, ay, dx, dy, (dx * dx + dy * dy).recip())
        }));
    };
    let ink_width = match (label, selected) {
        (_, true) => {
            stroke(CHECK, 0.0, 0.0, 1.0, 1.0);
            0.046
        }
        (Label::Window, false) => {
            stroke(W, 0.0, 0.0, 1.0, 1.0);
            0.046
        }
        (Label::Screen(number), false) => {
            let digits = number.to_string();
            let width = 0.30f64.min(0.68 / digits.len() as f64);
            let left = (1.0 - width * (digits.len() as f64 - 0.24)) / 2.0;
            for (column, digit) in digits.bytes().enumerate() {
                stroke(
                    DIGITS[usize::from(digit - b'0')],
                    left + column as f64 * width,
                    0.26,
                    width * 0.76,
                    0.48,
                );
            }
            0.041
        }
    };

    // Evaluate coverage directly in output buffer pixels, including on HiDPI.
    let density = f64::from(rect.width.min(rect.height));
    let coverage =
        |radius: f64, distance: f64| ((radius - distance) * density + 0.5).clamp(0.0, 1.0);
    for row in 0..rect.height {
        for col in 0..rect.width {
            let x = (f64::from(col) + 0.5) / f64::from(rect.width);
            let y = (f64::from(row) + 0.5) / f64::from(rect.height);
            let circle = coverage(0.5, (x - 0.5).hypot(y - 0.5));
            if circle == 0.0 {
                continue;
            }
            let mut distance_squared = f64::INFINITY;
            for &(ax, ay, dx, dy, inverse) in &segments {
                let t = (((x - ax) * dx + (y - ay) * dy) * inverse).clamp(0.0, 1.0);
                distance_squared =
                    distance_squared.min((x - ax - t * dx).powi(2) + (y - ay - t * dy).powi(2));
            }
            let ink = coverage(ink_width, distance_squared.sqrt()).min(circle);
            let white = 204.0 * (circle - ink);
            let background = 1.0 - (white + 255.0 * ink) / 255.0;
            let offset = (rect.y + row) as usize * stride + (rect.x + col) as usize * 4;
            let pixel = &mut data[offset..offset + 4];
            for channel in &mut pixel[..3] {
                *channel = (white + background * f64::from(*channel)).round() as u8;
            }
            pixel[3] =
                (255.0 * (1.0 - background) + background * f64::from(pixel[3])).round() as u8;
        }
    }
}

// Rounded, continuous strokes in a unit box. No font raster or font dependency.
const DIGITS: [&[(f64, f64)]; 10] = [
    &[
        (0.22, 0.0),
        (0.78, 0.0),
        (1.0, 0.2),
        (1.0, 0.8),
        (0.78, 1.0),
        (0.22, 1.0),
        (0.0, 0.8),
        (0.0, 0.2),
        (0.22, 0.0),
    ],
    &[(0.10, 0.22), (0.50, 0.0), (0.50, 1.0)],
    &[
        (0.0, 0.18),
        (0.25, 0.0),
        (0.78, 0.0),
        (1.0, 0.17),
        (1.0, 0.32),
        (0.0, 0.91),
        (0.0, 1.0),
        (1.0, 1.0),
    ],
    &[
        (0.0, 0.08),
        (0.72, 0.0),
        (1.0, 0.18),
        (1.0, 0.34),
        (0.70, 0.50),
        (0.35, 0.50),
        (0.70, 0.50),
        (1.0, 0.66),
        (1.0, 0.82),
        (0.72, 1.0),
        (0.0, 0.92),
    ],
    &[
        (0.65, 0.0),
        (0.0, 0.65),
        (1.0, 0.65),
        (0.70, 0.65),
        (0.70, 1.0),
        (0.70, 0.15),
    ],
    &[
        (1.0, 0.0),
        (0.05, 0.0),
        (0.05, 0.48),
        (0.74, 0.43),
        (1.0, 0.60),
        (1.0, 0.81),
        (0.74, 1.0),
        (0.18, 1.0),
        (0.0, 0.88),
    ],
    &[
        (0.87, 0.03),
        (0.33, 0.0),
        (0.0, 0.28),
        (0.0, 0.80),
        (0.22, 1.0),
        (0.78, 1.0),
        (1.0, 0.80),
        (1.0, 0.62),
        (0.78, 0.45),
        (0.22, 0.45),
        (0.0, 0.62),
    ],
    &[(0.0, 0.0), (1.0, 0.0), (0.90, 0.15), (0.30, 1.0)],
    &[
        (0.24, 0.50),
        (0.02, 0.32),
        (0.02, 0.16),
        (0.26, 0.0),
        (0.74, 0.0),
        (0.98, 0.16),
        (0.98, 0.32),
        (0.76, 0.50),
        (0.24, 0.50),
        (0.0, 0.66),
        (0.0, 0.83),
        (0.24, 1.0),
        (0.76, 1.0),
        (1.0, 0.83),
        (1.0, 0.66),
        (0.76, 0.50),
    ],
    &[
        (1.0, 0.38),
        (0.78, 0.55),
        (0.22, 0.55),
        (0.0, 0.38),
        (0.0, 0.20),
        (0.22, 0.0),
        (0.78, 0.0),
        (1.0, 0.20),
        (1.0, 0.72),
        (0.67, 1.0),
        (0.13, 0.97),
    ],
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glyphs_keep_smooth_edges_at_low_and_four_k_buffer_sizes() {
        for (diameter, label, selected) in [
            (34, Label::Window, false),
            (45, Label::Window, true),
            (90, Label::Window, false),
            (90, Label::Window, true),
            (34, Label::Screen(1), false),
            (45, Label::Screen(2), true),
            (90, Label::Screen(6), false),
            (90, Label::Screen(12), true),
        ] {
            let stride = diameter as usize * 4;
            let mut data = vec![0; stride * diameter as usize];
            let rect = LogicalRect {
                x: 0,
                y: 0,
                width: diameter,
                height: diameter,
            };
            draw(&mut data, stride, rect, label, selected);
            assert_eq!(&data[..4], &[0; 4]);
            assert!(data.chunks_exact(4).any(|pixel| pixel == [204; 4]));
            assert!(data.chunks_exact(4).any(|pixel| pixel == [0, 0, 0, 255]));
            assert!(data
                .chunks_exact(4)
                .any(|p| p[3] > 0 && p[3] < 204 && p[0] == p[3]));
            assert!(data
                .chunks_exact(4)
                .any(|p| p[0] > 0 && p[3] > 204 && p[3] < 255));
            assert!(data.chunks_exact(4).all(|p| p[0] <= p[3]));
        }
    }
}

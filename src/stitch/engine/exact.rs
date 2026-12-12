//! A translation is a suffix of one viewport equal to a prefix of the other.
//! Project onto one scanline to *exclude* offsets, never to accept one. If
//! exactly one survives in both directions combined, check the entire overlap.

use super::{minimum_overlap, PlacementRequest, SearchAxis};
use crate::stitch::canvas::canvas_overlap_rect;

/// All shorter suffix-prefix matches are borders of the longest one. The KMP
/// failure link gives the longest such border, so two lengths suffice even on
/// a periodic page. Both slices have the same length.
fn borders<T: Eq>(prefix: &[T], suffix: &[T], links: &mut [usize]) -> (usize, usize) {
    let advance = |mut n: usize, symbol: &T, links: &[usize]| {
        while n > 0 && prefix[n] != *symbol {
            n = links[n - 1];
        }
        n + usize::from(prefix[n] == *symbol)
    };
    for i in 1..prefix.len() {
        links[i] = advance(links[i - 1], &prefix[i], links);
    }
    let matched = suffix.iter().fold(0, |n, s| advance(n, s, links));
    (matched, if matched == 0 { 0 } else { links[matched - 1] })
}

fn unique_shift<T: Eq>(old: &[T], new: &[T], minimum: usize) -> Option<i32> {
    let n = old.len();
    let mut links = vec![0; n];
    let (down, down_alt) = borders(new, old, &mut links);
    let (up, up_alt) = borders(old, new, &mut links);
    // Include short legal overlaps as *rivals*, but only certify a translation
    // that independently explains at least half the viewport.
    let overlap = down.max(up);
    if down.min(up).max(down_alt).max(up_alt) >= minimum || overlap < minimum.max(n.div_ceil(2)) {
        return None;
    }
    let step = (n - overlap) as i32;
    Some(if down > up { step } else { -step })
}

pub(super) fn translation(request: &PlacementRequest<'_>, axis: SearchAxis) -> Option<i32> {
    let PlacementRequest {
        stitched,
        previous_rect: rect,
        frame,
        ..
    } = *request;
    let (w, h) = (frame.width(), frame.height());
    if (w, h) != (rect.width, rect.height) || w == 0 || h == 0 {
        return None;
    }
    let previous_x = u32::try_from(rect.x).ok()?;
    let previous_y = u32::try_from(rect.y).ok()?;
    if previous_x.checked_add(w)? > stitched.width || previous_y.checked_add(h)? > stitched.height {
        return None;
    }
    let n = match axis {
        SearchAxis::Vertical => h,
        SearchAxis::Horizontal => w,
    };
    let mut old = Vec::with_capacity(n as usize);
    let mut new = Vec::with_capacity(n as usize);
    for i in 0..n {
        let (x, y) = match axis {
            SearchAxis::Vertical => (w / 2, i),
            SearchAxis::Horizontal => (i, h / 2),
        };
        old.push(stitched.pixel(previous_x + x, previous_y + y)?);
        new.push(frame.pixel_rgb(x, y));
    }
    let delta = unique_shift(&old, &new, minimum_overlap(n, n) as usize)?;
    let (x, y) = match axis {
        SearchAxis::Vertical => (rect.x, rect.y.checked_add(delta)?),
        SearchAxis::Horizontal => (rect.x.checked_add(delta)?, rect.y),
    };

    // Reversals may overlap more of the canvas than just the previous frame.
    // Check it all, in pixel coordinates, before translating to engine rows.
    let (left, top, right, bottom) = canvas_overlap_rect(stitched, frame, x, y)?;
    let width = right - left;
    let mut line = vec![0; width as usize * 3];
    let start = left as usize * 3;
    for row in top..bottom {
        if stitched
            .row_coverage
            .get(row as usize)
            .is_some_and(|c| !c.covers(left, right))
        {
            return None;
        }
        frame.row_rgb_into(
            (left as i32 - x) as u32,
            (row as i32 - y) as u32,
            width,
            &mut line,
        );
        if !stitched
            .store
            .with_row(row as i32, |rgb| rgb[start..start + line.len()] == line)?
        {
            return None;
        }
    }
    Some(delta)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projected_shifts_match_exhaustive_search_including_all_periodic_ties() {
        for n in 1..=7 {
            let words: Vec<Vec<_>> = (0..1 << n)
                .map(|bits| (0..n).map(|i| (bits >> i) & 1).collect())
                .collect();
            for old in &words {
                for new in &words {
                    for minimum in 1..=n {
                        let extent = (n - minimum) as i32;
                        let shifts: Vec<_> = (-extent..=extent)
                            .filter(|&d| {
                                let len = n - d.unsigned_abs() as usize;
                                let (a, b) = (d.max(0) as usize, (-d).max(0) as usize);
                                old[a..a + len] == new[b..b + len]
                            })
                            .collect();
                        let expected = match shifts.as_slice() {
                            &[d] if d != 0 && d.unsigned_abs() as usize <= n / 2 => Some(d),
                            _ => None,
                        };
                        assert_eq!(unique_shift(old, new, minimum), expected);
                    }
                }
            }
        }
    }
}

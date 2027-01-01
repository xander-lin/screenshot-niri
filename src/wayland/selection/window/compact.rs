use std::collections::BTreeMap;
use std::error::Error;
use std::io::Write;
use std::os::fd::AsFd;

use wayland_client::{Proxy, QueueHandle};

use super::highlight::{draw_strip, strips};
use super::{badge, local_badge_input, set_badge_input, Label, NativeHighlight, WindowPicker};
use crate::geometry::LogicalRect;
use crate::wayland::selection::{
    Format, OverlaySurface, UiState, WlBuffer, WlCompositor, WlShm, WlSubcompositor, WlSubsurface,
    WlSurface, WpViewport, WpViewporter,
};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Grid {
    output: LogicalRect,
    width: i32,
    height: i32,
}

impl Grid {
    fn pixels(self, rect: LogicalRect) -> LogicalRect {
        // Round edges, not just sizes: adjoining logical rectangles must
        // address the same pixel boundary at fractional scale.
        let edge = |coord: i32, pixels: i32, logical: i32| {
            let logical = i64::from(logical);
            ((i64::from(coord) * i64::from(pixels) + logical / 2) / logical) as i32
        };
        let x = edge(rect.x, self.width, self.output.width);
        let y = edge(rect.y, self.height, self.output.height);
        LogicalRect {
            x,
            y,
            width: edge(rect.right(), self.width, self.output.width) - x,
            height: edge(rect.bottom(), self.height, self.output.height) - y,
        }
    }

    /// The existing badge raster uses floored edges. A subsurface position is
    /// rounded by the compositor, which can move the first pixel one column
    /// or row beyond that raster. Pad only those edges and keep the original
    /// circle for input. The padding is transparent.
    fn badge(self, rect: LogicalRect, selected: bool) -> Option<Piece> {
        let mut logical = super::super::selected_local_intersection(self.output, rect)?;
        let ink = super::super::local_buffer_rect(self.output, logical, self.width, self.height)?;
        let rounded = self.pixels(logical);
        if ink.x < rounded.x {
            logical.x -= 1;
            logical.width += 1;
        }
        if ink.y < rounded.y {
            logical.y -= 1;
            logical.height += 1;
        }
        let pixels = self.pixels(logical);
        Some(Piece {
            logical,
            pixels,
            badge: Some((
                LogicalRect {
                    x: ink.x - pixels.x,
                    y: ink.y - pixels.y,
                    ..ink
                },
                selected,
            )),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Control {
    Highlight(usize),
    Badge(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Piece {
    logical: LogicalRect,
    pixels: LogicalRect,
    badge: Option<(LogicalRect, bool)>,
}

struct Frame {
    grid: Grid,
    highlight: Option<NativeHighlight>,
    pieces: BTreeMap<Control, Piece>,
    input: Vec<LogicalRect>,
}

impl Frame {
    fn plan(grid: Grid, picker: &WindowPicker) -> Self {
        let highlight = picker
            .highlight
            .as_ref()
            .filter(|ring| ring.output == grid.output);
        let mut pieces = BTreeMap::new();
        if let Some(ring) = highlight {
            for (index, logical) in strips(grid.width, grid.height, ring)
                .into_iter()
                .enumerate()
            {
                let pixels = grid.pixels(logical);
                pieces.insert(
                    Control::Highlight(index),
                    Piece {
                        logical,
                        pixels,
                        badge: None,
                    },
                );
            }
        }
        for badge in &picker.badges {
            if let Some(piece) = grid.badge(badge.rect, picker.selected.contains(&badge.id)) {
                pieces.insert(Control::Badge(badge.id), piece);
            }
        }
        Self {
            grid,
            pieces,
            highlight: highlight.cloned(),
            input: local_badge_input(picker, grid.output).collect(),
        }
    }

    fn changes(&self, previous: Option<&Self>) -> Vec<(Control, Change)> {
        let mut changes = Vec::new();
        if let Some(previous) = previous {
            changes.extend(
                previous
                    .pieces
                    .keys()
                    .filter(|id| !self.pieces.contains_key(id))
                    .map(|&id| (id, Change::Remove)),
            );
        }
        let same_highlight =
            previous.is_some_and(|old| self.grid == old.grid && self.highlight == old.highlight);
        for (&id, piece) in &self.pieces {
            let old = previous.and_then(|frame| frame.pieces.get(&id));
            let same_pixels = old.is_some_and(|old| match id {
                Control::Badge(_) => {
                    (piece.pixels.width, piece.pixels.height, piece.badge)
                        == (old.pixels.width, old.pixels.height, old.badge)
                }
                Control::Highlight(_) => piece.pixels == old.pixels && same_highlight,
            });
            if !same_pixels {
                changes.push((id, Change::Paint));
            } else if old.map(|old| old.logical) != Some(piece.logical) {
                changes.push((id, Change::Place));
            }
        }
        changes
    }

    fn paint(
        &self,
        shm: &WlShm,
        qh: &QueueHandle<UiState>,
        id: Control,
    ) -> Result<Buffer, Box<dyn Error>> {
        let pixels = self.pieces[&id].pixels;
        Buffer::new(
            shm,
            qh,
            pixels.width,
            pixels.height,
            |data, stride| match id {
                Control::Badge(_) => {
                    let (ink, selected) = self.pieces[&id].badge.expect("missing badge rectangle");
                    badge::draw(data, stride, ink, Label::Window, selected);
                }
                Control::Highlight(_) => draw_strip(
                    data,
                    self.grid.width,
                    self.grid.height,
                    self.highlight
                        .as_ref()
                        .expect("highlight piece without highlight"),
                    pixels,
                ),
            },
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    Paint,
    Place,
    Remove,
}

/// SHM storage is written once, before the wl_buffer is created. The pool and
/// client fd can close immediately: the compositor retains its own reference.
/// Keep the wl_buffer proxy until the synchronized parent commit replaces or
/// detaches it. The storage is never reused, even if release has not arrived.
struct Buffer(WlBuffer);

const PARENT_PIXELS: (i32, i32) = (1, 1);

impl Buffer {
    fn new(
        shm: &WlShm,
        qh: &QueueHandle<UiState>,
        width: i32,
        height: i32,
        paint: impl FnOnce(&mut [u8], usize),
    ) -> Result<Self, Box<dyn Error>> {
        let stride = width
            .checked_mul(4)
            .ok_or("window control stride overflow")?;
        let size = stride
            .checked_mul(height)
            .filter(|&size| size > 0)
            .ok_or("invalid window control buffer size")?;
        let mut pixels = vec![0; size as usize];
        paint(&mut pixels, stride as usize);
        let mut file = tempfile::tempfile()?;
        file.write_all(&pixels)?;
        let pool = shm.create_pool(file.as_fd(), size, qh, ());
        let buffer = pool.create_buffer(0, width, height, stride, Format::Argb8888, qh, ());
        pool.destroy();
        Ok(Self(buffer))
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.0.destroy();
    }
}

fn damage(surface: &WlSurface, pixels: (i32, i32), logical: (i32, i32)) {
    if surface.version() >= 4 {
        surface.damage_buffer(0, 0, pixels.0, pixels.1);
    } else {
        surface.damage(0, 0, logical.0, logical.1);
    }
}

struct Globals<'a> {
    compositor: &'a WlCompositor,
    subcompositor: &'a WlSubcompositor,
    shm: &'a WlShm,
    viewporter: &'a WpViewporter,
}

struct Child {
    surface: WlSurface,
    subsurface: WlSubsurface,
    viewport: WpViewport,
    buffer: Option<Buffer>,
}

impl Child {
    fn new(
        globals: &Globals<'_>,
        qh: &QueueHandle<UiState>,
        parent: &WlSurface,
        id: Control,
    ) -> Self {
        let surface = globals.compositor.create_surface(qh, ());
        let subsurface = globals
            .subcompositor
            .get_subsurface(&surface, parent, qh, ());
        // Synchronized by default. Insert a new outline just above the parent
        // so it stays below the badges regardless of their creation order.
        if matches!(id, Control::Highlight(_)) {
            subsurface.place_above(parent);
        }
        let viewport = globals.viewporter.get_viewport(&surface, qh, ());
        let empty = globals.compositor.create_region(qh, ());
        surface.set_input_region(Some(&empty));
        empty.destroy();
        Self {
            surface,
            subsurface,
            viewport,
            buffer: None,
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        self.viewport.destroy();
        self.subsurface.destroy();
        self.surface.destroy();
    }
}

pub(in crate::wayland::selection) struct CompactOverlay {
    qh: QueueHandle<UiState>,
    parent: Option<Buffer>,
    destination: (i32, i32),
    parent_configured: bool,
    frame: Option<Frame>,
    children: BTreeMap<Control, Child>,
}

pub(in crate::wayland::selection) fn configure_compact(
    overlay: &mut OverlaySurface,
    qh: &QueueHandle<UiState>,
    (width, height): (i32, i32),
) {
    // These are virtual full-output dimensions used to rasterize the pieces.
    // No full-output buffer is allocated by the compact path.
    overlay.width = width;
    overlay.height = height;
    overlay
        .compact_window
        .get_or_insert_with(|| CompactOverlay {
            qh: qh.clone(),
            parent: None,
            destination: (0, 0),
            parent_configured: false,
            frame: None,
            children: BTreeMap::new(),
        });
}

impl CompactOverlay {
    pub(in crate::wayland::selection) fn ack_configure(&mut self) {
        // Even a configure that keeps the same geometry needs a commit to
        // apply the serial. No child repaint or buffer reattach is required.
        self.parent_configured = true;
    }

    fn render(
        &mut self,
        globals: &Globals<'_>,
        overlay: &mut OverlaySurface,
        frame: Frame,
    ) -> Result<(), Box<dyn Error>> {
        let changes = frame.changes(self.frame.as_ref());
        let destination = (overlay.logical_width, overlay.logical_height);
        let resized = self.destination != destination;
        let input_changed = self
            .frame
            .as_ref()
            .is_none_or(|old| old.input != frame.input);
        if changes.is_empty() && !resized && !input_changed && !self.parent_configured {
            return Ok(());
        }

        // Allocate before queuing any surface changes, so an I/O failure
        // cannot leave part of the window update pending on the parent.
        let mut painted = BTreeMap::new();
        for &(id, change) in &changes {
            if change == Change::Paint {
                painted.insert(id, frame.paint(globals.shm, &self.qh, id)?);
            }
        }
        if self.parent.is_none() {
            let (width, height) = PARENT_PIXELS;
            let transparent = Buffer::new(globals.shm, &self.qh, width, height, |_, _| {})?;
            overlay.surface.attach(Some(&transparent.0), 0, 0);
            damage(&overlay.surface, PARENT_PIXELS, destination);
            self.parent = Some(transparent);
        }
        if resized {
            // The parent stays 1×1 even when the virtual output raster and
            // the logical destination have the same size (the 1× case).
            let viewport = overlay.viewport.get_or_insert_with(|| {
                globals
                    .viewporter
                    .get_viewport(&overlay.surface, &self.qh, ())
            });
            viewport.set_destination(destination.0, destination.1);
            self.destination = destination;
        }
        if input_changed {
            set_badge_input(
                &overlay.surface,
                globals.compositor,
                &self.qh,
                frame.input.iter().copied(),
            );
        }

        let mut retired_children = Vec::new();
        let mut retired_buffers = Vec::new();
        for (id, change) in changes {
            if change == Change::Remove {
                let child = self.children.remove(&id).expect("removed control exists");
                child.surface.attach(None, 0, 0);
                child.surface.commit();
                retired_children.push(child);
                continue;
            }
            let child = self
                .children
                .entry(id)
                .or_insert_with(|| Child::new(globals, &self.qh, &overlay.surface, id));
            let piece = frame.pieces[&id];
            let old = self.frame.as_ref().and_then(|frame| frame.pieces.get(&id));
            if old.is_none_or(|old| {
                (old.logical.x, old.logical.y) != (piece.logical.x, piece.logical.y)
            }) {
                child
                    .subsurface
                    .set_position(piece.logical.x, piece.logical.y);
            }
            let resized = old.is_none_or(|old| {
                (old.logical.width, old.logical.height)
                    != (piece.logical.width, piece.logical.height)
            });
            if resized {
                child
                    .viewport
                    .set_destination(piece.logical.width, piece.logical.height);
            }
            if let Some(buffer) = painted.remove(&id) {
                child.surface.attach(Some(&buffer.0), 0, 0);
                damage(
                    &child.surface,
                    (piece.pixels.width, piece.pixels.height),
                    (piece.logical.width, piece.logical.height),
                );
                retired_buffers.extend(child.buffer.replace(buffer));
                child.surface.commit();
            } else if resized {
                child.surface.commit();
            }
        }
        overlay.surface.commit();
        self.parent_configured = false;
        // The parent commit applies child attachments, positions and input
        // together. Only now destroy any detached children or old buffers.
        drop(retired_children);
        drop(retired_buffers);
        overlay.buffers.clear();
        overlay.render_cache = None;
        self.frame = Some(frame);
        Ok(())
    }
}

pub(super) fn render_badges(state: &mut UiState) -> usize {
    let (Some(compositor), Some(subcompositor), Some(shm), Some(viewporter)) = (
        &state.compositor,
        &state.subcompositor,
        &state.shm,
        &state.viewporter,
    ) else {
        return 0;
    };
    let globals = Globals {
        compositor,
        subcompositor,
        shm,
        viewporter,
    };
    let picker = state.window_picker.as_mut().expect("active window picker");
    let mut satisfied = 0;
    for overlay in &mut state.overlays {
        let Some(mut compact) = overlay.compact_window.take() else {
            continue; // Wait for this layer surface's first configure.
        };
        let output = state
            .outputs
            .iter()
            .find(|output| output.info.global_name == overlay.output_name);
        let result = output.map_or(Ok(()), |output| {
            let grid = Grid {
                output: output.info.logical,
                width: overlay.width,
                height: overlay.height,
            };
            let frame = Frame::plan(grid, picker);
            compact.render(&globals, overlay, frame)
        });
        overlay.compact_window = Some(compact);
        if let Err(error) = result {
            picker.render_error = Some(error);
            break;
        }
        satisfied += 1;
    }
    satisfied
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::niri_appearance::Appearance;
    use crate::wayland::selection::WindowBadge;

    const GRID: Grid = Grid {
        output: LogicalRect {
            x: -2560,
            y: 120,
            width: 2560,
            height: 1440,
        },
        width: 3840,
        height: 2160,
    };

    fn rect(x: i32, y: i32, width: i32, height: i32) -> LogicalRect {
        LogicalRect {
            x,
            y,
            width,
            height,
        }
    }

    fn picker() -> WindowPicker {
        WindowPicker {
            badges: vec![
                WindowBadge {
                    id: 1,
                    rect: rect(-2105, 151, 60, 60),
                },
                WindowBadge {
                    id: 2,
                    rect: rect(-1800, 153, 60, 60),
                },
                WindowBadge {
                    id: 3,
                    rect: rect(120, 151, 60, 60),
                },
            ],
            highlight: Some(NativeHighlight {
                output: GRID.output,
                tile: [21.25, 16.75, 2500.5, 1394.5],
                appearance: Appearance::default(),
                urgent: false,
            }),
            ..WindowPicker::default()
        }
    }

    #[test]
    fn badge_padding_preserves_the_full_surface_raster_at_each_scale_phase() {
        for (width, height) in [(100, 80), (125, 100), (150, 120), (200, 160), (151, 119)] {
            let grid = Grid {
                output: rect(-100, 7, 100, 80),
                width,
                height,
            };
            for x in 0..=66 {
                let y = x % 47;
                let piece = grid.badge(rect(x - 100, y + 7, 34, 34), true).unwrap();
                let (ink, selected) = piece.badge.unwrap();
                assert!(selected);
                let local = rect(0, 0, piece.pixels.width, piece.pixels.height);
                assert_eq!(ink.intersection(local), Some(ink));
                assert_eq!(piece.pixels.x + ink.x, x * width / 100);
                assert_eq!(piece.pixels.y + ink.y, y * height / 80);
                assert_eq!(piece.pixels.x + ink.right(), (x + 34) * width / 100);
                assert_eq!(piece.pixels.y + ink.bottom(), (y + 34) * height / 80);
            }
        }
    }

    #[test]
    fn four_strips_share_fractional_edges_and_keep_shm_local() {
        let frame = Frame::plan(GRID, &picker());
        let [top, left, right, bottom] =
            [0, 1, 2, 3].map(|i| frame.pieces[&Control::Highlight(i)].pixels);
        assert_eq!(top.bottom(), left.y);
        assert_eq!(top.bottom(), right.y);
        assert_eq!(bottom.y, left.bottom());
        assert_eq!(bottom.y, right.bottom());
        assert_eq!(top.x, left.x);
        assert_eq!(top.right(), right.right());
        assert_eq!(bottom.x, left.x);
        assert_eq!(bottom.right(), right.right());
        assert!(left.right() < right.x);

        let badge = frame.pieces[&Control::Badge(1)];
        // The buffer includes transparent padding; the actual badge stays
        // at the same floored pixel edges as the full-output renderer.
        assert_eq!(badge.logical, rect(454, 30, 61, 61));
        assert_eq!(badge.pixels, rect(681, 45, 92, 92));
        assert_eq!(badge.badge, Some((rect(1, 1, 90, 90), false)));
        assert_eq!(frame.input, [rect(455, 31, 60, 60), rect(760, 33, 60, 60)]);
        assert!(!frame.pieces.contains_key(&Control::Badge(3)));

        let area = |rect: LogicalRect| rect.width * rect.height;
        let parent_area = PARENT_PIXELS.0 * PARENT_PIXELS.1;
        let total = parent_area
            + frame
                .pieces
                .values()
                .map(|piece| area(piece.pixels))
                .sum::<i32>();
        assert_eq!(parent_area * 4, 4);
        assert!(total * 20 < GRID.width * GRID.height);

        let mut picker = picker();
        picker.highlight.as_mut().unwrap().tile = [-0.5, -0.5, 2561., 1441.];
        let clipped = Frame::plan(GRID, &picker);
        for piece in clipped.pieces.values() {
            assert_eq!(
                piece.logical.intersection(rect(0, 0, 2560, 1440)),
                Some(piece.logical)
            );
            assert_eq!(
                piece.pixels.intersection(rect(0, 0, 3840, 2160)),
                Some(piece.pixels)
            );
        }
    }

    #[derive(Default)]
    struct MockControls {
        visible: BTreeMap<Control, (LogicalRect, usize)>,
        frame: Option<Frame>,
        paints: usize,
        retired: usize,
    }

    impl MockControls {
        fn commit(&mut self, frame: Frame) {
            for (id, change) in frame.changes(self.frame.as_ref()) {
                match change {
                    Change::Paint => {
                        self.paints += 1;
                        if self
                            .visible
                            .insert(id, (frame.pieces[&id].logical, self.paints))
                            .is_some()
                        {
                            self.retired += 1;
                        }
                    }
                    Change::Place => {
                        self.visible.get_mut(&id).unwrap().0 = frame.pieces[&id].logical
                    }
                    Change::Remove => {
                        self.visible.remove(&id).unwrap();
                        self.retired += 1;
                    }
                }
            }
            assert_eq!(self.paints - self.retired, self.visible.len());
            self.frame = Some(frame);
        }
    }

    #[test]
    fn move_toggle_rescale_and_hide_only_update_affected_controls() {
        let mut picker = picker();
        let mut mock = MockControls::default();
        mock.commit(Frame::plan(GRID, &picker));
        let paints = mock.paints;
        assert_eq!(paints, 6);
        let badge = Control::Badge(1);
        let (original, buffer) = mock.visible[&badge];
        mock.commit(Frame::plan(GRID, &picker));
        assert_eq!(mock.paints, paints);

        picker.badges[0].rect.x += 2;
        mock.commit(Frame::plan(GRID, &picker));
        assert_eq!(
            mock.visible[&badge],
            (
                LogicalRect {
                    x: original.x + 2,
                    ..original
                },
                buffer
            )
        );
        assert_eq!(mock.paints, paints);

        picker.selected.insert(1);
        let unchanged = mock.visible[&Control::Badge(2)];
        mock.commit(Frame::plan(GRID, &picker));
        assert_eq!(mock.paints, paints + 1);
        assert_eq!(mock.retired, 1);
        assert_eq!(mock.visible[&Control::Badge(2)], unchanged);

        let unscaled = Grid {
            width: GRID.output.width,
            height: GRID.output.height,
            ..GRID
        };
        mock.commit(Frame::plan(unscaled, &picker));
        assert_eq!(mock.paints, paints + 7);
        assert_eq!(mock.retired, 7);
        assert_eq!(mock.frame.as_ref().unwrap().pieces[&badge].pixels.width, 60);

        // The layout can hide every control in overview and restore it
        // later. Hidden surfaces and replaced buffers do not accumulate.
        for _ in 0..8 {
            let hidden = Frame::plan(unscaled, &WindowPicker::default());
            assert!(hidden.input.is_empty());
            mock.commit(hidden);
            assert!(mock.visible.is_empty());
            assert_eq!(mock.retired, mock.paints);
            mock.commit(Frame::plan(unscaled, &picker));
            assert_eq!(mock.visible.len(), 6);
        }
    }
}

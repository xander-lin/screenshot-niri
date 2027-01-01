use std::collections::HashSet;
use std::error::Error;

use wayland_client::QueueHandle;

use super::badge::{self, Label};
use super::{queue_render, DragState, SelectionSession, UiState, WindowAction};
use crate::geometry::LogicalRect;
use crate::niri_appearance::Appearance;

mod compact;
mod highlight;

pub(super) use compact::{configure_compact, CompactOverlay};

pub(super) fn uses_compact(state: &UiState) -> bool {
    state.window_picker.is_some()
        && compact_available(state.subcompositor.is_some(), state.viewporter.is_some())
}

fn compact_available(subcompositor: bool, viewporter: bool) -> bool {
    !cfg!(feature = "window-full-overlay") && subcompositor && viewporter
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WindowBadge {
    pub(crate) id: u64,
    pub(crate) rect: LogicalRect,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NativeHighlight {
    pub(crate) output: LogicalRect,
    pub(crate) tile: [f32; 4],
    pub(crate) appearance: Appearance,
    pub(crate) urgent: bool,
}

#[derive(Default, PartialEq)]
pub(crate) struct PickerLayout {
    pub(crate) badges: Vec<WindowBadge>,
    pub(crate) highlight: Option<NativeHighlight>,
}

#[derive(PartialEq)]
pub(super) struct WindowFrame {
    badges: Vec<(LogicalRect, bool)>,
    highlight: Option<NativeHighlight>,
}

#[derive(Default)]
pub(super) struct WindowPicker {
    badges: Vec<WindowBadge>,
    highlight: Option<NativeHighlight>,
    pub(super) selected: HashSet<u64>,
    render_error: Option<Box<dyn Error>>,
}

impl WindowPicker {
    pub(super) fn toggle_at(&mut self, x: i32, y: i32) -> bool {
        let Some(badge) = self
            .badges
            .iter()
            .find(|badge| badge::contains(badge.rect, x, y))
        else {
            return false;
        };
        if !self.selected.remove(&badge.id) {
            self.selected.insert(badge.id);
        }
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowNavigation {
    Left,
    Right,
    Up,
    Down,
}

pub(crate) enum WindowOutcome {
    Selected(HashSet<u64>),
    ReturnToNormal,
    Cancelled,
}

/// Cancel and return end the picker immediately. Confirmation waits for all
/// navigation received before it, even when Wayland dispatched them together.
fn next_window_input(state: &mut UiState) -> Result<Option<WindowNavigation>, WindowOutcome> {
    if state.drag == DragState::Cancelled {
        state.window_navigation.clear();
        return Err(WindowOutcome::Cancelled);
    }
    if state.window_action == Some(WindowAction::ReturnToNormal) {
        state.window_navigation.clear();
        return Err(WindowOutcome::ReturnToNormal);
    }
    if let Some(direction) = state.window_navigation.pop_front() {
        return Ok(Some(direction));
    }
    if state.window_action == Some(WindowAction::Confirm) {
        let picker = state.window_picker.as_mut().expect("active window picker");
        return Err(WindowOutcome::Selected(std::mem::take(
            &mut picker.selected,
        )));
    }
    Ok(None)
}

fn enter_window_picker(state: &mut UiState, qh: &QueueHandle<UiState>) {
    state.window_action = None;
    if state.window_picker.is_some() {
        return;
    }
    state.window_picker = Some(WindowPicker::default());
    let had_frozen_frames = !state.frozen_outputs.is_empty();
    state.frozen_outputs.clear();
    if uses_compact(state) {
        let outputs: Vec<_> = state
            .overlays
            .iter()
            .map(|overlay| overlay.output_name)
            .collect();
        for output in outputs {
            super::refresh_overlay_surface(state, output, qh);
        }
        return;
    }
    for overlay in &mut state.overlays {
        overlay.render_cache = None;
        if had_frozen_frames {
            // Even a buffer with initialized == false may contain a frozen
            // image: H invalidates that flag without clearing its pixels.
            let whole_buffer = LogicalRect {
                x: 0,
                y: 0,
                width: overlay.width,
                height: overlay.height,
            };
            for buffer in &mut overlay.buffers {
                buffer.window_footprint.clear();
                buffer.window_footprint.push(whole_buffer);
            }
        }
    }
}

impl SelectionSession {
    pub(crate) fn close_window_picker(self) -> Result<(), Box<dyn Error>> {
        drop(self.state);
        // Another Wayland connection is about to freeze the desktop. Wait for
        // our layer surfaces to be destroyed before it starts its screencopy.
        self.conn.roundtrip()?;
        Ok(())
    }

    pub(crate) fn run_window_picker(
        &mut self,
        mut update: impl FnMut(Option<WindowNavigation>) -> Result<Option<PickerLayout>, Box<dyn Error>>,
    ) -> Result<WindowOutcome, Box<dyn Error>> {
        enter_window_picker(&mut self.state, &self.event_queue.handle());
        self.update_badge_input()?;
        loop {
            if let Some(error) = self
                .state
                .window_picker
                .as_mut()
                .and_then(|picker| picker.render_error.take())
            {
                return Err(error);
            }
            let navigation = match next_window_input(&mut self.state) {
                Ok(navigation) => navigation,
                Err(outcome) => return Ok(outcome),
            };
            if let Some(layout) = update(navigation)? {
                let picker = self
                    .state
                    .window_picker
                    .as_mut()
                    .expect("active window picker");
                let highlight_changed = picker.highlight != layout.highlight;
                picker.highlight = layout.highlight;
                if picker.badges != layout.badges {
                    picker.badges = layout.badges;
                    self.update_badge_input()?;
                } else if highlight_changed {
                    queue_render(&mut self.state, false);
                }
            }
            if navigation.is_some()
                && (!self.state.window_navigation.is_empty()
                    || self.state.window_action == Some(WindowAction::Confirm))
            {
                continue;
            }
            // The IPC event stream is nonblocking; wake often enough to follow
            // placement changes without making the Wayland connection wait on it.
            super::flush_render_request(&mut self.state);
            self.dispatch_poll(24)?;
        }
    }

    fn update_badge_input(&mut self) -> Result<(), Box<dyn Error>> {
        if uses_compact(&self.state) {
            queue_render(&mut self.state, false);
            return Ok(());
        }
        let qh = self.event_queue.handle();
        let compositor = self
            .state
            .compositor
            .as_ref()
            .ok_or("missing wl_compositor")?;
        let picker = self
            .state
            .window_picker
            .as_ref()
            .expect("active window picker");
        for overlay in &self.state.overlays {
            let Some(output) = self
                .state
                .outputs
                .iter()
                .find(|o| o.info.global_name == overlay.output_name)
            else {
                continue;
            };
            let output = output.info.logical;
            set_badge_input(
                &overlay.surface,
                compositor,
                &qh,
                local_badge_input(picker, output),
            );
            overlay.surface.commit();
        }
        queue_render(&mut self.state, false);
        Ok(())
    }
}

fn local_badge_input(
    picker: &WindowPicker,
    output: LogicalRect,
) -> impl Iterator<Item = LogicalRect> + '_ {
    picker.badges.iter().filter_map(move |badge| {
        let rect = badge.rect;
        rect.intersection(output)?;
        Some(LogicalRect {
            x: rect.x - output.x,
            y: rect.y - output.y,
            ..rect
        })
    })
}

fn set_badge_input(
    surface: &super::WlSurface,
    compositor: &super::WlCompositor,
    qh: &QueueHandle<UiState>,
    badges: impl IntoIterator<Item = LogicalRect>,
) {
    let region = compositor.create_region(qh, ());
    for rect in badges {
        let radius = f64::from(rect.width) / 2.0;
        for row in 0..rect.height {
            let dy = f64::from(row) + 0.5 - radius;
            let half = (radius * radius - dy * dy).sqrt();
            let x0 = (radius - half - 0.5).ceil() as i32;
            let x1 = (radius + half + 0.5).floor() as i32;
            if x0 < x1 {
                region.add(rect.x + x0, rect.y + row, x1 - x0, 1);
            }
        }
    }
    surface.set_input_region(Some(&region));
    region.destroy();
}

pub(super) fn render_badges(state: &mut UiState) -> usize {
    if uses_compact(state) {
        return compact::render_badges(state);
    }
    let picker = state.window_picker.as_ref().expect("active window picker");
    let mut satisfied = 0;
    for overlay in &mut state.overlays {
        let Some(output) = state
            .outputs
            .iter()
            .find(|o| o.info.global_name == overlay.output_name)
        else {
            continue;
        };
        let badges: Vec<_> = picker
            .badges
            .iter()
            .filter_map(|badge| {
                let rect = super::selected_buffer_rect(
                    output.info,
                    badge.rect,
                    overlay.width,
                    overlay.height,
                )?;
                Some((rect, picker.selected.contains(&badge.id)))
            })
            .collect();
        let frame = WindowFrame {
            badges,
            highlight: picker
                .highlight
                .as_ref()
                .filter(|ring| ring.output == output.info.logical)
                .cloned(),
        };
        if overlay.window_frame.as_ref() == Some(&frame) {
            satisfied += 1;
            continue;
        }
        let Some(buffer) = overlay.buffers.iter_mut().find(|b| b.available) else {
            continue;
        };
        let data = unsafe { std::slice::from_raw_parts_mut(buffer.data, buffer.size) };
        draw_window_frame(
            data,
            overlay.width,
            overlay.height,
            &frame,
            &mut buffer.window_footprint,
        );
        overlay.surface.attach(Some(&buffer.buffer), 0, 0);
        overlay
            .surface
            .damage_buffer(0, 0, overlay.width, overlay.height);
        overlay.surface.commit();
        buffer.available = false;
        overlay.window_frame = Some(frame);
        satisfied += 1;
    }
    satisfied
}

fn draw_window_frame(
    data: &mut [u8],
    width: i32,
    height: i32,
    frame: &WindowFrame,
    footprint: &mut Vec<LogicalRect>,
) {
    let stride = width as usize * 4;
    for rect in footprint.drain(..) {
        let start = rect.y as usize * stride;
        let end = rect.bottom() as usize * stride;
        if rect.width == width {
            data[start..end].fill(0);
        } else {
            let columns = rect.x as usize * 4..rect.right() as usize * 4;
            for row in data[start..end].chunks_exact_mut(stride) {
                row[columns.clone()].fill(0);
            }
        }
    }
    if let Some(ring) = &frame.highlight {
        highlight::draw(data, width, height, ring, footprint);
    }
    for &(rect, selected) in &frame.badges {
        badge::draw(data, stride, rect, Label::Window, selected);
        footprint.push(rect);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wayland::selection::{
        apply_key_action, resolve_key_action, CaptureAction, OutputPositionSource, OutputRuntime,
        OutputSizeSource, OverlaySurface, KEY_DOWN, KEY_E, KEY_ENTER, KEY_ESC, KEY_LEFT, KEY_P,
        KEY_RIGHT, KEY_W,
    };

    #[test]
    fn compact_backend_requires_both_protocols_and_a_default_build() {
        assert!(!compact_available(false, false));
        assert!(!compact_available(false, true));
        assert!(!compact_available(true, false));
        assert_eq!(
            compact_available(true, true),
            !cfg!(feature = "window-full-overlay")
        );
    }

    #[test]
    fn navigation_before_each_confirmation_is_consumed_in_order() {
        for (confirm_key, expected) in [
            (KEY_ENTER, CaptureAction::Save),
            (KEY_E, CaptureAction::Edit),
            (KEY_P, CaptureAction::Pin),
        ] {
            let mut state = UiState::unbound(Vec::new(), false, 1);
            state.window_picker = Some(WindowPicker::default());
            // Same dispatch batch: only directions preceding confirmation
            // should reach the layout callback.
            for key in [
                KEY_LEFT,
                KEY_LEFT,
                KEY_DOWN,
                confirm_key,
                KEY_RIGHT,
                KEY_ESC,
                KEY_P,
            ] {
                let action = resolve_key_action(&state, key);
                apply_key_action(&mut state, action);
            }
            for expected in [
                WindowNavigation::Left,
                WindowNavigation::Left,
                WindowNavigation::Down,
            ] {
                assert!(
                    matches!(next_window_input(&mut state), Ok(Some(direction)) if direction == expected)
                );
            }
            let result = next_window_input(&mut state);
            assert!(matches!(result, Err(WindowOutcome::Selected(ids)) if ids.is_empty()));
            assert_eq!(state.capture_action, Some(expected));
        }
    }

    #[test]
    fn cancellation_and_return_discard_queued_navigation() {
        for terminal_key in [KEY_ESC, KEY_W] {
            let mut state = UiState::unbound(Vec::new(), false, 1);
            state.window_picker = Some(WindowPicker::default());
            for key in [KEY_LEFT, terminal_key, KEY_E] {
                let action = resolve_key_action(&state, key);
                apply_key_action(&mut state, action);
            }
            let outcome = next_window_input(&mut state);
            assert!(matches!(
                (terminal_key, outcome),
                (KEY_ESC, Err(WindowOutcome::Cancelled))
                    | (KEY_W, Err(WindowOutcome::ReturnToNormal))
            ));
            assert!(state.window_navigation.is_empty());
            assert!(state.capture_action.is_none());
        }
    }

    #[test]
    fn alternating_window_buffers_match_a_full_clear_for_every_frame() {
        let (width, height) = (96, 72);
        let whole = LogicalRect {
            x: 0,
            y: 0,
            width,
            height,
        };
        let output = LogicalRect {
            x: -40,
            y: 30,
            width: 64,
            height: 48,
        };
        let mut appearance = Appearance::default();
        appearance.border.enabled = true;
        appearance.border.width = 2.5;
        appearance.ring.width = 1.5;
        appearance.radii = [2.4, 5.2, 4., 7.7];
        let badge = LogicalRect {
            x: 44,
            y: 28,
            width: 15,
            height: 15,
        };
        let make_frame = |tile, badges| WindowFrame {
            badges,
            highlight: Some(NativeHighlight {
                output,
                tile,
                appearance: appearance.clone(),
                urgent: false,
            }),
        };
        let hidden = || WindowFrame {
            badges: Vec::new(),
            highlight: None,
        };
        let frames = [
            make_frame([6.7, 5.2, 50.1, 38.3], vec![(badge, false)]),
            make_frame([-4.4, 18.3, 43.4, 35.6], vec![(badge, true)]),
            make_frame([44., -3.2, 36., 24.7], Vec::new()),
            WindowFrame {
                badges: vec![(badge, false)],
                highlight: None,
            },
            make_frame([10., 4., 40., 1.], Vec::new()),
            hidden(),
            hidden(),
        ];
        let bytes = (width * height * 4) as usize;

        // Test both newly allocated SHM and buffers previously used for opaque
        // screenshots. The last two frames hide all controls on both buffers.
        for from_frozen in [false, true] {
            let first_footprint = if from_frozen { vec![whole] } else { Vec::new() };
            let mut footprints = [first_footprint.clone(), first_footprint];
            let mut buffers = [vec![0; bytes], vec![0; bytes]];
            if from_frozen {
                for (index, buffer) in buffers.iter_mut().enumerate() {
                    for pixel in buffer.chunks_exact_mut(4) {
                        pixel.copy_from_slice(&[21, 33, 99 + index as u8, 255]);
                    }
                }
            }
            let mut reference = vec![0; bytes];
            for (index, frame) in frames.iter().enumerate() {
                let buffer = index % buffers.len();
                reference.fill(0);
                draw_window_frame(&mut reference, width, height, frame, &mut Vec::new());
                draw_window_frame(
                    &mut buffers[buffer],
                    width,
                    height,
                    frame,
                    &mut footprints[buffer],
                );
                assert_eq!(buffers[buffer], reference, "frame {index}, buffer {buffer}");
                if index == 0 {
                    let footprint = &footprints[buffer];
                    assert!(footprint.len() <= 2 * 4 + 1);
                    assert!(footprint
                        .iter()
                        .all(|rect| rect.intersection(whole) == Some(*rect)));
                    let interior = LogicalRect {
                        x: 32,
                        y: 37,
                        width: 1,
                        height: 1,
                    };
                    assert!(footprint
                        .iter()
                        .all(|rect| rect.intersection(interior).is_none()));
                }
            }
            assert!(footprints.iter().all(Vec::is_empty));
        }
    }

    #[test]
    fn a_full_redraw_uses_the_window_picker_even_with_no_badges() {
        use std::os::unix::net::UnixStream;
        use wayland_client::protocol::{wl_output::WlOutput, wl_surface::WlSurface};
        use wayland_client::{Connection, Proxy};
        use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::ZwlrLayerSurfaceV1;

        let (client, _peer) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(client).unwrap();
        let backend = conn.backend().downgrade();
        let mut state = UiState::unbound(Vec::new(), false, 1);
        state.window_picker = Some(WindowPicker::default());
        state.outputs.push(OutputRuntime {
            info: crate::geometry::OutputInfo {
                global_name: 1,
                logical: LogicalRect {
                    x: 0,
                    y: 0,
                    width: 100,
                    height: 100,
                },
                scale: 2,
            },
            output: WlOutput::inert(backend.clone()),
            xdg_output: None,
            size: OutputSizeSource {
                native_mode: Some((150, 150)),
                ..Default::default()
            },
            position: OutputPositionSource::default(),
        });
        // A transparent window frame is on screen and no new buffer is free.
        // The window renderer counts this surface as satisfied; the live dim
        // renderer would instead queue a mask for the next buffer release.
        state.overlays.push(OverlaySurface {
            output_name: 1,
            viewport: None,
            fractional_scale: None,
            preferred_scale: 180,
            surface: WlSurface::inert(backend.clone()),
            layer_surface: ZwlrLayerSurfaceV1::inert(backend),
            buffers: Vec::new(),
            render_cache: None,
            screen_badge: None,
            window_frame: Some(WindowFrame {
                badges: Vec::new(),
                highlight: None,
            }),
            compact_window: None,
            width: 150,
            height: 150,
            logical_width: 100,
            logical_height: 100,
            configured: true,
        });
        queue_render(&mut state, true);
        assert!(state.pending_render.is_none());
    }

    #[test]
    fn selection_follows_window_identity_when_badges_move_between_workspaces() {
        let original = LogicalRect {
            x: 10,
            y: 10,
            width: 36,
            height: 36,
        };
        let moved = LogicalRect {
            x: 55,
            y: 10,
            ..original
        };
        let mut picker = WindowPicker {
            badges: vec![WindowBadge {
                id: 1,
                rect: original,
            }],
            ..Default::default()
        };
        assert!(!picker.toggle_at(10, 10));
        assert!(picker.toggle_at(28, 28));
        picker.badges = vec![WindowBadge {
            id: 2,
            rect: original,
        }];
        assert!(picker.toggle_at(28, 28));
        assert_eq!(picker.selected, HashSet::from([1, 2]));
        picker.badges = vec![WindowBadge { id: 1, rect: moved }];
        assert!(!picker.toggle_at(28, 28));
        assert!(picker.toggle_at(73, 28));
        assert_eq!(picker.selected, HashSet::from([2]));
    }
}

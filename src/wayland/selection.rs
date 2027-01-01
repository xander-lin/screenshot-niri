use std::borrow::Cow;
use std::error::Error;
use std::time::Duration;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};

use wayland_client::protocol::{
    wl_buffer::WlBuffer,
    wl_compositor::WlCompositor,
    wl_keyboard::{self, WlKeyboard},
    wl_output::{self, WlOutput},
    wl_pointer::{self, WlPointer},
    wl_region::WlRegion,
    wl_registry::{self, WlRegistry},
    wl_seat::{self, Capability, WlSeat},
    wl_shm::{Format, WlShm},
    wl_shm_pool::WlShmPool,
    wl_subcompositor::WlSubcompositor,
    wl_subsurface::WlSubsurface,
    wl_surface::WlSurface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport,
    wp_viewporter::WpViewporter,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

use crate::config::shortcuts::{
    Shortcuts, KEY_C, KEY_DIGIT_FIRST, KEY_DIGIT_LAST, KEY_DOWN, KEY_E, KEY_ENTER, KEY_ESC, KEY_H,
    KEY_KPENTER, KEY_L, KEY_LEFT, KEY_P, KEY_R, KEY_RIGHT, KEY_S, KEY_SPACE, KEY_UP, KEY_W, KEY_ZERO,
};
use crate::config::Config;
use crate::geometry::{LogicalRect, OutputInfo, SelectedViewport};
use crate::image::Image;
use crate::stitch::parallel::helper_threads;
use crate::wayland::screencopy::{swaps_axes, CapturedOutput};
use std::collections::{HashSet, VecDeque};

pub(crate) mod badge;
mod window;
pub(crate) use window::{NativeHighlight, PickerLayout, WindowBadge, WindowNavigation, WindowOutcome};
use window::{WindowFrame, WindowPicker};

const BTN_LEFT: u32 = 0x110;
/// Buffers per overlay: two — one on screen, one committed and awaiting display.
///
/// The overlay only ever paints a dim mask, a hole, a border and the stitched
/// preview, and it commits only when one of those changes. A third buffer was
/// reserved for the case where a compositor holds a buffer for a whole frame
/// while the client produces the next one, which would starve a two-buffer
/// rotation into a self-sustaining stall (no free buffer → no commit → no swap
/// → no release). Measured on niri 26.04 with two outputs it does not happen:
/// the preview at `--fps` keeps committing and releases arrive in time. If a
/// compositor is ever found that does hold a frame, this is the constant to
/// raise — the cost is a full-resolution RGBA set per overlay (8.1 MB at
/// 1920x1080).
const OVERLAY_BUFFER_COUNT: usize = 2;
/// Logical-pixel snap range around each selection edge in edit mode.
const EDGE_SNAP_RANGE: i32 = 8;
/// Smallest selection kept while dragging an edge.
const MIN_SELECTION_SIZE: i32 = 8;
const OVERLAY_OUTSIDE_MASK_BGRA: [u8; 4] = [0, 0, 0, 110];
const OVERLAY_SELECTED_TRANSPARENT_BGRA: [u8; 4] = [0, 0, 0, 0];
const OVERLAY_BORDER_WHITE_BGRA: [u8; 4] = [255, 255, 255, 255];
/// Border colour while the debug canvas view is shown: the box is displaying the
/// stitched canvas instead of the real screen, which is a state the user must be
/// able to tell apart at a glance.
const OVERLAY_DEBUG_BORDER_BGRA: [u8; 4] = [0, 220, 255, 255];
/// Warning border: white mixed into red (50/50). Used for a selection the
/// pointer is dragging across outputs and for stitcher refusals — lighter
/// than pure red so it reads as "attention", distinct from the plain white
/// selection border at any background brightness.
const OVERLAY_BORDER_WHITE_RED_BGRA: [u8; 4] = [128, 128, 255, 255];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionOutcome {
    Selected(SelectedViewport),
    LongModeRequested(SelectedViewport),
    WindowModeRequested,
    Cancelled,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureAction {
    #[default]
    Save,
    Edit,
    Pin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowAction {
    Open,
    Confirm,
    ReturnToNormal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragState {
    Idle,
    Dragging { origin_x: i32, origin_y: i32, current_x: i32, current_y: i32 },
    Finished(LogicalRect),
    Cancelled,
}

impl DragState {
    fn begin(&mut self, x: i32, y: i32) {
        *self = Self::Dragging { origin_x: x, origin_y: y, current_x: x, current_y: y };
    }

    fn update(&mut self, x: i32, y: i32) -> bool {
        if let Self::Dragging { origin_x, origin_y, current_x, current_y } = *self {
            if current_x == x && current_y == y {
                return false;
            }
            *self = Self::Dragging { origin_x, origin_y, current_x: x, current_y: y };
            return true;
        }
        false
    }

    fn finish(&mut self, x: i32, y: i32) {
        if let Self::Dragging { origin_x, origin_y, .. } = *self {
            *self = Self::Finished(LogicalRect::from_points(origin_x, origin_y, x, y));
        }
    }

    fn current_rect(self) -> Option<LogicalRect> {
        match self {
            Self::Dragging { origin_x, origin_y, current_x, current_y } => Some(LogicalRect::from_points(origin_x, origin_y, current_x, current_y)),
            Self::Finished(rect) => Some(rect),
            Self::Idle | Self::Cancelled => None,
        }
    }

    fn selected_rect(self) -> Option<LogicalRect> {
        match self {
            Self::Finished(rect) => Some(rect),
            _ => None,
        }
    }

    fn is_terminal(self) -> bool {
        matches!(self, Self::Finished(_) | Self::Cancelled)
    }

    fn is_finished(self) -> bool {
        matches!(self, Self::Finished(_))
    }

    fn finished_rect_mut(&mut self) -> Option<&mut LogicalRect> {
        match self {
            Self::Finished(rect) => Some(rect),
            _ => None,
        }
    }
}

struct OverlayBuffer {
    size: usize,
    data: *mut u8,
    _fd: OwnedFd,
    pool: WlShmPool,
    buffer: WlBuffer,
    available: bool,
    initialized: bool,
    last_selected: Option<LogicalRect>,
    screen_badge: Option<ScreenBadge>,
    /// Window-picker pixels to clear before this buffer is reused. Fresh SHM is zeroed.
    window_footprint: Vec<LogicalRect>,
    /// UiState::live_state_seq value this buffer was last committed with.
    live_seq: u64,
    live_paint: LivePaint,
}

impl Drop for OverlayBuffer {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
        if !self.data.is_null() && self.size != 0 {
            unsafe {
                libc::munmap(self.data.cast(), self.size);
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct BufferId {
    output_name: u32,
    index: usize,
}

struct OutputRuntime {
    info: OutputInfo,
    output: WlOutput,
    xdg_output: Option<ZxdgOutputV1>,
    size: OutputSizeSource,
    /// Where the compositor placed this output, from both sources that report
    /// it. Kept as a field so the resolution can be tested without standing up
    /// Wayland proxies.
    position: OutputPositionSource,
}

impl OutputRuntime {
    /// Copies whatever position is currently known into `info.logical`.
    fn resolve_logical_position(&mut self) {
        if let Some((x, y)) = self.position.resolve() {
            self.info.logical.x = x;
            self.info.logical.y = y;
        }
    }

    fn resolve_logical_size(&mut self) {
        if let Some((width, height)) = self.size.logical() {
            self.info.logical.width = width;
            self.info.logical.height = height;
        }
    }
}

/// Where an output sits, from the two events that can say so.
///
/// `logical_position` (`zxdg_output_v1`) wins: it is the layout coordinate the
/// session's rectangles are expressed in. `geometry` (`wl_output`) is the
/// fallback for a compositor without the xdg output manager; without it every
/// output would keep the `(0, 0)` placeholder it was seeded with, collapsing a
/// multi-screen desktop into one rectangle at the origin — and any selection
/// there would then look like it spans outputs. The protocol calls `geometry`
/// "partial information" and steers clients to `logical_position` instead,
/// which is why it is only ever the fallback: on a compositor that scales
/// outputs it may report pixels where the layout is in logical units.
///
/// Both arrive as independent events in no fixed order, so neither handler
/// decides on its own — each records what it saw and the position is resolved
/// from both. That is what stops a `geometry` landing *after* a
/// `logical_position` from overwriting it.
#[derive(Debug, Clone, Copy, Default)]
struct OutputPositionSource {
    logical: Option<(i32, i32)>,
    geometry: Option<(i32, i32)>,
}

impl OutputPositionSource {
    fn resolve(self) -> Option<(i32, i32)> {
        self.logical.or(self.geometry)
    }

    fn set_logical(&mut self, x: i32, y: i32) {
        self.logical = Some((x, y));
    }

    fn set_geometry(&mut self, x: i32, y: i32) {
        self.geometry = Some((x, y));
    }
}

#[derive(Default)]
struct OutputSizeSource {
    /// Current mode in native axes, before the geometry transform.
    native_mode: Option<(i32, i32)>,
    transform: Option<wl_output::Transform>,
    xdg_logical: Option<(i32, i32)>,
}

impl OutputSizeSource {
    fn display_mode(&self) -> Option<(i32, i32)> {
        let (width, height) = self.native_mode?;
        if self.transform.is_some_and(swaps_axes) {
            Some((height, width))
        } else {
            Some((width, height))
        }
    }

    fn logical(&self) -> Option<(i32, i32)> {
        // Without xdg_output, keep the pixel-size fallback in display axes.
        self.xdg_logical.or_else(|| self.display_mode())
    }
}

struct OverlaySurface {
    output_name: u32,
    viewport: Option<WpViewport>,
    /// Kept alive for the surface's lifetime so `preferred_scale` events keep
    /// arriving; nothing reads the proxy itself after construction.
    fractional_scale: Option<WpFractionalScaleV1>,
    /// Output's preferred scale in 120ths (wp_fractional_scale_v1); 120 until
    /// the compositor says otherwise.
    preferred_scale: i32,
    surface: WlSurface,
    layer_surface: ZwlrLayerSurfaceV1,
    buffers: Vec<OverlayBuffer>,
    render_cache: Option<OverlayRenderCache>,
    /// Last numbered badge committed to the surface, possibly from a different buffer.
    screen_badge: Option<ScreenBadge>,
    /// Badges and their selection state in the last committed window frame.
    window_frame: Option<WindowFrame>,
    compact_window: Option<window::CompactOverlay>,
    /// Buffer size in pixels. On a fractionally scaled output this is the
    /// frozen capture's pixel size (larger than the logical size), so the
    /// frozen image is displayed one buffer pixel per output pixel; a
    /// wp_viewport maps it back onto the logical surface.
    width: i32,
    height: i32,
    /// Surface size in logical pixels, as configured by the compositor.
    logical_width: i32,
    logical_height: i32,
    /// Set once the layer surface has been configured.
    ///
    /// Before that there is no agreed surface size and the client must not
    /// attach a buffer. `wp_fractional_scale_v1.preferred_scale` arrives on the
    /// surface's first commit, so it can be dispatched *before* the layer
    /// configure — buffer creation and rendering therefore wait for the
    /// configure, which is also where the logical size comes from.
    configured: bool,
}

/// Marks an overlay as being on the frozen-image path, and how big its buffer is.
///
/// It used to hold two whole buffers of pixels — `base` (the frozen frame) and
/// `dimmed` (that frame composited under the dim mask) — 8.1 MB each per output
/// at 1920x1080. Neither is storage: `base` is the frozen capture itself
/// (sampled directly, an identity when the buffer and the capture
/// share a grid) and `dimmed` is `base` composited under one constant mask. On a
/// two-output session that was 33 MB of duplication, and `H` rebuilt all of it on
/// every press. Both are now computed per pixel from the frozen frame, which the
/// session already holds once.
struct OverlayRenderCache {
    width: i32,
    height: i32,
}

struct FrozenOutput {
    info: OutputInfo,
    width: i32,
    height: i32,
    stride: i32,
    /// The frame as captured **without** the compositor's cursor overlay, which
    /// is what the selection overlay shows by default (`H` flips it).
    data: Vec<u8>,
    /// What the with-cursor capture adds to it.
    cursor_delta: CursorDelta,
}

type CursorPixel = (u32, [u8; 4]);
type CursorPatchRow = (u32, Vec<CursorPixel>);

/// A static desktop generally differs only under the pointer. Video and fast
/// scrolling can change most of the frame; keep the original second capture
/// in that case, since each sparse entry costs more than one pixel.
enum CursorDelta {
    /// Only changed rows, with every differing pixel sorted by x.
    Sparse(Vec<CursorPatchRow>),
    Dense(Vec<u8>),
}

#[derive(Clone, Copy)]
enum CursorRow<'a> {
    Unchanged,
    Sparse(&'a [CursorPixel]),
    Dense(&'a [u8]),
}

impl CursorRow<'_> {
    fn pixel(self, base: Option<&[u8]>, offset: usize) -> [u8; 4] {
        let Some(base) = base.and_then(|row| row.get(offset..offset + 4)) else {
            return [0, 0, 0, 255];
        };
        match self {
            Self::Unchanged => {}
            Self::Sparse(pixels) => {
                let x = (offset / 4) as u32;
                if let Ok(index) = pixels.binary_search_by_key(&x, |(x, _)| *x) {
                    return pixels[index].1;
                }
            }
            Self::Dense(row) => {
                let cursor = &row[offset..offset + 4];
                // As on the sparse path, changed pixels keep all four bytes
                // and unchanged desktop pixels are drawn opaque.
                if cursor[3] == 255 || cursor != base {
                    return [cursor[0], cursor[1], cursor[2], cursor[3]];
                }
            }
        }
        [base[0], base[1], base[2], 255]
    }
}

impl CursorDelta {
    const EMPTY: Self = Self::Sparse(Vec::new());

    /// Limit temporary sparse allocations to half of the visible frame, up
    /// to 1 MiB. Ordinary pointer patches on 1080p carry only 11–22 KiB of
    /// pixel entries; the cap also bounds work if the whole screen changes.
    fn sparse_budget(width: u32, height: u32) -> usize {
        (width as usize * height as usize * 2).min(1024 * 1024)
    }

    fn between(base: &Image, other: Cow<'_, Image>) -> Self {
        if (base.width, base.height, base.stride) != (other.width, other.height, other.stride) {
            return Self::EMPTY;
        }
        if let Some(rows) = Self::sparse_patch(base, &other) {
            return Self::Sparse(rows);
        }

        // The sparse allocations have already been dropped. With owned input
        // this just takes the original allocation; borrowed input clones here.
        let pixel_bytes = base.width as usize * 4;
        let stride = base.stride as usize;
        let byte_len = stride * base.height as usize;
        let mut data = match other {
            Cow::Owned(image) => image.data,
            Cow::Borrowed(image) => image.data[..byte_len].to_vec(),
        };
        data.truncate(byte_len);
        if stride > pixel_bytes {
            // Sparse patches never touched padding. Keep the same exported
            // bytes for callers that inspect the padded rows.
            for (base, cursor) in base.data.chunks_exact(stride).zip(data.chunks_exact_mut(stride)) {
                cursor[pixel_bytes..].copy_from_slice(&base[pixel_bytes..]);
            }
        }
        Self::Dense(data)
    }

    /// `None` means the next sparse allocation would exceed the budget. The
    /// caller validates both frames before comparing their visible rows.
    fn sparse_patch(base: &Image, other: &Image) -> Option<Vec<CursorPatchRow>> {
        let stride = base.stride as usize;
        let pixel_bytes = base.width as usize * 4;
        let mut budget = Self::sparse_budget(base.width, base.height);
        let mut rows = Vec::new();
        for y in 0..base.height {
            let start = y as usize * stride;
            let visible = start..start + pixel_bytes;
            let base_row = &base.data[visible.clone()];
            let other_row = &other.data[visible];
            if base_row == other_row {
                continue;
            }
            let mut pixels = Vec::new();
            let pairs = base_row.as_chunks::<4>().0.iter().zip(other_row.as_chunks::<4>().0);
            for (x, (base, other)) in pairs.enumerate() {
                if base != other {
                    push_with_cursor_budget(&mut pixels, (x as u32, *other), &mut budget)?;
                }
            }
            push_with_cursor_budget(&mut rows, (y, pixels), &mut budget)?;
        }
        Some(rows)
    }

    fn row(&self, y: usize, bytes: std::ops::Range<usize>) -> CursorRow<'_> {
        match self {
            Self::Sparse(rows) => rows.binary_search_by_key(&(y as u32), |(row, _)| *row)
                .map_or(CursorRow::Unchanged, |index| CursorRow::Sparse(&rows[index].1)),
            Self::Dense(data) => data.get(bytes).map_or(CursorRow::Unchanged, CursorRow::Dense),
        }
    }
}

/// Bound the actual capacities of both the row table and its pixel vectors,
/// including unused slots from growing either vector.
fn push_with_cursor_budget<T>(values: &mut Vec<T>, value: T, budget: &mut usize) -> Option<()> {
    if values.len() == values.capacity() {
        let item_size = std::mem::size_of::<T>();
        let old_capacity = values.capacity();
        let grow_by = old_capacity.max(4).min(*budget / item_size);
        if grow_by == 0 {
            return None;
        }
        values.try_reserve_exact(grow_by).ok()?;
        *budget = budget.checked_sub((values.capacity() - old_capacity) * item_size)?;
    }
    values.push(value);
    Some(())
}

impl Drop for OverlaySurface {
    fn drop(&mut self) {
        drop(self.compact_window.take());
        if let Some(viewport) = &self.viewport {
            viewport.destroy();
        }
        if let Some(scale) = &self.fractional_scale {
            scale.destroy();
        }
        self.layer_surface.destroy();
        self.surface.destroy();
    }
}

struct UiState {
    compositor: Option<WlCompositor>,
    subcompositor: Option<WlSubcompositor>,
    shm: Option<WlShm>,
    layer_shell: Option<ZwlrLayerShellV1>,
    xdg_output_manager: Option<ZxdgOutputManagerV1>,
    /// Optional: without it the overlays keep a logical-sized buffer (the
    /// pre-viewport behaviour) and simply accept the compositor's upscale.
    viewporter: Option<WpViewporter>,
    /// Optional: reports the output's preferred scale as 120ths (180 = 1.5).
    /// Without it the frozen capture still sizes the frozen overlay correctly;
    /// only the live overlay stays at the logical density.
    fractional_scale_manager: Option<WpFractionalScaleManagerV1>,
    seat: Option<WlSeat>,
    pointer: Option<WlPointer>,
    keyboard: Option<WlKeyboard>,
    shortcuts: Shortcuts,
    outputs: Vec<OutputRuntime>,
    /// One base frame per output plus its cursor variant. The variant is
    /// usually sparse and selected by `screenshot_cursor_hidden`.
    frozen_outputs: Vec<FrozenOutput>,
    overlays: Vec<OverlaySurface>,
    pointer_output_name: Option<u32>,
    long_mode: bool,
    screenshot_cursor_hidden: bool,
    pointer_x: i32,
    pointer_y: i32,
    drag: DragState,
    /// Set only after confirmation, including Save. Later input in the same
    /// dispatch batch must not change the confirmed geometry or action.
    capture_action: Option<CaptureAction>,
    screen_picker: bool,
    selected_screens: HashSet<u32>,
    pressed_screen_badge: Option<u32>,
    screen_viewport: Option<SelectedViewport>,
    window_action: Option<WindowAction>,
    window_picker: Option<WindowPicker>,
    window_navigation: VecDeque<WindowNavigation>,
    long_requested: bool,
    long_finish_requested: bool,
    long_direction: Option<SearchDirection>,
    /// Long mode only: the selection box shows the stitched canvas instead of
    /// the real screen, so a mis-stitch can be seen where it happens. Capture is
    /// paused while it is on (nothing may be captured with our drawing inside
    /// the box), and any other input leaves the view.
    debug_canvas_view: bool,
    long_preview: Option<LongPreviewSnapshot>,
    /// Set while the stitcher is refusing frames: the new content could not be
    /// placed, so the border turns red and the user is asked to scroll back.
    /// Distinct from the spans-outputs warning, which is about the selection
    /// itself rather than the stitch state.
    stitch_warning: bool,
    pending_render: Option<bool>,
    /// A redraw asked for during this event-loop turn.
    ///
    /// Pointer motion arrives far faster than the screen refreshes, and
    /// `blocking_dispatch` returns once per event, so drawing on every turn meant
    /// thousands of synchronous repaints a second. Requests are coalesced for the
    /// turn and then rate-limited to one frame per refresh; intermediate pointer
    /// positions only update `UiState`, and the frame that is drawn shows the
    /// latest one.
    render_requested: Option<bool>,
    /// When the overlay last committed, for the rate limit above.
    last_render: Option<std::time::Instant>,
    /// Selection-box edit mode (toggled with C). While set, the four box
    /// edges have snap targets and can be dragged to resize the box.
    editing: bool,
    edit_drag: Option<EditDrag>,
    /// Selection excluded from preview until the pending capture completes.
    capture_pending: Option<LogicalRect>,
    /// Sticky until completion: edits may return to the original rectangle.
    capture_invalid: bool,
    /// Global point where the selection drag started. `L` promotion uses it to
    /// clamp a spanning normal-mode selection to the output containing this
    /// point — the box belongs to the screen it was clicked on, not to
    /// whichever screen covers more of its area. A *long-mode* drag that spans
    /// outputs is discarded on release instead (see `discard_selection`).
    selection_anchor: Option<(i32, i32)>,
    /// Visible selection-border thickness in logical pixels (configurable).
    border_width: i32,
    /// Bumped whenever the live overlay's non-rect visual inputs change
    /// (stitched preview updates). Buffers record the seq they were last
    /// committed with; a buffer whose seq and rect already match the current
    /// state needs no new commit. This keeps the commit-on-change contract
    /// from v0.1.0: steady-state capture frames issue zero overlay commits,
    /// so capture throughput never depends on compositor release timing.
    live_state_seq: u64,
    /// Long-capture render scope: when set, overlay rendering and the
    /// pending-render debt count only this output's overlay. Long capture
    /// captures a single output; the other outputs' overlays are static
    /// frozen images whose canvases turn over independently and must not
    /// gate the selected output's rendering.
    render_scope: Option<u32>,
}

impl UiState {
    /// A session with no compositor objects bound and no overlays yet.
    ///
    /// Every field that is *not* a parameter starts at its "nothing has
    /// happened yet" value, and the list lives here once. It used to be spelled
    /// out at each construction site — the real one, a second copy in a
    /// now-deleted entry point, and the test helper — so adding a field meant
    /// remembering all three, and a missed one silently meant a different
    /// initial state in tests than in the product.
    fn unbound(frozen_outputs: Vec<FrozenOutput>, long_mode: bool, border_width: i32) -> Self {
        Self {
            compositor: None,
            subcompositor: None,
            shm: None,
            layer_shell: None,
            xdg_output_manager: None,
            viewporter: None,
            fractional_scale_manager: None,
            seat: None,
            pointer: None,
            keyboard: None,
            shortcuts: Shortcuts::default(),
            outputs: Vec::new(),
            frozen_outputs,
            overlays: Vec::new(),
            pointer_output_name: None,
            long_mode,
            screenshot_cursor_hidden: true,
            pointer_x: 0,
            pointer_y: 0,
            drag: DragState::Idle,
            capture_action: None,
            screen_picker: false,
            selected_screens: HashSet::new(),
            pressed_screen_badge: None,
            screen_viewport: None,
            window_action: None,
            window_picker: None,
            window_navigation: VecDeque::new(),
            long_requested: false,
            long_finish_requested: false,
            long_direction: None,
            debug_canvas_view: false,
            long_preview: None,
            stitch_warning: false,
            pending_render: None,
            render_requested: None,
            last_render: None,
            editing: false,
            edit_drag: None,
            capture_pending: None,
            capture_invalid: false,
            selection_anchor: None,
            border_width: border_width.clamp(
                crate::config::BORDER_WIDTH_MIN,
                crate::config::BORDER_WIDTH_MAX,
            ),
            live_state_seq: 1,
            render_scope: None,
        }
    }

    fn output_infos(&self) -> Vec<OutputInfo> {
        self.outputs.iter().map(|output| output.info).collect()
    }

    fn input_locked(&self) -> bool {
        self.capture_action.is_some()
            || self.drag == DragState::Cancelled
            || self.window_action == Some(WindowAction::ReturnToNormal)
    }

    fn selected_viewport(&self) -> Result<SelectedViewport, Box<dyn Error>> {
        let rect = self.drag.selected_rect().ok_or("selection finished without a rectangle")?;
        Ok(SelectedViewport::from_outputs(rect, &self.output_infos())?)
    }

    fn confirm_screen_viewport(&mut self, viewport: Option<SelectedViewport>, action: CaptureAction) {
        if let Some(viewport) = viewport {
            self.screen_viewport = Some(viewport);
            self.capture_action = Some(action);
        }
    }

    fn screen_badges_visible(&self) -> bool {
        self.screen_picker && !self.long_mode && !self.editing
            && (self.drag == DragState::Idle || self.pressed_screen_badge.is_some())
    }

    fn screen_badge_at(&self, x: i32, y: i32) -> Option<u32> {
        let name = self.pointer_output_name?;
        let output = self.outputs.iter().find(|o| o.info.global_name == name)?;
        let rect = screen_badge_rect(output.info.logical)?;
        badge::contains(rect, x, y).then_some(name)
    }

    fn cancel_badge_click_on_drag(&mut self, x: i32, y: i32) {
        if let DragState::Dragging { origin_x, origin_y, .. } = self.drag {
            if x.abs_diff(origin_x).max(y.abs_diff(origin_y)) >= 4 {
                self.pressed_screen_badge = None;
            }
        }
    }

    fn release_screen_badge(&mut self, x: i32, y: i32) -> bool {
        self.cancel_badge_click_on_drag(x, y);
        let Some(name) = self.pressed_screen_badge.take() else { return false };
        if !self.toggle_screen_badge(name, self.screen_badge_at(x, y)) {
            return false;
        }
        self.drag = DragState::Idle;
        self.selection_anchor = None;
        true
    }

    fn toggle_screen_badge(&mut self, pressed: u32, released: Option<u32>) -> bool {
        if released != Some(pressed) {
            return false;
        }
        if !self.selected_screens.remove(&pressed) {
            self.selected_screens.insert(pressed);
        }
        true
    }

    fn pointer_global_position(&self) -> Option<(i32, i32)> {
        let output_name = self.pointer_output_name?;
        let output = self.outputs.iter().find(|output| output.info.global_name == output_name)?;
        Some((output.info.logical.x + self.pointer_x, output.info.logical.y + self.pointer_y))
    }
}

// ── Long screenshot session ──────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchDirection {
    Down,
    Up,
    Left,
    Right,
    #[allow(dead_code)]
    Vertical,
}

/// One of the four selection-box edges that can be grabbed in edit mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionEdge {
    Left,
    Right,
    Top,
    Bottom,
}

/// An in-progress edit-mode drag: either reshaping one edge or moving the
/// whole box by its interior.
///
/// `origin` is the box as it was when the drag started. A long-mode drag that
/// ends up spanning outputs is reverted to it, so the drag behaves as if it had
/// never happened instead of leaving a box that can never be captured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditDrag {
    Edge { edge: SelectionEdge, origin: LogicalRect },
    /// Pointer grab offset from the box origin, so the box follows the
    /// pointer without jumping to it.
    Move { offset_x: i32, offset_y: i32, origin: LogicalRect },
}

impl EditDrag {
    fn origin(self) -> LogicalRect {
        match self {
            Self::Edge { origin, .. } | Self::Move { origin, .. } => origin,
        }
    }
}

/// Border color for the current selection.
///
/// White-red means "attention" and has two causes: a long-mode selection spans
/// outputs (release discards it, because a long capture is a single screen by
/// construction), or the stitcher is refusing the current content. Neither is a
/// silent failure.
fn selection_border_color(spans_warning: bool, stitch_warning: bool) -> [u8; 4] {
    if stitch_warning || spans_warning {
        OVERLAY_BORDER_WHITE_RED_BGRA
    } else {
        OVERLAY_BORDER_WHITE_BGRA
    }
}

fn selection_spans_outputs(state: &UiState, rect: LogicalRect) -> bool {
    let infos = state.output_infos();
    crate::geometry::rect_spans_outputs(rect, &infos)
}

/// Border color for the live selection, honoring the spans-outputs warning.
fn border_color_for_state(state: &UiState, rect: Option<LogicalRect>) -> [u8; 4] {
    let spans = rect.map_or(false, |rect| selection_spans_outputs(state, rect));
    let color = border_color_for(rect, spans, state.long_mode, state.stitch_warning);
    // The debug canvas view gets its own border colour so "the box is showing
    // the canvas" is visible at a glance. A stitch warning still wins: red means
    // the content could not be placed, which matters more than the mode.
    if state.debug_canvas_view && color == OVERLAY_BORDER_WHITE_BGRA {
        OVERLAY_DEBUG_BORDER_BGRA
    } else {
        color
    }
}

/// The colour decision, independent of Wayland state so it can be tested.
///
/// Only long mode warns about a spanning selection: a long capture is a single
/// screen by construction, so a spanning rect there is a real problem the user
/// must fix (release discards the box and returns to an empty selection).
/// Normal mode composites a spanning selection from per-output pieces,
/// which is a supported capture — warning about it would flag a working
/// selection as an error, during the drag and in edit mode alike.
fn border_color_for(
    rect: Option<LogicalRect>,
    spans: bool,
    long_mode: bool,
    stitch_warning: bool,
) -> [u8; 4] {
    selection_border_color(rect.is_some() && spans && long_mode, stitch_warning)
}

/// Selection rectangle used for overlay rendering: the current box united
/// with the region of an in-flight capture, so the hole always covers what
/// a pending frame was prepared from. The dim tracks the box live in both
/// directions — during an edit drag the border and the dim edge move
/// together, so shrinking animates as smoothly as enlarging. Correctness of
/// captured frames is not trusted to the hole: captures pause while an edit
/// drag is in progress, and any frame exposed to changed geometry is
/// invalidated before it can reach the stitcher.
fn ui_render_selection(state: &UiState) -> Option<LogicalRect> {
    let current = if state.pressed_screen_badge.is_some() { None } else { state.drag.current_rect() };
    match (current, state.capture_pending) {
        (Some(current), Some(pending)) => Some(rect_union(current, pending)),
        (current, pending) => current.or(pending),
    }
}

/// Edits keep the current box visible. Frames exposed to an edited border
/// are discarded instead of hiding the UI until capture completes.
fn ui_render_border(state: &UiState) -> bool {
    state.drag.current_rect().is_some()
}

fn invalidate_changed_capture(state: &mut UiState) {
    if state.capture_pending.is_some_and(|pending| state.drag.current_rect() != Some(pending)) {
        state.capture_invalid = true;
    }
}

/// During an edit drag, a pending capture prepared from a different rectangle
/// is already invalid (sticky, see `invalidate_changed_capture`); drop its
/// region so the hole and the dim edge follow the current box immediately.
/// Without this the hole stays at the widest point of the drag and shrinking
/// looks like the border slides while the dim lags behind.
fn drop_invalid_pending(state: &mut UiState) {
    if state.capture_pending.is_some() && state.capture_pending != state.drag.current_rect() {
        state.capture_pending = None;
    }
}

fn border_bounds(rect: LogicalRect, thickness: i32) -> LogicalRect {
    let thickness = thickness.max(1);
    LogicalRect {
        x: rect.x.saturating_sub(thickness),
        y: rect.y.saturating_sub(thickness),
        width: rect.width.saturating_add(thickness.saturating_mul(2)),
        height: rect.height.saturating_add(thickness.saturating_mul(2)),
    }
}

/// Converts a length in logical pixels to overlay buffer pixels, rounding up so
/// a configured border is never thinner than requested.
fn buffer_length(value: i32, buffer_extent: i32, logical_extent: i32) -> i32 {
    if buffer_extent <= 0 || logical_extent <= 0 {
        return value.max(1);
    }
    let scaled = (i64::from(value) * i64::from(buffer_extent) + i64::from(logical_extent) - 1)
        / i64::from(logical_extent);
    i32::try_from(scaled).unwrap_or(i32::MAX).max(1)
}

/// One closed, outside-only ring for both frozen selection and live capture.
fn selection_border_pixel(x: i32, y: i32, rect: LogicalRect, thickness: i32, color: [u8; 4]) -> Option<[u8; 4]> {
    let outer = border_bounds(rect, thickness);
    let inside = |r: LogicalRect| x >= r.x && x < r.right() && y >= r.y && y < r.bottom();
    (!rect.is_empty() && inside(outer) && !inside(rect)).then_some(color)
}

/// The visible box follows the current rectangle. The rendered hole may be
/// larger during an edit drag so an in-flight capture remains clean.
fn ui_render_border_rect(state: &UiState) -> Option<LogicalRect> {
    ui_render_border(state).then(|| state.drag.current_rect()).flatten()
}

/// Moves the whole box so the grab point stays under the pointer, clamped to
/// `bounds` (the whole desktop for edit drags). Size never changes.
pub fn apply_box_move(
    rect: LogicalRect,
    offset_x: i32,
    offset_y: i32,
    pointer_x: i32,
    pointer_y: i32,
    bounds: LogicalRect,
) -> LogicalRect {
    let width = rect.width.min(bounds.width);
    let height = rect.height.min(bounds.height);
    let new_x = (pointer_x - offset_x).clamp(bounds.x, bounds.right() - width);
    let new_y = (pointer_y - offset_y).clamp(bounds.y, bounds.bottom() - height);
    LogicalRect { x: new_x, y: new_y, width, height }
}

/// Returns the edge whose on-screen segment is nearest to `(x, y)`, provided
/// the distance is within `snap` logical pixels. Deterministic tie-break
/// order is Left, Top, Right, Bottom, so corners resolve consistently.
pub fn hit_test_edge(rect: LogicalRect, x: i32, y: i32, snap: i32) -> Option<SelectionEdge> {
    if rect.width <= 0 || rect.height <= 0 {
        return None;
    }
    let candidates = [
        (
            SelectionEdge::Left,
            distance_point_segment_squared(x, y, rect.x, rect.y, rect.x, rect.bottom()),
        ),
        (
            SelectionEdge::Top,
            distance_point_segment_squared(x, y, rect.x, rect.y, rect.right(), rect.y),
        ),
        (
            SelectionEdge::Right,
            distance_point_segment_squared(x, y, rect.right(), rect.y, rect.right(), rect.bottom()),
        ),
        (
            SelectionEdge::Bottom,
            distance_point_segment_squared(x, y, rect.x, rect.bottom(), rect.right(), rect.bottom()),
        ),
    ];
    let snap_squared = f64::from(snap).max(0.0) * f64::from(snap).max(0.0);
    let mut best: Option<(SelectionEdge, f64)> = None;
    for (edge, distance) in candidates {
        if distance <= snap_squared && best.map_or(true, |(_, best_distance)| distance < best_distance) {
            best = Some((edge, distance));
        }
    }
    best.map(|(edge, _)| edge)
}

fn distance_point_segment_squared(px: i32, py: i32, ax: i32, ay: i32, bx: i32, by: i32) -> f64 {
    let dx = f64::from(bx - ax);
    let dy = f64::from(by - ay);
    let length_squared = dx * dx + dy * dy;
    let to_x = f64::from(px - ax);
    let to_y = f64::from(py - ay);
    if length_squared == 0.0 {
        return to_x * to_x + to_y * to_y;
    }
    let t = ((to_x * dx + to_y * dy) / length_squared).clamp(0.0, 1.0);
    let closest_x = to_x - t * dx;
    let closest_y = to_y - t * dy;
    closest_x * closest_x + closest_y * closest_y
}

/// Moves one edge of `rect` to follow the pointer, clamped to `bounds` and to
/// the minimum selectable size. The opposite edge always stays fixed.
pub fn apply_edge_drag(
    rect: LogicalRect,
    edge: SelectionEdge,
    x: i32,
    y: i32,
    bounds: LogicalRect,
) -> LogicalRect {
    match edge {
        SelectionEdge::Left => {
            let max_x = rect.right() - MIN_SELECTION_SIZE;
            let new_x = x.clamp(bounds.x.min(max_x), max_x.max(bounds.x));
            LogicalRect { x: new_x, width: rect.right() - new_x, ..rect }
        }
        SelectionEdge::Right => {
            let min_right = rect.x + MIN_SELECTION_SIZE;
            let new_right = x.clamp(min_right, bounds.right().max(min_right));
            LogicalRect { width: new_right - rect.x, ..rect }
        }
        SelectionEdge::Top => {
            let max_y = rect.bottom() - MIN_SELECTION_SIZE;
            let new_y = y.clamp(bounds.y.min(max_y), max_y.max(bounds.y));
            LogicalRect { y: new_y, height: rect.bottom() - new_y, ..rect }
        }
        SelectionEdge::Bottom => {
            let min_bottom = rect.y + MIN_SELECTION_SIZE;
            let new_bottom = y.clamp(min_bottom, bounds.bottom().max(min_bottom));
            LogicalRect { height: new_bottom - rect.y, ..rect }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LongDirection {
    Down,
    Up,
    #[allow(dead_code)]
    Right,
    #[allow(dead_code)]
    Left,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LongSessionStatus {
    Running,
    FinishRequested,
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct LongPreviewSnapshot {
    pub image: Image,
    /// True when every pixel of `image` was captured.
    ///
    /// Comes from the canvas conversion, which is the only place that knows:
    /// a ragged (T/L/arch) canvas and a window over never-written rows both
    /// leave transparent pixels, and those must not be painted (the dimmed
    /// base has to stay visible through them). When it is true the draw copies
    /// contiguous runs instead of testing each pixel's alpha.
    pub opaque: bool,
    pub current_origin_x: i32,
    pub current_origin_y: i32,
    pub viewport_rect: LogicalRect,
    pub capture_width: u32,
    pub capture_height: u32,
}

pub struct SelectionSession {
    conn: Connection,
    event_queue: wayland_client::EventQueue<UiState>,
    state: UiState,
}

impl SelectionSession {
    pub(crate) fn new_window(config: &Config) -> Result<Self, Box<dyn Error>> {
        Self::new_internal(Vec::new(), false, true, config.border_width, config.shortcuts)
    }

    pub(crate) fn clear_window_request(&mut self) {
        self.state.window_action = None;
        self.state.window_navigation.clear();
    }

    pub fn new_long(border_width: i32) -> Result<Self, Box<dyn Error>> {
        Self::new_internal(Vec::new(), true, false, border_width, Shortcuts::default())
    }

    pub fn new_long_with_config(config: &Config) -> Result<Self, Box<dyn Error>> {
        Self::new_internal(Vec::new(), true, false, config.border_width, config.shortcuts)
    }

    pub fn with_frozen_pair(
        frozen_outputs: &[CapturedOutput],
        frozen_outputs_without_cursor: &[CapturedOutput],
        border_width: i32,
    ) -> Result<Self, Box<dyn Error>> {
        fn borrow(capture: &CapturedOutput) -> (u32, Cow<'_, Image>) {
            (capture.output_name, Cow::Borrowed(&capture.image))
        }
        let frozen_outputs = frozen_outputs_from_captures(
            frozen_outputs.iter().map(borrow).collect(),
            frozen_outputs_without_cursor.iter().map(borrow).collect(),
        )?;
        Self::new_internal(frozen_outputs, false, false, border_width, Shortcuts::default())
    }

    pub(crate) fn with_owned_frozen_pair(
        with_cursor: Vec<CapturedOutput>,
        without_cursor: Vec<CapturedOutput>,
        config: &Config,
    ) -> Result<Self, Box<dyn Error>> {
        let own = |capture: CapturedOutput| (capture.output_name, Cow::Owned(capture.image));
        let frozen_outputs = frozen_outputs_from_captures(
            with_cursor.into_iter().map(own).collect(),
            without_cursor.into_iter().map(own).collect(),
        )?;
        Self::new_internal(frozen_outputs, false, false, config.border_width, config.shortcuts)
    }

    fn new_internal(
        frozen_outputs: Vec<FrozenOutput>,
        long_mode: bool,
        window_mode: bool,
        border_width: i32,
        shortcuts: Shortcuts,
    ) -> Result<Self, Box<dyn Error>> {
        let conn = Connection::connect_to_env()?;
        let mut event_queue = conn.new_event_queue::<UiState>();
        let qh = event_queue.handle();
        let mut state = UiState::unbound(
            frozen_outputs,
            long_mode,
            border_width,
        );
        state.shortcuts = shortcuts;
        if window_mode {
            state.window_picker = Some(WindowPicker::default());
        }

        conn.display().get_registry(&qh, ());
        event_queue.roundtrip(&mut state)?;
        bind_xdg_outputs(&mut state, &qh);
        event_queue.roundtrip(&mut state)?;
        if state.compositor.is_none() {
            return Err("compositor does not expose wl_compositor required by zwlr_layer_shell_v1".into());
        }
        if state.shm.is_none() {
            return Err("compositor does not expose wl_shm required by zwlr_layer_shell_v1 overlay buffers".into());
        }
        if state.layer_shell.is_none() {
            return Err("compositor does not expose zwlr_layer_shell_v1 required for selection overlay".into());
        }
        if state.outputs.is_empty() {
            return Err("compositor did not advertise any wl_output".into());
        }
        if state.pointer.is_none() {
            return Err("no wl_pointer from wl_seat is available for selection".into());
        }
        if !state.frozen_outputs.is_empty() {
            validate_frozen_outputs(&state.outputs, &state.frozen_outputs)?;
        }
        create_overlays(&mut state, &qh)?;
        conn.flush()?;
        Ok(Self { conn, event_queue, state })
    }

    pub fn run_selection(&mut self) -> Result<SelectionOutcome, Box<dyn Error>> {
        while selection_loop_active(&self.state) {
            // Wait for events normally, but wake at the frame interval while a
            // redraw is pending: a request deferred by the rate limit must still
            // be drawn if the pointer stops right then.
            if self.state.render_requested.is_some() {
                let timeout = OVERLAY_FRAME_INTERVAL.as_millis() as i32;
                self.dispatch_poll(timeout)?;
            } else {
                self.event_queue.blocking_dispatch(&mut self.state)?;
            }
            flush_render_request(&mut self.state);
        }
        self.event_queue.dispatch_pending(&mut self.state)?;
        if self.state.drag == DragState::Cancelled {
            Ok(SelectionOutcome::Cancelled)
        } else if let Some(viewport) = self.state.screen_viewport.take() {
            Ok(SelectionOutcome::Selected(viewport))
        } else if self.state.window_action == Some(WindowAction::Open) {
            Ok(SelectionOutcome::WindowModeRequested)
        } else if self.state.long_requested {
            Ok(SelectionOutcome::LongModeRequested(self.state.selected_viewport()?))
        } else {
            Ok(SelectionOutcome::Selected(self.state.selected_viewport()?))
        }
    }

    pub(crate) fn capture_action(&self) -> CaptureAction {
        self.state.capture_action.unwrap_or_default()
    }

    /// Current selection rectangle once a selection exists, live-updated by
    /// edge drags in edit mode. The long-capture loop polls this to follow
    /// selection-box edits made during capture.
    pub fn selection_rect(&self) -> Option<LogicalRect> {
        self.state.drag.selected_rect()
    }

    /// Whether an edit-mode drag (edge resize or box move) is currently in
    /// progress. The capture loop pauses frame requests while this is true:
    /// intermediate box geometry must not be captured, only the settled
    /// rectangle after release.
    pub fn edit_drag_active(&self) -> bool {
        self.state.edit_drag.is_some()
    }

    /// True while the long-mode box is showing the stitched canvas instead of
    /// the real screen. Capture pauses for as long as it is set: the box must
    /// never be photographed with our own drawing inside it.
    pub fn debug_view_active(&self) -> bool {
        self.state.debug_canvas_view
    }

    /// Advertised output geometry, for recomputing viewports after the
    /// selection rectangle changed in edit mode.
    pub fn output_infos(&self) -> Vec<OutputInfo> {
        self.state.output_infos()
    }

    pub fn set_selected_viewport_passthrough(
        &mut self,
        viewport: &SelectedViewport,
    ) -> Result<(), Box<dyn Error>> {
        let qh = self.event_queue.handle();
        self.state.drag = DragState::Finished(viewport.rect);
        self.state.capture_action = None;
        self.state.long_requested = false;
        self.state.long_finish_requested = false;
        self.state.long_direction = None;
        self.state.long_preview = None;
        self.state.editing = false;
        self.state.edit_drag = None;
        self.state.capture_pending = None;
        self.state.capture_invalid = false;
        // Long capture is single-screen: from here on, rendering and the
        // pending-render debt are scoped to the selected output only.
        let scope_output = viewport.regions[0].output_global_name;
        self.state.render_scope = Some(scope_output);
        // After L promotion, future layer configure events must not rebuild
        // a frozen render cache over the live capture hole.
        self.state.frozen_outputs.clear();
        for overlay in &mut self.state.overlays {
            overlay.render_cache = None;
            invalidate_overlay_base(overlay);
        }
        // The other outputs' canvases are never drawn on again: the pointer is
        // grabbed by the selected output, capture is scoped to it, and the
        // overlays there keep whatever the compositor last took from them.
        // Holding their buffers alive holds a full-resolution RGBA set per
        // screen — 8.1 MB each at 1920x1080 — for surfaces that will not be
        // committed to again. Measured on a two-output session: 4 buffers and
        // 32.4 MB of `RssShmem` during selection, 2 buffers and 16.2 MB once
        // the capture is running.
        for overlay in &mut self.state.overlays {
            if overlay.output_name != scope_output {
                overlay.buffers.clear();
            }
        }
        // Retry until at least one overlay is rendered (buffer available).
        // Scoped to the selected output: long capture is single-screen.
        let scope = self.state.render_scope;
        for _ in 0..50 {
            self.event_queue.dispatch_pending(&mut self.state)?;
            if render_live_overlays(&mut self.state, scope) > 0 {
                break;
            }
            self.dispatch_poll(10)?;
        }
        set_overlay_keyboard_exclusive(&mut self.state);
        set_overlay_pointer_passthrough(&mut self.state, &qh)?;
        #[cfg(feature = "trace-logs")]
        for overlay in &self.state.overlays {
            crate::trace_log!(
                "long-start: output={} cache={} buffers={} available={}",
                overlay.output_name,
                overlay.render_cache.is_some(),
                overlay.buffers.len(),
                overlay.buffers.iter().filter(|b| b.available).count(),
            );
        }
        self.event_queue.dispatch_pending(&mut self.state)?;
        if let Err(err) = self.conn.flush() {
            // EAGAIN only means the socket accepted partial data; the rest
            // goes out with the next dispatch. Only real I/O errors are fatal.
            match err {
                wayland_client::backend::WaylandError::Io(io)
                    if io.kind() == std::io::ErrorKind::WouldBlock => {}
                other => return Err(other.into()),
            }
        }
        Ok(())
    }

    pub fn long_status(&self) -> LongSessionStatus {
        if self.state.drag == DragState::Cancelled {
            LongSessionStatus::Cancelled
        } else if self.state.long_finish_requested {
            LongSessionStatus::FinishRequested
        } else {
            LongSessionStatus::Running
        }
    }

    pub fn long_direction(&self) -> Option<SearchDirection> {
        self.state.long_direction
    }

    #[allow(dead_code)] // part of the session's read-only surface
    pub fn screenshot_cursor_hidden(&self) -> bool {
        self.state.screenshot_cursor_hidden
    }

    /// The frozen frames the session is displaying, in the form the PNG
    /// compositor wants.
    ///
    /// Copies the displayed frame for callers that retain the session. The
    /// cursor variant can come from either a patch or the stored second frame.
    pub fn frozen_captures_for_output(&self) -> Vec<CapturedOutput> {
        let with_cursor = !self.state.screenshot_cursor_hidden;
        self.state
            .frozen_outputs
            .iter()
            .map(|frozen| CapturedOutput {
                output_name: frozen.info.global_name,
                image: frozen.to_image(with_cursor),
            })
            .collect()
    }

    /// Hands off the selected buffers for encoding. The overlay is closed
    /// after this, so neither the unselected frames nor the unused cursor data
    /// need to stay alive.
    pub(crate) fn take_frozen_captures(&mut self, viewport: &SelectedViewport) -> Vec<CapturedOutput> {
        let with_cursor = !self.state.screenshot_cursor_hidden;
        std::mem::take(&mut self.state.frozen_outputs)
            .into_iter()
            .filter(|frozen| {
                viewport.regions.iter().any(|region| region.output_global_name == frozen.info.global_name)
            })
            .map(|frozen| frozen.into_capture(with_cursor))
            .collect()
    }

    /// Turns the long-capture border red while the stitcher is refusing
    /// content, and back to normal once it places a frame again.
    ///
    /// The preview is deliberately left alone: it keeps showing what has
    /// already been stitched, so the warning reads as "new content is not being
    /// added" rather than "your capture is gone".
    pub fn set_stitch_warning(&mut self, warning: bool) -> Result<(), Box<dyn Error>> {
        if self.state.stitch_warning == warning {
            return Ok(());
        }
        self.state.stitch_warning = warning;
        self.state.live_state_seq = self.state.live_state_seq.wrapping_add(1);
        self.state.pending_render = Some(true);
        render_live_overlays(&mut self.state, None);
        self.conn.flush()?;
        Ok(())
    }

    #[allow(dead_code)] // part of the session's read-only surface
    pub fn stitch_warning(&self) -> bool {
        self.state.stitch_warning
    }

    /// Replaces the live preview and returns the image it displaced.
    ///
    /// The returned `Image` is the caller's to recycle: `app` keeps its pixel
    /// allocation and hands it back on the next frame, which is what makes the
    /// 8.3 MB (1080p) preview buffer a one-time cost instead of a per-frame
    /// allocation. Nothing in the session retains it — the overlay has already
    /// been drawn from a copy in its own shm buffer — so returning it here is
    /// the only way the allocation can outlive the snapshot it belonged to.
    pub fn update_long_capture_preview(
        &mut self,
        snapshot: LongPreviewSnapshot,
    ) -> Result<Option<Image>, Box<dyn Error>> {
        let replaced = self.state.long_preview.replace(snapshot);
        // New preview content must repaint the overlay even when the selection
        // rectangle is unchanged; buffers recorded the previous seq.
        self.state.live_state_seq = self.state.live_state_seq.wrapping_add(1);
        queue_render(&mut self.state, true);
        self.event_queue.dispatch_pending(&mut self.state)?;
        self.conn.flush()?;
        Ok(replaced.map(|snapshot| snapshot.image))
    }

    pub fn dispatch_poll(&mut self, timeout_ms: i32) -> Result<(), Box<dyn Error>> {
        use wayland_client::backend::WaylandError;
        if self.event_queue.dispatch_pending(&mut self.state)? > 0 {
            // The events just dispatched can have asked for a redraw (a pointer
            // drag, a key). Long capture drives this session with `dispatch_poll`
            // and never runs `run_selection`, so this is the only place that can
            // honour the request: without it an edit-mode drag updated the box
            // in state and never on screen, and the border only caught up when
            // the next captured frame rendered the overlay for another reason.
            flush_render_request(&mut self.state);
            return Ok(());
        }
        let mut events = libc::POLLIN;
        match self.event_queue.flush() {
            Ok(()) => {}
            Err(WaylandError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => {
                events |= libc::POLLOUT;
            }
            Err(err) => return Err(err.into()),
        }
        let Some(guard) = self.event_queue.prepare_read() else {
            return Ok(());
        };
        let fd = guard.connection_fd().as_raw_fd();
        let mut poll_fd = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        loop {
            let ready = unsafe { libc::poll(&mut poll_fd, 1, timeout_ms) };
            if ready > 0 {
                break;
            }
            if ready == 0 {
                drop(guard);
                return Ok(());
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EINTR) {
                drop(guard);
                return Err(err.into());
            }
        }
        if poll_fd.revents & libc::POLLNVAL != 0 {
            return Err("invalid Wayland connection descriptor".into());
        }
        if poll_fd.revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) != 0 {
            // Retiring a child buffer can leave only delete_id/release messages
            // for already-destroyed objects. The backend consumes those without
            // dispatching a UI event and may then report WouldBlock.
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(err) => return Err(err.into()),
            }
        } else {
            drop(guard); // Writable only; the next iteration retries flush.
        }
        self.event_queue.dispatch_pending(&mut self.state)?;
        flush_render_request(&mut self.state);
        Ok(())
    }

    /// Commit a clean overlay on the selected output, then synchronize this
    /// connection before the worker requests capture on its own connection.
    /// Return the exact selection used. Subsequent edits invalidate that frame.
    pub fn prepare_capture_clean(&mut self) -> Result<Option<LogicalRect>, Box<dyn Error>> {
        for attempt in 0..6 {
            #[cfg(not(feature = "trace-logs"))]
            let _ = attempt;
            self.event_queue.dispatch_pending(&mut self.state)?;
            if self.state.edit_drag.is_some() {
                crate::trace_log!("prepare: skip edit_drag active");
                return Ok(None);
            }
            // The debug canvas view paints the stitched canvas *inside* the
            // box, so a capture prepared now would photograph our own drawing.
            // Skip instead: the worker is paused while the view is up, and it
            // retries only after it is dismissed.
            if self.state.debug_canvas_view {
                crate::trace_log!("prepare: skip debug canvas view");
                return Ok(None);
            }
            if self.long_status() != LongSessionStatus::Running {
                crate::trace_log!("prepare: skip status={:?}", self.long_status());
                return Ok(None);
            }
            let Some(rect) = self.state.drag.selected_rect() else {
                crate::trace_log!("prepare: skip no selected_rect");
                return Ok(None);
            };
            let viewport = SelectedViewport::from_outputs(rect, &self.state.output_infos())?;
            if viewport.regions.len() != 1 {
                crate::trace_log!(
                    "prepare: skip spanning rect={:?} regions={} outputs={:?}",
                    rect,
                    viewport.regions.len(),
                    self.state.output_infos().iter().map(|o| (o.global_name, o.logical)).collect::<Vec<_>>()
                );
                return Ok(None);
            }
            let output_name = viewport.regions[0].output_global_name;
            self.state.capture_pending = Some(rect);
            self.state.capture_invalid = false;
            {
                #[cfg(not(feature = "trace-logs"))]
                let _ = output_name;
                #[cfg(feature = "trace-logs")]
                let target = self.state.overlays.iter().find(|o| o.output_name == output_name);
                crate::trace_log!(
                    "prepare: target output={} cache={} buffers={} available={}",
                    output_name,
                    target.map_or(false, |o| o.render_cache.is_some()),
                    target.map_or(0, |o| o.buffers.len()),
                    target.map_or(0, |o| o.buffers.iter().filter(|b| b.available).count()),
                );
            }
            let rendered = render_live_overlays(&mut self.state, Some(output_name));
            if rendered > 0 {
                // flush alone does not order requests on different connections.
                // Events dispatched here may edit the box; invalidation is
                // sticky until completion, even if it moves back again.
                self.event_queue.roundtrip(&mut self.state)?;
                crate::trace_log!("prepare: ack capture output={} rect={:?}", output_name, rect);
                return Ok(Some(rect));
            }
            self.state.capture_pending = None;
            // All buffers busy; wait for a wl_buffer.release and retry.
            crate::trace_log!("prepare: no buffer rendered={} attempt={}", rendered, attempt);
            self.dispatch_poll(4)?;
        }
        crate::trace_log!("prepare: giving up after 6 attempts");
        Ok(None)
    }

    /// Return whether the completed frame is safe to stitch. A rectangle that
    /// moved away and back still rejects the frame via sticky invalidation.
    pub fn complete_capture(&mut self) -> bool {
        invalidate_changed_capture(&mut self.state);
        let valid = !self.state.capture_invalid;
        self.state.capture_invalid = false;
        if let Some(pending) = self.state.capture_pending.take() {
            if self.state.drag.current_rect() != Some(pending) {
                queue_render(&mut self.state, true);
            }
        }
        valid
    }

    pub fn close(self) -> Result<(), Box<dyn Error>> {
        if self.state.window_picker.is_some() {
            return self.close_window_picker();
        }
        drop(self.state);
        drop(self.event_queue);
        let _ = self.conn.flush();
        Ok(())
    }
}

/// The interactive selection loop keeps running while a drag is in progress
/// or while edit mode holds a finished rectangle open for adjustment.
fn selection_loop_active(state: &UiState) -> bool {
    state.screen_viewport.is_none() && state.window_action != Some(WindowAction::Open)
        && (!state.drag.is_terminal() || state.editing)
}

fn create_overlays(state: &mut UiState, qh: &QueueHandle<UiState>) -> Result<(), Box<dyn Error>> {
    let compositor = state.compositor.as_ref().ok_or("compositor does not expose wl_compositor")?;
    let layer_shell = state.layer_shell.as_ref().ok_or("compositor does not expose zwlr_layer_shell_v1")?;
    for output in &state.outputs {
        let surface = compositor.create_surface(qh, ());
        let layer_surface = layer_shell.get_layer_surface(
            &surface,
            Some(&output.output),
            Layer::Overlay,
            "screenshot-selection".into(),
            qh,
            output.info.global_name,
        );
        layer_surface.set_anchor(Anchor::Top | Anchor::Right | Anchor::Bottom | Anchor::Left);
        layer_surface.set_exclusive_zone(-1);
        layer_surface.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        layer_surface.set_size(0, 0);
        surface.commit();
        let fractional_scale = state
            .fractional_scale_manager
            .as_ref()
            .map(|manager| manager.get_fractional_scale(&surface, qh, output.info.global_name));
        state.overlays.push(OverlaySurface {
            output_name: output.info.global_name,
            viewport: None,
            fractional_scale,
            preferred_scale: 120,
            surface,
            layer_surface,
            buffers: Vec::new(),
            render_cache: None,
            screen_badge: None,
            window_frame: None,
            compact_window: None,
            // Until the first configure both sizes are the logical geometry;
            // a fractionally scaled output replaces the buffer size with the
            // frozen capture's pixel size in the configure handler.
            width: output.info.logical.width.max(1),
            height: output.info.logical.height.max(1),
            logical_width: output.info.logical.width.max(1),
            logical_height: output.info.logical.height.max(1),
            configured: false,
        });
    }
    Ok(())
}

fn render_overlays_full_dim(state: &mut UiState) -> usize {
    render_live_overlays(state, None)
}

fn render_live_overlays(state: &mut UiState, output_name: Option<u32>) -> usize {
    invalidate_changed_capture(state);
    let border_width = state.border_width;
    let border_color = border_color_for_state(state, state.drag.current_rect());
    let rect = ui_render_selection(state);
    let border_rect = ui_render_border_rect(state);
    let live_seq = state.live_state_seq;
    // "Satisfied" overlays are either freshly committed or already display
    // exactly the requested state. Returning satisfied (not merely committed)
    // lets steady-state prepare calls ack without touching the compositor —
    // the commit-on-change contract that keeps capture throughput independent
    // of compositor buffer-release timing.
    let mut satisfied = 0;
    for i in 0..state.overlays.len() {
        let overlay = &mut state.overlays[i];
        if output_name.is_some_and(|name| overlay.output_name != name) {
            continue;
        }
        if overlay.render_cache.is_some() {
            continue;
        }
        let Some(output) = state.outputs.iter().find(|o| o.info.global_name == overlay.output_name) else {
            continue;
        };
        let buffer = match overlay.buffers.iter().position(|b| b.available) {
            Some(pos) => &mut overlay.buffers[pos],
            None => continue,
        };
        let data = unsafe { std::slice::from_raw_parts_mut(buffer.data, buffer.size) };
        // Map through the actual overlay buffer size, not wl_output.scale:
        // our surfaces use buffer scale 1 even on a scaled output.
        let selection_local = rect.and_then(|r| selected_buffer_rect(output.info, r, overlay.width, overlay.height));
        let border_local = border_rect.and_then(|r| selected_buffer_rect(output.info, r, overlay.width, overlay.height));
        if buffer.initialized
            && buffer.last_selected == selection_local
            && buffer.live_seq == live_seq
        {
            // This buffer already displays exactly the requested state.
            satisfied += 1;
            continue;
        }

        let damage = buffer.live_paint.draw(data, overlay.width, overlay.height, LiveScene {
            output: output.info.logical,
            hole: selection_local,
            border: border_local,
            preview: state.long_preview.as_ref(),
            debug: state.debug_canvas_view,
            border_width,
            border_color,
        });
        overlay.surface.attach(Some(&buffer.buffer), 0, 0);
        overlay.surface.damage_buffer(damage.x, damage.y, damage.width, damage.height);
        overlay.surface.commit();
        crate::trace_log!("render: committed canvas output={} (buffer freed the previous one on niri side)", overlay.output_name);
        buffer.available = false;
        buffer.initialized = true;
        buffer.last_selected = selection_local;
        buffer.live_seq = live_seq;
        satisfied += 1;
    }
    satisfied
}

/// The region `draw_live_foreground` can have touched.
///
/// With a stitched preview that is the whole buffer: the preview paints the
/// dimmed area *outside* the hole — that is the point of it, it shows the rows
/// the box has already scrolled past — so there is no rectangle smaller than the
/// buffer that bounds it. Without a preview only the border ring is drawn, and
/// the ring is the box grown by the configured thickness.
///
/// Falls back to the whole buffer whenever the geometry is unknown, which is the
/// safe direction: over-reporting damage costs a repaint, under-reporting leaves
/// stale pixels on screen.
fn foreground_damage(
    has_preview: bool,
    border: Option<LogicalRect>,
    border_width: i32,
    full: LogicalRect,
) -> LogicalRect {
    if has_preview {
        return full;
    }
    match border {
        Some(border) => border_bounds(border, border_width)
            .intersection(full)
            .unwrap_or(full),
        None => full,
    }
}

/// The area the ring can touch, clamped to the buffer.
fn ring_bounds(rect: LogicalRect, thickness: i32, width: i32, height: i32) -> LogicalRect {
    let outer = border_bounds(rect, thickness);
    let x0 = outer.x.clamp(0, width);
    let y0 = outer.y.clamp(0, height);
    let x1 = outer.right().clamp(0, width);
    let y1 = outer.bottom().clamp(0, height);
    LogicalRect { x: x0, y: y0, width: (x1 - x0).max(0), height: (y1 - y0).max(0) }
}

fn draw_selection_border(data: &mut [u8], width: i32, height: i32, x: i32, y: i32, w: i32, h: i32, thickness: i32, border: [u8; 4]) {
    let stride = width as usize * 4;
    let rect = LogicalRect { x, y, width: w, height: h };
    for_each_border_pixel(width, height, rect, thickness, |px, py| {
        let offset = py as usize * stride + px as usize * 4;
        data[offset..offset + 4].copy_from_slice(&border);
    });
}

/// Visits every pixel the selection border paints.
///
/// Shared with `erase_ring` so a restore cannot disagree with the draw about
/// the ring's shape (corners included).
fn for_each_border_pixel(
    width: i32,
    height: i32,
    rect: LogicalRect,
    thickness: i32,
    mut visit: impl FnMut(i32, i32),
) {
    let LogicalRect { x, y, width: w, height: h } = rect;
    let thickness = thickness.max(1);
    let x0 = x.saturating_sub(thickness).max(0);
    let y0 = y.saturating_sub(thickness).max(0);
    let x1 = x.saturating_add(w).saturating_add(thickness).min(width);
    let y1 = y.saturating_add(h).saturating_add(thickness).min(height);
    for py in y0..y1 {
        // Skip the interior span: border work is proportional to perimeter.
        let spans = if py >= y && py < y + h {
            [(x0, x.min(x1)), ((x + w).max(x0), x1)]
        } else {
            [(x0, x1), (0, 0)]
        };
        for (start, end) in spans {
            for px in start..end {
                if selection_border_pixel(px, py, rect, thickness, OVERLAY_OUTSIDE_MASK_BGRA).is_some() {
                    visit(px, py);
                }
            }
        }
    }
}

fn set_overlay_keyboard_exclusive(state: &mut UiState) {
    for overlay in &mut state.overlays {
        overlay.layer_surface.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        overlay.surface.commit();
    }
}

fn set_overlay_pointer_passthrough(
    state: &mut UiState,
    qh: &QueueHandle<UiState>,
) -> Result<(), Box<dyn Error>> {
    let compositor = state.compositor.as_ref().ok_or("compositor does not expose wl_compositor")?;
    for overlay in &mut state.overlays {
        let region = compositor.create_region(qh, ());
        overlay.surface.set_input_region(Some(&region));
        overlay.surface.commit();
        region.destroy();
    }
    Ok(())
}

/// Restores full pointer input on the overlays so edit mode can receive
/// button/motion events. Receiving the pointer also means wheel events stop
/// at the overlay: the underlying content cannot scroll while the selection
/// box is being edited.
fn set_overlay_pointer_input_interactive(state: &mut UiState) {
    for overlay in &mut state.overlays {
        overlay.surface.set_input_region(None);
        overlay.surface.commit();
    }
}

/// Whether a finished long-mode selection must be discarded.
///
/// Long capture is single-screen by construction, so a box that spans outputs
/// is not a selection — the red border says so. Clamping it to one output would
/// silently capture something the user did not select, so the box is dropped
/// instead and the user drags again.
fn long_selection_must_be_discarded(long_mode: bool, rect: Option<LogicalRect>, infos: &[OutputInfo]) -> bool {
    long_mode && rect.is_some_and(|rect| crate::geometry::rect_spans_outputs(rect, infos))
}

/// Applies [`long_selection_must_be_discarded`] to the current state.
fn discard_spanning_long_selection(state: &mut UiState) -> bool {
    let infos = state.output_infos();
    if !long_selection_must_be_discarded(state.long_mode, state.drag.selected_rect(), &infos) {
        return false;
    }
    discard_selection(state);
    true
}

/// Drops the selection as if the drag had never happened.
///
/// Long capture is single-screen, so a box spanning outputs cannot become a
/// capture: clamping it to one output captures something the user did not
/// select, and the red border already told them so. Returning to the empty
/// selection state is the honest outcome — the user drags again.
fn discard_selection(state: &mut UiState) {
    state.drag = DragState::Idle;
    state.selection_anchor = None;
    invalidate_overlay_bases(state);
}

/// Drops one overlay's cached base so the next render redraws the dim mask and
/// the hole from scratch instead of trusting what its buffers hold.
fn invalidate_overlay_base(overlay: &mut OverlaySurface) {
    for buffer in &mut overlay.buffers {
        buffer.live_paint = LivePaint::default();
    }
}

/// Drops cached overlay bases so the next render rebuilds them with the
/// current selection rectangle (used after selection-box edits).
fn invalidate_overlay_bases(state: &mut UiState) {
    for overlay in &mut state.overlays {
        invalidate_overlay_base(overlay);
    }
}

/// Leaves the debug canvas view and restores the real screen in the box.
fn leave_debug_canvas_view(state: &mut UiState) {
    if !state.debug_canvas_view {
        return;
    }
    state.debug_canvas_view = false;
    invalidate_overlay_bases(state);
    state.live_state_seq = state.live_state_seq.wrapping_add(1);
    request_render(state, true);
}

/// Abandons the frozen screen images and switches every overlay to the live
/// render path, so the real screen shows through the selection hole
/// immediately. Called when long capture is requested: the user pressed L to
/// capture live content, and a frozen frame must not survive into the handover.
fn drop_frozen_bases(state: &mut UiState) {
    state.frozen_outputs.clear();
    for overlay in &mut state.overlays {
        overlay.render_cache = None;
        invalidate_overlay_base(overlay);
    }
    queue_render(state, true);
}

fn digit_key_index(key: u32) -> Option<usize> {
    if (KEY_DIGIT_FIRST..=KEY_DIGIT_LAST).contains(&key) {
        Some((key - KEY_DIGIT_FIRST) as usize)
    } else {
        None
    }
}

/// Decisions the keyboard can make over pure selection state. The Wayland
/// dispatch impl turns these into side effects; keeping the decision pure
/// makes the modal transitions unit-testable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyAction {
    Cancel,
    ToggleWindowMode,
    ConfirmWindows(CaptureAction),
    NavigateWindows(WindowNavigation),
    ToggleEdit,
    PromoteLong,
    ToggleCursorFrame,
    ConfirmSelection(CaptureAction),
    ConfirmScreens(CaptureAction),
    HintDirection(SearchDirection),
    ToggleDebugCanvas,
    CaptureOutputByIndex(usize),
    CaptureAllOutputs,
    OpenScreenPicker,
    Ignore,
}

fn resolve_key_action(state: &UiState, key: u32) -> KeyAction {
    let Some(key) = state.shortcuts.command_key(key) else {
        return KeyAction::Ignore;
    };
    let confirmation = match key {
        KEY_ENTER | KEY_KPENTER | KEY_SPACE => Some(CaptureAction::Save),
        KEY_E => Some(CaptureAction::Edit),
        KEY_P => Some(CaptureAction::Pin),
        _ => None,
    };
    if state.input_locked() {
        KeyAction::Ignore
    } else if key == KEY_ESC {
        KeyAction::Cancel
    } else if key == KEY_W && !state.long_mode {
        KeyAction::ToggleWindowMode
    } else if state.window_picker.is_some() || state.window_action == Some(WindowAction::Open) {
        match (key, confirmation) {
            (KEY_SPACE, _) => KeyAction::Ignore,
            (_, Some(action)) if state.window_picker.is_some() => {
                KeyAction::ConfirmWindows(action)
            }
            (KEY_LEFT, _) => KeyAction::NavigateWindows(WindowNavigation::Left),
            (KEY_RIGHT, _) => KeyAction::NavigateWindows(WindowNavigation::Right),
            (KEY_UP, _) => KeyAction::NavigateWindows(WindowNavigation::Up),
            (KEY_DOWN, _) => KeyAction::NavigateWindows(WindowNavigation::Down),
            _ => KeyAction::Ignore,
        }
    } else if key == KEY_C {
        if state.drag.current_rect().is_some() {
            KeyAction::ToggleEdit
        } else {
            KeyAction::Ignore
        }
    } else if key == KEY_L {
        KeyAction::PromoteLong
    } else if key == KEY_H && !state.long_mode {
        KeyAction::ToggleCursorFrame
    } else if let Some(action) = confirmation {
        let confirm_rect = match action {
            CaptureAction::Save => {
                key != KEY_KPENTER && (state.editing || (state.long_mode && state.drag.is_finished()))
            }
            // A finished box can precede the handover to long capture. The
            // render scope is only set once that handover begins.
            _ if state.long_mode => state.render_scope.is_some() && state.drag.is_finished(),
            _ => state.pressed_screen_badge.is_none() && state.drag.current_rect().is_some(),
        };
        if state.screen_badges_visible()
            && state.drag == DragState::Idle
            && !state.selected_screens.is_empty()
            && key != KEY_SPACE
        {
            KeyAction::ConfirmScreens(action)
        } else if confirm_rect {
            KeyAction::ConfirmSelection(action)
        } else {
            KeyAction::Ignore
        }
    } else if key == KEY_R && state.long_mode && state.drag.is_finished() && !state.editing {
        KeyAction::ToggleDebugCanvas
    } else if state.long_mode && state.drag.is_finished() {
        match key {
            KEY_DOWN => KeyAction::HintDirection(SearchDirection::Down),
            KEY_UP => KeyAction::HintDirection(SearchDirection::Up),
            KEY_LEFT => KeyAction::HintDirection(SearchDirection::Left),
            KEY_RIGHT => KeyAction::HintDirection(SearchDirection::Right),
            _ => KeyAction::Ignore,
        }
    } else if !state.long_mode && state.drag == DragState::Idle {
        if key == KEY_ZERO {
            KeyAction::CaptureAllOutputs
        } else if key == KEY_S {
            KeyAction::OpenScreenPicker
        } else {
            digit_key_index(key).map_or(KeyAction::Ignore, KeyAction::CaptureOutputByIndex)
        }
    } else {
        KeyAction::Ignore
    }
}

/// Overlay pointer-input change requested by an applied key action; the
/// dispatcher performs the actual Wayland input-region update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverlayInputMode {
    Interactive,
    Passthrough,
}

fn apply_key_action(state: &mut UiState, action: KeyAction) -> Option<OverlayInputMode> {
    if matches!(action, KeyAction::Cancel | KeyAction::ToggleWindowMode | KeyAction::ToggleEdit | KeyAction::PromoteLong) {
        state.pressed_screen_badge = None;
    }
    match action {
        KeyAction::Cancel => {
            state.editing = false;
            state.edit_drag = None;
            state.drag = DragState::Cancelled;
            None
        }
        KeyAction::ToggleWindowMode => {
            state.window_action = Some(if state.window_picker.is_some() {
                WindowAction::ReturnToNormal
            } else {
                state.edit_drag = None;
                if matches!(state.drag, DragState::Dragging { .. }) {
                    discard_selection(state);
                }
                WindowAction::Open
            });
            None
        }
        KeyAction::ConfirmWindows(action) => {
            state.window_action = Some(WindowAction::Confirm);
            state.capture_action = Some(action);
            None
        }
        KeyAction::NavigateWindows(direction) => {
            state.window_navigation.push_back(direction);
            None
        }
        KeyAction::ToggleEdit => toggle_edit_mode(state),
        KeyAction::ToggleDebugCanvas => {
            state.debug_canvas_view = !state.debug_canvas_view;
            // The base is unchanged, but the hole has to go back to transparent
            // (or be painted by the canvas) rather than keep the previous
            // foreground, so the rebuilt-base path is the safe one.
            invalidate_overlay_bases(state);
            state.live_state_seq = state.live_state_seq.wrapping_add(1);
            request_render(state, true);
            None
        }
        KeyAction::PromoteLong => {
            state.editing = false;
            state.edit_drag = None;
            state.long_requested = true;
            state.long_mode = true;
            if state.drag.is_finished() {
                state.drag.finish(state.pointer_x, state.pointer_y);
            }
            // Same anchor rule as release: a promoted spanning selection
            // belongs to the output the drag started on.
            if let Some(rect) = state.drag.selected_rect() {
                if selection_spans_outputs(state, rect) {
                    let clamped = state
                        .selection_anchor
                        .map(|(ax, ay)| crate::geometry::clamp_rect_to_output_at_point(
                            rect,
                            &state.output_infos(),
                            ax,
                            ay,
                        ))
                        .unwrap_or_else(|| crate::geometry::clamp_rect_to_largest_output(
                            rect,
                            &state.output_infos(),
                        ));
                    state.drag = DragState::Finished(clamped);
                }
            }
            // Drop the frozen images on the key press itself, not when the
            // long-capture session starts. Until this point the overlays show
            // a frozen frame; the user pressed L to capture live content and
            // should see the real screen (through the selection hole) at once,
            // with no frozen frame lingering during the session handover.
            drop_frozen_bases(state);
            None
        }
        KeyAction::ToggleCursorFrame => {
            toggle_frozen_frame(state);
            None
        }
        KeyAction::ConfirmSelection(action) => {
            let Some(rect) = state.drag.current_rect() else { return None };
            state.drag = DragState::Finished(rect);
            state.editing = false;
            state.edit_drag = None;
            if !state.long_mode {
                state.capture_action = Some(action);
            } else if state.render_scope.is_some() {
                state.long_finish_requested = true;
                state.capture_action = Some(action);
            }
            None
        }
        KeyAction::ConfirmScreens(action) => {
            let viewport = picked_screen_viewport(&state.selected_screens, state.output_infos());
            state.confirm_screen_viewport(viewport, action);
            None
        }
        KeyAction::HintDirection(direction) => {
            state.long_direction = Some(direction);
            None
        }
        KeyAction::CaptureOutputByIndex(index) => {
            if let Some(rect) = full_output_rect_by_index(&state.output_infos(), index) {
                state.drag = DragState::Finished(rect);
                state.capture_action = Some(CaptureAction::Save);
            }
            None
        }
        KeyAction::OpenScreenPicker => {
            state.screen_picker = true;
            request_render(state, false);
            None
        }
        KeyAction::CaptureAllOutputs => {
            let viewport = picked_screen_viewport(
                &state.outputs.iter().map(|output| output.info.global_name).collect(),
                state.output_infos(),
            );
            state.confirm_screen_viewport(viewport, CaptureAction::Save);
            None
        }
        KeyAction::Ignore => None,
    }
}

/// Toggles selection-box edit mode (C key). Entering edit mode finalizes an
/// in-progress drag into an adjustable rectangle; in long mode the overlay
/// must grab (or release) pointer input, which also blocks wheel scroll.
/// Returns the required overlay input mode in long mode, `None` otherwise.
fn toggle_edit_mode(state: &mut UiState) -> Option<OverlayInputMode> {
    if state.editing {
        state.editing = false;
        state.edit_drag = None;
        if !state.long_mode && state.drag.is_finished() {
            state.capture_action = Some(CaptureAction::Save);
        }
        let mode = state.long_mode.then_some(OverlayInputMode::Passthrough);
        invalidate_overlay_bases(state);
        render_overlays(state);
        mode
    } else {
        if let DragState::Dragging { .. } = state.drag {
            let (x, y) = state
                .pointer_global_position()
                .unwrap_or((state.pointer_x, state.pointer_y));
            state.drag.finish(x, y);
        }
        // Same rule as a release: a long-mode box that spans outputs is not a
        // selection, so C discards it rather than opening an edit mode on a box
        // that can never be captured.
        if discard_spanning_long_selection(state) {
            render_overlays(state);
            return None;
        }
        state.editing = true;
        state.edit_drag = None;
        let mode = state.long_mode.then_some(OverlayInputMode::Interactive);
        invalidate_overlay_bases(state);
        render_overlays(state);
        mode
    }
}

/// Bounds the selection box may be dragged within: the union of every output.
///
/// The box is deliberately *not* confined to the output it was captured on.
/// A long-mode box that crosses outputs turns red and is reverted on release
/// (`settled_edit_rect`), which tells the user why the drag was refused;
/// clamping at the output edge instead looks like the pointer stopped working.
fn selection_drag_bounds(infos: &[OutputInfo]) -> Option<LogicalRect> {
    infos
        .iter()
        .map(|info| info.logical)
        .reduce(|left, right| LogicalRect {
            x: left.x.min(right.x),
            y: left.y.min(right.y),
            width: left.right().max(right.right()) - left.x.min(right.x),
            height: left.bottom().max(right.bottom()) - left.y.min(right.y),
        })
}

/// The rect an edit drag settles on.
///
/// A long-mode box that would end up spanning outputs is not a selection (long
/// capture is single-screen), so the drag is undone: the box goes back to where
/// it was when the drag started, exactly as if the drag had never happened.
fn settled_edit_rect(long_mode: bool, dragged: LogicalRect, origin: LogicalRect, infos: &[OutputInfo]) -> LogicalRect {
    if long_mode && crate::geometry::rect_spans_outputs(dragged, infos) {
        origin
    } else {
        dragged
    }
}

fn full_output_rect_by_index(output_infos: &[OutputInfo], index: usize) -> Option<LogicalRect> {
    let mut ordered = output_infos.to_vec();
    sort_numbered_outputs(&mut ordered);
    Some(ordered.get(index)?.logical)
}

fn sort_numbered_outputs(outputs: &mut [OutputInfo]) {
    outputs.sort_by_key(|output| (output.logical.x, output.logical.y));
}

fn picked_screen_viewport(selected: &HashSet<u32>, mut outputs: Vec<OutputInfo>) -> Option<SelectedViewport> {
    outputs.retain(|output| selected.contains(&output.global_name));
    let rect = selection_drag_bounds(&outputs)?;
    SelectedViewport::from_outputs(rect, &outputs).ok()
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ScreenBadge {
    rect: LogicalRect,
    number: usize,
    selected: bool,
}

fn screen_badge_rect(output: LogicalRect) -> Option<LogicalRect> {
    let size = badge::diameter(output).min(output.width).min(output.height);
    (size > 0).then_some(LogicalRect {
        x: output.x + (output.width - size) / 2,
        y: output.y + (output.height - size) / 2,
        width: size,
        height: size,
    })
}

fn toggle_frozen_frame(state: &mut UiState) {
    state.screenshot_cursor_hidden = !state.screenshot_cursor_hidden;
    for index in 0..state.overlays.len() {
        // Only the overlay buffers need invalidating. The renderer samples
        // the cursor variant directly, so H doesn't rebuild a frozen frame.
        let overlay = &mut state.overlays[index];
        for buffer in &mut overlay.buffers {
            buffer.initialized = false;
            buffer.last_selected = None;
        }
    }
    queue_render(state, false);
}

/// Renders what it can and records a debt when some overlay had no buffer.
///
/// Returns `(committed, expected)` so the caller can decide what to do with the
/// shortfall. Long capture is single-screen: while `render_scope` is set the
/// render — and the debt — cover only the selected output. The other outputs'
/// overlays are static frozen images, and counting them would make the debt
/// clearable only when every output's canvas turns over in one pass, which
/// per-output release timing never guarantees.
fn render_scoped(state: &mut UiState, full: bool) -> (usize, usize) {
    if state.window_picker.is_some() {
        return (window::render_badges(state), state.overlays.len());
    }
    match state.render_scope {
        Some(name) => (
            render_live_overlays(state, Some(name)),
            state.overlays.iter().filter(|overlay| overlay.output_name == name).count(),
        ),
        None => {
            let committed = if full {
                render_overlays_full_dim(state)
            } else {
                render_overlays(state)
            };
            (committed, state.overlays.len())
        }
    }
}

/// Renders now, and remembers the request when an overlay had no free buffer.
///
/// The debt is what makes a redraw survive a busy buffer set: it is retried
/// from `wl_buffer.release` (`flush_pending_render`), which is the next moment
/// a redraw can succeed.
/// One frame per display refresh.
const OVERLAY_FRAME_INTERVAL: Duration = Duration::from_micros(16_000);

/// Ask for a redraw without drawing it yet. `full` wins over a partial request.
fn request_render(state: &mut UiState, full: bool) {
    state.render_requested = Some(state.render_requested.map_or(full, |pending| pending || full));
}

/// Draw at most one frame per [`OVERLAY_FRAME_INTERVAL`]. A request that is too
/// early stays pending, so the next frame shows the latest position rather than
/// being dropped.
fn flush_render_request(state: &mut UiState) {
    let Some(full) = state.render_requested else { return; };
    let now = std::time::Instant::now();
    if state
        .last_render
        .is_some_and(|last| now.duration_since(last) < OVERLAY_FRAME_INTERVAL)
    {
        return;
    }
    state.last_render = Some(now);
    state.render_requested = None;
    queue_render(state, full);
}

fn queue_render(state: &mut UiState, full: bool) {
    let (committed, expected) = render_scoped(state, full);
    state.pending_render = (committed < expected).then_some(full);
}

/// Retries a queued render. Called on every buffer release so a render that
/// could not commit — every buffer of that output still held by the
/// compositor — goes out as soon as one comes back.
fn flush_pending_render(state: &mut UiState) {
    let Some(full) = state.pending_render else { return; };
    let (committed, expected) = render_scoped(state, full);
    crate::trace_log!(
        "flush_pending: full={} committed={}/{} (scope={:?}) -> pending={}",
        full,
        committed,
        expected,
        state.render_scope,
        if committed >= expected { "None" } else { "Some" }
    );
    if committed >= expected {
        state.pending_render = None;
    }
}

fn bind_xdg_outputs(state: &mut UiState, qh: &QueueHandle<UiState>) {
    let Some(manager) = state.xdg_output_manager.as_ref() else {
        return;
    };
    for output in &mut state.outputs {
        output.xdg_output = Some(manager.get_xdg_output(&output.output, qh, output.info.global_name));
    }
}

fn render_overlays(state: &mut UiState) -> usize {
    if state.window_picker.is_some() {
        return window::render_badges(state);
    }
    let mut committed = 0;
    let rect = ui_render_selection(state);
    let border_width = state.border_width;
    // The frozen path must honour the same spans/stall warning colour as the
    // live path; it used to hardcode white, which is why a drag across outputs
    // kept the plain border until long mode started.
    let border = border_color_for_state(state, state.drag.current_rect());
    let frozen_capture = &state.frozen_outputs;
    // The stored frame *is* the without-cursor capture, so
    // `screenshot_cursor_hidden` (the default, and what `H` toggles) means "do
    // not apply the patch".
    let with_cursor = !state.screenshot_cursor_hidden;
    let mut numbered_outputs = Vec::new();
    if state.screen_badges_visible() {
        numbered_outputs = state.output_infos();
        sort_numbered_outputs(&mut numbered_outputs);
    }
    for overlay in &mut state.overlays {
        // Live overlays always use the same compositor, including edit/input
        // redraws; the frozen-image dirty-region path is normal-mode only.
        let Some(render_cache) = overlay.render_cache.as_ref() else {
            continue;
        };
        let Some(frozen) = frozen_from(frozen_capture, overlay.output_name) else {
            continue;
        };
        let Some(buffer) = overlay.buffers.iter_mut().find(|buffer| buffer.available) else {
            continue;
        };
        let Some(output) = state.outputs.iter().find(|output| output.info.global_name == overlay.output_name) else {
            continue;
        };
        let data = unsafe { std::slice::from_raw_parts_mut(buffer.data, buffer.size) };
        let current_selected = rect.and_then(|selected| selected_buffer_rect(output.info, selected, overlay.width, overlay.height));
        let screen_badge = numbered_outputs.iter().position(|o| o.global_name == overlay.output_name)
            .and_then(|index| {
                let rect = screen_badge_rect(output.info.logical)?;
                let rect = selected_buffer_rect(output.info, rect, overlay.width, overlay.height)?;
                Some(ScreenBadge { rect, number: index + 1, selected: state.selected_screens.contains(&overlay.output_name) })
            });
        // The border is drawn in logical pixels; its dirty ring must be the
        // same ring measured in this overlay's buffer pixels.
        let border_buffer_width = buffer_length(border_width, overlay.width, output.info.logical.width);
        // The bands that actually changed, not their bounding box: a 1-pixel
        // step of an 800x500 box changes ~16 000 pixels, while the union of the
        // two rings is ~408 000. Compositing the box measured 93% of a drag's
        // CPU, almost all of it re-deriving pixels that were already correct.
        // The bands are derived from the box mapped into buffer pixels (its
        // edges floored), while the renderer classifies a buffer pixel by the
        // *logical* pixel it covers. On a fractionally scaled output the two
        // roundings can disagree by one buffer pixel at the box's edge, and a
        // band one pixel too small leaves a line of the previous box on screen
        // — the reported residue after moving the box in normal mode (the live
        // path repaints the whole buffer, which is why long mode never showed
        // it). One buffer pixel of outset costs the perimeter and makes the two
        // agree; at an identity scale the two mappings cannot disagree.
        let damage_outset = i32::from(
            overlay.width != output.info.logical.width || overlay.height != output.info.logical.height,
        );
        let mut damage: Vec<LogicalRect> = if buffer.initialized {
            changed_selection_rects(
                buffer.last_selected,
                current_selected,
                border_buffer_width,
                overlay.width,
                overlay.height,
            )
            .into_iter()
            .map(|band| outset_rect(band, damage_outset))
            .filter_map(|band| {
                band.intersection(LogicalRect {
                    x: 0,
                    y: 0,
                    width: overlay.width,
                    height: overlay.height,
                })
            })
            .collect()
        } else {
            vec![LogicalRect { x: 0, y: 0, width: overlay.width, height: overlay.height }]
        };
        // Rebuild the badge's backing pixels before blending it again. Include
        // both footprints if a reused buffer has a different badge position.
        let repaint_badge = !buffer.initialized || screen_badge != buffer.screen_badge
            || screen_badge.is_some_and(|badge| damage.iter().any(|band| band.intersection(badge.rect).is_some()));
        if repaint_badge && buffer.initialized {
            damage.extend(buffer.screen_badge.map(|badge| badge.rect));
            if screen_badge.map(|badge| badge.rect) != buffer.screen_badge.map(|badge| badge.rect) {
                damage.extend(screen_badge.map(|badge| badge.rect));
            }
        }
        if buffer.initialized {
            for band in &damage {
                draw_overlay_region(data, render_cache, output.info, frozen, with_cursor, rect, *band, border_width, border);
            }
        } else {
            draw_overlay(data, render_cache, output.info, frozen, with_cursor, rect, border_width, border);
            buffer.initialized = true;
        }
        if repaint_badge {
            if let Some(badge) = screen_badge {
                badge::draw(data, overlay.width as usize * 4, badge.rect, badge::Label::Screen(badge.number), badge.selected);
            }
        }
        buffer.screen_badge = screen_badge;
        if overlay.screen_badge != screen_badge {
            // Wayland damage is relative to the visible surface, not the
            // previous contents of the buffer being attached now.
            damage.extend(overlay.screen_badge.map(|badge| badge.rect));
            damage.extend(screen_badge.map(|badge| badge.rect));
        }
        if damage.is_empty() {
            continue;
        }
        buffer.last_selected = current_selected;
        overlay.surface.attach(Some(&buffer.buffer), 0, 0);
        for band in &damage {
            overlay.surface.damage_buffer(band.x, band.y, band.width, band.height);
        }
        overlay.surface.commit();
        overlay.screen_badge = screen_badge;
        buffer.available = false;
        committed += 1;
    }
    committed + render_live_overlays(state, None)
}

/// Builds the session's frozen frames from a with-cursor / without-cursor pair.
///
/// Keep the **without-cursor** frame, which the overlay shows until `H`. The
/// with-cursor frame is kept as a sparse patch when practical. Either way, any
/// pixels that changed between the two captures are reproduced exactly.
///
/// Without a matching output ID, keep the with-cursor frame for that output.
/// If the geometry differs, keep the without-cursor frame and omit the patch.
fn frozen_outputs_from_captures<'a>(
    captures: Vec<(u32, Cow<'a, Image>)>,
    mut without_cursor: Vec<(u32, Cow<'a, Image>)>,
) -> Result<Vec<FrozenOutput>, Box<dyn Error>> {
    let mut frozen_outputs = Vec::with_capacity(captures.len());
    let mut captures = captures.into_iter();
    while let Some((name, cursor)) = captures.next() {
        let base_index = without_cursor
            .iter()
            .position(|(output_name, _)| *output_name == name);
        let frozen = if let Some(index) = base_index {
            // Preserve first-match pairing if a caller repeats an output ID.
            let base = if captures.as_slice().iter().any(|(output_name, _)| *output_name == name) {
                Cow::Borrowed(without_cursor[index].1.as_ref())
            } else {
                without_cursor.remove(index).1
            };
            frozen_output_from_image(name, base, Some(cursor))?
        } else {
            frozen_output_from_image(name, cursor, None)?
        };
        frozen_outputs.push(frozen);
    }
    Ok(frozen_outputs)
}

/// One capture, as the frozen frame the overlay draws from.
fn frozen_output_from_image(
    output_name: u32,
    image: Cow<'_, Image>,
    cursor: Option<Cow<'_, Image>>,
) -> Result<FrozenOutput, Box<dyn Error>> {
    let (width, height, stride) = validate_frozen_image(output_name, &image)?;
    let cursor_delta = if let Some(cursor) = cursor {
        validate_frozen_image(output_name, &cursor)?;
        CursorDelta::between(&image, cursor)
    } else {
        CursorDelta::EMPTY
    };
    Ok(FrozenOutput {
        info: OutputInfo {
            global_name: output_name,
            logical: LogicalRect { x: 0, y: 0, width, height },
            scale: 1,
        },
        width,
        height,
        stride,
        data: image.into_owned().data,
        cursor_delta,
    })
}

fn validate_frozen_image(output_name: u32, image: &Image) -> Result<(i32, i32, i32), Box<dyn Error>> {
    if !matches!(image.format, Format::Xrgb8888 | Format::Argb8888) {
        return Err(format!("unsupported frozen output format for output {output_name}: {:?}", image.format).into());
    }
    if image.width == 0 || image.height == 0 {
        return Err(format!("frozen output {output_name} dimensions must be positive").into());
    }
    let minimum_stride = image.width.checked_mul(4).ok_or("frozen output stride overflow")?;
    if image.stride < minimum_stride {
        return Err(format!("frozen output {output_name} stride is smaller than width * 4").into());
    }
    let minimum_len = usize::try_from(image.stride)?.checked_mul(usize::try_from(image.height)?).ok_or("frozen output data length overflow")?;
    if image.data.len() < minimum_len {
        return Err(format!("frozen output {output_name} data is shorter than stride * height").into());
    }
    let width = i32::try_from(image.width)?;
    let height = i32::try_from(image.height)?;
    let stride = i32::try_from(image.stride)?;
    Ok((width, height, stride))
}

#[allow(dead_code)]
fn validate_frozen_outputs(outputs: &[OutputRuntime], frozen_outputs: &[FrozenOutput]) -> Result<(), Box<dyn Error>> {
    for output in outputs {
        if !frozen_outputs.iter().any(|frozen| frozen.info.global_name == output.info.global_name) {
            return Err(format!("missing frozen screenshot for advertised output {}", output.info.global_name).into());
        }
    }
    Ok(())
}

impl FrozenOutput {
    /// This frame as an `Image`, with the requested cursor visibility.
    fn to_image(&self, with_cursor: bool) -> Image {
        let data = match (&self.cursor_delta, with_cursor) {
            (CursorDelta::Dense(data), true) => data.clone(),
            _ => {
                let keep = self.byte_len().min(self.data.len());
                self.data[..keep].to_vec()
            }
        };
        self.image_from_data(data, with_cursor)
    }

    fn into_capture(mut self, with_cursor: bool) -> CapturedOutput {
        let data = match (&mut self.cursor_delta, with_cursor) {
            (CursorDelta::Dense(data), true) => std::mem::take(data),
            _ => std::mem::take(&mut self.data),
        };
        CapturedOutput {
            output_name: self.info.global_name,
            image: self.image_from_data(data, with_cursor),
        }
    }

    fn byte_len(&self) -> usize {
        (self.stride.max(0) as usize).saturating_mul(self.height.max(0) as usize)
    }

    fn image_from_data(&self, mut data: Vec<u8>, with_cursor: bool) -> Image {
        data.resize(self.byte_len(), 0);
        if let (CursorDelta::Sparse(rows), true) = (&self.cursor_delta, with_cursor) {
            for (y, pixels) in rows {
                let row_start = *y as usize * self.stride as usize;
                for (x, pixel) in pixels {
                    let offset = row_start + *x as usize * 4;
                    if offset + 4 <= data.len() {
                        data[offset..offset + 4].copy_from_slice(pixel);
                    }
                }
            }
        }
        Image {
            width: self.width as u32,
            height: self.height as u32,
            stride: self.stride as u32,
            format: Format::Argb8888,
            data,
        }
    }
}

/// The frozen frame for one output, from the session's single stored list.
fn frozen_from(captures: &[FrozenOutput], output_name: u32) -> Option<&FrozenOutput> {
    captures
        .iter()
        .find(|frozen| frozen.info.global_name == output_name)
}

/// Sample one frozen pixel using the same mapping and row reader as redraw.
#[cfg(test)]
fn frozen_pixel(
    frozen: &FrozenOutput,
    overlay_width: i32,
    overlay_height: i32,
    local_x: i32,
    local_y: i32,
    with_cursor: bool,
) -> [u8; 4] {
    let x = sample_index(local_x, overlay_width, frozen.width);
    let y = sample_index(local_y, overlay_height, frozen.height);
    let stride = frozen.stride as usize;
    let row = y * stride..(y + 1) * stride;
    let cursor = if with_cursor {
        frozen.cursor_delta.row(y, row.clone())
    } else {
        CursorRow::Unchanged
    };
    cursor.pixel(frozen.data.get(row), x * 4)
}

fn build_overlay_render_cache(width: i32, height: i32) -> OverlayRenderCache {
    OverlayRenderCache { width, height }
}

fn composited_overlay_pixel(base: [u8; 4], global_x: i32, global_y: i32, selected: Option<LogicalRect>, border_width: i32) -> [u8; 4] {
    let overlay = overlay_pixel(global_x, global_y, selected, border_width, OVERLAY_BORDER_WHITE_BGRA);
    let alpha = overlay[3] as u32;
    if alpha == 0 {
        return base;
    }
    if alpha == 255 {
        return [overlay[0], overlay[1], overlay[2], 255];
    }
    let inverse_alpha = 255 - alpha;
    [
        (((overlay[0] as u32 * alpha) + (base[0] as u32 * inverse_alpha) + 127) / 255) as u8,
        (((overlay[1] as u32 * alpha) + (base[1] as u32 * inverse_alpha) + 127) / 255) as u8,
        (((overlay[2] as u32 * alpha) + (base[2] as u32 * inverse_alpha) + 127) / 255) as u8,
        255,
    ]
}

fn draw_overlay(data: &mut [u8], cache: &OverlayRenderCache, output: OutputInfo, frozen: &FrozenOutput, with_cursor: bool, selected: Option<LogicalRect>, border_width: i32, border: [u8; 4]) {
    draw_overlay_region(data, cache, output, frozen, with_cursor, selected, LogicalRect { x: 0, y: 0, width: cache.width, height: cache.height }, border_width, border);
}

/// Recomposites the damaged region of a frozen overlay.
///
/// Everything that depends on only one axis is hoisted out of the inner loop:
/// the two coordinate mappings, the capture column the buffer column samples,
/// and the capture row a buffer row samples. They are what made this function
/// dominate a drag — `perf` put 28% of a drag's CPU here, split between two
/// 64-bit divisions, two `clamp`s and a bounds-checked slice per *pixel*, all of
/// which are the same value for a whole row or column.
///
/// Look up the cursor variant once per row. On a static desktop most rows
/// have no patch and need no per-pixel search.
fn draw_overlay_region(data: &mut [u8], cache: &OverlayRenderCache, output: OutputInfo, frozen: &FrozenOutput, with_cursor: bool, selected: Option<LogicalRect>, dirty: LogicalRect, border_width: i32, border: [u8; 4]) {
    if cache.width <= 0 || cache.height <= 0 {
        return;
    }
    let width = cache.width as usize;
    // Buffer pixels are not logical pixels on a fractionally scaled output: the
    // buffer is the frozen capture's pixel grid, the selection lives in global
    // logical coordinates. Map before comparing, otherwise the hole and the
    // border land at `scale` times their position.
    let logical = output.logical;
    let dirty = dirty.intersection(LogicalRect { x: 0, y: 0, width: cache.width, height: cache.height });
    let Some(dirty) = dirty else { return };
    if dirty.width <= 0 || dirty.height <= 0 {
        return;
    }

    let source_stride = frozen.stride.max(0) as usize;
    let classifier = SelectionClassifier::new(selected, border_width, border);

    // The two mappings are identities in the normal case — the buffer is the
    // capture's own grid, and the surface is the output's logical size — and that
    // is worth branching for once per frame rather than paying two 64-bit
    // divisions per pixel: `perf` put 14% of a drag in `sample_index` alone.
    let identity_scale = frozen.width == cache.width
        && frozen.height == cache.height
        && logical.width == cache.width
        && logical.height == cache.height;

    for local_y in dirty.y..dirty.bottom() {
        let global_y = if identity_scale {
            logical.y + local_y
        } else {
            logical.y + (i64::from(local_y) * i64::from(logical.height.max(1)) / i64::from(cache.height)) as i32
        };
        let source_row = if identity_scale {
            local_y as usize
        } else {
            sample_index(local_y, cache.height, frozen.height)
        };
        let row_start = source_row * source_stride;
        // The whole capture row, when it exists. `None` means the stored frame
        // is too short — read as black rather than panicking, as before.
        let row_bytes = row_start..row_start + source_stride;
        let source_row_bytes = frozen.data.get(row_bytes.clone());
        let cursor = if with_cursor {
            frozen.cursor_delta.row(source_row, row_bytes)
        } else {
            CursorRow::Unchanged
        };
        let dst_row = local_y as usize * width;
        for local_x in dirty.x..dirty.right() {
            let (global_x, source_column) = if identity_scale {
                (logical.x + local_x, local_x as usize * 4)
            } else {
                (
                    logical.x + (i64::from(local_x) * i64::from(logical.width.max(1)) / i64::from(cache.width)) as i32,
                    sample_index(local_x, cache.width, frozen.width) * 4,
                )
            };
            let offset = (dst_row + local_x as usize) * 4;
            if offset + 4 > data.len() {
                return;
            }
            let pixel = cursor.pixel(source_row_bytes, source_column);
            match classifier.classify(global_x, global_y) {
                OVERLAY_SELECTED_TRANSPARENT_BGRA => {
                    data[offset..offset + 4].copy_from_slice(&pixel);
                }
                OVERLAY_OUTSIDE_MASK_BGRA => {
                    let dimmed = composited_overlay_pixel(pixel, global_x, global_y, None, border_width);
                    data[offset..offset + 4].copy_from_slice(&dimmed);
                }
                border => {
                    data[offset..offset + 4].copy_from_slice(&border);
                }
            }
        }
    }
}

/// Capture index that buffer index `local` samples along one axis.
///
/// One division and one clamp; the row mapping is hoisted out of the pixel loop.
fn sample_index(local: i32, buffer_extent: i32, capture_extent: i32) -> usize {
    if buffer_extent <= 0 || capture_extent <= 0 {
        return 0;
    }
    let index = ((i64::from(local) * i64::from(capture_extent)) / i64::from(buffer_extent)) as i32;
    index.clamp(0, capture_extent - 1) as usize
}

/// Per-frame classification of a pixel against the selection.
///
/// `overlay_pixel` recomputes `border_bounds` on every call — four saturating
/// adds that depend only on the box — and it is called once per pixel of the
/// damaged region. `perf` put 12% of a drag there. The bounds are the same for
/// the whole frame, so they belong here, computed once.
struct SelectionClassifier {
    selected: Option<LogicalRect>,
    outer: LogicalRect,
    border: [u8; 4],
}

impl SelectionClassifier {
    fn new(selected: Option<LogicalRect>, border_width: i32, border: [u8; 4]) -> Self {
        Self {
            selected,
            outer: selected.map(|rect| border_bounds(rect, border_width)).unwrap_or(LogicalRect { x: 0, y: 0, width: 0, height: 0 }),
            border,
        }
    }

    #[inline]
    fn classify(&self, x: i32, y: i32) -> [u8; 4] {
        let Some(rect) = self.selected else {
            return OVERLAY_OUTSIDE_MASK_BGRA;
        };
        let inside = |r: LogicalRect| x >= r.x && x < r.right() && y >= r.y && y < r.bottom();
        // Outside the box but inside its ring: border.
        if !rect.is_empty() && inside(self.outer) && !inside(rect) {
            return self.border;
        }
        if !inside(rect) {
            return OVERLAY_OUTSIDE_MASK_BGRA;
        }
        OVERLAY_SELECTED_TRANSPARENT_BGRA
    }
}

fn overlay_pixel(global_x: i32, global_y: i32, selected: Option<LogicalRect>, border_width: i32, border: [u8; 4]) -> [u8; 4] {
    let Some(rect) = selected else {
        return OVERLAY_OUTSIDE_MASK_BGRA;
    };
    if let Some(border) = selection_border_pixel(global_x, global_y, rect, border_width, border) {
        return border;
    }
    if global_x < rect.x || global_x >= rect.right() || global_y < rect.y || global_y >= rect.bottom() {
        return OVERLAY_OUTSIDE_MASK_BGRA;
    }

    OVERLAY_SELECTED_TRANSPARENT_BGRA
}

/// Maps a selection rectangle into this overlay's buffer pixels: intersect
/// with the output's real logical geometry (the selection lives in global
/// logical coordinates), then map to the actual buffer dimensions. A pseudo
/// `(0,0,buffer)` rect would misplace or hide the box on outputs that are
/// not at the logical origin or have a scale factor.
fn selected_buffer_rect(output: OutputInfo, selected: LogicalRect, buffer_width: i32, buffer_height: i32) -> Option<LogicalRect> {
    let local = selected_local_intersection(output.logical, selected)?;
    local_buffer_rect(output.logical, local, buffer_width, buffer_height)
}

fn local_buffer_rect(output: LogicalRect, local: LogicalRect, buffer_width: i32, buffer_height: i32) -> Option<LogicalRect> {
    let map_x = |x: i32| (i64::from(x) * i64::from(buffer_width) / i64::from(output.width.max(1))) as i32;
    let map_y = |y: i32| (i64::from(y) * i64::from(buffer_height) / i64::from(output.height.max(1))) as i32;
    LogicalRect {
        x: map_x(local.x),
        y: map_y(local.y),
        width: map_x(local.right()) - map_x(local.x),
        height: map_y(local.bottom()) - map_y(local.y),
    }
    .intersection(LogicalRect { x: 0, y: 0, width: buffer_width, height: buffer_height })
}

#[cfg(test)]
fn draw_overlay_dim_with_selection(
    data: &mut [u8],
    width: i32,
    height: i32,
    output: OutputInfo,
    selected: Option<LogicalRect>,
    border_width: i32,
    border: [u8; 4],
    draw_border: bool,
) {
    let local = selected.and_then(|sel| selected_buffer_rect(output, sel, width, height));
    draw_live_base(data, width, height, local);
    draw_live_foreground(data, width, height, output.logical, local, local.filter(|_| draw_border), None, border_width, border);
}

fn draw_live_base(data: &mut [u8], width: i32, height: i32, hole: Option<LogicalRect>) {
    erase_rect(
        data,
        width,
        height,
        LogicalRect { x: 0, y: 0, width, height },
        hole,
    );
}

/// Fills `slice` (whole BGRA pixels) with one colour.
fn fill_colour(slice: &mut [u8], colour: [u8; 4]) {
    if colour == OVERLAY_SELECTED_TRANSPARENT_BGRA {
        slice.fill(0);
        return;
    }
    for pixel in slice.as_chunks_mut::<4>().0 {
        pixel.copy_from_slice(&colour);
    }
}

/// The base colour at one buffer pixel: the dim mask outside the hole, the
/// transparent hole inside it.
fn base_colour_at(x: i32, y: i32, hole: Option<LogicalRect>) -> [u8; 4] {
    let inside = hole.is_some_and(|hole| {
        x >= hole.x && x < hole.right() && y >= hole.y && y < hole.bottom()
    });
    if inside {
        OVERLAY_SELECTED_TRANSPARENT_BGRA
    } else {
        OVERLAY_OUTSIDE_MASK_BGRA
    }
}

/// Paints the base back over `rect`, in place.
///
/// The base is one uniform colour per pixel, so restoring is a fill rather than
/// a copy of a cached mask — the 33 MB cache a 4K session used to hold per
/// output is gone.
fn erase_rect(
    data: &mut [u8],
    width: i32,
    height: i32,
    rect: LogicalRect,
    hole: Option<LogicalRect>,
) {
    let stride = width.max(0) as usize * 4;
    let x0 = rect.x.clamp(0, width);
    let x1 = rect.right().clamp(0, width);
    let y0 = rect.y.clamp(0, height);
    let y1 = rect.bottom().clamp(0, height);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let hole = hole.unwrap_or(LogicalRect { x: 0, y: 0, width: 0, height: 0 });
    let hole_y1 = hole.y.saturating_add(hole.height);
    for y in y0..y1 {
        let row = &mut data[y as usize * stride..(y as usize + 1) * stride];
        let (hx0, hx1) = if y >= hole.y && y < hole_y1 {
            (hole.x.clamp(x0, x1), hole.right().clamp(x0, x1))
        } else {
            (x0, x0)
        };
        fill_colour(&mut row[x0 as usize * 4..hx0 as usize * 4], OVERLAY_OUTSIDE_MASK_BGRA);
        fill_colour(&mut row[hx0 as usize * 4..hx1 as usize * 4], OVERLAY_SELECTED_TRANSPARENT_BGRA);
        fill_colour(&mut row[hx1 as usize * 4..x1 as usize * 4], OVERLAY_OUTSIDE_MASK_BGRA);
    }
}

/// Paints the base back over the ring `draw_selection_border` drew.
fn erase_ring(
    data: &mut [u8],
    width: i32,
    height: i32,
    rect: LogicalRect,
    thickness: i32,
    hole: Option<LogicalRect>,
) {
    let stride = width.max(0) as usize * 4;
    for_each_border_pixel(width, height, rect, thickness, |px, py| {
        let colour = base_colour_at(px, py, hole);
        let offset = py as usize * stride + px as usize * 4;
        data[offset..offset + 4].copy_from_slice(&colour);
    });
}

/// State belongs to one backing buffer. A matching base stays in place, so a
/// new preview only has to restore stale pixels and repaint the foreground.
#[derive(Default)]
pub(crate) struct LivePaint {
    base_key: Option<(i32, i32, Option<LogicalRect>)>,
    painted: Painted,
}

struct LiveScene<'a> {
    output: LogicalRect,
    hole: Option<LogicalRect>,
    border: Option<LogicalRect>,
    preview: Option<&'a LongPreviewSnapshot>,
    debug: bool,
    border_width: i32,
    border_color: [u8; 4],
}

impl LivePaint {
    /// Paint the same buffers in a live session and in an offline replay.
    /// Everything after this step (attach, damage, commit) needs Wayland.
    fn draw(&mut self, data: &mut [u8], width: i32, height: i32, scene: LiveScene<'_>) -> LogicalRect {
        let LiveScene { output, hole, border, preview, debug, border_width, border_color } = scene;
        let base_key = (width, height, hole);
        let rebuilt = self.base_key != Some(base_key);
        if rebuilt {
            draw_live_base(data, width, height, hole);
            self.base_key = Some(base_key);
            self.painted = Painted::default();
        }
        let thickness = buffer_length(border_width, width, output.width);
        let next = Painted {
            preview: preview_footprint(preview, output, width, height),
            ring: border.map(|rect| (rect, thickness)),
        };
        let erased = erase_stale(data, width, height, hole, self.painted, next,
            preview.is_none_or(|snapshot| snapshot.opaque));
        // Debug draws inside the box too. Uncaptured gaps still show the real screen.
        let preview_hole = if debug { None } else { hole };
        draw_live_foreground(data, width, height, output, preview_hole, border, preview,
            border_width, border_color);
        self.painted = next;

        let full = LogicalRect { x: 0, y: 0, width, height };
        if rebuilt {
            return full;
        }
        let damage = foreground_damage(preview.is_some(), border, thickness, full);
        erased.map_or(damage, |erased| union_rect(Some(damage), erased))
    }

    /// The replay uses a 1:1 output and a settled, inset capture rectangle.
    pub(crate) fn replay(&mut self, data: &mut [u8], output: LogicalRect, preview: &LongPreviewSnapshot, warning: bool) {
        let selection = outset_rect(preview.viewport_rect, 1).intersection(output);
        let damage = self.draw(data, output.width, output.height, LiveScene {
            output,
            hole: selection,
            border: selection,
            preview: Some(preview),
            debug: false,
            border_width: crate::config::DEFAULT_BORDER_WIDTH,
            border_color: selection_border_color(false, warning),
        });
        std::hint::black_box((data, damage));
    }
}

/// What the last commit painted over the base, in buffer pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Painted {
    preview: Option<LogicalRect>,
    ring: Option<(LogicalRect, i32)>,
}

/// Restores the base under whatever the previous commit painted and this one
/// will not repaint, and returns the bounding rect it restored (for damage).
///
/// A steady-state long capture repaints the same preview footprint every frame,
/// so this restores nothing at all — that is the whole point: the 33 MB copy
/// that used to precede every commit was re-painting pixels the frame was
/// about to overwrite.
fn erase_stale(
    data: &mut [u8],
    width: i32,
    height: i32,
    hole: Option<LogicalRect>,
    painted: Painted,
    next: Painted,
    preview_opaque: bool,
) -> Option<LogicalRect> {
    let mut erased: Option<LogicalRect> = None;
    // A preview repaints its whole footprint only when it is opaque: a ragged
    // (T/L/arch) canvas leaves its never-captured pixels untouched, so those
    // must be restored even when the footprint is unchanged.
    let covered = match (painted.preview, next.preview) {
        (None, _) => true,
        (Some(old), Some(new)) => preview_opaque && contains_rect(new, old),
        (Some(_), None) => false,
    };
    if !covered {
        if let Some(old) = painted.preview {
            erase_rect(data, width, height, old, hole);
            erased = Some(union_rect(erased, old));
        }
    }
    // The ring is repainted identically only when it did not move; otherwise
    // the old band has to go back to the base.
    if painted.ring != next.ring {
        if let Some((rect, thickness)) = painted.ring {
            erase_ring(data, width, height, rect, thickness, hole);
            erased = Some(union_rect(erased, ring_bounds(rect, thickness, width, height)));
        }
    }
    erased
}

fn contains_rect(outer: LogicalRect, inner: LogicalRect) -> bool {
    inner.x >= outer.x
        && inner.y >= outer.y
        && inner.right() <= outer.right()
        && inner.bottom() <= outer.bottom()
}

fn union_rect(a: Option<LogicalRect>, b: LogicalRect) -> LogicalRect {
    match a {
        None => b,
        Some(a) => {
            let x0 = a.x.min(b.x);
            let y0 = a.y.min(b.y);
            let x1 = a.right().max(b.right());
            let y1 = a.bottom().max(b.bottom());
            LogicalRect { x: x0, y: y0, width: x1 - x0, height: y1 - y0 }
        }
    }
}

/// Live compositing order: cached dim/hole base → stitched preview → border.
/// Border geometry follows the current box, independently of capture exclusion.
fn draw_live_foreground(
    data: &mut [u8], width: i32, height: i32, output: LogicalRect,
    hole: Option<LogicalRect>, border_rect: Option<LogicalRect>, preview: Option<&LongPreviewSnapshot>,
    border_width: i32, border: [u8; 4],
) {
    if let Some(preview) = preview {
        draw_preview_on_overlay(data, width, height, preview, output, hole);
    }
    if let Some(local) = border_rect {
        // The box is already in buffer pixels; its thickness is configured in
        // logical pixels, so it has to be converted the same way.
        let thickness = buffer_length(border_width, width, output.width);
        draw_selection_border(data, width, height, local.x, local.y, local.width, local.height, thickness, border);
    }
}

fn selected_local_intersection(output: LogicalRect, selected: LogicalRect) -> Option<LogicalRect> {
    selected.intersection(output).map(|intersection| LogicalRect {
        x: intersection.x - output.x,
        y: intersection.y - output.y,
        width: intersection.width,
        height: intersection.height,
    })
}

/// Where a stitched preview lands in an overlay buffer.
///
/// The mapping is separable — the image column depends only on the buffer
/// column and the image row only on the buffer row — so the set of buffer
/// pixels that address the image is a rectangle. `footprint` returns it, and
/// the draw clips itself to it. The render loop compares that rectangle between
/// frames to decide whether this frame repaints everything the previous one
/// painted; an over-estimate only costs a restore, an under-estimate would
/// leave stale pixels.
struct PreviewMap {
    origin_x: i64,
    origin_y: i64,
    capture_w: i64,
    capture_h: i64,
    vp_buffer_x: i64,
    vp_buffer_y: i64,
    vp_buffer_w: i64,
    vp_buffer_h: i64,
    image_w: i64,
    image_h: i64,
}

impl PreviewMap {
    fn new(
        preview: &LongPreviewSnapshot,
        output_logical: LogicalRect,
        overlay_w: i32,
        overlay_h: i32,
    ) -> Option<Self> {
        let image_w = i64::from(preview.image.width);
        let image_h = i64::from(preview.image.height);
        if image_w == 0 || image_h == 0 || overlay_w <= 0 || overlay_h <= 0 {
            return None;
        }
        let logical_w = i64::from(output_logical.width.max(1));
        let logical_h = i64::from(output_logical.height.max(1));
        let vp = preview.viewport_rect;
        // The preview belongs to the selection's output; rendering it on a
        // disjoint one would anchor the mapping far outside the buffer and
        // paint canvas content that is not on this screen.
        vp.intersection(output_logical)?;
        let buffer_x = |logical: i32| -> i64 {
            (i64::from(logical - output_logical.x) * i64::from(overlay_w)) / logical_w
        };
        let buffer_y = |logical: i32| -> i64 {
            (i64::from(logical - output_logical.y) * i64::from(overlay_h)) / logical_h
        };
        let vp_buffer_x = buffer_x(vp.x);
        let vp_buffer_y = buffer_y(vp.y);
        Some(Self {
            origin_x: i64::from(preview.current_origin_x),
            origin_y: i64::from(preview.current_origin_y),
            capture_w: i64::from(preview.capture_width.max(1)),
            capture_h: i64::from(preview.capture_height.max(1)),
            vp_buffer_x,
            vp_buffer_y,
            vp_buffer_w: (buffer_x(vp.right()) - vp_buffer_x).max(1),
            vp_buffer_h: (buffer_y(vp.bottom()) - vp_buffer_y).max(1),
            image_w,
            image_h,
        })
    }

    // Buffer pixel -> stitched pixel, in one step.
    //
    // The buffer is at the content's own density (`overlay_buffer_size`), so
    // this is an identity whenever the capture's pixel grid is the buffer's.
    // Mapping through global logical coordinates instead — buffer to logical,
    // logical to capture — quantises the phase to logical pixels and then
    // re-expands it, which samples the canvas at 1x and draws it at the
    // buffer's density: a 1.5x upscale of a 1x sample, i.e. a visibly soft
    // preview on any fractionally scaled output.
    //
    // `div_euclid` (floor) keeps the covering rule the same on both sides of
    // the anchor; truncation toward zero shifts the already-captured content
    // left of / above the selection by up to one pixel.
    fn canvas_x(&self, bx: i32) -> i64 {
        self.origin_x
            + ((i64::from(bx) - self.vp_buffer_x) * self.capture_w).div_euclid(self.vp_buffer_w)
    }

    fn canvas_y(&self, by: i32) -> i64 {
        self.origin_y
            + ((i64::from(by) - self.vp_buffer_y) * self.capture_h).div_euclid(self.vp_buffer_h)
    }

    /// The buffer rect whose pixels address the image, if any.
    fn footprint(&self, overlay_w: i32, overlay_h: i32) -> Option<LogicalRect> {
        let x0 = first_reaching(overlay_w, 0, |bx| self.canvas_x(bx));
        let x1 = first_reaching(overlay_w, self.image_w, |bx| self.canvas_x(bx));
        let y0 = first_reaching(overlay_h, 0, |by| self.canvas_y(by));
        let y1 = first_reaching(overlay_h, self.image_h, |by| self.canvas_y(by));
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        Some(LogicalRect { x: x0, y: y0, width: x1 - x0, height: y1 - y0 })
    }
}

/// The first index in `[0, len)` where a non-decreasing `map` reaches `target`,
/// or `len` when it never does.
fn first_reaching(len: i32, target: i64, map: impl Fn(i32) -> i64) -> i32 {
    let (mut lo, mut hi) = (0, len);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if map(mid) >= target {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    lo
}

/// The buffer rect a preview paints on one overlay.
fn preview_footprint(
    preview: Option<&LongPreviewSnapshot>,
    output_logical: LogicalRect,
    overlay_w: i32,
    overlay_h: i32,
) -> Option<LogicalRect> {
    let preview = preview?;
    PreviewMap::new(preview, output_logical, overlay_w, overlay_h)?.footprint(overlay_w, overlay_h)
}

fn draw_preview_on_overlay(
    data: &mut [u8],
    overlay_w: i32,
    overlay_h: i32,
    preview: &LongPreviewSnapshot,
    output_logical: LogicalRect,
    selection_local: Option<LogicalRect>,
) {
    draw_preview_on_overlay_with_threads(
        data,
        overlay_w,
        overlay_h,
        preview,
        output_logical,
        selection_local,
        // 0 = decide once the visible area is known.
        0,
    );
}

const PREVIEW_MIN_PIXELS_PER_THREAD: u64 = 500_000;

/// Visible pixels per row, above, inside, and below the clipped hole.
fn preview_row_bands(
    footprint: LogicalRect,
    hole: Option<LogicalRect>,
) -> [(std::ops::Range<i32>, u64); 3] {
    let width = footprint.width as u64;
    let (hole_top, hole_bottom, hidden_width) = hole.map_or((footprint.y, footprint.y, 0), |hole| {
        (hole.y, hole.bottom(), hole.width as u64)
    });
    [
        (footprint.y..hole_top, width),
        (hole_top..hole_bottom, width - hidden_width),
        (hole_bottom..footprint.bottom(), width),
    ]
}

/// Cut at visible-pixel quotas rounded to whole rows. A fully hidden band
/// cannot end a chunk, and adjacent quotas landing on the same row share it.
fn preview_row_chunks(
    bands: &[(std::ops::Range<i32>, u64); 3],
    pixels: u64,
    threads: usize,
) -> impl Iterator<Item = std::ops::Range<i32>> + '_ {
    let mut start = bands
        .iter()
        .find(|(rows, width)| !rows.is_empty() && *width > 0)
        .map_or(0, |(rows, _)| rows.start);
    let pixels_per_thread = pixels.div_ceil(threads as u64);
    (1..=threads).filter_map(move |chunk| {
        let mut target = (pixels_per_thread * chunk as u64).min(pixels);
        let end = bands.iter().find_map(|(rows, width)| {
            let work = rows.len() as u64 * *width;
            if work > 0 && target <= work {
                return Some(rows.start + target.div_ceil(*width) as i32);
            }
            target -= work;
            None
        })?;
        let chunk = start..end;
        start = end;
        (!chunk.is_empty()).then_some(chunk)
    })
}

/// [`draw_preview_on_overlay`] with an explicit thread count, so a test can
/// compare the split draw against the serial one pixel for pixel.
fn draw_preview_on_overlay_with_threads(
    data: &mut [u8],
    overlay_w: i32,
    overlay_h: i32,
    preview: &LongPreviewSnapshot,
    output_logical: LogicalRect,
    selection_local: Option<LogicalRect>,
    threads: usize,
) {
    let Some(map) = PreviewMap::new(preview, output_logical, overlay_w, overlay_h) else {
        return;
    };
    let Some(footprint) = map.footprint(overlay_w, overlay_h) else {
        return;
    };
    let hole = selection_local.and_then(|hole| {
        let x = hole.x.max(footprint.x);
        let y = hole.y.max(footprint.y);
        let right = hole.x.saturating_add(hole.width).min(footprint.right());
        let bottom = hole.y.saturating_add(hole.height).min(footprint.bottom());
        (right > x && bottom > y).then(|| LogicalRect {
            x,
            y,
            width: right - x,
            height: bottom - y,
        })
    });
    let visible_pixels = footprint.area() as u64 - hole.map_or(0, |hole| hole.area() as u64);
    if visible_pixels == 0 {
        return;
    }
    let bands = preview_row_bands(footprint, hole);
    let visible_rows = bands
        .iter()
        .filter(|(_, width)| *width > 0)
        .map(|(rows, _)| rows.len())
        .sum::<usize>();
    let threads = if visible_rows < 32 {
        1
    } else if threads == 0 {
        helper_threads(visible_pixels, PREVIEW_MIN_PIXELS_PER_THREAD)
    } else {
        threads
    }
    .min(visible_rows);

    let buf_stride = overlay_w as usize * 4;

    // Buffer-major: every buffer pixel of the dimmed area picks the stitched
    // pixel it covers. Iterating the stitched image instead would leave gaps
    // as soon as the buffer is denser than the logical grid (fractional scale),
    // and the live screen would show through them.
    //
    // Two properties decide the shape of this loop. A row fully covered by a
    // full-width hole draws nothing, and a row the hole only partly covers
    // draws two runs (left of it, right of it) — testing every column for
    // membership made a 4K draw that painted nothing cost 3.2 ms. And when the
    // capture and the buffer share a density (the normal case) the source
    // columns are contiguous with the buffer columns, so a run is one memcpy
    // instead of 4 bytes at a time: the same 24.6 MB costs 1.4 ms that way.
    let one_to_one = map.capture_w == map.vp_buffer_w && map.capture_h == map.vp_buffer_h;
    let columns: Vec<Option<usize>> = if one_to_one {
        Vec::new()
    } else {
        (0..overlay_w)
            .map(|bx| {
                let sx = map.canvas_x(bx);
                (sx >= 0 && sx < map.image_w).then(|| sx as usize * 4)
            })
            .collect()
    };
    let draw = |data: &mut [u8], row_base, rows| {
        draw_preview_rows(
            data, row_base, buf_stride, &map, preview, footprint, hole, one_to_one, &columns, rows,
        );
    };
    let mut chunks = preview_row_chunks(&bands, visible_pixels, threads).peekable();
    let Some(first) = chunks.next() else {
        return;
    };
    if chunks.peek().is_none() {
        draw(data, 0, first);
        return;
    }
    let Some((caller, mut rest)) = data
        .get_mut(first.start as usize * buf_stride..)
        .and_then(|data| data.split_at_mut_checked(first.len() * buf_stride))
    else {
        return;
    };
    std::thread::scope(|scope| {
        for rows in chunks {
            let Some((chunk, remainder)) = rest.split_at_mut_checked(rows.len() * buf_stride) else {
                break;
            };
            rest = remainder;
            scope.spawn(move || draw(chunk, rows.start, rows));
        }
        draw(caller, first.start, first);
    });
}

/// One row range of the preview draw, into `data` starting at `row_base`.
#[allow(clippy::too_many_arguments)]
fn draw_preview_rows(
    data: &mut [u8],
    row_base: i32,
    buf_stride: usize,
    map: &PreviewMap,
    preview: &LongPreviewSnapshot,
    footprint: LogicalRect,
    hole: Option<LogicalRect>,
    one_to_one: bool,
    columns: &[Option<usize>],
    rows: std::ops::Range<i32>,
) {
    let img_data = &preview.image.data;
    let img_stride = preview.image.stride as usize;
    let x0 = footprint.x;
    let x1 = footprint.right();
    for by in rows {
        // The visible runs of this row: the whole footprint, or the two sides
        // of the clipped hole when the hole touches it.
        let segments = match hole {
            Some(hole) if by >= hole.y && by < hole.bottom() => {
                if hole.width == footprint.width {
                    continue;
                }
                [(x0, hole.x), (hole.right(), x1)]
            }
            _ => [(x0, x1), (x0, x0)],
        };
        let sy = map.canvas_y(by);
        if sy < 0 || sy >= map.image_h {
            continue;
        }
        let src_row = sy as usize * img_stride;
        let dst_row = (by - row_base) as usize * buf_stride;
        for (x0, x1) in segments {
            if x1 <= x0 {
                continue;
            }
            if one_to_one {
                // Canvas column `bx` is `origin_x + (bx - vp_buffer_x)`.
                let offset = i64::from(x0) - (map.vp_buffer_x - map.origin_x);
                if offset < 0 {
                    continue;
                }
                let src_start = src_row + offset as usize * 4;
                let len = (x1 - x0) as usize * 4;
                let dst_start = dst_row + x0 as usize * 4;
                if src_start + len > img_data.len() || dst_start + len > data.len() {
                    continue;
                }
                if preview.opaque {
                    data[dst_start..dst_start + len]
                        .copy_from_slice(&img_data[src_start..src_start + len]);
                } else {
                    // Never-captured corners of ragged (T/L/arch) canvases stay
                    // transparent; leave the dimmed overlay visible beneath them.
                    for step in (0..len).step_by(4) {
                        if img_data[src_start + step + 3] == 0 {
                            continue;
                        }
                        data[dst_start + step..dst_start + step + 4]
                            .copy_from_slice(&img_data[src_start + step..src_start + step + 4]);
                    }
                }
                continue;
            }
            for bx in x0..x1 {
                let Some(src_column) = columns[bx as usize] else {
                    continue;
                };
                let src_off = src_row + src_column;
                if src_off + 3 >= img_data.len() {
                    continue;
                }
                // Never-captured corners of ragged (T/L/arch) canvases stay
                // transparent; leave the dimmed overlay visible beneath them.
                if img_data[src_off + 3] == 0 {
                    continue;
                }
                let dst_off = dst_row + bx as usize * 4;
                data[dst_off..dst_off + 4].copy_from_slice(&img_data[src_off..src_off + 4]);
            }
        }
    }
}

/// `a` minus `b`, as up to four disjoint rectangles.
///
/// Used to turn "the border ring moved" into the handful of bands that actually
/// changed instead of their bounding box. A 1-pixel step of an 800x500 box
/// changes about 2 000 pixels; the bounding box of the two rings is 408 000 —
/// 200 times the work for the same result, and it was 93% of a drag's CPU.
fn rect_difference(a: LogicalRect, b: LogicalRect) -> Vec<LogicalRect> {
    if a.is_empty() {
        return Vec::new();
    }
    let Some(overlap) = a.intersection(b) else {
        return vec![a];
    };
    let mut parts = Vec::with_capacity(4);
    let mut push = |x: i32, y: i32, width: i32, height: i32| {
        if width > 0 && height > 0 {
            parts.push(LogicalRect { x, y, width, height });
        }
    };
    // Above, below, left, right of the overlap. Disjoint by construction, and
    // together they are exactly `a` outside `b`.
    push(a.x, a.y, a.width, overlap.y - a.y);
    push(a.x, overlap.bottom(), a.width, a.bottom() - overlap.bottom());
    push(a.x, overlap.y, overlap.x - a.x, overlap.height);
    push(overlap.right(), overlap.y, a.right() - overlap.right(), overlap.height);
    parts
}

/// The ring of a box: its outer bounds, minus the box itself, as four bands.
///
/// Four disjoint rectangles rather than "outer minus inner", so a difference
/// between two frames can be computed band by band without an area sweep.
fn ring_bands(rect: LogicalRect, thickness: i32) -> [LogicalRect; 4] {
    let outer = border_bounds(rect, thickness);
    let top = (outer.y..rect.y).len() as i32;
    let bottom_start = rect.bottom();
    [
        // Above the box.
        LogicalRect { x: outer.x, y: outer.y, width: outer.width, height: top },
        // Below the box.
        LogicalRect {
            x: outer.x,
            y: bottom_start,
            width: outer.width,
            height: outer.bottom() - bottom_start,
        },
        // Left of the box.
        LogicalRect { x: outer.x, y: rect.y, width: rect.x - outer.x, height: rect.height },
        // Right of the box.
        LogicalRect {
            x: rect.right(),
            y: rect.y,
            width: outer.right() - rect.right(),
            height: rect.height,
        },
    ]
}

/// Everything that can have changed on screen between two selection states.
///
/// Two kinds of pixels differ: the ring is drawn in a new place (so both its old
/// and its new position change), and where the box edge swept, the hole's
/// inside/outside flipped — the capture inside it is the same, so only the strip
/// between the old and the new edge changes.
///
/// The result is a handful of thin bands, not a bounding box: proportional to the
/// border's perimeter plus the distance moved, instead of to the box's area.
fn changed_selection_rects(
    previous: Option<LogicalRect>,
    current: Option<LogicalRect>,
    thickness: i32,
    width: i32,
    height: i32,
) -> Vec<LogicalRect> {
    let clamp = LogicalRect { x: 0, y: 0, width, height };
    let mut changed = Vec::new();
    match (previous, current) {
        (Some(previous), Some(current)) => {
            for band in ring_bands(previous, thickness) {
                changed.extend(rect_difference(band, current));
            }
            for band in ring_bands(current, thickness) {
                changed.extend(rect_difference(band, previous));
            }
            // The hole: what was inside the old box and is outside the new one,
            // and the reverse. Identical pixels, only the covering flag differs.
            changed.extend(rect_difference(previous, current));
            changed.extend(rect_difference(current, previous));
        }
        (Some(only), None) | (None, Some(only)) => {
            for band in ring_bands(only, thickness) {
                changed.push(band);
            }
            changed.push(only);
        }
        (None, None) => {}
    }
    changed
        .into_iter()
        .filter_map(|rect| rect.intersection(clamp))
        .filter(|rect| !rect.is_empty())
        .collect()
}

/// Grows a rectangle by `by` pixels on every side.
fn outset_rect(rect: LogicalRect, by: i32) -> LogicalRect {
    LogicalRect {
        x: rect.x - by,
        y: rect.y - by,
        width: rect.width + by * 2,
        height: rect.height + by * 2,
    }
}

fn rect_union(a: LogicalRect, b: LogicalRect) -> LogicalRect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    let right = a.right().max(b.right());
    let bottom = a.bottom().max(b.bottom());
    LogicalRect { x, y, width: right - x, height: bottom - y }
}


/// The transformed mode's pixel size, when its shape matches the logical size.
fn mode_pixels_for(mode: Option<(i32, i32)>, logical: (i32, i32)) -> Option<(i32, i32)> {
    let (mode_width, mode_height) = mode?;
    let (logical_width, logical_height) = logical;
    if mode_width <= 0 || mode_height <= 0 || logical_width <= 0 || logical_height <= 0 {
        return None;
    }
    let lhs = i64::from(mode_width) * i64::from(logical_height);
    let rhs = i64::from(mode_height) * i64::from(logical_width);
    // 1% tolerance: xdg_output rounds the logical size, so the cross products
    // of matching sizes are equal only up to that rounding.
    if (lhs - rhs).abs() * 100 > lhs.max(rhs) {
        return None;
    }
    Some((mode_width, mode_height))
}

/// Overlay buffer size in pixels.
///
/// Hard lower bounds, in the order they are known:
///
/// - the frozen image that is about to be displayed (we must not resample our
///   own screenshot before the compositor shows it);
/// - when there is no frozen image yet — a `--long` session starts live — the
///   output's current mode in display axes, at the density of the live capture;
/// - the output's density from `wp_fractional_scale_v1`, when the compositor
///   advertises it (180 = 1.5), otherwise the compositor upscales the overlay.
///
/// The capture wins over the mode: it is what we display, so its grid is the
/// one to match. Without `wp_viewporter` a buffer larger than the surface
/// cannot be mapped back, so the logical size wins.
fn overlay_buffer_size(
    logical: (i32, i32),
    capture: Option<(i32, i32)>,
    output_pixels: Option<(i32, i32)>,
    preferred_scale: i32,
    viewport_available: bool,
) -> (i32, i32) {
    let logical_width = logical.0.max(1);
    let logical_height = logical.1.max(1);
    if !viewport_available {
        return (logical_width, logical_height);
    }
    let numerator = i64::from(preferred_scale.max(1));
    let hinted = |extent: i32| (i64::from(extent) * numerator + 119) / 120;
    let (capture_width, capture_height) = capture.or(output_pixels).unwrap_or((0, 0));
    (
        hinted(logical_width)
            .max(i64::from(capture_width))
            .max(i64::from(logical_width)) as i32,
        hinted(logical_height)
            .max(i64::from(capture_height))
            .max(i64::from(logical_height)) as i32,
    )
}

/// Whether an output may still be drawn on, and therefore still needs buffers.
///
/// Long capture is scoped to one output: `render_scope` is set at the `L`
/// handover and the other outputs' buffers are released there (8.1 MB per screen
/// at 1920x1080) because those surfaces are never committed to again. An empty
/// `buffers` vec reads as "needs buffers" to the resize test, so a late
/// `configure` or `preferred_scale` on such an output would silently allocate
/// them back and undo the saving. This predicate is what stops it.
fn output_is_render_scoped(render_scope: Option<u32>, output_name: u32) -> bool {
    match render_scope {
        Some(scope) => scope == output_name,
        None => true,
    }
}

/// Recomputes one overlay's buffer size, render cache and viewport.
///
/// Both inputs change independently and either may arrive first: the logical
/// size comes from the layer-surface configure, the pixel density from
/// `wp_fractional_scale_v1.preferred_scale`, and the frozen capture size from
/// the screenshot that was taken before the selection started.
fn refresh_overlay_surface(state: &mut UiState, output_name: u32, qh: &QueueHandle<UiState>) {
    let Some(output) = state
        .outputs
        .iter()
        .find(|output| output.info.global_name == output_name)
    else {
        return;
    };
    let output_pixels = mode_pixels_for(
        output.size.display_mode(),
        (output.info.logical.width, output.info.logical.height),
    );
    let frozen = frozen_from(&state.frozen_outputs, output_name);
    let shm = state.shm.clone();
    let viewporter = state.viewporter.clone();
    let Some(index) = state.overlays.iter().position(|overlay| overlay.output_name == output_name) else {
        return;
    };
    // Long capture is scoped to one output, and the `L` handover released the
    // others' buffers (8.1 MB each at 1920x1080) because those surfaces are
    // never committed to again. A late `configure` or `preferred_scale` on one
    // of them must not allocate them back: an empty `buffers` reads as "needs
    // buffers" to the `resized` test below, so without this guard the saving is
    // silently undone.
    if !output_is_render_scoped(state.render_scope, output_name) {
        return;
    }
    // A `preferred_scale` that beats the layer configure is recorded in the
    // field and applied here once the configure supplies the logical size; it
    // must not create buffers, because a buffer attached before the first
    // configure is a protocol-order violation.
    if !state.overlays[index].configured {
        return;
    }
    let logical_width = state.overlays[index].logical_width.max(1);
    let logical_height = state.overlays[index].logical_height.max(1);
    let preferred_scale = state.overlays[index].preferred_scale;
    let (buffer_width, buffer_height) = overlay_buffer_size(
        (logical_width, logical_height),
        frozen.map(|frozen| (frozen.width, frozen.height)),
        output_pixels,
        preferred_scale,
        viewporter.is_some(),
    );
    if window::uses_compact(state) {
        let overlay = &mut state.overlays[index];
        window::configure_compact(overlay, qh, (buffer_width, buffer_height));
        return;
    }
    let resized = (buffer_width, buffer_height)
        != (state.overlays[index].width, state.overlays[index].height)
        || state.overlays[index].buffers.len() != OVERLAY_BUFFER_COUNT;
    if resized {
        let Some(shm) = shm else {
            return;
        };
        match create_overlay_buffers(&shm, output_name, buffer_width, buffer_height, qh) {
            Ok(buffers) => {
                let overlay = &mut state.overlays[index];
                overlay.buffers = buffers;
                overlay.render_cache = None;
                overlay.screen_badge = None;
                overlay.window_frame = None;
                overlay.width = buffer_width;
                overlay.height = buffer_height;
                crate::trace_log!(
                    "overlay: buffers {}x{} output={} (logical {}x{}, preferred {})",
                    buffer_width,
                    buffer_height,
                    output_name,
                    logical_width,
                    logical_height,
                    preferred_scale
                );
            }
            Err(err) => {
                crate::trace_log!("overlay: buffers FAILED output={} err={}", output_name, err);
                #[cfg(not(feature = "trace-logs"))]
                let _ = &err;
                state.drag = DragState::Cancelled;
                return;
            }
        }
    }
    // The cache is geometry-only now, so it is built whenever there is a frozen
    // frame to draw and the size changed — no pixels are copied to build it.
    if frozen.is_some() {
        let cache_matches = state.overlays[index]
            .render_cache
            .as_ref()
            .is_some_and(|cache| cache.width == buffer_width && cache.height == buffer_height);
        if !cache_matches {
            state.overlays[index].render_cache =
                Some(build_overlay_render_cache(buffer_width, buffer_height));
        }
    }
    // A viewport destination is surface state: it only takes effect on the next
    // commit. The frozen renderer commits only when there is damage, so a
    // reconfigure that changes the logical size without changing the buffer
    // size (a resolution change mid-selection) would otherwise keep the old
    // mapping until something else forces a redraw.
    let mut destination_set = false;
    match viewporter {
        Some(viewporter) if (buffer_width, buffer_height) != (logical_width, logical_height) => {
            let overlay = &mut state.overlays[index];
            if overlay.viewport.is_none() {
                overlay.viewport = Some(viewporter.get_viewport(&overlay.surface, qh, ()));
            }
            if let Some(viewport) = overlay.viewport.as_ref() {
                viewport.set_destination(logical_width, logical_height);
                destination_set = true;
            }
        }
        _ => {
            if let Some(viewport) = state.overlays[index].viewport.as_ref() {
                viewport.set_destination(-1, -1);
                destination_set = true;
            }
        }
    }
    if destination_set {
        state.overlays[index].window_frame = None;
        state.overlays[index].surface.commit();
    }
}

fn create_overlay_buffers(
    shm: &WlShm,
    output_name: u32,
    width: i32,
    height: i32,
    qh: &QueueHandle<UiState>,
) -> Result<Vec<OverlayBuffer>, Box<dyn Error>> {
    let mut buffers = Vec::with_capacity(OVERLAY_BUFFER_COUNT);
    for index in 0..OVERLAY_BUFFER_COUNT {
        buffers.push(create_overlay_buffer(shm, width, height, qh, BufferId { output_name, index })?);
    }
    Ok(buffers)
}

fn create_overlay_buffer(
    shm: &WlShm,
    width: i32,
    height: i32,
    qh: &QueueHandle<UiState>,
    id: BufferId,
) -> Result<OverlayBuffer, Box<dyn Error>> {
    if width <= 0 || height <= 0 {
        return Err("overlay dimensions must be positive".into());
    }
    let stride = width.checked_mul(4).ok_or("overlay stride overflow")?;
    let size = usize::try_from(stride)?.checked_mul(usize::try_from(height)?).ok_or("overlay buffer size overflow")?;
    let file = tempfile::tempfile()?;
    file.set_len(size as u64)?;
    let fd = OwnedFd::from(file);
    let data = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd.as_fd().as_raw_fd(),
            0,
        )
    };
    if data == libc::MAP_FAILED {
        return Err(std::io::Error::last_os_error().into());
    }
    // `wl_shm.create_pool` takes an i32 byte count. Above 2 GiB (~537
    // megapixels) the cast would wrap to a negative length, so refuse
    // rather than hand the compositor a bogus size.
    let pool_size = i32::try_from(size).map_err(|_| "shm buffer exceeds 2 GiB")?;
    let pool = shm.create_pool(fd.as_fd(), pool_size, qh, ());
    let buffer = pool.create_buffer(0, width, height, stride, Format::Argb8888, qh, id);
    Ok(OverlayBuffer { size, data: data.cast(), _fd: fd, pool, buffer, available: true, initialized: false, last_selected: None, screen_badge: None, window_footprint: Vec::new(), live_seq: 0, live_paint: LivePaint::default() })
}

impl Dispatch<WlRegistry, ()> for UiState {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global { name, interface, version } = event else {
            return;
        };
        match interface.as_str() {
            "wl_compositor" => state.compositor = Some(registry.bind::<WlCompositor, _, _>(name, version.min(5), qh, ())),
            "wl_subcompositor" => state.subcompositor = Some(registry.bind::<WlSubcompositor, _, _>(name, version.min(1), qh, ())),
            "wl_shm" => state.shm = Some(registry.bind::<WlShm, _, _>(name, version.min(1), qh, ())),
            "zwlr_layer_shell_v1" => state.layer_shell = Some(registry.bind::<ZwlrLayerShellV1, _, _>(name, version.min(4), qh, ())),
            "zxdg_output_manager_v1" => state.xdg_output_manager = Some(registry.bind::<ZxdgOutputManagerV1, _, _>(name, version.min(3), qh, ())),
            "wp_viewporter" => state.viewporter = Some(registry.bind::<WpViewporter, _, _>(name, version.min(1), qh, ())),
            "wp_fractional_scale_manager_v1" => {
                state.fractional_scale_manager = Some(registry.bind::<WpFractionalScaleManagerV1, _, _>(name, version.min(1), qh, ()))
            }
            "wl_seat" => state.seat = Some(registry.bind::<WlSeat, _, _>(name, version.min(7), qh, ())),
            "wl_output" => {
                let output = registry.bind::<WlOutput, _, _>(name, version.min(4), qh, name);
                state.outputs.push(OutputRuntime {
                    info: OutputInfo { global_name: name, logical: LogicalRect { x: 0, y: 0, width: 1, height: 1 }, scale: 1 },
                    output,
                    xdg_output: None,
                    size: OutputSizeSource::default(),
                    position: OutputPositionSource::default(),
                });
            }
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for UiState {
    fn event(state: &mut Self, seat: &WlSeat, event: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_seat::Event::Capabilities { capabilities } = event {
            let WEnum::Value(capabilities) = capabilities else {
                return;
            };
            if capabilities.contains(Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()))
            }
            if capabilities.contains(Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()))
            }
        }
    }
}

impl Dispatch<WlPointer, ()> for UiState {
    fn event(state: &mut Self, _: &WlPointer, event: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if state.input_locked() {
            return;
        }
        match event {
            wl_pointer::Event::Enter { surface_x, surface_y, surface, .. } => {
                state.pointer_x = surface_x as i32;
                state.pointer_y = surface_y as i32;
                state.pointer_output_name = state.overlays.iter().find(|overlay| overlay.surface == surface).map(|overlay| overlay.output_name);
            }
            wl_pointer::Event::Motion { surface_x, surface_y, .. } => {
                state.pointer_x = surface_x as i32;
                state.pointer_y = surface_y as i32;
                if state.window_picker.is_some() || state.window_action == Some(WindowAction::Open) {
                    return;
                }
                let Some((x, y)) = state.pointer_global_position() else {
                    return;
                };
                if let Some(drag_mode) = state.edit_drag {
                    if let Some(rect) = state.drag.selected_rect() {
                        let bounds = selection_drag_bounds(&state.output_infos()).unwrap_or(rect);
                        let updated = match drag_mode {
                            EditDrag::Edge { edge, .. } => apply_edge_drag(rect, edge, x, y, bounds),
                            EditDrag::Move { offset_x, offset_y, .. } => {
                                apply_box_move(rect, offset_x, offset_y, x, y, bounds)
                            }
                        };
                        if updated != rect {
                            if let Some(current) = state.drag.finished_rect_mut() {
                                *current = updated;
                            }
                            invalidate_changed_capture(state);
                            // An in-flight frame prepared from a different
                            // rectangle is already invalid, so its region does
                            // not need to stay in the hole. Dropping it here is
                            // what lets the dim edge follow the box when the
                            // user shrinks: keeping the old region would hold
                            // the hole at the widest point of the drag.
                            drop_invalid_pending(state);
                            invalidate_overlay_bases(state);
                            request_render(state, false);
                        }
                    }
                } else {
                    state.cancel_badge_click_on_drag(x, y);
                    if state.drag.update(x, y) {
                        request_render(state, false);
                    }
                }
            }
            wl_pointer::Event::Button { button, state: button_state, .. } if button == BTN_LEFT => {
                let WEnum::Value(button_state) = button_state else {
                    return;
                };
                let Some((x, y)) = state.pointer_global_position() else {
                    return;
                };
                if let Some(picker) = state.window_picker.as_mut() {
                    if button_state == wl_pointer::ButtonState::Pressed && picker.toggle_at(x, y) {
                        request_render(state, false);
                    }
                    return;
                }
                if state.window_action == Some(WindowAction::Open) {
                    return;
                }
                match button_state {
                    wl_pointer::ButtonState::Pressed => {
                        // A click means the user is interacting with the box,
                        // not reading the debug view.
                        leave_debug_canvas_view(state);
                        if state.editing && state.drag.is_finished() {
                            // Edges have snap targets only in edit mode; the
                            // box interior drags the whole box around.
                            state.edit_drag = state
                                .drag
                                .selected_rect()
                                .and_then(|rect| {
                                    hit_test_edge(rect, x, y, EDGE_SNAP_RANGE)
                                        .map(|edge| EditDrag::Edge { edge, origin: rect })
                                        .or_else(|| rect
                                            .intersection(LogicalRect { x, y, width: 1, height: 1 })
                                            .map(|_| EditDrag::Move {
                                                offset_x: x - rect.x,
                                                offset_y: y - rect.y,
                                                origin: rect,
                                            }))
                                });
                        } else if !state.editing {
                            if state.drag == DragState::Idle && state.screen_badges_visible() {
                                state.pressed_screen_badge = state.screen_badge_at(x, y);
                            }
                            state.drag.begin(x, y);
                            state.selection_anchor = Some((x, y));
                        }
                    }
                    wl_pointer::ButtonState::Released => {
                        if state.release_screen_badge(x, y) {
                            request_render(state, false);
                            return;
                        }
                        if let Some(drag_mode) = state.edit_drag.take() {
                            // Finished one edit drag; stay in edit mode.
                            // capture_pending retains the old hole until the
                            // worker completes.
                            if let Some(rect) = state.drag.selected_rect() {
                                let settled = settled_edit_rect(
                                    state.long_mode,
                                    rect,
                                    drag_mode.origin(),
                                    &state.output_infos(),
                                );
                                if settled != rect {
                                    // The box went back where it started, so
                                    // nothing is captured from the box the
                                    // drag produced. The frame prepared while
                                    // it moved was already invalidated.
                                    crate::trace_log!(
                                        "edit: drag across outputs reverted to {:?}",
                                        settled
                                    );
                                    if let Some(current) = state.drag.finished_rect_mut() {
                                        *current = settled;
                                    }
                                }
                            }
                            invalidate_overlay_bases(state);
                        } else if !state.editing {
                            state.drag.finish(x, y);
                            // Long capture is single-screen, so a box spanning
                            // outputs is not a selection (that is what the red
                            // border says). Clamping it to one output would
                            // silently capture something the user did not
                            // select, so the drag is discarded instead and the
                            // user drags again.
                            discard_spanning_long_selection(state);
                            if !state.long_mode && state.drag.is_finished() {
                                state.capture_action = Some(CaptureAction::Save);
                            }
                        }
                    }
                    _ => {}
                }
                // Queue (rather than render directly): when one output's
                // buffers are all busy a direct render leaves that output
                // showing stale content — one screen red, the other white
                // during a spanning drag. queue_render re-renders on buffer
                // release. Coalesced with any motion in the same turn.
                request_render(state, false);
            }
            // Axis (wheel) events are intentionally ignored: edit mode keeps
            // pointer input on the overlay so scrolling stops here and the
            // displayed content never moves while the box is adjusted.
            _ => {}
        }
    }
}

impl Dispatch<WlKeyboard, ()> for UiState {
    fn event(state: &mut Self, _: &WlKeyboard, event: wl_keyboard::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_keyboard::Event::Key { key, state: key_state, .. } = event {
            if !matches!(key_state, WEnum::Value(wl_keyboard::KeyState::Pressed)) {
                return;
            }
            let action = resolve_key_action(state, key);
            if matches!(action, KeyAction::Ignore) {
                return;
            }
            // The debug canvas view is modal: any other key (a scroll hint, an
            // edit, confirm, cancel) means the user is moving on, so the box
            // goes back to the real screen before that key does its work.
            if state.debug_canvas_view && !matches!(action, KeyAction::ToggleDebugCanvas) {
                leave_debug_canvas_view(state);
            }
            if let Some(mode) = apply_key_action(state, action) {
                match mode {
                    OverlayInputMode::Interactive => set_overlay_pointer_input_interactive(state),
                    OverlayInputMode::Passthrough => {
                        let _ = set_overlay_pointer_passthrough(state, qh);
                    }
                }
            }
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, u32> for UiState {
    fn event(
        state: &mut Self,
        layer_surface: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        name: &u32,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, width, height } => {
                layer_surface.ack_configure(serial);
                crate::trace_log!("configure: output={} size={}x{}", name, width, height);
                if state.shm.is_none() {
                    state.drag = DragState::Cancelled;
                    return;
                }
                let Some(overlay) = state.overlays.iter_mut().find(|overlay| overlay.output_name == *name) else {
                    return;
                };
                overlay.logical_width = (width as i32).max(1);
                overlay.logical_height = (height as i32).max(1);
                overlay.configured = true;
                refresh_overlay_surface(state, *name, qh);
                if let Some(compact) = state.overlays.iter_mut()
                    .find(|overlay| overlay.output_name == *name)
                    .and_then(|overlay| overlay.compact_window.as_mut())
                {
                    compact.ack_configure();
                }
                render_overlays(state);
            }
            zwlr_layer_surface_v1::Event::Closed if state.window_picker.is_some() => {
                state.overlays.retain(|overlay| overlay.output_name != *name);
                if state.pointer_output_name == Some(*name) {
                    state.pointer_output_name = None;
                }
                if state.overlays.is_empty() {
                    state.drag = DragState::Cancelled;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlBuffer, BufferId> for UiState {
    fn event(state: &mut Self, released: &WlBuffer, _: wayland_client::protocol::wl_buffer::Event, id: &BufferId, _: &Connection, _: &QueueHandle<Self>) {
        crate::trace_log!("wl_buffer: release received output={} index={}", id.output_name, id.index);
        if let Some(buffer) = state
            .overlays
            .iter_mut()
            .find(|overlay| overlay.output_name == id.output_name)
            .and_then(|overlay| overlay.buffers.get_mut(id.index))
            .filter(|buffer| buffer.buffer == *released)
        {
            buffer.available = true;
        }
        flush_pending_render(state);
    }
}

impl Dispatch<WlOutput, u32> for UiState {
    fn event(state: &mut Self, _: &WlOutput, event: wl_output::Event, name: &u32, _: &Connection, qh: &QueueHandle<Self>) {
        let Some(output) = state.outputs.iter_mut().find(|output| output.info.global_name == *name) else {
            return;
        };
        match event {
            wl_output::Event::Scale { factor } => output.info.scale = factor.max(1),
            wl_output::Event::Geometry { x, y, transform, .. } => {
                output.position.set_geometry(x, y);
                output.resolve_logical_position();
                output.size.transform = transform.into_result().ok();
                output.resolve_logical_size();
            }
            wl_output::Event::Mode { flags: WEnum::Value(flags), width, height, .. }
                if flags.contains(wl_output::Mode::Current) =>
            {
                output.size.native_mode = Some((width.max(1), height.max(1)));
                output.resolve_logical_size();
            }
            wl_output::Event::Done if window::uses_compact(state) => {
                refresh_overlay_surface(state, *name, qh);
                request_render(state, false);
            }
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputV1, u32> for UiState {
    fn event(state: &mut Self, _: &ZxdgOutputV1, event: zxdg_output_v1::Event, name: &u32, _: &Connection, qh: &QueueHandle<Self>) {
        let Some(output) = state.outputs.iter_mut().find(|output| output.info.global_name == *name) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                output.position.set_logical(x, y);
                output.resolve_logical_position();
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                output.size.xdg_logical = Some((width.max(1), height.max(1)));
                output.resolve_logical_size();
            }
            _ => return,
        }
        if window::uses_compact(state) {
            refresh_overlay_surface(state, *name, qh);
            request_render(state, false);
        }
    }
}

impl Dispatch<WlShm, ()> for UiState {
    fn event(_: &mut Self, _: &WlShm, _: <WlShm as wayland_client::Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<WlCompositor, ()> for UiState {
    fn event(_: &mut Self, _: &WlCompositor, _: <WlCompositor as wayland_client::Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<ZwlrLayerShellV1, ()> for UiState {
    fn event(_: &mut Self, _: &ZwlrLayerShellV1, _: <ZwlrLayerShellV1 as wayland_client::Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<ZxdgOutputManagerV1, ()> for UiState {
    fn event(_: &mut Self, _: &ZxdgOutputManagerV1, _: <ZxdgOutputManagerV1 as wayland_client::Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

delegate_noop!(UiState: ignore WlSurface);
delegate_noop!(UiState: ignore WlSubcompositor);
delegate_noop!(UiState: ignore WlSubsurface);
delegate_noop!(UiState: ignore WlBuffer);
delegate_noop!(UiState: ignore WpViewport);
delegate_noop!(UiState: ignore WpViewporter);
delegate_noop!(UiState: ignore WpFractionalScaleManagerV1);

impl Dispatch<WpFractionalScaleV1, u32> for UiState {
    fn event(
        state: &mut Self,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        output_name: &u32,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wp_fractional_scale_v1::Event::PreferredScale { scale } = event else {
            return;
        };
        let Some(overlay) = state.overlays.iter_mut().find(|overlay| overlay.output_name == *output_name) else {
            return;
        };
        let scale = scale.max(1) as i32;
        if overlay.preferred_scale == scale {
            return;
        }
        overlay.preferred_scale = scale;
        refresh_overlay_surface(state, *output_name, qh);
        queue_render(state, true);
    }
}
delegate_noop!(UiState: ignore WlRegion);
delegate_noop!(UiState: ignore WlShmPool);

#[cfg(test)]
mod tests {
    use super::*;

    const SELECTED: LogicalRect = LogicalRect { x: 10, y: 20, width: 30, height: 40 };

    fn solid_image(width: u32, height: u32, rows: &[(u32, u32, [u8; 4])]) -> Image {
        let stride = width * 4;
        let mut data = vec![0u8; (stride * height) as usize];
        for &(row_begin, row_end, pixel) in rows {
            for y in row_begin..row_end {
                for x in 0..width {
                    let offset = ((y * stride) + x * 4) as usize;
                    data[offset..offset + 4].copy_from_slice(&pixel);
                }
            }
        }
        Image {
            width,
            height,
            stride,
            format: Format::Xrgb8888,
            data,
        }
    }

    #[test]
    fn preview_draws_grown_stitch_above_selection_and_keeps_hole_clear() {
        // Output occupies global (0,0) 100x100; selection hole at local (10,20) 40x40.
        // Stitch grew upward: current frame (40x40) sits at stitched rows 40..80,
        // history rows 0..40 are white, current rows are black.
        let preview = LongPreviewSnapshot {
            image: solid_image(
                40,
                80,
                &[(0, 40, [255, 255, 255, 255]), (40, 80, [0, 0, 0, 255])],
            ),
            opaque: true,
            current_origin_x: 0,
            current_origin_y: 40,
            viewport_rect: LogicalRect { x: 10, y: 20, width: 40, height: 40 },
            capture_width: 40,
            capture_height: 40,
        };
        let output_logical = LogicalRect { x: 0, y: 0, width: 100, height: 100 };
        let selection_local = Some(LogicalRect { x: 10, y: 20, width: 40, height: 40 });

        let mut data = vec![7u8; 100 * 100 * 4];
        draw_preview_on_overlay(&mut data, 100, 100, &preview, output_logical, selection_local);

        let pixel = |x: usize, y: usize| -> [u8; 4] {
            let offset = (y * 100 + x) * 4;
            [data[offset], data[offset + 1], data[offset + 2], data[offset + 3]]
        };
        // History rows above the hole are drawn opaque white.
        assert_eq!(pixel(30, 10), [255, 255, 255, 255]);
        // Inside the selection hole nothing is drawn (live content stays visible).
        assert_eq!(pixel(30, 40), [7, 7, 7, 7]);
        // Outside the stitched width nothing is drawn.
        assert_eq!(pixel(5, 10), [7, 7, 7, 7]);
    }

    /// A selection that fills the output has no visible preview area, and the
    /// draw must leave every pixel alone. It used to walk all of them: at 4K
    /// that was 3.2 ms to paint nothing.
    #[test]
    fn a_full_width_hole_draws_nothing_at_all() {
        let preview = LongPreviewSnapshot {
            image: solid_image(100, 100, &[(0, 100, [1, 2, 3, 255])]),
            opaque: true,
            current_origin_x: 0,
            current_origin_y: 0,
            viewport_rect: LogicalRect { x: 0, y: 0, width: 100, height: 100 },
            capture_width: 100,
            capture_height: 100,
        };
        let output = LogicalRect { x: 0, y: 0, width: 100, height: 100 };
        let hole = Some(LogicalRect { x: 0, y: 0, width: 100, height: 100 });
        let mut data = vec![9u8; 100 * 100 * 4];
        draw_preview_on_overlay(&mut data, 100, 100, &preview, output, hole);
        assert!(data.iter().all(|&byte| byte == 9), "a full-width hole must draw nothing");
    }

    /// A hole that only covers the middle of a row splits it into two runs;
    /// both sides must be drawn and the hole left untouched.
    #[test]
    fn a_hole_splits_a_row_into_two_drawn_runs() {
        let preview = LongPreviewSnapshot {
            image: solid_image(100, 100, &[(0, 100, [10, 20, 30, 255])]),
            opaque: true,
            current_origin_x: 0,
            current_origin_y: 0,
            viewport_rect: LogicalRect { x: 0, y: 0, width: 100, height: 100 },
            capture_width: 100,
            capture_height: 100,
        };
        let output = LogicalRect { x: 0, y: 0, width: 100, height: 100 };
        let hole = Some(LogicalRect { x: 40, y: 0, width: 20, height: 100 });
        let mut data = vec![0u8; 100 * 100 * 4];
        draw_preview_on_overlay(&mut data, 100, 100, &preview, output, hole);
        let pixel = |x: usize, y: usize| -> [u8; 4] {
            let offset = (y * 100 + x) * 4;
            [data[offset], data[offset + 1], data[offset + 2], data[offset + 3]]
        };
        assert_eq!(pixel(0, 0), [10, 20, 30, 255], "left of the hole");
        assert_eq!(pixel(39, 99), [10, 20, 30, 255], "left edge, last row");
        assert_eq!(pixel(40, 0), [0, 0, 0, 0], "hole untouched");
        assert_eq!(pixel(59, 99), [0, 0, 0, 0], "hole untouched");
        assert_eq!(pixel(60, 0), [10, 20, 30, 255], "right of the hole");
        assert_eq!(pixel(99, 99), [10, 20, 30, 255], "right edge, last row");
    }

    /// The base is one uniform colour per pixel, which is why a buffer can keep
    /// it instead of copying a cached mask back before every commit.
    #[test]
    fn a_base_is_uniform_dim_outside_the_hole_and_transparent_inside() {
        let mut data = vec![7u8; 4 * 3 * 4];
        let hole = LogicalRect { x: 1, y: 1, width: 2, height: 1 };
        draw_live_base(&mut data, 4, 3, Some(hole));
        for y in 0..3 {
            for x in 0..4 {
                let offset = (y * 4 + x) * 4;
                let want = if y == 1 && (1..3).contains(&x) {
                    [0, 0, 0, 0]
                } else {
                    [0, 0, 0, 110]
                };
                assert_eq!(&data[offset..offset + 4], &want, "({x},{y})");
            }
        }
    }

    /// A steady-state long capture repaints the same preview footprint every
    /// frame, so the base under it must not be restored first: that copy was
    /// 33 MB (1.6 ms) per committed frame at 4K.
    #[test]
    fn a_preview_that_covers_the_previous_footprint_restores_nothing() {
        let mut data = vec![7u8; 8 * 8 * 4];
        let before = data.clone();
        let rect = LogicalRect { x: 2, y: 2, width: 4, height: 4 };
        let erased = erase_stale(
            &mut data,
            8,
            8,
            None,
            Painted { preview: Some(rect), ring: None },
            Painted { preview: Some(rect), ring: None },
            true,
        );
        assert_eq!(erased, None, "nothing was restored");
        assert_eq!(data, before, "no pixel may be touched");
    }

    /// When the footprint moves, what the previous frame painted and this one
    /// does not cover goes back to the base.
    #[test]
    fn a_preview_that_moves_restores_what_it_covered() {
        let mut data = vec![7u8; 8 * 8 * 4];
        let old = LogicalRect { x: 2, y: 2, width: 4, height: 4 };
        let new = LogicalRect { x: 3, y: 3, width: 4, height: 4 };
        let erased = erase_stale(
            &mut data,
            8,
            8,
            None,
            Painted { preview: Some(old), ring: None },
            Painted { preview: Some(new), ring: None },
            true,
        );
        assert_eq!(erased, Some(old));
        for y in 0..8 {
            for x in 0..8 {
                let offset = (y * 8 + x) * 4;
                let inside_old = (2..6).contains(&x) && (2..6).contains(&y);
                let want = if inside_old { [0, 0, 0, 110] } else { [7, 7, 7, 7] };
                assert_eq!(&data[offset..offset + 4], &want, "({x},{y})");
            }
        }
    }

    /// A ragged canvas leaves its never-captured pixels untouched, so an
    /// unchanged footprint does not mean the frame repainted it.
    #[test]
    fn a_ragged_preview_restores_its_footprint_even_when_unchanged() {
        let mut data = vec![7u8; 8 * 8 * 4];
        let rect = LogicalRect { x: 2, y: 2, width: 4, height: 4 };
        let erased = erase_stale(
            &mut data,
            8,
            8,
            None,
            Painted { preview: Some(rect), ring: None },
            Painted { preview: Some(rect), ring: None },
            false,
        );
        assert_eq!(
            erased,
            Some(rect),
            "a non-opaque preview cannot be trusted to repaint its own footprint"
        );
    }

    /// The ring is repainted identically only when it did not move; otherwise
    /// the old band must go back to the base, and the box interior — which the
    /// ring never covers — must be left alone.
    #[test]
    fn a_border_that_moved_restores_only_its_old_ring() {
        let (w, h) = (20, 20);
        let mut data = vec![0u8; (w * h * 4) as usize];
        draw_live_base(&mut data, w, h, None);
        let old = LogicalRect { x: 4, y: 4, width: 8, height: 8 };
        draw_selection_border(&mut data, w, h, old.x, old.y, old.width, old.height, 2, [255, 0, 0, 255]);
        let sentinel = [1, 2, 3, 4];
        let interior = ((8 * w + 8) * 4) as usize;
        data[interior..interior + 4].copy_from_slice(&sentinel);

        let new = LogicalRect { x: 12, y: 12, width: 6, height: 6 };
        let erased = erase_stale(
            &mut data,
            w,
            h,
            None,
            Painted { preview: None, ring: Some((old, 2)) },
            Painted { preview: None, ring: Some((new, 2)) },
            true,
        );
        assert!(erased.is_some());
        for_each_border_pixel(w, h, old, 2, |px, py| {
            let offset = ((py * w + px) * 4) as usize;
            assert_eq!(
                &data[offset..offset + 4],
                &OVERLAY_OUTSIDE_MASK_BGRA,
                "old ring pixel ({px},{py})"
            );
        });
        assert_eq!(
            &data[interior..interior + 4],
            &sentinel,
            "the ring restore must not touch the box interior"
        );
    }

    /// The render loop trusts the footprint to decide whether the previous
    /// frame's pixels are all repainted, so no pixel outside it may be drawn.
    #[test]
    fn the_preview_footprint_bounds_every_pixel_the_draw_touches() {
        let output = LogicalRect { x: 0, y: 0, width: 80, height: 80 };
        let cases = [
            // 1:1 with the buffer, offset so the image is clipped on all sides.
            (40, 80, 5, 17, 1),
            // A denser capture than the buffer (the fractional-scale case).
            (40, 80, 5, 17, 2),
        ];
        for (image_w, image_h, origin_x, origin_y, density) in cases {
            let preview = LongPreviewSnapshot {
                image: solid_image(image_w, image_h, &[(0, image_h, [9, 9, 9, 255])]),
                opaque: true,
                current_origin_x: origin_x,
                current_origin_y: origin_y,
                viewport_rect: LogicalRect { x: 10, y: 20, width: 40, height: 40 },
                capture_width: 40 * density,
                capture_height: 40 * density,
            };
            let (w, h) = (80, 80);
            let mut data = vec![0u8; (w * h * 4) as usize];
            draw_preview_on_overlay(&mut data, w, h, &preview, output, None);
            let footprint =
                preview_footprint(Some(&preview), output, w, h).expect("the image lands somewhere");
            for y in 0..h {
                for x in 0..w {
                    let offset = ((y * w + x) * 4) as usize;
                    if data[offset..offset + 4] == [0, 0, 0, 0] {
                        continue;
                    }
                    assert!(
                        x >= footprint.x
                            && x < footprint.right()
                            && y >= footprint.y
                            && y < footprint.bottom(),
                        "painted ({x},{y}) outside {footprint:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn overlay_buffer_size_never_shrinks_below_content_or_density() {
        // 1920x1080 output at 1.5 reports a 1280x720 logical size; the frozen
        // capture is 1920x1080 and the hint is 180 (120ths).
        assert_eq!(overlay_buffer_size((1280, 720), Some((1920, 1080)), Some((1920, 1080)), 180, true), (1920, 1080));
        // Same density with no capture yet (the live path): still 1.5x.
        assert_eq!(overlay_buffer_size((1280, 720), None, None, 180, true), (1920, 1080));
        assert_eq!(overlay_buffer_size((1280, 720), None, None, 150, true), (1600, 900));
        assert_eq!(overlay_buffer_size((1280, 720), None, None, 120, true), (1280, 720));
        // Long capture starts live: no frozen frame, and niri does not advertise
        // wp_fractional_scale_v1, so there is no hint either. The output's mode
        // is the grid the live capture arrives at, so the overlay is already at
        // the right density instead of being upscaled by the compositor.
        assert_eq!(overlay_buffer_size((1280, 720), None, Some((1920, 1080)), 120, true), (1920, 1080));
        // A capture is what we display, so its grid wins over the mode.
        assert_eq!(overlay_buffer_size((1280, 720), Some((1280, 720)), Some((1920, 1080)), 120, true), (1280, 720));
        // A capture denser than the hint wins: the image we display must never
        // be resampled on its way to the screen.
        assert_eq!(overlay_buffer_size((1280, 720), Some((2560, 1440)), None, 180, true), (2560, 1440));
        // Without wp_viewporter a larger buffer cannot be mapped back.
        assert_eq!(overlay_buffer_size((1280, 720), Some((1920, 1080)), None, 180, false), (1280, 720));
    }

    #[test]
    fn the_output_mode_is_a_density_source_only_when_the_shape_matches() {
        // 1920x1080 mode, 1280x720 logical: 1.5.
        assert_eq!(mode_pixels_for(Some((1920, 1080)), (1280, 720)), Some((1920, 1080)));
        // Same shape with xdg_output rounding: 1.5 of 1281x721 is not integral.
        assert_eq!(mode_pixels_for(Some((1920, 1080)), (1281, 721)), Some((1920, 1080)));
        // A landscape mode that still disagrees with the logical shape is ignored.
        assert_eq!(mode_pixels_for(Some((1920, 1080)), (720, 1280)), None);
        // No current mode event yet.
        assert_eq!(mode_pixels_for(None, (1280, 720)), None);
    }

    #[test]
    fn rotated_output_uses_the_current_mode_in_display_axes() {
        use std::os::unix::net::UnixStream;
        use wayland_client::Proxy;
        use wl_output::Transform;

        let (client, _peer) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(client).unwrap();
        let queue = conn.new_event_queue::<UiState>();
        let qh = queue.handle();
        let backend = conn.backend().downgrade();
        let output = WlOutput::inert(backend.clone());
        let xdg_output = ZxdgOutputV1::inert(backend);
        let geometry = |transform| wl_output::Event::Geometry {
            x: 0,
            y: 0,
            physical_width: 0,
            physical_height: 0,
            subpixel: WEnum::Value(wl_output::Subpixel::Unknown),
            make: String::new(),
            model: String::new(),
            transform: WEnum::Value(transform),
        };
        let mode = |flags, width, height| wl_output::Event::Mode {
            flags: WEnum::Value(flags),
            width,
            height,
            refresh: 0,
        };
        let send = |state: &mut UiState, name, event| {
            <UiState as Dispatch<WlOutput, u32>>::event(state, &output, event, &name, &conn, &qh);
        };
        let size = |state: &UiState, index: usize| {
            let logical = state.outputs[index].info.logical;
            (logical.width, logical.height)
        };

        for (transform, mode_first) in [(Transform::_90, true), (Transform::_270, false)] {
            let mut state = ui_state();
            for name in [1, 2] {
                state.outputs.push(OutputRuntime {
                    info: OutputInfo {
                        global_name: name,
                        logical: LogicalRect { x: 0, y: 0, width: 1, height: 1 },
                        scale: 1,
                    },
                    output: output.clone(),
                    xdg_output: None,
                    size: OutputSizeSource::default(),
                    position: OutputPositionSource::default(),
                });
            }
            send(&mut state, 2, mode(wl_output::Mode::Current, 1920, 1080));
            send(&mut state, 1, mode(wl_output::Mode::Preferred, 800, 600));
            assert_eq!(size(&state, 0), (1, 1));
            let current = mode(wl_output::Mode::Current, 2560, 1440);
            let geometry_event = geometry(transform);
            let events = if mode_first { [current, geometry_event] } else { [geometry_event, current] };
            for event in events {
                send(&mut state, 1, event);
            }
            assert_eq!(size(&state, 0), (1440, 2560));
            assert_eq!(size(&state, 1), (1920, 1080));

            <UiState as Dispatch<ZxdgOutputV1, u32>>::event(
                &mut state,
                &xdg_output,
                zxdg_output_v1::Event::LogicalSize { width: 720, height: 1280 },
                &1,
                &conn,
                &qh,
            );
            send(&mut state, 1, geometry(Transform::Flipped90));
            send(&mut state, 1, mode(wl_output::Mode::Current, 1920, 1080));
            let logical = size(&state, 0);
            assert_eq!(logical, (720, 1280));
            let pixels = mode_pixels_for(state.outputs[0].size.display_mode(), logical);
            assert_eq!(overlay_buffer_size(logical, None, pixels, 120, true), (1080, 1920));
        }
    }

    #[test]
    fn frozen_overlay_maps_buffer_pixels_through_the_logical_grid() {
        // 4x4 logical output, 6x6 buffer (1.5x). A selection at global
        // (1,1)-(3,3) must be the hole at buffer [2,4), not [1,3).
        let output_info = OutputInfo { global_name: 1, logical: LogicalRect { x: 0, y: 0, width: 4, height: 4 }, scale: 2 };
        let frozen = frozen_test_output(output_info, 6, 6, [10, 20, 30, 255]);
        let cache = build_overlay_render_cache(6, 6);
        let mut data = vec![0u8; 6 * 6 * 4];
        let selected = LogicalRect { x: 1, y: 1, width: 2, height: 2 };
        draw_overlay(&mut data, &cache, output_info, &frozen, false, Some(selected), 1, OVERLAY_BORDER_WHITE_BGRA);

        // Inside the hole the frozen pixel is shown undimmed; outside it is
        // dimmed, and the closed ring is white. Comparing against the raw
        // frozen colour distinguishes the hole from both.
        let frozen = [10, 20, 30, 255];
        // buffer (1,1) is global (0,0) - outside the selection.
        assert_ne!(pixel_at(&data, 6, 1, 1), frozen);
        // buffer (2,2) and (4,4) are global (1,1) and (2,2) - inside.
        assert_eq!(pixel_at(&data, 6, 2, 2), frozen);
        assert_eq!(pixel_at(&data, 6, 4, 4), frozen);
        // buffer (5,5) is global (3,3) - outside again.
        assert_ne!(pixel_at(&data, 6, 5, 5), frozen);
    }

    /// At fractional scale the buffer and the canvas are at the same density,
    /// so the preview must show each stitched pixel exactly once. Mapping
    /// through global logical coordinates samples the canvas at 1x and draws it
    /// at the buffer's density, which is the soft preview this pins against.
    #[test]
    fn a_fractional_buffer_maps_the_preview_one_to_one_with_the_canvas() {
        // 4x4 logical output, 6x6 buffer (1.5x). The selection is (1,1)-(3,3)
        // logical and was captured at 3x3 pixels — the buffer's own grid.
        let output_logical = LogicalRect { x: 0, y: 0, width: 4, height: 4 };
        let mut image = Image {
            width: 3,
            height: 3,
            stride: 12,
            format: Format::Argb8888,
            data: vec![0; 3 * 3 * 4],
        };
        for y in 0..3usize {
            for x in 0..3usize {
                let offset = (y * 3 + x) * 4;
                image.data[offset] = (x * 40) as u8;
                image.data[offset + 1] = (y * 40) as u8;
                image.data[offset + 2] = 128;
                image.data[offset + 3] = 255;
            }
        }
        let preview = LongPreviewSnapshot {
            image,
            current_origin_x: 0,
            current_origin_y: 0,
            viewport_rect: LogicalRect { x: 1, y: 1, width: 2, height: 2 },            opaque: true,

            capture_width: 3,
            capture_height: 3,
        };
        let mut data = vec![7u8; 6 * 6 * 4];
        draw_preview_on_overlay(&mut data, 6, 6, &preview, output_logical, None);

        for y in 0..3usize {
            for x in 0..3usize {
                assert_eq!(
                    pixel_at(&data, 6, 1 + x, 1 + y),
                    [(x * 40) as u8, (y * 40) as u8, 128, 255],
                    "buffer ({},{}) must show canvas ({x},{y})",
                    1 + x,
                    1 + y
                );
            }
        }
        // Nothing is drawn outside the selection's buffer extent.
        assert_eq!(pixel_at(&data, 6, 0, 0), [7, 7, 7, 7]);
        assert_eq!(pixel_at(&data, 6, 4, 4), [7, 7, 7, 7]);
    }

    /// The preview belongs to the selection's output. Rendering it on a
    /// disjoint output must not paint canvas content there: the mapping's
    /// anchor falls far outside the buffer and the offsets land on unrelated
    /// pixels (a long canvas makes that reachable).
    #[test]
    fn a_preview_is_not_drawn_on_a_disjoint_output() {
        let mut image = solid_image(400, 8, &[(0, 8, [1, 2, 3, 255])]);
        for y in 0..8usize {
            for x in 200..204usize {
                let offset = y * image.stride as usize + x * 4;
                image.data[offset..offset + 4].copy_from_slice(&[9, 9, 9, 255]);
            }
        }
        let preview = LongPreviewSnapshot {
            image,
            current_origin_x: 0,
            current_origin_y: 0,
            viewport_rect: LogicalRect { x: 200, y: 0, width: 4, height: 4 },            opaque: true,

            capture_width: 4,
            capture_height: 4,
        };
        // The selection is on an output at x=0..200; this overlay is elsewhere.
        let other_output = LogicalRect { x: 400, y: 0, width: 8, height: 8 };
        let mut data = vec![7u8; 8 * 8 * 4];
        draw_preview_on_overlay(&mut data, 8, 8, &preview, other_output, None);
        assert!(data.iter().all(|byte| *byte == 7), "nothing may be drawn on a disjoint output");
    }

    #[test]
    fn preview_fills_a_denser_buffer_without_gaps() {
        let preview = LongPreviewSnapshot {
            image: solid_image(2, 2, &[(0, 2, [255, 255, 255, 255])]),
            opaque: true,
            current_origin_x: 0,
            current_origin_y: 0,
            viewport_rect: LogicalRect { x: 0, y: 0, width: 2, height: 2 },
            capture_width: 2,
            capture_height: 2,
        };
        let output_logical = LogicalRect { x: 0, y: 0, width: 2, height: 2 };
        let mut data = vec![7u8; 4 * 4 * 4];
        draw_preview_on_overlay(&mut data, 4, 4, &preview, output_logical, None);
        for y in 0..4 {
            for x in 0..4 {
                assert_eq!(pixel_at(&data, 4, x, y), [255, 255, 255, 255], "buffer pixel ({x},{y})");
            }
        }

        // The hole is in buffer coordinates and stays untouched.
        let mut data = vec![7u8; 4 * 4 * 4];
        let hole = LogicalRect { x: 0, y: 0, width: 2, height: 2 };
        draw_preview_on_overlay(&mut data, 4, 4, &preview, output_logical, Some(hole));
        assert_eq!(pixel_at(&data, 4, 0, 0), [7, 7, 7, 7]);
        assert_eq!(pixel_at(&data, 4, 3, 3), [255, 255, 255, 255]);
    }

    #[test]
    fn preview_skips_transparent_stitched_pixels() {
        // A ragged stitched canvas marks never-captured corners transparent;
        // the preview must leave the dimmed overlay visible beneath them
        // instead of painting them black.
        let preview = LongPreviewSnapshot {
            image: solid_image(
                2,
                2,
                &[(0, 1, [255, 255, 255, 255]), (1, 2, [255, 255, 255, 0])],
            ),
            opaque: false,
            current_origin_x: 0,
            current_origin_y: 0,
            viewport_rect: LogicalRect { x: 0, y: 0, width: 2, height: 2 },
            capture_width: 2,
            capture_height: 2,
        };
        let output_logical = LogicalRect { x: 0, y: 0, width: 2, height: 2 };

        let mut data = vec![7u8; 2 * 2 * 4];
        draw_preview_on_overlay(&mut data, 2, 2, &preview, output_logical, None);

        let pixel = |x: usize, y: usize| -> [u8; 4] {
            let offset = (y * 2 + x) * 4;
            [data[offset], data[offset + 1], data[offset + 2], data[offset + 3]]
        };
        // Covered row is drawn opaque.
        assert_eq!(pixel(0, 0), [255, 255, 255, 255]);
        // Transparent row leaves the underlying overlay pixel untouched.
        assert_eq!(pixel(0, 1), [7, 7, 7, 7]);
    }

    #[test]
    fn dim_selection_draws_box_for_offset_outputs() {
        // Second output at global logical x=1920: the selection box must be
        // drawn on that output's buffer (regression: a pseudo (0,0) output
        // rect pushed the box off-buffer and nothing was visible).
        let output = OutputInfo {
            global_name: 2,
            logical: LogicalRect { x: 1920, y: 0, width: 100, height: 100 },
            scale: 1,
        };
        let mut data = vec![0u8; 100 * 100 * 4];
        draw_overlay_dim_with_selection(
            &mut data,
            100,
            100,
            output,
            Some(LogicalRect { x: 1920 + 20, y: 10, width: 30, height: 40 }),
            3,
            OVERLAY_BORDER_WHITE_BGRA,
            true,
        );

        let pixel = |x: usize, y: usize| -> [u8; 4] {
            let offset = (y * 100 + x) * 4;
            [data[offset], data[offset + 1], data[offset + 2], data[offset + 3]]
        };
        // Border row just above the box top edge (local x 20, y 9) is white.
        assert_eq!(pixel(20, 9), OVERLAY_BORDER_WHITE_BGRA);
        // Inside the box is transparent; outside stays dimmed.
        assert_eq!(pixel(35, 30), OVERLAY_SELECTED_TRANSPARENT_BGRA);
        assert_eq!(pixel(5, 5), OVERLAY_OUTSIDE_MASK_BGRA);
    }

    #[test]
    fn dim_selection_scales_logical_to_buffer_pixels() {
        // Fractional-free scale 2: a logical 30x40 box at (20,10) must land
        // at buffer (40,20) with size 60x80 on a 200x200 buffer.
        let output = OutputInfo {
            global_name: 1,
            logical: LogicalRect { x: 0, y: 0, width: 100, height: 100 },
            scale: 2,
        };
        let mut data = vec![0u8; 200 * 200 * 4];
        draw_overlay_dim_with_selection(
            &mut data,
            200,
            200,
            output,
            Some(LogicalRect { x: 20, y: 10, width: 30, height: 40 }),
            3,
            OVERLAY_BORDER_WHITE_BGRA,
            true,
        );

        let pixel = |x: usize, y: usize| -> [u8; 4] {
            let offset = (y * 200 + x) * 4;
            [data[offset], data[offset + 1], data[offset + 2], data[offset + 3]]
        };
        // Border above the scaled box top (buffer y 19, x 40) is white.
        assert_eq!(pixel(40, 19), OVERLAY_BORDER_WHITE_BGRA);
        // Interior of the scaled box is transparent.
        assert_eq!(pixel(70, 60), OVERLAY_SELECTED_TRANSPARENT_BGRA);
        // A point inside the unscaled logical box but outside the scaled one
        // stays dimmed, proving the box was scaled rather than left logical.
        assert_eq!(pixel(25, 15), OVERLAY_OUTSIDE_MASK_BGRA);
    }

    #[test]
    fn dim_selection_without_border_draws_only_the_hole() {
        // During an edit drag the border is suppressed and the hole is the
        // drag-trajectory union: every pixel around the hole stays dimmed,
        // and pixels of a rectangle the drag moved away from become
        // transparent too (in-flight captures must see through them).
        let output = OutputInfo {
            global_name: 1,
            logical: LogicalRect { x: 0, y: 0, width: 100, height: 100 },
            scale: 1,
        };
        let union = LogicalRect { x: 10, y: 10, width: 60, height: 40 };
        let mut data = vec![0u8; 100 * 100 * 4];
        draw_overlay_dim_with_selection(
            &mut data,
            100,
            100,
            output,
            Some(union),
            3,
            OVERLAY_BORDER_WHITE_BGRA,
            false,
        );

        let pixel = |x: usize, y: usize| -> [u8; 4] {
            let offset = (y * 100 + x) * 4;
            [data[offset], data[offset + 1], data[offset + 2], data[offset + 3]]
        };
        // Hole interior stays transparent.
        assert_eq!(pixel(20, 20), OVERLAY_SELECTED_TRANSPARENT_BGRA);
        // The border ring just outside the hole is NOT drawn: it stays dim.
        assert_eq!(pixel(20, 9), OVERLAY_OUTSIDE_MASK_BGRA);
        assert_eq!(pixel(9, 20), OVERLAY_OUTSIDE_MASK_BGRA);
        assert_eq!(pixel(20, 50), OVERLAY_OUTSIDE_MASK_BGRA);
    }

    #[test]
    fn scaled_output_with_scale_one_overlay_keeps_actual_capture_area_clear() {
        // Layer configure sizes are logical; we do not set wl_surface buffer
        // scale. The old output.scale multiplication put the border in this hole.
        let output = OutputInfo {
            global_name: 2,
            logical: LogicalRect { x: -100, y: 200, width: 100, height: 100 },
            scale: 2,
        };
        let rect = LogicalRect { x: -80, y: 210, width: 30, height: 40 };
        let mut pixels = vec![0; 100 * 100 * 4];
        draw_overlay_dim_with_selection(&mut pixels, 100, 100, output, Some(rect), 3, OVERLAY_BORDER_WHITE_BGRA, true);
        for y in 10..50 {
            for x in 20..50 {
                assert_eq!(&pixels[(y * 100 + x) * 4..(y * 100 + x + 1) * 4], &OVERLAY_SELECTED_TRANSPARENT_BGRA);
            }
        }
        assert_eq!(&pixels[(9 * 100 + 20) * 4..(9 * 100 + 21) * 4], &OVERLAY_BORDER_WHITE_BGRA);
    }

    #[test]
    fn edited_capture_is_rejected_while_current_border_stays_visible() {
        let output = OutputInfo {
            global_name: 1,
            logical: LogicalRect { x: 0, y: 0, width: 100, height: 100 },
            scale: 1,
        };
        let original = LogicalRect { x: 10, y: 20, width: 60, height: 60 };
        for settled in [
            LogicalRect { x: 30, y: 40, width: 20, height: 20 }, // shrink
            LogicalRect { x: 50, y: 60, width: 30, height: 30 }, // move
        ] {
            let mut state = ui_state();
            state.capture_pending = Some(original);
            state.drag = DragState::Finished(settled);
            // Release cleared edit_drag, but the capture is still pending.
            invalidate_changed_capture(&mut state);
            assert!(state.capture_invalid);
            assert!(ui_render_border(&state));
            let hole = ui_render_selection(&state);
            let mut pixels = vec![0; 100 * 100 * 4];
            draw_live_base(&mut pixels, 100, 100, hole);
            let preview = LongPreviewSnapshot {
                image: solid_image(100, 100, &[(0, 100, [255, 255, 255, 255])]),
            opaque: true,
                current_origin_x: 0,
                current_origin_y: 0,
                viewport_rect: output.logical,
                capture_width: 100,
                capture_height: 100,
            };
            draw_live_foreground(&mut pixels, 100, 100, output.logical, hole, ui_render_border_rect(&state), Some(&preview), 3,
                OVERLAY_BORDER_WHITE_BGRA);
            assert_eq!(pixel_at(&pixels, 100, (settled.x - 1) as usize, (settled.y - 1) as usize), OVERLAY_BORDER_WHITE_BGRA);
            for y in settled.y..settled.bottom() {
                for x in settled.x..settled.right() {
                    let offset = ((y * 100 + x) * 4) as usize;
                    assert_eq!(&pixels[offset..offset + 4], &OVERLAY_SELECTED_TRANSPARENT_BGRA);
                }
            }
            // Returning to the old geometry must not make a polluted frame valid.
            state.drag = DragState::Finished(original);
            invalidate_changed_capture(&mut state);
            assert!(state.capture_invalid);
            state.drag = DragState::Finished(settled);
            state.capture_pending = None;
            assert_eq!(ui_render_selection(&state), Some(settled));
            assert!(ui_render_border(&state));
        }
    }

    #[test]
    fn r_key_toggles_the_debug_canvas_only_in_long_mode() {
        let mut state = ui_state();
        state.drag = DragState::Finished(SELECTED);
        assert_eq!(resolve_key_action(&state, KEY_R), KeyAction::Ignore, "normal mode has no canvas view");
        state.long_mode = true;
        assert_eq!(resolve_key_action(&state, KEY_R), KeyAction::ToggleDebugCanvas);
        let seq = state.live_state_seq;
        apply_key_action(&mut state, KeyAction::ToggleDebugCanvas);
        assert!(state.debug_canvas_view);
        assert_ne!(state.live_state_seq, seq, "every overlay must repaint");
        apply_key_action(&mut state, KeyAction::ToggleDebugCanvas);
        assert!(!state.debug_canvas_view);
        // While the box is being adjusted, the debug view is unavailable.
        state.editing = true;
        assert_eq!(resolve_key_action(&state, KEY_R), KeyAction::Ignore);
    }

    #[test]
    fn leaving_the_debug_view_restores_the_real_screen() {
        let mut state = ui_state();
        state.long_mode = true;
        state.drag = DragState::Finished(SELECTED);
        apply_key_action(&mut state, KeyAction::ToggleDebugCanvas);
        assert!(state.debug_canvas_view);
        let seq = state.live_state_seq;
        leave_debug_canvas_view(&mut state);
        assert!(!state.debug_canvas_view);
        assert_ne!(state.live_state_seq, seq);
        // Idempotent: leaving twice does not churn the overlay.
        let seq = state.live_state_seq;
        leave_debug_canvas_view(&mut state);
        assert_eq!(state.live_state_seq, seq);
    }

    /// With the debug view on, the preview is drawn inside the box as well, so
    /// the user sees the stitched canvas where the capture happens. The border
    /// is the debug colour and still wins over the preview.
    #[test]
    fn the_debug_canvas_view_paints_the_canvas_inside_the_box() {
        let output = LogicalRect { x: 0, y: 0, width: 100, height: 100 };
        let hole = LogicalRect { x: 30, y: 30, width: 40, height: 40 };
        let preview_color = [40, 80, 120, 255];
        let preview = LongPreviewSnapshot {
            image: solid_image(100, 100, &[(0, 100, preview_color)]),
            opaque: true,
            current_origin_x: 0,
            current_origin_y: 0,
            viewport_rect: output,
            capture_width: 100,
            capture_height: 100,
        };
        let mut base = vec![0; 100 * 100 * 4];
        draw_live_base(&mut base, 100, 100, Some(hole));
        let mut normal = base.clone();
        draw_live_foreground(&mut normal, 100, 100, output, Some(hole), Some(hole), Some(&preview), 3, OVERLAY_BORDER_WHITE_BGRA);
        let mut debug = base.clone();
        draw_live_foreground(&mut debug, 100, 100, output, None, Some(hole), Some(&preview), 3, OVERLAY_DEBUG_BORDER_BGRA);
        let pixel = |data: &[u8], x: i32, y: i32| {
            let offset = ((y * 100 + x) * 4) as usize;
            [data[offset], data[offset + 1], data[offset + 2], data[offset + 3]]
        };
        assert_eq!(pixel(&normal, 50, 50), OVERLAY_SELECTED_TRANSPARENT_BGRA, "the box shows the real screen normally");
        assert_eq!(pixel(&debug, 50, 50), preview_color, "the debug view shows the canvas in the box");
        // Outside the box both show the canvas; the border still lands on top.
        assert_eq!(pixel(&normal, 10, 10), preview_color);
        assert_eq!(pixel(&debug, 10, 10), preview_color);
        assert_eq!(pixel(&debug, 50, 29), OVERLAY_DEBUG_BORDER_BGRA);
    }

    #[test]
    fn preview_chunks_balance_visible_pixels_without_empty_tasks() {
        let footprint = LogicalRect { x: 20, y: 10, width: 100, height: 100 };
        let partial = LogicalRect { x: 30, y: 20, width: 80, height: 80 };
        let bands = preview_row_bands(footprint, Some(partial));
        let chunks: Vec<_> = preview_row_chunks(&bands, 3_600, 4).collect();
        assert_eq!(chunks, [10..19, 19..60, 60..101, 101..110]);

        let full_rows = LogicalRect { y: 12, height: 96, ..footprint };
        let bands = preview_row_bands(footprint, Some(full_rows));
        let chunks: Vec<_> = preview_row_chunks(&bands, 400, 4).collect();
        assert_eq!(chunks, [10..11, 11..12, 12..109, 109..110]);

        let almost_hidden = LogicalRect { height: 99, ..footprint };
        let bands = preview_row_bands(footprint, Some(almost_hidden));
        let chunks: Vec<_> = preview_row_chunks(&bands, 100, 4).collect();
        assert_eq!(chunks, [109..110]);

        let bands = preview_row_bands(footprint, Some(footprint));
        assert_eq!(preview_row_chunks(&bands, 0, 4).next(), None);
    }

    /// A split draw must match the serial pixels in both mappings, including
    /// ragged snapshots and holes that cover whole or partial footprint rows.
    #[test]
    fn split_preview_draw_matches_the_serial_pixels() {
        let (width, height) = (180, 139);
        let output = LogicalRect { x: 0, y: 0, width, height };
        let viewport = LogicalRect { x: 7, y: 3, width: 141, height: 127 };
        for (capture, viewport, selection, opaque) in [
            ((141, 127), viewport, output, true),
            ((141, 127), viewport, LogicalRect { y: 27, height: 58, ..viewport }, true),
            ((141, 127), viewport, LogicalRect { width: 140, ..viewport }, false),
            ((101, 79), viewport, LogicalRect { x: 23, y: 29, width: 58, height: 81 }, false),
        ] {
            let (image_width, image_height) = (141usize, 127usize);
            let mut image = solid_image(image_width as u32, image_height as u32, &[]);
            for (index, pixel) in image.data.chunks_exact_mut(4).enumerate() {
                let x = index % image_width;
                let y = index / image_width;
                pixel.copy_from_slice(&[
                    (x * 7) as u8,
                    (y * 11) as u8,
                    (x + y * 3) as u8,
                    if opaque || (x + y) % 3 != 0 { 255 } else { 0 },
                ]);
            }
            let preview = LongPreviewSnapshot {
                image,
                opaque,
                current_origin_x: 0,
                current_origin_y: 0,
                viewport_rect: viewport,
                capture_width: capture.0,
                capture_height: capture.1,
            };
            let base = vec![17; (width * height * 4) as usize];
            let mut serial = base.clone();
            draw_preview_on_overlay_with_threads(
                &mut serial, width, height, &preview, output, Some(selection), 1,
            );
            assert_eq!(serial == base, selection == output);
            for threads in [2, 4] {
                let mut split = base.clone();
                draw_preview_on_overlay_with_threads(
                    &mut split, width, height, &preview, output, Some(selection), threads,
                );
                assert_eq!(split, serial, "{threads} threads, capture {capture:?}, hole {selection:?}");
            }
        }
    }

    #[test]
    fn live_border_is_above_preview_on_every_redraw() {
        let output = LogicalRect { x: 0, y: 0, width: 100, height: 100 };
        let hole = LogicalRect { x: 30, y: 30, width: 40, height: 40 };
        let mut base = vec![0; 100 * 100 * 4];
        draw_live_base(&mut base, 100, 100, Some(hole));
        // Reuse the same border-free cache while preview, border color,
        // thickness, and visibility change between renders.
        for (color, thickness) in [(OVERLAY_BORDER_WHITE_BGRA, 3), (OVERLAY_BORDER_WHITE_RED_BGRA, 5)] {
            let preview_color = [40, 80, 120, 255];
            let preview = LongPreviewSnapshot {
                image: solid_image(100, 100, &[(0, 100, preview_color)]),
            opaque: true,
                current_origin_x: 0,
                current_origin_y: 0,
                viewport_rect: output,
                capture_width: 100,
                capture_height: 100,
            };
            for visible in [true, false, true] {
                let mut data = base.clone();
                draw_live_foreground(&mut data, 100, 100, output, Some(hole), visible.then_some(hole), Some(&preview), thickness, color);
                let pixel = |x: i32, y: i32| {
                    let offset = ((y * 100 + x) * 4) as usize;
                    &data[offset..offset + 4]
                };
                for step in 0..thickness {
                    for (x, y) in [(40, 29 - step), (40, 70 + step), (29 - step, 40), (70 + step, 40)] {
                        assert_eq!(pixel(x, y), if visible { &color } else { &preview_color });
                    }
                }
                assert_eq!(pixel(10, 10), &preview_color);
                for y in hole.y..hole.bottom() {
                    for x in hole.x..hole.right() {
                        assert_eq!(pixel(x, y), &OVERLAY_SELECTED_TRANSPARENT_BGRA);
                    }
                }
            }
        }
    }

    #[test]
    fn frozen_and_live_borders_are_identical_closed_rings_for_all_widths() {
        let output = OutputInfo {
            global_name: 1,
            logical: LogicalRect { x: -100, y: 200, width: 100, height: 100 },
            scale: 2,
        };
        let rect = LogicalRect { x: -70, y: 230, width: 40, height: 40 };
        let local = selected_buffer_rect(output, rect, 100, 100).unwrap();
        let frozen = frozen_test_output(output, 100, 100, [20, 30, 40, 255]);
        for thickness in 1..=16 {
            let cache = build_overlay_render_cache(100, 100);
            let mut normal = vec![0; 100 * 100 * 4];
            let mut live = normal.clone();
            draw_overlay(&mut normal, &cache, output, &frozen, false, Some(rect), thickness, OVERLAY_BORDER_WHITE_BGRA);
            draw_overlay_dim_with_selection(&mut live, 100, 100, output, Some(rect), thickness, OVERLAY_BORDER_WHITE_BGRA, true);
            for y in 0..100 {
                for x in 0..100 {
                    // Independent expected ring, including corner squares.
                    let expected = x >= 30 - thickness && x < 70 + thickness
                        && y >= 30 - thickness && y < 70 + thickness
                        && !(x >= 30 && x < 70 && y >= 30 && y < 70);
                    let n = pixel_at(&normal, 100, x as usize, y as usize);
                    let l = pixel_at(&live, 100, x as usize, y as usize);
                    assert_eq!(n == OVERLAY_BORDER_WHITE_BGRA, expected, "normal {x},{y}, width {thickness}");
                    assert_eq!(l == OVERLAY_BORDER_WHITE_BGRA, expected, "live {x},{y}, width {thickness}");
                }
            }
            // Clipping keeps a border at negative/out-of-output coordinates safe.
            let mut clipped = vec![0; 100 * 100 * 4];
            draw_selection_border(&mut clipped, 100, 100, -5, -5, local.width, local.height, thickness, OVERLAY_BORDER_WHITE_BGRA);
        }
    }

    #[test]
    fn dirty_redraw_erases_old_border_including_corners() {
        let output = OutputInfo { global_name: 1, logical: LogicalRect { x: 0, y: 0, width: 100, height: 100 }, scale: 1 };
        let old = LogicalRect { x: 20, y: 20, width: 20, height: 20 };
        let new = LogicalRect { x: 60, y: 60, width: 20, height: 20 };
        let frozen = frozen_test_output(output, 100, 100, [20, 30, 40, 255]);
        let cache = build_overlay_render_cache(100, 100);
        let mut data = vec![0; 100 * 100 * 4];
        draw_overlay(&mut data, &cache, output, &frozen, false, Some(old), 16, OVERLAY_BORDER_WHITE_BGRA);
        let bands = changed_selection_rects(Some(old), Some(new), 16, 100, 100);
        for band in &bands {
            draw_overlay_region(&mut data, &cache, output, &frozen, false, Some(new), *band, 16, OVERLAY_BORDER_WHITE_BGRA);
        }
        let mut expected = vec![0; data.len()];
        draw_overlay(&mut expected, &cache, output, &frozen, false, Some(new), 16, OVERLAY_BORDER_WHITE_BGRA);
        assert_eq!(data, expected);
    }

    /// The same dirty-redraw contract as `dirty_redraw_erases_old_border…`,
    /// but on an output whose overlay buffer is denser than the logical grid
    /// (a fractionally scaled 4K output: 1.5 buffer pixels per logical one).
    ///
    /// The damage bands are computed from the box mapped into *buffer* pixels
    /// while the renderer classifies each buffer pixel by the *logical* pixel
    /// it covers. Those two roundings can disagree by one pixel at the box's
    /// edge, and a band that is one buffer pixel too small leaves a thin line
    /// of the previous box on screen — the reported residue after moving the
    /// selection box in normal mode (the live path repaints the whole buffer,
    /// which is why long mode does not show it).
    #[test]
    fn dirty_redraw_erases_old_border_on_a_fractionally_scaled_output() {
        let output = OutputInfo { global_name: 1, logical: LogicalRect { x: 0, y: 0, width: 100, height: 80 }, scale: 2 };
        let (buffer_w, buffer_h) = (150, 120);
        let frozen = frozen_test_output(output, buffer_w, buffer_h, [20, 30, 40, 255]);
        let cache = build_overlay_render_cache(buffer_w, buffer_h);
        let thickness = 3;
        let buffer_thickness = buffer_length(thickness, buffer_w, output.logical.width);
        let old = LogicalRect { x: 20, y: 20, width: 30, height: 20 };
        let new = LogicalRect { x: 27, y: 23, width: 31, height: 21 };
        let old_local = selected_buffer_rect(output, old, buffer_w, buffer_h).unwrap();
        let new_local = selected_buffer_rect(output, new, buffer_w, buffer_h).unwrap();
        let mut data = vec![0u8; (buffer_w * buffer_h * 4) as usize];
        draw_overlay(&mut data, &cache, output, &frozen, false, Some(old), thickness, OVERLAY_BORDER_WHITE_BGRA);
        let clamp = LogicalRect { x: 0, y: 0, width: buffer_w, height: buffer_h };
        for band in changed_selection_rects(Some(old_local), Some(new_local), buffer_thickness, buffer_w, buffer_h)
            .into_iter()
            .filter_map(|band| outset_rect(band, 1).intersection(clamp))
        {
            draw_overlay_region(&mut data, &cache, output, &frozen, false, Some(new), band, thickness, OVERLAY_BORDER_WHITE_BGRA);
        }
        let mut expected = vec![0u8; data.len()];
        draw_overlay(&mut expected, &cache, output, &frozen, false, Some(new), thickness, OVERLAY_BORDER_WHITE_BGRA);
        for y in 0..buffer_h {
            for x in 0..buffer_w {
                let offset = ((y * buffer_w + x) * 4) as usize;
                assert_eq!(
                    data[offset..offset + 4],
                    expected[offset..offset + 4],
                    "buffer pixel ({x},{y}) still shows the old box"
                );
            }
        }
    }

    #[test]
    fn render_selection_follows_the_box_in_both_directions() {
        let mut state = ui_state();
        state.drag = DragState::Finished(SELECTED);
        // No drag in progress: the render selection is the live rectangle.
        assert_eq!(ui_render_selection(&state), Some(SELECTED));
        assert!(ui_render_border(&state));

        // During an edit drag the hole is the *current* box, never a union of
        // the trajectory: shrinking must move the dim edge immediately, or the
        // border slides while the dim stays behind (the reported stutter).
        state.edit_drag = Some(EditDrag::Move { offset_x: 1, offset_y: 1, origin: SELECTED });
        let shrunk = LogicalRect { x: 20, y: 20, width: 30, height: 30 };
        state.drag = DragState::Finished(shrunk);
        assert_eq!(ui_render_selection(&state), Some(shrunk));
        assert!(ui_render_border(&state));
        assert_eq!(ui_render_border_rect(&state), Some(shrunk));

        // A pending capture keeps its region in the hole until it completes,
        // so an in-flight frame is never exposed by the moving box.
        let pending = LogicalRect { x: 10, y: 10, width: 60, height: 60 };
        state.capture_pending = Some(pending);
        assert_eq!(ui_render_selection(&state), Some(rect_union(shrunk, pending)));
    }

    #[test]
    fn shrinking_during_an_edit_drag_does_not_leave_a_dim_trail() {
        // Regression: the hole used to be the union of every rectangle the
        // drag had passed through. Enlarging looked continuous because the
        // union grew with the box; shrinking left the dim edge at the widest
        // point, so the border moved while the dim did not.
        let mut state = ui_state();
        let wide = LogicalRect { x: 10, y: 10, width: 80, height: 80 };
        let narrow = LogicalRect { x: 40, y: 40, width: 20, height: 20 };
        state.drag = DragState::Finished(wide);
        state.edit_drag = Some(EditDrag::Edge { edge: SelectionEdge::Right, origin: SELECTED });
        // Widest point, then shrunk: the rendered hole must be the narrow box.
        state.drag = DragState::Finished(narrow);
        assert_eq!(ui_render_selection(&state), Some(narrow));
    }

    #[test]
    fn edit_drag_drops_an_invalid_pending_region_so_the_hole_follows_the_box() {
        // An in-flight capture prepared from the wide rectangle cannot be
        // trusted after the box moved, so the motion handler invalidates it
        // and drops its region. The hole must then be the current box, not
        // the stale union — otherwise shrinking still lags.
        let mut state = ui_state();
        let wide = LogicalRect { x: 10, y: 10, width: 80, height: 80 };
        let narrow = LogicalRect { x: 40, y: 40, width: 20, height: 20 };
        state.drag = DragState::Finished(narrow);
        state.edit_drag = Some(EditDrag::Edge { edge: SelectionEdge::Left, origin: SELECTED });
        state.capture_pending = Some(wide);

        invalidate_changed_capture(&mut state);
        drop_invalid_pending(&mut state);

        assert!(state.capture_invalid, "the in-flight frame must stay discarded");
        assert_eq!(state.capture_pending, None);
        assert_eq!(ui_render_selection(&state), Some(narrow));
    }

    #[test]
    fn edit_drag_keeps_a_matching_pending_region() {
        // Moving a box and returning it to the pending rectangle leaves the
        // pending capture valid; its region stays in the hole.
        let mut state = ui_state();
        let rect = LogicalRect { x: 20, y: 20, width: 40, height: 40 };
        state.drag = DragState::Finished(rect);
        state.edit_drag = Some(EditDrag::Move { offset_x: 1, offset_y: 1, origin: SELECTED });
        state.capture_pending = Some(rect);

        invalidate_changed_capture(&mut state);
        drop_invalid_pending(&mut state);

        assert!(!state.capture_invalid);
        assert_eq!(state.capture_pending, Some(rect));
        assert_eq!(ui_render_selection(&state), Some(rect));
    }

    #[test]
    fn edit_drag_active_reflects_edit_state() {
        let mut state = ui_state();
        assert!(!state.edit_drag.is_some());
        state.edit_drag = Some(EditDrag::Edge { edge: SelectionEdge::Left, origin: SELECTED });
        assert!(state.edit_drag.is_some());
    }

    #[test]
    fn apply_box_move_follows_pointer_and_clamps_to_bounds() {
        let rect = LogicalRect { x: 100, y: 100, width: 40, height: 30 };
        // Grabbed 10 px inside the box; the box origin tracks the pointer.
        let roomy = LogicalRect { x: 90, y: 90, width: 200, height: 200 };
        let moved = apply_box_move(rect, 10, 5, 130, 115, roomy);
        assert_eq!(moved, LogicalRect { x: 120, y: 110, width: 40, height: 30 });
        // Moving past the bounds clamps while keeping the size.
        let bounds = LogicalRect { x: 90, y: 90, width: 60, height: 60 };
        let clamped = apply_box_move(rect, 0, 0, 500, 500, bounds);
        assert_eq!(clamped, LogicalRect { x: 110, y: 120, width: 40, height: 30 });
        let clamped = apply_box_move(rect, 0, 0, -50, -50, bounds);
        assert_eq!(clamped, LogicalRect { x: 90, y: 90, width: 40, height: 30 });
    }

    #[test]
    fn border_color_uses_the_same_warning_color_for_spans_and_stitch_failures() {
        assert_eq!(selection_border_color(true, false), OVERLAY_BORDER_WHITE_RED_BGRA);
        assert_eq!(selection_border_color(false, false), OVERLAY_BORDER_WHITE_BGRA);
        // A stitch warning warns on its own: it is about the content, not
        // about the selection geometry.
        assert_eq!(selection_border_color(false, true), OVERLAY_BORDER_WHITE_RED_BGRA);
        assert_eq!(selection_border_color(true, true), OVERLAY_BORDER_WHITE_RED_BGRA);
        // The warning colour must be visibly distinct from the plain border.
        assert_ne!(OVERLAY_BORDER_WHITE_RED_BGRA, OVERLAY_BORDER_WHITE_BGRA);
    }

    #[test]
    fn only_long_mode_warns_about_a_spanning_selection() {
        // Normal mode composites a spanning selection from per-output pieces,
        // so it is a supported capture and must never be flagged — not while
        // dragging, not after release, not in edit mode.
        let spanning = LogicalRect { x: 10, y: 10, width: 200, height: 20 };
        let inside = LogicalRect { x: 10, y: 10, width: 20, height: 20 };

        assert_eq!(
            border_color_for(Some(spanning), true, false, false),
            OVERLAY_BORDER_WHITE_BGRA,
            "a spanning normal-mode selection is a valid capture"
        );
        assert_eq!(
            border_color_for(Some(inside), false, false, false),
            OVERLAY_BORDER_WHITE_BGRA
        );
        // Long mode cannot capture a spanning selection: it warns.
        assert_eq!(
            border_color_for(Some(spanning), true, true, false),
            OVERLAY_BORDER_WHITE_RED_BGRA
        );
        // A stitch warning warns regardless of mode or geometry: it is about
        // the content, not the selection.
        assert_eq!(
            border_color_for(Some(inside), false, true, true),
            OVERLAY_BORDER_WHITE_RED_BGRA
        );
        assert_eq!(
            border_color_for(Some(inside), false, false, true),
            OVERLAY_BORDER_WHITE_RED_BGRA
        );
        // No rect, nothing to warn about.
        assert_eq!(
            border_color_for(None, true, true, false),
            OVERLAY_BORDER_WHITE_BGRA
        );
    }

    #[test]
    fn digit_key_maps_to_zero_based_index() {
        assert_eq!(digit_key_index(KEY_DIGIT_FIRST), Some(0));
        assert_eq!(digit_key_index(KEY_DIGIT_LAST), Some(8));
        assert_eq!(digit_key_index(KEY_DIGIT_LAST + 1), None);
        assert_eq!(digit_key_index(KEY_H), None);
    }

    #[test]
    fn s_opens_the_picker_without_capturing_and_numbers_stay_immediate() {
        let mut state = ui_state();
        assert!(!state.screen_badges_visible());
        assert_eq!(resolve_key_action(&state, KEY_DIGIT_FIRST), KeyAction::CaptureOutputByIndex(0));
        assert_eq!(resolve_key_action(&state, KEY_ZERO), KeyAction::CaptureAllOutputs);
        assert_eq!(resolve_key_action(&state, KEY_S), KeyAction::OpenScreenPicker);
        apply_key_action(&mut state, KeyAction::OpenScreenPicker);
        assert!(state.screen_badges_visible());
        assert_eq!(state.drag, DragState::Idle);
        assert!(selection_loop_active(&state));
        assert_eq!(resolve_key_action(&state, KEY_DIGIT_FIRST), KeyAction::CaptureOutputByIndex(0));
        assert_eq!(resolve_key_action(&state, KEY_ZERO), KeyAction::CaptureAllOutputs);
        // The rect is the bounding box of the outputs, computed by the same
        // union the edit-drag bounds use.
        let left = OutputInfo { global_name: 1, logical: LogicalRect { x: 0, y: 20, width: 100, height: 80 }, scale: 1 };
        let right = OutputInfo { global_name: 2, logical: LogicalRect { x: 100, y: 0, width: 120, height: 90 }, scale: 1 };
        assert_eq!(
            selection_drag_bounds(&[right, left]),
            Some(LogicalRect { x: 0, y: 0, width: 220, height: 100 })
        );
        // Long mode and an in-progress/finished selection reject it, exactly
        // like the 1-9 keys.
        state.long_mode = true;
        assert_eq!(resolve_key_action(&state, KEY_ZERO), KeyAction::Ignore);
        assert_eq!(resolve_key_action(&state, KEY_S), KeyAction::Ignore);
        state.long_mode = false;
        state.drag = DragState::Finished(SELECTED);
        assert_eq!(resolve_key_action(&state, KEY_ZERO), KeyAction::Ignore);
        state.drag = DragState::Dragging { origin_x: 1, origin_y: 1, current_x: 2, current_y: 2 };
        assert_eq!(resolve_key_action(&state, KEY_ZERO), KeyAction::Ignore);
    }

    #[test]
    fn hit_test_edge_finds_nearest_edge_within_snap() {
        let rect = LogicalRect { x: 100, y: 100, width: 40, height: 30 };
        assert_eq!(hit_test_edge(rect, 98, 115, 8), Some(SelectionEdge::Left));
        assert_eq!(hit_test_edge(rect, 142, 115, 8), Some(SelectionEdge::Right));
        assert_eq!(hit_test_edge(rect, 120, 97, 8), Some(SelectionEdge::Top));
        assert_eq!(hit_test_edge(rect, 120, 133, 8), Some(SelectionEdge::Bottom));
        // Deep inside the box nothing snaps.
        assert_eq!(hit_test_edge(rect, 120, 115, 8), None);
        assert_eq!(hit_test_edge(rect, 50, 50, 8), None);
    }

    #[test]
    fn hit_test_edge_resolves_corners_deterministically() {
        let rect = LogicalRect { x: 100, y: 100, width: 40, height: 30 };
        // Equidistant to the left and top edges: Left wins by tie-break order.
        assert_eq!(hit_test_edge(rect, 97, 97, 8), Some(SelectionEdge::Left));
        assert_eq!(hit_test_edge(rect, 143, 133, 8), Some(SelectionEdge::Right));
    }

    #[test]
    fn hit_test_edge_rejects_empty_rectangles() {
        let rect = LogicalRect { x: 100, y: 100, width: 0, height: 30 };
        assert_eq!(hit_test_edge(rect, 100, 110, 8), None);
    }

    #[test]
    fn apply_edge_drag_moves_edges_independently() {
        let rect = LogicalRect { x: 100, y: 100, width: 40, height: 30 };
        let bounds = LogicalRect { x: 0, y: 0, width: 1920, height: 1080 };
        assert_eq!(
            apply_edge_drag(rect, SelectionEdge::Left, 90, 115, bounds),
            LogicalRect { x: 90, y: 100, width: 50, height: 30 }
        );
        assert_eq!(
            apply_edge_drag(rect, SelectionEdge::Right, 150, 115, bounds),
            LogicalRect { x: 100, y: 100, width: 50, height: 30 }
        );
        assert_eq!(
            apply_edge_drag(rect, SelectionEdge::Top, 115, 80, bounds),
            LogicalRect { x: 100, y: 80, width: 40, height: 50 }
        );
        assert_eq!(
            apply_edge_drag(rect, SelectionEdge::Bottom, 115, 140, bounds),
            LogicalRect { x: 100, y: 100, width: 40, height: 40 }
        );
    }

    /// A long-mode box spanning outputs is not a selection: it is dropped, not
    /// clamped to one output (which would capture a box the user never chose).
    #[test]
    fn a_long_selection_that_spans_outputs_is_discarded_not_clamped() {
        let infos = [
            OutputInfo { global_name: 1, logical: LogicalRect { x: 0, y: 0, width: 100, height: 80 }, scale: 1 },
            OutputInfo { global_name: 2, logical: LogicalRect { x: 100, y: 0, width: 100, height: 80 }, scale: 1 },
        ];
        let spanning = LogicalRect { x: 90, y: 10, width: 30, height: 20 };
        let inside = LogicalRect { x: 10, y: 10, width: 30, height: 20 };

        assert!(long_selection_must_be_discarded(true, Some(spanning), &infos));
        assert!(!long_selection_must_be_discarded(true, Some(inside), &infos));
        // Normal mode composites a spanning selection from per-output pieces,
        // so the same box is a valid capture there.
        assert!(!long_selection_must_be_discarded(false, Some(spanning), &infos));
        assert!(!long_selection_must_be_discarded(true, None, &infos));
    }

    /// An edit drag may cross outputs (that is how the red warning becomes
    /// visible), and a long-mode drag that ends up spanning is undone.
    #[test]
    fn an_edit_drag_across_outputs_is_undone_on_release() {
        let infos = [
            OutputInfo { global_name: 1, logical: LogicalRect { x: 0, y: 0, width: 100, height: 80 }, scale: 1 },
            OutputInfo { global_name: 2, logical: LogicalRect { x: 100, y: 0, width: 100, height: 80 }, scale: 1 },
        ];
        let origin = LogicalRect { x: 10, y: 10, width: 40, height: 30 };
        let across = LogicalRect { x: 90, y: 10, width: 40, height: 30 };
        let inside = LogicalRect { x: 20, y: 10, width: 40, height: 30 };

        // Long mode: the box goes back where it was, as if nothing was dragged.
        assert_eq!(settled_edit_rect(true, across, origin, &infos), origin);
        // A drag that stays on one output is kept.
        assert_eq!(settled_edit_rect(true, inside, origin, &infos), inside);
        // Normal mode composites a spanning selection, so it is never undone.
        assert_eq!(settled_edit_rect(false, across, origin, &infos), across);

        // The drag bounds are the whole desktop, so the box really can be
        // dragged over the seam (where the border turns red).
        let bounds = selection_drag_bounds(&infos).unwrap();
        assert_eq!(bounds, LogicalRect { x: 0, y: 0, width: 200, height: 80 });
        let dragged = apply_box_move(inside, 0, 0, 90, 30, bounds);
        assert!(crate::geometry::rect_spans_outputs(dragged, &infos));
    }

    #[test]
    fn discarding_a_selection_returns_to_the_empty_selection_state() {
        let mut state = ui_state();
        state.long_mode = true;
        state.drag = DragState::Finished(SELECTED);
        state.selection_anchor = Some((10, 20));

        discard_selection(&mut state);

        assert_eq!(state.drag, DragState::Idle);
        assert_eq!(state.selection_anchor, None);
        // The selection state is what the next press starts from, so the
        // overlay must be told to repaint without a box.
        assert!(state.long_mode);
    }

    #[test]
    fn apply_edge_drag_clamps_to_bounds_and_min_size() {
        let rect = LogicalRect { x: 100, y: 100, width: 40, height: 30 };
        let bounds = LogicalRect { x: 90, y: 90, width: 60, height: 60 };
        assert_eq!(apply_edge_drag(rect, SelectionEdge::Left, 0, 115, bounds).x, 90);
        assert_eq!(apply_edge_drag(rect, SelectionEdge::Left, 200, 115, bounds).width, MIN_SELECTION_SIZE);
        assert_eq!(apply_edge_drag(rect, SelectionEdge::Right, 500, 115, bounds).width, 50);
        assert_eq!(apply_edge_drag(rect, SelectionEdge::Right, 0, 115, bounds).width, MIN_SELECTION_SIZE);
        assert_eq!(apply_edge_drag(rect, SelectionEdge::Top, 115, 0, bounds).y, 90);
        assert_eq!(apply_edge_drag(rect, SelectionEdge::Bottom, 115, 500, bounds).height, 50);
    }

    fn ui_state() -> UiState {
        UiState::unbound(Vec::new(), false, crate::config::DEFAULT_BORDER_WIDTH)
    }

    #[test]
    fn custom_shortcuts_keep_their_mode_specific_behavior() {
        let mut state = ui_state();
        state.shortcuts = Config::parse("\
            shortcut.window_mode = F1\n\
            shortcut.up = F2\n\
            shortcut.confirm_region = F3\n\
            shortcut.confirm_picker = F4\n\
            shortcut.screen_1 = F5\n\
            shortcut.screen_picker = F6\n\
            shortcut.pin = F7\n\
            shortcut.debug_canvas = F8\n").shortcuts;
        // Linux key codes for the physical F1–F8 positions.
        let [window, up, region, picker, screen, screens, pin, debug] = [59, 60, 61, 62, 63, 64, 65, 66];
        let key = |state: &UiState, physical| resolve_key_action(state, physical);

        assert_eq!(key(&state, KEY_W), KeyAction::Ignore);
        assert_eq!(key(&state, window), KeyAction::ToggleWindowMode);
        assert_eq!(key(&state, up), KeyAction::Ignore);
        assert_eq!(key(&state, screens), KeyAction::OpenScreenPicker);
        assert_eq!(key(&state, screen), KeyAction::CaptureOutputByIndex(0));
        state.drag = DragState::Finished(SELECTED);
        state.editing = true;
        assert_eq!(key(&state, region), KeyAction::ConfirmSelection(CaptureAction::Save));
        assert_eq!(key(&state, picker), KeyAction::Ignore);
        state.drag = DragState::Idle;
        state.editing = false;

        apply_key_action(&mut state, KeyAction::OpenScreenPicker);
        state.selected_screens.insert(1);
        assert_eq!(key(&state, screen), KeyAction::CaptureOutputByIndex(0));
        assert_eq!(key(&state, region), KeyAction::Ignore);
        assert_eq!(key(&state, picker), KeyAction::ConfirmScreens(CaptureAction::Save));
        assert_eq!(key(&state, pin), KeyAction::ConfirmScreens(CaptureAction::Pin));

        state.window_picker = Some(WindowPicker::default());
        assert_eq!(key(&state, window), KeyAction::ToggleWindowMode);
        assert_eq!(key(&state, up), KeyAction::NavigateWindows(WindowNavigation::Up));
        assert_eq!(key(&state, screen), KeyAction::Ignore);
        assert_eq!(key(&state, region), KeyAction::Ignore);
        assert_eq!(key(&state, picker), KeyAction::ConfirmWindows(CaptureAction::Save));
        assert_eq!(key(&state, pin), KeyAction::ConfirmWindows(CaptureAction::Pin));

        state.window_picker = None;
        state.long_mode = true;
        state.drag = DragState::Finished(SELECTED);
        state.render_scope = Some(1);
        assert_eq!(key(&state, window), KeyAction::Ignore);
        assert_eq!(key(&state, up), KeyAction::HintDirection(SearchDirection::Up));
        assert_eq!(key(&state, KEY_UP), KeyAction::Ignore);
        assert_eq!(key(&state, debug), KeyAction::ToggleDebugCanvas);
        assert_eq!(key(&state, KEY_SPACE), KeyAction::Ignore);
        assert_eq!(key(&state, region), KeyAction::ConfirmSelection(CaptureAction::Save));
        assert_eq!(key(&state, picker), KeyAction::Ignore);
        assert_eq!(key(&state, pin), KeyAction::ConfirmSelection(CaptureAction::Pin));
    }

    #[test]
    fn display_bookkeeping_alone_does_not_end_the_window_picker() {
        use std::io::Write;
        use std::os::unix::net::UnixStream;

        let (client, mut server) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(client).unwrap();
        let mut session = SelectionSession {
            event_queue: conn.new_event_queue(),
            conn,
            state: ui_state(),
        };
        session.state.window_picker = Some(WindowPicker::default());
        // wl_display.delete_id for a retired object, with no user events.
        // The socket is readable but the backend returns WouldBlock after
        // consuming the message internally. A real disconnect still fails.
        for word in [1u32, (12 << 16) | 1, 23] {
            server.write_all(&word.to_ne_bytes()).unwrap();
        }
        session.dispatch_poll(50).unwrap();
        assert!(!session.state.input_locked());
        drop(server);
        assert!(session.dispatch_poll(50).is_err());
    }

    /// The `L` handover releases the unselected outputs' buffers; a later
    /// `configure`/`preferred_scale` must not allocate them back.
    #[test]
    fn an_out_of_scope_output_keeps_its_buffers_released() {
        // Before `L` every output is renderable.
        assert!(output_is_render_scoped(None, 1));
        assert!(output_is_render_scoped(None, 2));
        // After `L` only the captured output is.
        assert!(output_is_render_scoped(Some(2), 2));
        assert!(!output_is_render_scoped(Some(2), 1));
    }

    /// `zxdg_output_v1` is the layout authority; `wl_output.geometry` only
    /// covers a compositor that does not speak it.
    #[test]
    fn an_output_falls_back_to_geometry_position_without_xdg_output() {
        // niri and anything else with the xdg output manager: logical wins.
        let mut position = OutputPositionSource::default();
        position.set_logical(1920, 0);
        position.set_geometry(3840, 0);
        assert_eq!(position.resolve(), Some((1920, 0)));

        // Without xdg_output, geometry is all there is — and the alternative is
        // leaving every output at the (0, 0) placeholder, which makes a
        // two-screen desktop one rectangle and every selection look spanning.
        let mut position = OutputPositionSource::default();
        position.set_geometry(1920, 0);
        assert_eq!(position.resolve(), Some((1920, 0)));

        // Neither has arrived yet: leave the seeded placeholder alone.
        assert_eq!(OutputPositionSource::default().resolve(), None);
    }

    /// The order the two events arrive in must not decide the answer: a
    /// `geometry` landing *after* a `logical_position` must not overwrite it.
    #[test]
    fn a_later_geometry_event_does_not_override_the_logical_position() {
        let mut position = OutputPositionSource::default();
        position.set_logical(1920, 0);
        assert_eq!(position.resolve(), Some((1920, 0)));
        // …then wl_output.geometry, reporting a different (pixel) origin.
        position.set_geometry(3840, 0);
        assert_eq!(
            position.resolve(),
            Some((1920, 0)),
            "geometry must stay the fallback, not become a second authority"
        );
    }

    #[test]
    fn window_picker_confirms_without_an_explicit_selection() {
        let mut state = ui_state();
        let action = resolve_key_action(&state, KEY_W);
        apply_key_action(&mut state, action);
        assert_eq!(state.window_action, Some(WindowAction::Open));
        assert!(!selection_loop_active(&state));
        assert_eq!(resolve_key_action(&state, KEY_E), KeyAction::Ignore);

        for (key, expected) in [
            (KEY_ENTER, CaptureAction::Save),
            (KEY_KPENTER, CaptureAction::Save),
            (KEY_E, CaptureAction::Edit),
            (KEY_P, CaptureAction::Pin),
        ] {
            let mut state = ui_state();
            state.window_picker = Some(WindowPicker::default());
            for ignored in [KEY_SPACE, KEY_C, KEY_L, KEY_H, KEY_ZERO, KEY_S, KEY_DIGIT_FIRST] {
                assert_eq!(resolve_key_action(&state, ignored), KeyAction::Ignore);
            }
            let action = resolve_key_action(&state, key);
            assert_eq!(action, KeyAction::ConfirmWindows(expected));
            apply_key_action(&mut state, action);
            assert_eq!(state.window_action, Some(WindowAction::Confirm));
            assert_eq!(state.capture_action, Some(expected));
        }
    }

    #[test]
    fn picked_screens_omit_the_unselected_output_between_them() {
        let outputs = [41, 19, 27].into_iter().enumerate().map(|(index, global_name)| OutputInfo {
            global_name,
            logical: LogicalRect { x: 100 * index as i32, y: -20, width: 100, height: 80 },
            scale: 1,
        }).collect();
        let viewport = picked_screen_viewport(&HashSet::from([27, 41]), outputs).unwrap();
        assert_eq!(viewport.regions.iter().map(|region| region.output_global_name).collect::<Vec<_>>(), [41, 27]);
        assert_eq!(viewport.capture_size(&[]).unwrap(), (200, 80));
        assert_eq!(viewport.capture_regions(&[])[1].dst_x, 100);
    }

    #[test]
    fn screen_clicks_toggle_the_same_output_and_leave_keyboard_shortcuts_intact() {
        let mut state = ui_state();
        apply_key_action(&mut state, KeyAction::OpenScreenPicker);
        assert_eq!(resolve_key_action(&state, KEY_ENTER), KeyAction::Ignore);
        assert_eq!(resolve_key_action(&state, KEY_E), KeyAction::Ignore);
        assert_eq!(resolve_key_action(&state, KEY_P), KeyAction::Ignore);
        assert!(!state.toggle_screen_badge(41, Some(19)));
        assert!(state.toggle_screen_badge(41, Some(41)));
        assert!(state.toggle_screen_badge(27, Some(27)));
        assert!(state.toggle_screen_badge(41, Some(41)));
        assert_eq!(state.selected_screens, HashSet::from([27]));
        assert_eq!(resolve_key_action(&state, KEY_ENTER), KeyAction::ConfirmScreens(CaptureAction::Save));
        assert_eq!(resolve_key_action(&state, KEY_ZERO), KeyAction::CaptureAllOutputs);
        assert_eq!(resolve_key_action(&state, KEY_DIGIT_FIRST), KeyAction::CaptureOutputByIndex(0));
        assert_eq!(resolve_key_action(&state, KEY_SPACE), KeyAction::Ignore);

        state.drag.begin(20, 30);
        state.pressed_screen_badge = Some(27);
        assert!(state.screen_badges_visible());
        assert_eq!(resolve_key_action(&state, KEY_P), KeyAction::Ignore);
        state.cancel_badge_click_on_drag(24, 30);
        assert!(!state.screen_badges_visible());
        assert!(matches!(state.drag, DragState::Dragging { .. }));
    }

    #[test]
    fn screen_confirmation_records_the_action_only_for_a_valid_selection() {
        use std::os::unix::net::UnixStream;
        use wayland_client::Proxy;

        let (client, _peer) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(client).unwrap();
        for (key, expected) in [(KEY_E, CaptureAction::Edit), (KEY_P, CaptureAction::Pin)] {
            let mut state = ui_state();
            apply_key_action(&mut state, KeyAction::OpenScreenPicker);
            state.selected_screens.insert(27);
            let action = resolve_key_action(&state, key);
            assert_eq!(action, KeyAction::ConfirmScreens(expected));

            // The selection may refer to an output no longer in the layout.
            apply_key_action(&mut state, action);
            assert!(state.capture_action.is_none());
            assert!(selection_loop_active(&state));

            state.outputs.push(OutputRuntime {
                info: OutputInfo { global_name: 27, logical: SELECTED, scale: 1 },
                output: WlOutput::inert(conn.backend().downgrade()),
                xdg_output: None,
                size: OutputSizeSource::default(),
                position: OutputPositionSource::default(),
            });
            apply_key_action(&mut state, action);
            assert_eq!(state.screen_viewport.as_ref().unwrap().regions[0].output_global_name, 27);
            assert_eq!(state.capture_action, Some(expected));
            assert!(!selection_loop_active(&state));
        }
    }

    #[test]
    fn w_requests_a_return_to_normal_only_from_window_mode() {
        let mut state = ui_state();
        state.window_picker = Some(WindowPicker::default());
        let action = resolve_key_action(&state, KEY_W);
        apply_key_action(&mut state, action);
        assert_eq!(state.window_action, Some(WindowAction::ReturnToNormal));
        state.window_picker = None;
        state.window_action = None;
        state.long_mode = true;
        assert_eq!(resolve_key_action(&state, KEY_W), KeyAction::Ignore);
    }

    #[test]
    fn enter_key_resolves_to_confirm_while_editing_normal_selection() {
        let mut state = ui_state();
        state.drag = DragState::Finished(SELECTED);
        state.editing = true;
        let confirm = KeyAction::ConfirmSelection(CaptureAction::Save);
        assert_eq!(resolve_key_action(&state, KEY_ENTER), confirm);
        assert_eq!(resolve_key_action(&state, KEY_SPACE), confirm);
        // Confirming leaves edit mode so the selection loop returns the rect.
        apply_key_action(&mut state, confirm);
        assert!(!state.editing);
        assert_eq!(state.drag, DragState::Finished(SELECTED));
        assert_eq!(state.capture_action, Some(CaptureAction::Save));
    }

    #[test]
    fn confirmation_keys_finish_running_long_capture_in_or_out_of_adjustment() {
        for (key, expected) in [
            (KEY_ENTER, CaptureAction::Save),
            (KEY_SPACE, CaptureAction::Save),
            (KEY_E, CaptureAction::Edit),
            (KEY_P, CaptureAction::Pin),
        ] {
            for editing in [false, true] {
                let mut state = ui_state();
                state.long_mode = true;
                state.render_scope = Some(1);
                state.drag = DragState::Finished(SELECTED);
                state.editing = editing;
                let action = resolve_key_action(&state, key);
                apply_key_action(&mut state, action);
                assert!(!state.editing);
                assert!(state.long_finish_requested);
                assert_eq!(state.capture_action, Some(expected));
                for later in [KEY_E, KEY_P, KEY_ENTER, KEY_ESC, KEY_C] {
                    assert_eq!(resolve_key_action(&state, later), KeyAction::Ignore);
                }
            }
        }
    }

    #[test]
    fn notification_keys_do_not_finish_long_capture_before_handover() {
        let mut state = ui_state();
        state.long_mode = true;
        for drag in [
            DragState::Idle,
            DragState::Dragging { origin_x: 10, origin_y: 20, current_x: 40, current_y: 60 },
            DragState::Finished(SELECTED),
        ] {
            state.drag = drag;
            for key in [KEY_E, KEY_P] {
                let action = resolve_key_action(&state, key);
                assert_eq!(action, KeyAction::Ignore);
                apply_key_action(&mut state, action);
                assert!(!state.long_finish_requested);
                assert!(state.capture_action.is_none());
            }
        }
        state.editing = true;
        let action = resolve_key_action(&state, KEY_ENTER);
        apply_key_action(&mut state, action);
        assert!(!state.editing);
        assert!(!selection_loop_active(&state));
        assert!(!state.long_finish_requested);
        assert!(state.capture_action.is_none());
    }

    #[test]
    fn notification_keys_confirm_the_current_global_drag_rectangle() {
        for (key, expected) in [(KEY_E, CaptureAction::Edit), (KEY_P, CaptureAction::Pin)] {
            let mut state = ui_state();
            state.drag.begin(-130, 212);
            state.drag.update(-64, 260);
            // Pointer locals differ from the drag's saved global coordinates.
            state.pointer_x = 36;
            state.pointer_y = 60;
            let action = resolve_key_action(&state, key);
            apply_key_action(&mut state, action);
            assert_eq!(state.drag.selected_rect(), Some(LogicalRect::from_points(-130, 212, -64, 260)));
            assert_eq!(state.capture_action, Some(expected));
            assert!(!selection_loop_active(&state));
            assert!(state.input_locked());
            for later in [KEY_E, KEY_P, KEY_ESC, KEY_C, KEY_W, KEY_L, KEY_DIGIT_FIRST] {
                assert_eq!(resolve_key_action(&state, later), KeyAction::Ignore);
            }
        }
    }

    #[test]
    fn c_key_finalizes_drag_into_adjustable_rectangle_then_e_or_p_confirms_it() {
        for (key, expected) in [(KEY_E, CaptureAction::Edit), (KEY_P, CaptureAction::Pin)] {
            let mut state = ui_state();
            state.pointer_x = 50;
            state.pointer_y = 40;
            state.drag.begin(10, 10);
            state.drag.update(50, 40);
            let action = resolve_key_action(&state, KEY_C);
            assert_eq!(action, KeyAction::ToggleEdit);
            // Normal mode never changes overlay input mode.
            assert_eq!(apply_key_action(&mut state, action), None);
            assert!(state.editing);
            assert!(state.capture_action.is_none());
            assert_eq!(state.drag.selected_rect(), Some(LogicalRect::from_points(10, 10, 50, 40)));

            state.drag = DragState::Finished(SELECTED);
            let action = resolve_key_action(&state, key);
            apply_key_action(&mut state, action);
            assert!(!state.editing);
            assert_eq!(state.drag.selected_rect(), Some(SELECTED));
            assert_eq!(state.capture_action, Some(expected));
        }
    }

    #[test]
    fn tapping_c_again_confirms_a_normal_adjustment_as_save() {
        let mut state = ui_state();
        state.drag = DragState::Finished(SELECTED);
        state.editing = true;
        let action = resolve_key_action(&state, KEY_C);
        apply_key_action(&mut state, action);
        assert_eq!(state.drag.selected_rect(), Some(SELECTED));
        assert_eq!(state.capture_action, Some(CaptureAction::Save));
        assert_eq!(resolve_key_action(&state, KEY_P), KeyAction::Ignore);
    }

    #[test]
    fn c_key_toggle_requests_pointer_input_modes_only_in_long_mode() {
        let mut state = ui_state();
        state.long_mode = true;
        state.drag = DragState::Finished(SELECTED);
        assert_eq!(
            apply_key_action(&mut state, KeyAction::ToggleEdit),
            Some(OverlayInputMode::Interactive)
        );
        assert!(state.editing);
        assert_eq!(
            apply_key_action(&mut state, KeyAction::ToggleEdit),
            Some(OverlayInputMode::Passthrough)
        );
        assert!(!state.editing);
    }

    #[test]
    fn c_e_and_p_are_ignored_without_a_selection() {
        let mut state = ui_state();
        for key in [KEY_C, KEY_E, KEY_P] {
            let action = resolve_key_action(&state, key);
            assert_eq!(action, KeyAction::Ignore);
            apply_key_action(&mut state, action);
        }
        assert!(!state.editing);
        assert_eq!(state.drag, DragState::Idle);
        assert!(state.capture_action.is_none());
    }

    #[test]
    fn escape_cancels_and_leaves_edit_mode() {
        let mut state = ui_state();
        state.drag = DragState::Finished(SELECTED);
        state.editing = true;
        state.edit_drag = Some(EditDrag::Edge { edge: SelectionEdge::Left, origin: SELECTED });
        assert_eq!(resolve_key_action(&state, KEY_ESC), KeyAction::Cancel);
        apply_key_action(&mut state, KeyAction::Cancel);
        assert!(!state.editing);
        assert_eq!(state.edit_drag, None);
        assert_eq!(state.drag, DragState::Cancelled);
    }

    #[test]
    fn arrow_keys_hint_directions_during_long_capture_only() {
        let mut state = ui_state();
        state.long_mode = true;
        state.drag = DragState::Finished(SELECTED);
        assert_eq!(resolve_key_action(&state, KEY_LEFT), KeyAction::HintDirection(SearchDirection::Left));
        assert_eq!(resolve_key_action(&state, KEY_RIGHT), KeyAction::HintDirection(SearchDirection::Right));
        apply_key_action(&mut state, KeyAction::HintDirection(SearchDirection::Right));
        assert_eq!(state.long_direction, Some(SearchDirection::Right));

        // Outside a finished long capture the arrows do nothing.
        let plain = ui_state();
        assert_eq!(resolve_key_action(&plain, KEY_LEFT), KeyAction::Ignore);
    }

    #[test]
    fn promote_long_resets_edit_mode() {
        let mut state = ui_state();
        state.drag = DragState::Finished(SELECTED);
        state.editing = true;
        apply_key_action(&mut state, KeyAction::PromoteLong);
        assert!(!state.editing);
        assert!(state.long_mode);
        assert!(state.long_requested);
    }

    #[test]
    fn full_output_rect_orders_outputs_left_to_right() {
        let right = OutputInfo { global_name: 2, logical: LogicalRect { x: 300, y: 0, width: 100, height: 80 }, scale: 1 };
        let left = OutputInfo { global_name: 1, logical: LogicalRect { x: 0, y: 20, width: 100, height: 80 }, scale: 1 };
        let infos = [right, left];

        assert_eq!(full_output_rect_by_index(&infos, 0), Some(left.logical));
        assert_eq!(full_output_rect_by_index(&infos, 1), Some(right.logical));
        assert_eq!(full_output_rect_by_index(&infos, 2), None);
    }

    #[test]
    fn overlay_pixel_dims_outside_selection() {
        assert_eq!(overlay_pixel(6, 20, Some(SELECTED), 3, OVERLAY_BORDER_WHITE_BGRA), OVERLAY_OUTSIDE_MASK_BGRA);
        assert_eq!(overlay_pixel(10, 16, Some(SELECTED), 3, OVERLAY_BORDER_WHITE_BGRA), OVERLAY_OUTSIDE_MASK_BGRA);
    }

    #[test]
    fn overlay_pixel_keeps_selection_interior_transparent() {
        assert_eq!(overlay_pixel(13, 23, Some(SELECTED), 3, OVERLAY_BORDER_WHITE_BGRA), OVERLAY_SELECTED_TRANSPARENT_BGRA);
    }

    #[test]
    fn overlay_pixel_keeps_selection_edge_clear() {
        assert_eq!(overlay_pixel(10, 20, Some(SELECTED), 3, OVERLAY_BORDER_WHITE_BGRA), OVERLAY_SELECTED_TRANSPARENT_BGRA);
    }

    #[test]
    fn overlay_pixel_draws_white_adjacent_border() {
        assert_eq!(overlay_pixel(9, 19, Some(SELECTED), 3, OVERLAY_BORDER_WHITE_BGRA), OVERLAY_BORDER_WHITE_BGRA);
    }

    #[test]
    fn overlay_pixel_honours_the_requested_warning_color() {
        // Regression: the frozen path hardcoded the border colour, so a drag
        // across outputs kept the plain white border.
        assert_eq!(
            overlay_pixel(9, 19, Some(SELECTED), 3, OVERLAY_BORDER_WHITE_RED_BGRA),
            OVERLAY_BORDER_WHITE_RED_BGRA
        );
        assert_eq!(
            overlay_pixel(13, 23, Some(SELECTED), 3, OVERLAY_BORDER_WHITE_RED_BGRA),
            OVERLAY_SELECTED_TRANSPARENT_BGRA
        );
        assert_eq!(
            overlay_pixel(6, 20, Some(SELECTED), 3, OVERLAY_BORDER_WHITE_RED_BGRA),
            OVERLAY_OUTSIDE_MASK_BGRA
        );
    }

    #[test]
    fn selected_local_intersection_translates_global_selection_to_output_local() {
        let output = LogicalRect { x: 100, y: 50, width: 80, height: 60 };
        let selected = LogicalRect { x: 90, y: 70, width: 40, height: 30 };

        assert_eq!(
            selected_local_intersection(output, selected),
            Some(LogicalRect { x: 0, y: 20, width: 30, height: 30 })
        );
    }

    #[test]
    fn selected_local_intersection_returns_none_for_other_outputs() {
        let output = LogicalRect { x: 100, y: 50, width: 80, height: 60 };
        let selected = LogicalRect { x: 0, y: 0, width: 40, height: 30 };

        assert_eq!(selected_local_intersection(output, selected), None);
    }

    /// The band decomposition must cover exactly the pixels that changed.
    ///
    /// Checked against a brute-force per-pixel reference over a small canvas:
    /// for every pixel, "did the drawn result differ between the two states" is
    /// computed directly from `overlay_pixel`, and the bands must cover all of
    /// those and nothing else that is unnecessary (they may cover pixels that
    /// happen to be equal, but not miss any that differ).
    #[test]
    fn changed_selection_rects_covers_exactly_what_differs() {
        let (width, height, thickness) = (40, 30, 2);
        let states = [
            Some(LogicalRect { x: 4, y: 4, width: 12, height: 8 }),
            Some(LogicalRect { x: 5, y: 4, width: 12, height: 8 }),
            Some(LogicalRect { x: 5, y: 5, width: 12, height: 8 }),
            Some(LogicalRect { x: 5, y: 5, width: 6, height: 4 }),
            Some(LogicalRect { x: 0, y: 0, width: 39, height: 29 }),
            None,
        ];
        for pair in states.windows(2) {
            let (previous, current) = (pair[0], pair[1]);
            let bands = changed_selection_rects(previous, current, thickness, width, height);
            for y in 0..height {
                for x in 0..width {
                    let before = overlay_pixel(x, y, previous, thickness, OVERLAY_BORDER_WHITE_BGRA);
                    let after = overlay_pixel(x, y, current, thickness, OVERLAY_BORDER_WHITE_BGRA);
                    if before == after {
                        continue;
                    }
                    let covered = bands.iter().any(|band| {
                        x >= band.x && x < band.right() && y >= band.y && y < band.bottom()
                    });
                    assert!(
                        covered,
                        "pixel ({x},{y}) changed from {previous:?} to {current:?} but no band covers it"
                    );
                }
            }
        }
    }

    /// The point of the decomposition: a 1-pixel step must cost the perimeter,
    /// not the area.
    #[test]
    fn a_one_pixel_step_damages_a_strip_not_the_whole_box() {
        let thickness = 3;
        let previous = LogicalRect { x: 400, y: 300, width: 800, height: 500 };
        let current = LogicalRect { x: 401, y: 300, width: 800, height: 500 };
        let bands = changed_selection_rects(Some(previous), Some(current), thickness, 1920, 1080);
        let area: i64 = bands.iter().map(|band| band.area()).sum();
        let union_rect = rect_union(border_bounds(previous, thickness), border_bounds(current, thickness)).area();
        // Measured: 15 672 px against 408 342 px, a 26x reduction. The floor is
        // the ring's own perimeter (2 * (800 + 500) * 3 px), which is the work a
        // correct redraw of a moved border cannot avoid.
        assert!(
            area < union_rect / 20,
            "bands cover {area} px against {union_rect} px for the bounding box"
        );
    }

    #[test]
    fn drag_update_returns_false_when_idle() {
        let mut drag = DragState::Idle;

        assert!(!drag.update(10, 20));
        assert_eq!(drag, DragState::Idle);
    }

    #[test]
    fn drag_update_returns_false_for_same_current_point() {
        let mut drag = DragState::Idle;
        drag.begin(10, 20);

        assert!(!drag.update(10, 20));
        assert_eq!(drag.current_rect(), Some(LogicalRect::from_points(10, 20, 10, 20)));
    }

    #[test]
    fn drag_update_returns_true_when_current_point_changes() {
        let mut drag = DragState::Idle;
        drag.begin(10, 20);

        assert!(drag.update(15, 25));
        assert_eq!(drag.current_rect(), Some(LogicalRect::from_points(10, 20, 15, 25)));
    }

    #[test]
    fn draw_overlay_masks_output_and_clears_only_local_selection() {
        let output = LogicalRect { x: 100, y: 50, width: 10, height: 10 };
        let selected = LogicalRect { x: 102, y: 52, width: 8, height: 8 };
        let mut data = vec![0; (output.width * output.height * 4) as usize];

        let output_info = OutputInfo { global_name: 1, logical: output, scale: 1 };
        let frozen_pixel = [10, 20, 30, 255];
        let frozen = frozen_test_output(output_info, output.width, output.height, frozen_pixel);
        let cache = build_overlay_render_cache(output.width, output.height);

        draw_overlay(&mut data, &cache, output_info, &frozen, false, Some(selected), 3, OVERLAY_BORDER_WHITE_BGRA);

        assert_eq!(pixel_at(&data, output.width as usize, 0, 0), OVERLAY_BORDER_WHITE_BGRA);
        // The border is a closed outside ring, including the four corners.
        assert_eq!(pixel_at(&data, output.width as usize, 1, 1), OVERLAY_BORDER_WHITE_BGRA);
        assert_eq!(pixel_at(&data, output.width as usize, 2, 2), frozen_pixel);
        assert_eq!(pixel_at(&data, output.width as usize, 5, 5), frozen_pixel);
    }

    #[test]
    fn draw_overlay_region_restores_old_selection_area() {
        let output = LogicalRect { x: 100, y: 50, width: 8, height: 8 };
        let previous = LogicalRect { x: 101, y: 51, width: 5, height: 5 };
        let current = LogicalRect { x: 103, y: 53, width: 3, height: 3 };
        let bands = changed_selection_rects(
            selected_local_intersection(output, previous),
            selected_local_intersection(output, current),
            3,
            output.width,
            output.height,
        );
        let mut data = vec![0; (output.width * output.height * 4) as usize];

        let output_info = OutputInfo { global_name: 1, logical: output, scale: 1 };
        let frozen_pixel = [10, 20, 30, 255];
        let frozen = frozen_test_output(output_info, output.width, output.height, frozen_pixel);
        let cache = build_overlay_render_cache(output.width, output.height);

        draw_overlay(&mut data, &cache, output_info, &frozen, false, Some(previous), 3, OVERLAY_BORDER_WHITE_BGRA);
        for band in &bands {
            draw_overlay_region(&mut data, &cache, output_info, &frozen, false, Some(current), *band, 3, OVERLAY_BORDER_WHITE_BGRA);
        }

        assert_eq!(pixel_at(&data, output.width as usize, 1, 1), OVERLAY_BORDER_WHITE_BGRA);
        assert_eq!(pixel_at(&data, output.width as usize, 2, 2), OVERLAY_BORDER_WHITE_BGRA);
    }

    #[test]
    /// The cache holds geometry, not pixels.
    ///
    /// It used to keep two whole buffers — the frozen frame and its dimmed
    /// version — which was 8.1 MB per output per layer at 1920x1080 and rebuilt
    /// in full on every `H`. Both are derived from the one frozen capture, so
    /// this pins that a draw produces exactly the same pixels without them.
    fn the_render_cache_holds_no_pixels_but_draws_the_frozen_frame() {
        let output = LogicalRect { x: 0, y: 0, width: 2, height: 1 };
        let output_info = OutputInfo { global_name: 1, logical: output, scale: 1 };
        let mut frozen = frozen_test_output(output_info, output.width, output.height, [10, 20, 30, 255]);
        frozen.data[4..8].copy_from_slice(&[40, 50, 60, 255]);

        let cache = build_overlay_render_cache(output.width, output.height);
        // Nothing pixel-sized is retained.
        assert_eq!(cache.width, output.width);
        assert_eq!(cache.height, output.height);
        assert_eq!(std::mem::size_of::<OverlayRenderCache>(), 8);

        // A selection covering nothing leaves the frozen frame untouched.
        let mut data = vec![0u8; (output.width * output.height * 4) as usize];
        draw_overlay(&mut data, &cache, output_info, &frozen, false, None, 3, OVERLAY_BORDER_WHITE_BGRA);
        // `None` means the whole output is dimmed; with no selection the border
        // is drawn over it, so compare the inside against the dimmed value the
        // cache used to precompute.
        let dimmed_left = composited_overlay_pixel([10, 20, 30, 255], 0, 0, None, 3);
        assert_eq!(pixel_at(&data, 2, 0, 0), dimmed_left);
        let dimmed_right = composited_overlay_pixel([40, 50, 60, 255], 1, 0, None, 3);
        assert_eq!(pixel_at(&data, 2, 1, 0), dimmed_right);
    }

    /// The with-cursor capture is stored as a patch on the without-cursor one.
    ///
    /// Measured on a real 1920x1080 output the two differ by 1 440–2 706 pixels
    /// of 2 073 600 (0.07–0.13%), so this is a mouse-pointer-sized patch instead
    /// of a second 8.3 MB frame — and the second output, where the cursor is not,
    /// costs nothing at all.
    #[test]
    fn the_cursor_frame_is_stored_as_a_patch_on_the_frozen_one() {
        let info = OutputInfo {
            global_name: 1,
            logical: LogicalRect { x: 0, y: 0, width: 16, height: 8 },
            scale: 1,
        };
        let base = frozen_test_output(info, 16, 8, [10, 10, 10, 255]);
        let mut cursor = frozen_test_output(info, 16, 8, [10, 10, 10, 255]);
        // A 2x2 cursor at (3,1), which is all the two captures differ by.
        for y in 1..3 {
            for x in 3..5 {
                let offset = (y * 16 + x) * 4;
                cursor.data[offset..offset + 4].copy_from_slice(&[200, 200, 200, 255]);
            }
        }

        let delta = CursorDelta::between(&base.to_image(false), Cow::Owned(cursor.to_image(false)));
        let CursorDelta::Sparse(rows) = &delta else { panic!("expected a sparse cursor patch") };
        assert_eq!(rows.len(), 2, "only the two cursor rows carry a patch");
        assert_eq!(rows.iter().map(|(_, pixels)| pixels.len()).sum::<usize>(), 4);
        let allocated = rows.capacity() * std::mem::size_of::<CursorPatchRow>()
            + rows.iter().map(|(_, pixels)| pixels.capacity() * std::mem::size_of::<CursorPixel>()).sum::<usize>();
        assert!(allocated <= CursorDelta::sparse_budget(16, 8));

        // Drawing with the patch reproduces the with-cursor frame exactly…
        let base_pixels = base.data.clone();
        let with_patch = FrozenOutput {
            cursor_delta: delta,
            ..base
        };
        for y in 0..8 {
            for x in 0..16 {
                assert_eq!(
                    frozen_pixel(&with_patch, 16, 8, x, y, true),
                    frozen_pixel(&cursor, 16, 8, x, y, false),
                    "with-cursor pixel ({x},{y})"
                );
                // …and without it, the frame the session stored.
                let offset = (y * 16 + x) as usize * 4;
                let stored = &base_pixels[offset..offset + 4];
                assert_eq!(
                    frozen_pixel(&with_patch, 16, 8, x, y, false),
                    [stored[0], stored[1], stored[2], stored[3]],
                    "without-cursor pixel ({x},{y})"
                );
            }
        }
    }

    /// A pair that does not share a geometry records no patch at all.
    ///
    /// The overlay then keeps showing the base frame, which is what the user
    /// selected minus the cursor. Showing a mis-mapped patch would put garbage
    /// on screen; a missing cursor is not a wrong capture.
    #[test]
    fn a_cursor_patch_needs_a_matching_geometry() {
        let info = OutputInfo {
            global_name: 1,
            logical: LogicalRect { x: 0, y: 0, width: 4, height: 4 },
            scale: 1,
        };
        let base = frozen_test_output(info, 4, 4, [10, 10, 10, 255]);
        let other = frozen_test_output(info, 2, 2, [90, 90, 90, 255]);
        let delta = CursorDelta::between(&base.to_image(false), Cow::Owned(other.to_image(false)));
        assert!(matches!(&delta, CursorDelta::Sparse(rows) if rows.capacity() == 0));
        // Reading through an empty patch is the base frame, not a panic.
        let with_patch = FrozenOutput {
            cursor_delta: delta,
            ..base
        };
        let _ = &with_patch;
        assert_eq!(frozen_pixel(&with_patch, 4, 4, 1, 1, true), [10, 10, 10, 255]);
    }

    #[test]
    fn identical_visible_rows_allocate_no_cursor_patch() {
        let base = Image { width: 3, height: 2, stride: 16, format: Format::Argb8888, data: vec![7; 32] };
        let mut other = base.clone();
        other.data[12..16].fill(42);
        other.data[28..32].fill(42);
        let frozen = frozen_output_from_image(1, Cow::Borrowed(&base), Some(Cow::Borrowed(&other))).unwrap();
        assert!(matches!(&frozen.cursor_delta, CursorDelta::Sparse(rows) if rows.capacity() == 0));
        assert_eq!(frozen.to_image(true).data, base.data);
    }

    #[test]
    fn dense_cursor_fallback_reuses_the_original_frame_for_display_and_export() {
        let (width, height) = (24, 12);
        let pixel_bytes = width * 4;
        let stride = pixel_bytes + 8;
        let logical = LogicalRect { x: -40, y: 80, width: 18, height: 9 };
        let info = OutputInfo { global_name: 1, logical, scale: 2 };
        let cache = build_overlay_render_cache(36, 18);

        for with_cursor in [false, true] {
            let mut base = Image {
                width: width as u32,
                height: height as u32,
                stride: stride as u32,
                format: Format::Argb8888,
                data: vec![0x11; stride * height],
            };
            let mut cursor = base.clone();
            for y in 0..height {
                let start = y * stride;
                for x in 0..width {
                    let offset = start + x * 4;
                    let original = [x as u8, y as u8, 20, 127];
                    let updated = if x == 0 && y == 0 { original } else { [x as u8, y as u8, 90, 201] };
                    base.data[offset..offset + 4].copy_from_slice(&original);
                    cursor.data[offset..offset + 4].copy_from_slice(&updated);
                }
                cursor.data[start + pixel_bytes..start + stride].fill(0x22);
            }
            let base_ptr = base.data.as_ptr();
            let cursor_ptr = cursor.data.as_ptr();
            let cursor_capacity = cursor.data.capacity();
            let mut expected = if with_cursor { cursor.data.clone() } else { base.data.clone() };
            for row in expected.chunks_exact_mut(stride) {
                row[pixel_bytes..].fill(0x11);
            }
            if with_cursor {
                let borrowed = frozen_output_from_image(1, Cow::Borrowed(&base), Some(Cow::Borrowed(&cursor))).unwrap();
                let borrowed = borrowed.into_capture(true).image.data;
                assert_ne!(borrowed.as_ptr(), cursor_ptr);
                assert_eq!(borrowed, expected);
            }

            let frozen = frozen_output_from_image(1, Cow::Owned(base), Some(Cow::Owned(cursor))).unwrap();
            let CursorDelta::Dense(dense) = &frozen.cursor_delta else { panic!("expected a dense cursor frame") };
            assert_eq!(dense.as_ptr(), cursor_ptr);
            assert_eq!(dense.capacity(), cursor_capacity);
            let mut state = UiState::unbound(vec![frozen], false, 1);
            if with_cursor {
                let toggle = resolve_key_action(&state, KEY_H);
                apply_key_action(&mut state, toggle);
            }
            let shown_with_cursor = !state.screenshot_cursor_hidden;
            let frozen = state.frozen_outputs.pop().unwrap();
            let mut pixels = vec![0; (cache.width * cache.height * 4) as usize];
            draw_overlay(&mut pixels, &cache, info, &frozen, shown_with_cursor, Some(logical), 1, OVERLAY_BORDER_WHITE_BGRA);
            for y in 0..cache.height as usize {
                for x in 0..cache.width as usize {
                    let source_x = x * width / cache.width as usize;
                    let source_y = y * height / cache.height as usize;
                    let offset = source_y * stride + source_x * 4;
                    let mut want: [u8; 4] = expected[offset..offset + 4].try_into().unwrap();
                    if !with_cursor || (source_x == 0 && source_y == 0) {
                        want[3] = 255;
                    }
                    assert_eq!(pixel_at(&pixels, cache.width as usize, x, y), want);
                }
            }
            assert_eq!(frozen.to_image(shown_with_cursor).data, expected);
            let output = frozen.into_capture(shown_with_cursor);
            assert_eq!(output.image.data, expected);
            assert_eq!(output.image.data.as_ptr(), if with_cursor { cursor_ptr } else { base_ptr });
        }
    }

    #[test]
    fn cursor_patch_budget_counts_capacity_during_growth() {
        let item_size = std::mem::size_of::<CursorPixel>();
        let mut budget = 5 * item_size;
        let mut first_row = Vec::<CursorPixel>::new();
        push_with_cursor_budget(&mut first_row, (0, [0; 4]), &mut budget).unwrap();
        assert_eq!(budget, item_size, "unused slots still consume the budget");
        let mut second_row = Vec::<CursorPixel>::new();
        push_with_cursor_budget(&mut second_row, (0, [0; 4]), &mut budget).unwrap();
        assert_eq!(budget, 0);
        assert!(push_with_cursor_budget(&mut second_row, (1, [0; 4]), &mut budget).is_none());
        assert_eq!(first_row.capacity() + second_row.capacity(), 5);
        assert_eq!(CursorDelta::sparse_budget(3840, 2160), 1024 * 1024);
    }

    /// The frame handed to the PNG compositor is the one that was displayed.
    ///
    /// The session stores the without-cursor capture plus a patch, so the
    /// with-cursor frame has to be materialised at the end — once, not held.
    #[test]
    fn the_capture_handed_to_the_compositor_matches_what_was_shown() {
        let info = OutputInfo {
            global_name: 7,
            logical: LogicalRect { x: 0, y: 0, width: 32, height: 8 },
            scale: 1,
        };
        let base = frozen_test_output(info, 32, 8, [10, 10, 10, 255]);
        let mut cursor = frozen_test_output(info, 32, 8, [10, 10, 10, 255]);
        // One cursor pixel at (2,1).
        let offset = (32 + 2) * 4;
        cursor.data[offset..offset + 4].copy_from_slice(&[250, 0, 0, 255]);
        let delta = CursorDelta::between(&base.to_image(false), Cow::Owned(cursor.to_image(false)));
        assert!(matches!(&delta, CursorDelta::Sparse(rows) if rows.len() == 1));
        let stored = FrozenOutput { cursor_delta: delta, ..base };

        // Without the cursor: the stored frame, byte for byte.
        let without = stored.to_image(false);
        assert_eq!((without.width, without.height, without.stride), (32, 8, 128));
        assert_eq!(without.data, stored.data);
        // With the cursor: the patch applied, and only there.
        let with = stored.to_image(true);
        assert_eq!(
            &with.data[offset..offset + 4],
            &[250, 0, 0, 255]
        );
        assert_eq!(&with.data[0..4], &[10, 10, 10, 255]);
        assert_eq!(with.data.len(), stored.data.len());
    }

    #[test]
    fn frozen_capture_handoff_reuses_selected_buffers_and_applies_h_in_place() {
        use std::os::unix::net::UnixStream;

        let infos: Vec<_> = [41, 19, 27].into_iter().enumerate().map(|(index, global_name)| OutputInfo {
            global_name,
            logical: LogicalRect { x: index as i32 * 4, y: 0, width: 4, height: 2 },
            scale: 1,
        }).collect();
        let viewport = picked_screen_viewport(&HashSet::from([41, 27]), infos.clone()).unwrap();
        let (client, _peer) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(client).unwrap();

        for with_cursor in [false, true] {
            let mut cursor_frames = Vec::new();
            let mut base_frames = Vec::new();
            let mut expected = Vec::new();
            for info in &infos {
                let mut base = frozen_test_output(*info, 32, 8, [10, 10, 10, 255]).to_image(false);
                let mut cursor = base.clone();
                cursor.data[4..8].copy_from_slice(&[250, 0, 0, 255]);
                cursor.data[24..28].copy_from_slice(&[0, 0, 200, 255]);
                let pixels = if with_cursor { cursor.data.clone() } else { base.data.clone() };
                // Trailing allocation bytes are neither visible nor returned.
                base.data.extend([111; 4]);
                expected.push((info.global_name, base.data.as_ptr(), pixels));
                base_frames.push((info.global_name, Cow::Owned(base)));
                cursor_frames.push((info.global_name, Cow::Owned(cursor)));
            }
            base_frames.reverse(); // Pair by output ID, not by enumeration order.
            let frozen = frozen_outputs_from_captures(cursor_frames, base_frames).unwrap();
            for (output, (name, original, _)) in frozen.iter().zip(&expected) {
                assert_eq!(output.info.global_name, *name);
                assert_eq!(output.data.as_ptr(), *original);
            }
            let mut session = SelectionSession {
                conn: conn.clone(),
                event_queue: conn.new_event_queue(),
                state: UiState::unbound(frozen, false, 1),
            };
            if with_cursor {
                let toggle = resolve_key_action(&session.state, KEY_H);
                apply_key_action(&mut session.state, toggle);
            }
            let old_captures = session.frozen_captures_for_output();
            assert_eq!(old_captures.len(), 3);
            let captures = session.take_frozen_captures(&viewport);
            assert_eq!(captures.len(), 2);
            assert!(session.state.frozen_outputs.is_empty());
            assert!(session.take_frozen_captures(&viewport).is_empty());
            for (capture, (name, original, pixels)) in captures.iter().zip([&expected[0], &expected[2]]) {
                assert_eq!(capture.output_name, *name);
                assert_eq!(capture.image.data.as_ptr(), *original);
                assert_eq!(capture.image.data, *pixels);
                let copied = old_captures.iter().find(|frame| frame.output_name == *name).unwrap();
                assert_eq!(copied.image.data, capture.image.data);
            }
        }
    }

    #[test]
    fn taking_owned_frames_preserves_pair_fallbacks_and_validation() {
        let base = Image { width: 1, height: 1, stride: 4, format: Format::Argb8888, data: vec![1; 4] };
        let cursor = Image { width: 2, height: 1, stride: 8, format: Format::Xrgb8888, data: vec![2; 8] };
        let base_ptr = base.data.as_ptr();
        let missing = cursor.clone();
        let missing_ptr = missing.data.as_ptr();
        let captures = vec![(1, Cow::Owned(cursor)), (2, Cow::Owned(missing))];
        let without = vec![(1, Cow::Owned(base))];
        let mut frames = frozen_outputs_from_captures(captures, without).unwrap().into_iter();
        let mismatched = frames.next().unwrap().into_capture(true);
        assert_eq!(mismatched.image.data.as_ptr(), base_ptr);
        assert_eq!(mismatched.image.data, vec![1; 4]);
        let missing = frames.next().unwrap().into_capture(false);
        assert_eq!(missing.image.data.as_ptr(), missing_ptr);
        assert_eq!(missing.image.data, vec![2; 8]);

        let mut invalid = missing.image.clone();
        invalid.data.pop();
        let captures = vec![(2, Cow::Owned(invalid))];
        let without = vec![(2, Cow::Borrowed(&missing.image))];
        assert!(frozen_outputs_from_captures(captures, without).is_err());
    }

    #[test]
    fn frozen_pixel_samples_scale_two_outputs() {
        let output_info = OutputInfo { global_name: 1, logical: LogicalRect { x: 0, y: 0, width: 2, height: 2 }, scale: 2 };
        let mut frozen = frozen_test_output(output_info, 4, 4, [0, 0, 0, 255]);
        frozen.data[(2 * frozen.stride + 2 * 4) as usize..(2 * frozen.stride + 3 * 4) as usize].copy_from_slice(&[11, 22, 33, 255]);

        assert_eq!(frozen_pixel(&frozen, 2, 2, 1, 1, false), [11, 22, 33, 255]);
    }

    fn pixel_at(data: &[u8], width: usize, x: usize, y: usize) -> [u8; 4] {
        let offset = (y * width + x) * 4;
        data[offset..offset + 4].try_into().unwrap()
    }

    fn frozen_test_output(info: OutputInfo, width: i32, height: i32, pixel: [u8; 4]) -> FrozenOutput {
        let mut data = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..width * height {
            data.extend_from_slice(&pixel);
        }
        FrozenOutput {
            info,
            width,
            height,
            stride: width * 4,
            data,
            cursor_delta: CursorDelta::EMPTY,
        }
    }
}

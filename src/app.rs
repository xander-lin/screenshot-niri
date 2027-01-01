use std::collections::HashSet;
use std::error::Error;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use crate::cli::{Args, Command, Mode};
use crate::config::Config;
use crate::niri_appearance::NiriAppearance;
use crate::stitch::{ImageRgbView, PushResult, RawStitcher};
use crate::wayland::screencopy::CaptureOutputRegion;
use crate::wayland::selection::{CaptureAction, LongDirection, SelectionOutcome, SelectionSession, WindowOutcome};

mod preview;
#[doc(hidden)]
pub use preview::BenchmarkPreview;

type CaptureResult = Result<CaptureAction, Box<dyn Error>>;

const LONG_UI_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Frame-rate cap while the stitcher is refusing content. Every refused frame
/// costs a full anchor-window scan, and the user's recovery (scrolling back) is
/// a seconds-long action, so 5 fps captures it just as well as the configured
/// rate at a sixth of the cost.
const LONG_WARNING_FRAME_RATE: u32 = 5;
/// Granularity of the capture-thread pacing sleep loop.
const LONG_FRAME_PACE_SLEEP: Duration = Duration::from_millis(2);

fn long_frame_interval(max_frame_rate: u32) -> Duration {
    Duration::from_nanos(1_000_000_000 / u64::from(max_frame_rate.max(1)))
}

pub fn run() -> Result<(), Box<dyn Error>> {
    match Command::parse()? {
        Command::Screenshot(args) if args.help => {
            print!("{}", crate::cli::HELP);
            Ok(())
        }
        Command::Screenshot(args) => {
            let config = Config::load();
            let action = crate::stitch::with_thread_limit(config.max_threads, || match args.mode {
                Mode::Normal => run_normal(&args, &config),
                Mode::Long => run_long(&args, &config),
                Mode::Window => run_window(&args, &config),
            })?;
            // Scripts may open the file as soon as they read this result. Every
            // capture path has completed both the PNG and the clipboard by now.
            crate::cli::write_capture_result(std::io::stdout().lock(), action, &args.output_path)?;
            Ok(())
        }
        Command::ClipboardProvider(args) => crate::clipboard::serve_path(&args.path, args.mode),
    }
}

fn run_normal(args: &Args, config: &Config) -> CaptureResult {
    let mut session = freeze_for_selection(config)?;
    let outcome = loop {
        let outcome = session.run_selection()?;
        let SelectionOutcome::WindowModeRequested = outcome else {
            break outcome;
        };
        let mut niri = match crate::niri::NiriIpc::connect() {
            Ok(niri) => niri,
            Err(err) => {
                eprintln!("screenshot: {err}");
                session.clear_window_request();
                continue;
            }
        };
        let (outcome, appearance) = pick_windows(args, config, &mut session, &mut niri)?;
        match outcome {
            WindowOutcome::ReturnToNormal => {
                session.close_window_picker()?;
                // The desktop may have changed while browsing workspaces.
                session = freeze_for_selection(config)?;
            }
            WindowOutcome::Cancelled => break SelectionOutcome::Cancelled,
            WindowOutcome::Selected(ids) => {
                return save_windows(args, session, niri, ids, appearance.as_ref());
            }
        }
    };
    match outcome {
        SelectionOutcome::Selected(viewport) => {
            let action = session.capture_action();
            let captures = session.take_frozen_captures(&viewport);
            // The foreground ends at the release: close the overlays before
            // any save work, so the frozen screen disappears now and the
            // compositing, PNG encode and clipboard handshake all run as
            // background work with the UI already gone.
            session.close()?;
            let output_path = args.output_path.clone();
            let encode = std::thread::spawn(move || -> Result<(), String> {
                let (width, height) =
                    viewport.capture_size(&captures).map_err(|e| e.to_string())?;
                let frame = crate::image::composite_owned_region(
                    &viewport.capture_regions(&captures),
                    width,
                    height,
                    captures,
                )
                .map_err(|e| e.to_string())?;
                crate::image::write_png_owned(&output_path, frame).map_err(|e| e.to_string())
            });
            // Armed while the encode thread runs: the provider only
            // advertises the path and reads the file at paste time, so it
            // does not need the PNG to exist yet. The encode is joined, not
            // detached — a killed writer would leave a truncated PNG.
            let clipboard =
                crate::clipboard::serve_path_detached(&args.output_path, args.clipboard_mode);
            encode
                .join()
                .map_err(|_| "png encode thread panicked".to_string())
                .and_then(|result| result)?;
            clipboard?;
            Ok(action)
        }
        SelectionOutcome::LongModeRequested(viewport) => {
            run_long_capture(args, viewport, session, config)
        }
        SelectionOutcome::Cancelled => {
            session.close()?;
            Err("selection cancelled".into())
        }
        SelectionOutcome::WindowModeRequested => unreachable!("handled during selection"),
    }
}

fn freeze_for_selection(config: &Config) -> Result<SelectionSession, Box<dyn Error>> {
    // H must reproduce the alternate frame even if the desktop changed
    // between captures. The session normally keeps only a small cursor patch.
    let frozen_outputs = crate::wayland::screencopy::capture_outputs_with_cursor()?;
    let frozen_outputs_without_cursor = crate::wayland::screencopy::capture_outputs_without_cursor()?;
    SelectionSession::with_owned_frozen_pair(
        frozen_outputs,
        frozen_outputs_without_cursor,
        config,
    )
}

fn run_window(args: &Args, config: &Config) -> CaptureResult {
    let mut niri = crate::niri::NiriIpc::connect()?;
    let mut session = SelectionSession::new_window(config)?;
    let (outcome, appearance) = pick_windows(args, config, &mut session, &mut niri)?;
    match outcome {
        WindowOutcome::Selected(ids) => save_windows(args, session, niri, ids, appearance.as_ref()),
        WindowOutcome::ReturnToNormal => {
            session.close_window_picker()?;
            run_normal(args, config)
        }
        WindowOutcome::Cancelled => {
            session.close()?;
            Err("selection cancelled".into())
        }
    }
}

fn pick_windows(
    args: &Args,
    config: &Config,
    session: &mut SelectionSession,
    niri: &mut crate::niri::NiriIpc,
) -> Result<(WindowOutcome, Option<NiriAppearance>), Box<dyn Error>> {
    let mut events = niri.watch_layout()?;
    let mut appearance = niri.picker_appearance(config.niri_config_path(args.niri_config.as_deref()));
    let mut motion = crate::niri::PickerMotion::default();
    let mut last_refresh: Option<Instant> = None;
    let outcome = session.run_window_picker(|navigation| {
        if let Some(direction) = navigation {
            niri.navigate(direction)?;
        }
        // Output geometry has no IPC event. A move can also settle without
        // another event once niri has reported the destination.
        let now = Instant::now();
        if events.changed(&mut appearance)?
            || navigation.is_some()
            || motion.refresh_due(now)
            || last_refresh.is_none_or(|last| now.duration_since(last) >= Duration::from_secs(1))
        {
            last_refresh = Some(now);
            return Ok(Some(niri.picker_layout(&mut motion, appearance.current.as_ref(), now)?));
        }
        Ok(None)
    })?;
    Ok((outcome, appearance.current))
}

fn save_windows(
    args: &Args,
    session: SelectionSession,
    mut niri: crate::niri::NiriIpc,
    mut ids: HashSet<u64>,
    appearance: Option<&NiriAppearance>,
) -> CaptureResult {
    let action = session.capture_action();
    let layout = niri.layout()?;
    session.close()?;
    // The full window list includes windows without a current placement.
    // Only closed windows leave the selection; live ones still need a plan.
    ids.retain(|&id| layout.has_window(id));
    if ids.is_empty() {
        // While dragging, the workspace reports a temporary replacement as
        // active. Never turn an implicit capture into a shot of that window.
        if layout.has_interactive_move() {
            return Err("cannot identify the active window during a niri window move".into());
        }
        let id = layout.active_window().ok_or("no active niri window on the current workspace")?;
        ids.insert(id);
    }
    let plan = layout.collage(&ids);
    let planned = plan.ids();
    validate_window_plan(&ids, &planned)?;
    let corners = appearance
        .map(|config| layout.capture_corners(&ids, config))
        .unwrap_or_default();
    // The Wayland toplevel identifiers in niri are the decimal IPC window
    // IDs. Direct capture avoids temporary PNGs and intermediate clipboard
    // selections, including when the caller requested just a file URI.
    #[cfg(not(feature = "window-ipc-capture"))]
    let mut images = crate::wayland::window_capture::capture_windows(&planned)?;
    #[cfg(feature = "window-ipc-capture")]
    let mut images = niri.capture_windows(&planned)?;
    for (id, (geometry, radii)) in corners {
        let image = images.get_mut(&id).ok_or("missing window screenshot")?;
        crate::image::clip_window_corners(image, geometry, radii)?;
    }
    let frame = crate::image::compose_windows(&plan, images)?;
    crate::image::write_png_owned(&args.output_path, frame)?;
    crate::clipboard::serve_path_detached(&args.output_path, args.clipboard_mode)?;
    Ok(action)
}

/// Reject a partial collage before asking the compositor for any pixels.
fn validate_window_plan(selected: &HashSet<u64>, planned: &[u64]) -> Result<(), String> {
    let planned: HashSet<_> = planned.iter().copied().collect();
    let mut missing: Vec<_> = selected.difference(&planned).copied().collect();
    if missing.is_empty() {
        return Ok(());
    }
    missing.sort_unstable();
    Err(format!("selected niri windows have no current placement: {missing:?}"))
}

fn run_long(args: &Args, config: &Config) -> CaptureResult {
    let mut selection_session = SelectionSession::new_long_with_config(config)?;
    let viewport = match selection_session.run_selection()? {
        SelectionOutcome::Selected(viewport) | SelectionOutcome::LongModeRequested(viewport) => viewport,
        SelectionOutcome::Cancelled => {
            selection_session.close()?;
            return Err("selection cancelled".into());
        }
        SelectionOutcome::WindowModeRequested => unreachable!("window mode is disabled in long capture"),
    };
    run_long_capture(args, viewport, selection_session, config)
}

enum CaptureMessage {
    PrepareCapture { #[allow(dead_code)] index: usize, ack: mpsc::SyncSender<PrepareAck> },
    Frame { image: crate::image::Image, region: CaptureOutputRegion },
    Error(String),
    Finished,
}

/// Reply to a PrepareCapture handshake. The region is computed by the UI
/// thread from the very rectangle it used to render the capture-clean
/// overlay, so the capture region and the on-screen hole/border geometry are
/// always derived from the same instant — the worker never captures with a
/// stale region while the overlay already shows a different box (the root
/// cause of spurious white borders in stitched long captures).
enum PrepareAck {
    Capture { region: CaptureOutputRegion, wait_for_damage: bool },
    /// Skip this frame: an edit drag is reshaping the box, or the clean
    /// overlay could not be committed (all buffers busy).
    Skip,
}

impl PrepareAck {
    fn for_region(region: CaptureOutputRegion, previous: Option<CaptureOutputRegion>) -> Self {
        // A static desktop might produce no more damage. Only wait once a
        // valid frame for this exact viewport has reached the UI.
        Self::Capture { region, wait_for_damage: previous == Some(region) }
    }
}

struct LongCaptureWorker {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    paused: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Set while the stitcher is refusing content. Capture keeps running so a
    /// scroll back is noticed immediately, but at `LONG_WARNING_FRAME_RATE`
    /// instead of the configured rate: every refused frame costs a full anchor
    /// window scan, and the user's recovery is a seconds-long action that 5 fps
    /// resolves just as well.
    warning: std::sync::Arc<std::sync::atomic::AtomicBool>,
    receiver: mpsc::Receiver<CaptureMessage>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LongCaptureWorker {
    fn start(initial_region: CaptureOutputRegion, max_frame_rate: u32) -> Self {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let paused = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let warning = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (sender, receiver) = mpsc::sync_channel::<CaptureMessage>(4);
        let thread_stop = std::sync::Arc::clone(&stop);
        let thread_paused = std::sync::Arc::clone(&paused);
        let thread_warning = std::sync::Arc::clone(&warning);
        let output_name = initial_region.output_name;
        let normal_interval = long_frame_interval(max_frame_rate);
        let warning_interval = long_frame_interval(LONG_WARNING_FRAME_RATE);
        let thread = std::thread::spawn(move || {
            let mut session = match crate::wayland::screencopy::CaptureSession::new(output_name) {
                Ok(s) => s,
                Err(err) => {
                    let _ = sender.send(CaptureMessage::Error(err.to_string()));
                    return;
                }
            };
            let mut last: Option<std::time::Instant> = None;
            let mut index: usize = 0;
            'outer: while !thread_stop.load(std::sync::atomic::Ordering::Relaxed) {
                // While an edit-mode edge drag is in progress the box geometry
                // is in flux; idle instead of capturing intermediate sizes.
                if thread_paused.load(std::sync::atomic::Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                let frame_interval = if thread_warning.load(std::sync::atomic::Ordering::Relaxed) {
                    warning_interval
                } else {
                    normal_interval
                };
                if index > 0 {
                    if let Some(prev) = last {
                        while prev.elapsed() < frame_interval {
                            if thread_stop.load(std::sync::atomic::Ordering::Relaxed) {
                                return;
                            }
                            std::thread::sleep(LONG_FRAME_PACE_SLEEP);
                        }
                    }
                }
                last = Some(std::time::Instant::now());
                let (ack_tx, ack_rx) = mpsc::sync_channel(0);
                if sender.send(CaptureMessage::PrepareCapture { index, ack: ack_tx }).is_err() {
                    return;
                }
                // The UI thread owns the authoritative region: it renders the
                // capture-clean overlay and hands back the region derived
                // from that same rectangle. Skipping means the geometry was
                // in flux (edit drag) or the clean render failed; retry.
                let (region, wait_for_damage) = 'ack: loop {
                    if thread_stop.load(std::sync::atomic::Ordering::Relaxed) {
                        return;
                    }
                    match ack_rx.recv_timeout(Duration::from_millis(10)) {
                        Ok(PrepareAck::Capture { region, wait_for_damage }) => break 'ack (region, wait_for_damage),
                        Ok(PrepareAck::Skip) => {
                            crate::trace_log!("worker: prepare skipped, retrying");
                            std::thread::sleep(Duration::from_millis(8));
                            continue 'outer;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                };
                match session.capture_region_frame_without_cursor(region, wait_for_damage, &thread_stop) {
                    Ok(Some(image)) => {
                        crate::trace_log!("worker: frame captured index={} {}x{}", index, image.width, image.height);
                        if sender.send(CaptureMessage::Frame { image, region }).is_err() {
                            return;
                        }
                    }
                    Ok(None) => {
                        crate::trace_log!("worker: capture cancelled (None) at index={}", index);
                        break;
                    }
                    Err(err) => {
                        let _ = sender.send(CaptureMessage::Error(err.to_string()));
                        return;
                    }
                }
                index += 1;
            }
            let _ = sender.send(CaptureMessage::Finished);
        });
        Self { stop, paused, warning, receiver, thread: Some(thread) }
    }

    /// Pauses or resumes frame capture. Paused while an edit-mode edge drag
    /// reshapes the selection box; resumed on release so the next frame uses
    /// the settled geometry.
    fn set_paused(&self, paused: bool) {
        self.paused.store(paused, std::sync::atomic::Ordering::Relaxed);
    }

    /// Switches the capture cadence between the configured rate and the
    /// reduced warning rate. Never stops capturing: the recovery depends on
    /// noticing that content overlaps the canvas again.
    fn set_stitch_warning(&self, warning: bool) {
        self.warning.store(warning, std::sync::atomic::Ordering::Relaxed);
    }

    fn recv_timeout(&self, dur: Duration) -> Result<CaptureMessage, RecvTimeoutError> {
        self.receiver.recv_timeout(dur)
    }

    fn stop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for LongCaptureWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_long_capture(
    args: &Args,
    viewport: crate::geometry::SelectedViewport,
    mut selection_session: crate::wayland::selection::SelectionSession,
    config: &Config,
) -> CaptureResult {
    // L-promoted selections may span outputs even though the interactive
    // long path already clamps: fall back to the largest single-output piece.
    let mut viewport = viewport;
    if viewport.regions.len() != 1 {
        let infos = selection_session.output_infos();
        let clamped = crate::geometry::clamp_rect_to_largest_output(viewport.rect, &infos);
        viewport = crate::geometry::SelectedViewport::from_outputs(clamped, &infos)?;
    }
    if let Err(err) = selection_session.set_selected_viewport_passthrough(&viewport) {
        selection_session.close()?;
        return Err(err);
    }

    let initial_region = crate::geometry::prepare_capture_region(viewport.rect, &selection_session.output_infos())
        .ok_or("long capture requires a selection on one output")?;
    let max_frame_rate = args.max_frame_rate.unwrap_or(config.max_fps);
    let mut worker = LongCaptureWorker::start(initial_region, max_frame_rate);
    let mut stitcher = RawStitcher::new();
    let mut cancelled = false;
    let mut capture_finished = false;
    let mut capture_error = None;
    let mut raw_dedup = RawFrameDedup::default();
    // Allocation for the next preview image. The overlay window is the same
    // size on almost every frame, so this makes the 8.3 MB (1080p) preview
    // buffer a one-time cost instead of a per-frame allocation.
    let mut preview_buffer: Vec<u8> = Vec::new();
    // Live selection state followed from edit-mode edge drags.
    let mut live_rect = viewport.rect;

    while !capture_finished {
        // Service input even when duplicate/no-match frames bypass the loop tail.
        selection_session.dispatch_poll(0)?;
        match selection_session.long_status() {
            crate::wayland::selection::LongSessionStatus::Running => {}
            crate::wayland::selection::LongSessionStatus::FinishRequested => break,
            crate::wayland::selection::LongSessionStatus::Cancelled => {
                cancelled = true;
                break;
            }
        }
        match worker.recv_timeout(LONG_UI_POLL_INTERVAL) {
            Ok(CaptureMessage::PrepareCapture { ack, .. }) => {
                // Decision made on the UI thread, single-threaded: the clean
                // overlay render and the region handed back to the worker are
                // derived from the same rectangle at the same instant. During
                // an edit drag (or when the clean render cannot commit) the
                // frame is skipped rather than captured against stale
                // geometry — that mismatch was the root cause of white
                // borders inside stitched long captures.
                let decision = selection_session.prepare_capture_clean()?
                    .and_then(|rect| crate::geometry::prepare_capture_region(rect, &selection_session.output_infos()));
                if decision.is_none() {
                    selection_session.complete_capture();
                }
                let _ = match decision {
                    Some(region) => ack.send(PrepareAck::for_region(region, raw_dedup.region)),
                    None => ack.send(PrepareAck::Skip),
                };
            }
            Ok(CaptureMessage::Frame { image, region }) => {
                if !selection_session.complete_capture() {
                    crate::trace_log!("ui: frame rejected by complete_capture (sticky invalid)");
                    continue;
                }
                if raw_dedup.should_skip(region, &image) {
                    crate::trace_log!("ui: frame skipped as duplicate");
                    continue;
                }
                let direction: Option<LongDirection> = match selection_session.long_direction() {
                    Some(crate::wayland::selection::SearchDirection::Down) => Some(LongDirection::Down),
                    Some(crate::wayland::selection::SearchDirection::Up) => Some(LongDirection::Up),
                    Some(crate::wayland::selection::SearchDirection::Left) => Some(LongDirection::Left),
                    Some(crate::wayland::selection::SearchDirection::Right) => Some(LongDirection::Right),
                    Some(crate::wayland::selection::SearchDirection::Vertical) | None => None,
                };
                // One view, borrowed twice: `ImageRgbView` is `{ &Image, crop }`,
                // so the compose and analysis halves of the push read the same
                // pixels without a copy. Validating the image once is enough.
                let view = match ImageRgbView::new(&image) {
                    Ok(view) => view,
                    Err(_) => continue,
                };
                // `ImageRgbView` is `Copy` and holds no pixels of its own, so this is two
                // views over one validated image, not a second copy.
                let (compose, analysis) = (view, view);
                let offset = crate::geometry::frame_screen_offset(region, &image);
                let (capture_width, capture_height) = (image.width, image.height);
                let outcome = stitcher.push_frame_with_offset(&compose, &analysis, direction, offset);
                drop(image);
                let outcome = match outcome {
                    Ok(o) => {
                        crate::trace_log!("ui: pushed frame offset=({},{}) outcome={:?}", offset.x, offset.y, o);
                        o
                    }
                    Err(err) => {
                        crate::trace_log!("ui: push_frame_with_offset errored: {}", err);
                        #[cfg(not(feature = "trace-logs"))]
                        let _ = &err;
                        continue;
                    }
                };
                // The border is the only failure signal the user gets, so it is
                // driven directly from the stitcher's decision: red while it is
                // refusing, normal as soon as a frame is placed again. `Duplicate`
                // is not a failure (nothing changed), so it leaves the border as
                // it was rather than flapping.
                match outcome {
                    PushResult::Initialized | PushResult::Accepted { .. } => {
                        worker.set_stitch_warning(false);
                        let _ = selection_session.set_stitch_warning(false);
                    }
                    PushResult::Pending => {}
                    PushResult::NoMatch => {
                        worker.set_stitch_warning(true);
                        let _ = selection_session.set_stitch_warning(true);
                        crate::trace_log!(
                            "ui: stitch refused ({}), border red at {} fps",
                            stitcher
                                .last_reject_reason()
                                .map(|reason| reason.as_str())
                                .unwrap_or("unknown"),
                            LONG_WARNING_FRAME_RATE
                        );
                    }
                    PushResult::Duplicate => {}
                }
                if matches!(outcome, PushResult::Initialized | PushResult::Accepted { .. }) {
                    if let Some(s) = stitcher.stitched() {
                        // Only the part of the canvas the overlay can reach.
                        // Handing it the whole canvas meant a full RGBA copy of
                        // the entire capture on every accepted frame — 22 MB on
                        // `real-1`, 45 MB on `real-long` — of which the overlay
                        // read one screenful.
                        let output_infos = selection_session.output_infos();
                        // Map the preview through the frame's own capture
                        // region (the inset rectangle the stitched content
                        // actually came from), not the un-inset selection box:
                        // they differ by the one-pixel inset, and a preview
                        // offset from the real screen content gets re-captured
                        // after selection-box edits.
                        let preview_viewport =
                            crate::geometry::capture_region_logical_rect(region, &output_infos)
                                .unwrap_or(live_rect);
                        let output = output_infos
                            .iter()
                            .find(|info| info.global_name == region.output_name)
                            .map(|info| info.logical)
                            .unwrap_or(preview_viewport);
                        if let Ok(snapshot) = preview::snapshot(
                            s, capture_width, capture_height, preview_viewport, output,
                            std::mem::take(&mut preview_buffer),
                        ) {
                            // Recycle the displaced preview's allocation. Without
                            // this hand-off the buffer taken above is consumed
                            // by the snapshot and freed here, so every frame
                            // would allocate a fresh 8.3 MB (1080p) image.
                            if let Ok(Some(replaced)) =
                                selection_session.update_long_capture_preview(snapshot)
                            {
                                preview_buffer = replaced.data;
                            }
                        }
                    }
                }
            }
            Ok(CaptureMessage::Error(error)) => {
                capture_error = Some(error);
                capture_finished = true;
            }
            Ok(CaptureMessage::Finished) => {
                capture_finished = true;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                capture_finished = true;
            }
        }
        if capture_finished {
            // Drain remaining frames from queue before exit
            while let Ok(msg) = worker.recv_timeout(Duration::from_millis(0)) {
                if let CaptureMessage::PrepareCapture { ack, .. } = msg {
                    let _ = ack.send(PrepareAck::Skip);
                }
            }
            break;
        }
        selection_session.dispatch_poll(0)?;
        // Follow selection-box edits made in edit mode first (the preview
        // mapping tracks the adjusted rectangle), then let the worker resume:
        // paused-flag and geometry must never race apart. The capture region
        // itself is no longer fed to the worker here — it is derived from
        // the same rectangle as the clean render inside the PrepareCapture
        // handshake above.
        if let Some(rect) = selection_session.selection_rect() {
            if rect != live_rect {
                match crate::geometry::SelectedViewport::from_outputs(
                    rect,
                    &selection_session.output_infos(),
                ) {
                    Ok(viewport) if viewport.regions.len() == 1 => {
                        live_rect = rect;
                    }
                    _ => {}
                }
            }
        }
        // Pause capture while an edit-mode edge drag is reshaping the box;
        // resume on release so the next frame captures the settled geometry.
        // Pause while the box is reshaped *and* while it is showing the stitched
        // canvas (R): the debug view paints inside the selection, so a capture
        // taken with it up would photograph our own drawing.
        worker.set_paused(selection_session.debug_view_active() || selection_session.edit_drag_active());
        match selection_session.long_status() {
            crate::wayland::selection::LongSessionStatus::Running => {}
            crate::wayland::selection::LongSessionStatus::FinishRequested => break,
            crate::wayland::selection::LongSessionStatus::Cancelled => {
                cancelled = true;
                break;
            }
        }
    }
    worker.stop();
    let action = selection_session.capture_action();
    selection_session.close()?;
    // The receiver may still own a queued frame. Release it and both scratch
    // buffers before materializing the full-size output canvas.
    drop(worker);
    drop(raw_dedup);
    drop(preview_buffer);

    if cancelled {
        return Err("long capture cancelled".into());
    }
    if let Some(error) = capture_error {
        return Err(error.into());
    }
    let stitched = stitcher.finish().ok_or("long capture produced no frames")?;
    // The overlays are already closed (above). The RGBA conversion of a long
    // canvas reads the tiled store, which is deliberately not `Send` (its
    // design is single-threaded), so the conversion stays here — but the PNG
    // encode itself runs on the background thread with the clipboard armed
    // in parallel: the same exit shape as normal mode.
    let final_image = crate::stitch::image_from_stitched_frame(&stitched)?;
    drop(stitched);
    let output_path = args.output_path.clone();
    let encode = std::thread::spawn(move || -> Result<(), String> {
        crate::image::write_png_owned(&output_path, final_image).map_err(|e| e.to_string())
    });
    let clipboard = crate::clipboard::serve_path_detached(&args.output_path, args.clipboard_mode);
    encode
        .join()
        .map_err(|_| "png encode thread panicked".to_string())
        .and_then(|result| result)?;
    clipboard?;
    Ok(action)
}

/// The canvas region the overlay can display, as a [`CanvasWindow`].
///
/// The overlay maps each of its buffer pixels to the canvas pixel under it, so
/// the canvas pixels it can reach are the capture's own rectangle plus the part
/// of the output the box does not cover, on each side. That is an exact
/// geometric bound, not a guess: for logical column `x` of the output the
/// overlay reads canvas column `origin_x + (x - viewport.x) * density`.
///
/// The window used to be three viewports tall whatever the box position — at 4K
/// that is 25 MP converted per accepted frame, of which the overlay reads at
/// most the screen. The reach is now the margin between the box and the output
/// edge, which is what the preview actually paints.
fn preview_window(
    canvas: &crate::stitch::StitchedFrame,
    origin_x: i32,
    origin_y: i32,
    capture_width: u32,
    capture_height: u32,
    viewport: crate::geometry::LogicalRect,
    output: crate::geometry::LogicalRect,
) -> crate::stitch::CanvasWindow {
    let (left, top, right, bottom) = preview_reach(capture_width, capture_height, viewport, output);
    crate::stitch::CanvasWindow::clipped(
        canvas,
        origin_x - left,
        origin_y - top,
        left.saturating_add(capture_width as i32).saturating_add(right),
        top.saturating_add(capture_height as i32).saturating_add(bottom),
    )
    .unwrap_or_else(|| crate::stitch::CanvasWindow::full(canvas))
}

/// Canvas pixels the overlay can reach outside the capture, per side:
/// `(left, top, right, bottom)`.
///
/// The overlay maps a screen pixel to the canvas pixel under it, so the reach is
/// the part of the output the box does not cover, converted to canvas pixels by
/// the capture's own density.
fn preview_reach(
    capture_width: u32,
    capture_height: u32,
    viewport: crate::geometry::LogicalRect,
    output: crate::geometry::LogicalRect,
) -> (i32, i32, i32, i32) {
    let dx = f64::from(capture_width) / f64::from(viewport.width.max(1));
    let dy = f64::from(capture_height) / f64::from(viewport.height.max(1));
    // `ceil` plus one: the overlay floors its own division, and one canvas pixel
    // of slack costs nothing while a missing column would show the dim base
    // through the preview.
    let reach = |from: i32, to: i32, density: f64| -> i32 {
        let span = f64::from(to.saturating_sub(from)).max(0.0);
        (span * density).ceil() as i32 + 1
    };
    (
        reach(output.x, viewport.x, dx),
        reach(output.y, viewport.y, dy),
        reach(viewport.right(), output.right(), dx),
        reach(viewport.bottom(), output.bottom(), dy),
    )
}

const RAW_DEDUP_STEP: usize = 8;

/// The last frame that passed the raw dedup gate, whether or not it stitched.
#[doc(hidden)]
#[derive(Default)]
pub struct RawFrameDedup {
    region: Option<CaptureOutputRegion>,
    layout: (u32, u32, u32), // Width, height, stride.
    samples: Vec<[u8; 3]>,
}

impl RawFrameDedup {
    pub fn should_skip(&mut self, region: CaptureOutputRegion, image: &crate::image::Image) -> bool {
        let layout = (image.width, image.height, image.stride);
        let columns = (image.width as usize).div_ceil(RAW_DEDUP_STEP);
        let rows = raw_frame_sample_rows(image);
        // A geometry change may produce nearly identical pixels with brand-new
        // strips. Always send that frame to the stitcher.
        if self.region == Some(region)
            && self.layout == layout
            && !self.samples.is_empty()
            && rows
                .clone()
                .is_some_and(|rows| self.matches(rows, columns))
        {
            return true;
        }

        self.region = Some(region);
        self.layout = layout;
        self.samples.clear();
        if let Some(rows) = rows {
            let Some(sample_count) = columns.checked_mul(rows.len()) else {
                return false;
            };
            self.samples.reserve(sample_count);
            for row in rows {
                self.samples.extend(raw_frame_row_samples(row));
            }
        }
        false
    }

    fn matches<'a>(&self, rows: impl Iterator<Item = &'a [u8]>, columns: usize) -> bool {
        let sample_count = self.samples.len() as f64;
        let mut total_diff = 0u64;
        for (row, previous_row) in rows.zip(self.samples.chunks_exact(columns)) {
            for ([b, g, r], &[old_b, old_g, old_r]) in raw_frame_row_samples(row).zip(previous_row) {
                total_diff += u64::from(b.abs_diff(old_b))
                    + u64::from(g.abs_diff(old_g))
                    + u64::from(r.abs_diff(old_r));
            }
            // Same strict mean channel difference as before. Use the final
            // sample count: the sum can only increase on subsequent rows.
            if (total_diff as f64 / sample_count / 3.0) >= 0.5 {
                return false;
            }
        }
        true
    }
}

fn raw_frame_sample_rows(
    image: &crate::image::Image,
) -> Option<impl ExactSizeIterator<Item = &[u8]> + Clone> {
    let (width, height, stride) = (
        image.width as usize,
        image.height as usize,
        image.stride as usize,
    );
    let required = stride.checked_mul(height)?;
    // Keep the original offsets even for a short stride when all sampled
    // colour bytes exist. The last sample needs only three bytes, not alpha.
    let last_y = (height.checked_sub(1)? / RAW_DEDUP_STEP) * RAW_DEDUP_STEP;
    let last_x = (width.checked_sub(1)? / RAW_DEDUP_STEP).checked_mul(RAW_DEDUP_STEP * 4)?;
    let row_bytes = last_x.checked_add(3)?;
    let last_sample_end = last_y.checked_mul(stride)?.checked_add(row_bytes)?;
    if image.data.len() < required.max(last_sample_end) {
        return None;
    }
    Some((0..height).step_by(RAW_DEDUP_STEP).map(move |y| {
        let start = y * stride;
        &image.data[start..start + row_bytes]
    }))
}

fn raw_frame_row_samples(row: &[u8]) -> impl Iterator<Item = [u8; 3]> + '_ {
    row.chunks(RAW_DEDUP_STEP * 4)
        .map(|pixel| *pixel.first_chunk::<3>().unwrap())
}

/// Original full-frame comparison, kept as a test oracle for the sampled cache.
#[cfg(test)]
fn raw_frame_nearly_identical(a: &crate::image::Image, b: &crate::image::Image) -> bool {
    if a.width != b.width || a.height != b.height || a.stride != b.stride {
        return false;
    }
    let w = a.width as usize;
    let h = a.height as usize;
    let stride = a.stride as usize;
    let required = stride * h;
    if a.data.len() < required || b.data.len() < required {
        return false;
    }
    let step = 8usize;
    let mut total_diff: u64 = 0;
    let mut samples: u64 = 0;
    for y in (0..h).step_by(step) {
        let row = y * stride;
        for x in (0..w).step_by(step) {
            let off = row + x * 4;
            for c in 0..3 {
                total_diff += a.data[off + c].abs_diff(b.data[off + c]) as u64;
            }
            samples += 1;
        }
    }
    if samples == 0 { return false; }
    // Average channel difference < 0.5 means nearly identical
    (total_diff as f64 / samples as f64 / 3.0) < 0.5
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::{
        capture_region_logical_rect, inset_capture_region, prepare_capture_region,
    };
    use crate::image::Image;
    use crate::wayland::screencopy::Region;
    use wayland_client::protocol::wl_shm::Format;

    fn region_at(x: i32, y: i32, w: i32, h: i32) -> CaptureOutputRegion {
        CaptureOutputRegion { output_name: 1, region: Region { x, y, width: w, height: h }, dst_x: 0, dst_y: 0 }
    }

    fn solid(width: u32, height: u32, value: u8) -> Image {
        let stride = width * 4;
        Image {
            width,
            height,
            stride,
            format: Format::Xrgb8888,
            data: vec![value; (stride * height) as usize],
        }
    }

    #[test]
    fn only_wait_for_damage_after_a_valid_frame_at_the_same_position() {
        let region = region_at(7, 10, 120, 180);
        for (previous, expected) in [
            (None, false),
            (Some(region), true),
            (Some(region_at(8, 10, 120, 180)), false),
            (Some(region_at(7, 10, 120, 200)), false),
        ] {
            let PrepareAck::Capture { wait_for_damage, .. } = PrepareAck::for_region(region, previous) else { panic!() };
            assert_eq!(wait_for_damage, expected);
        }
    }

    #[test]
    fn window_capture_rejects_partial_layouts_before_requesting_any_png() {
        let selected = HashSet::from([7, 11]);
        assert!(validate_window_plan(&selected, &[11, 7]).is_ok());
        assert!(validate_window_plan(&selected, &[11]).unwrap_err().contains("[7]"));
        assert!(validate_window_plan(&selected, &[]).is_err());
    }

    #[test]
    fn frame_interval_matches_configured_rate() {
        assert_eq!(long_frame_interval(60), Duration::from_nanos(1_000_000_000 / 60));
        assert_eq!(long_frame_interval(1), Duration::from_secs(1));
        assert_eq!(long_frame_interval(240), Duration::from_nanos(1_000_000_000 / 240));
        // Degenerate zero falls back to a 1 fps crawl instead of dividing by zero.
        assert_eq!(long_frame_interval(0), Duration::from_secs(1));
    }

    #[test]
    fn warning_frame_rate_is_a_sixth_of_the_default_cap() {
        // The point of the reduced rate is cost, not responsiveness: a refused
        // frame scans a whole anchor window, and the user's recovery is a
        // seconds-long scroll. 5 fps against the 30 fps default keeps the
        // recovery latency well under a scroll gesture at a sixth of the cost.
        assert_eq!(LONG_WARNING_FRAME_RATE, 5);
        assert_eq!(
            long_frame_interval(LONG_WARNING_FRAME_RATE),
            Duration::from_millis(200)
        );
        assert!(
            long_frame_interval(LONG_WARNING_FRAME_RATE)
                > long_frame_interval(crate::config::DEFAULT_MAX_FRAME_RATE)
        );
    }

    #[test]
    fn inset_capture_region_shrinks_one_logical_pixel_per_side() {
        let region = region_at(100, 200, 300, 400);
        // Scale 1: exactly one buffer pixel inward per side.
        assert_eq!(
            inset_capture_region(region, 1),
            region_at(101, 201, 298, 398)
        );
        // Scale 2: one logical pixel equals two buffer pixels.
        assert_eq!(
            inset_capture_region(region, 2),
            region_at(102, 202, 296, 396)
        );
        // Degenerate tiny regions stay at least one pixel in size.
        let tiny = region_at(0, 0, 2, 2);
        assert_eq!(inset_capture_region(tiny, 1).region.width, 1);
        assert_eq!(inset_capture_region(tiny, 1).region.height, 1);
    }

    #[test]
    fn effective_frame_rate_prefers_flag_over_config() {
        // `--fps` wins when given; otherwise the config file value applies.
        let config = Config::parse("max_fps = 15");
        assert_eq!(Some(45).unwrap_or(config.max_fps), 45);
        assert_eq!(None.unwrap_or(config.max_fps), 15);
    }

    #[test]
    fn tiny_capture_regions_stay_inside_selection() {
        for width in 1..=4 {
            for height in 1..=4 {
                let original = region_at(99, 199, width, height);
                let inset = inset_capture_region(original, 1).region;
                assert!(inset.x >= 99 && inset.y >= 199);
                assert!(inset.width > 0 && inset.height > 0);
                assert!(inset.x + inset.width <= 99 + width);
                assert!(inset.y + inset.height <= 199 + height);
            }
        }
    }

    #[test]
    fn scaled_long_capture_requests_logical_units_and_stitches_in_pixels() {
        let outputs = [crate::geometry::OutputInfo {
            global_name: 1,
            logical: crate::geometry::LogicalRect { x: -1000, y: 200, width: 1000, height: 800 },
            scale: 2,
        }];
        let rect = crate::geometry::LogicalRect { x: -900, y: 250, width: 300, height: 200 };
        let region = prepare_capture_region(rect, &outputs).unwrap();
        assert_eq!(region, region_at(101, 51, 298, 198));
        assert_eq!(capture_region_logical_rect(region, &outputs), Some(crate::geometry::LogicalRect {
            x: -899, y: 251, width: 298, height: 198,
        }));
        let frame = solid(596, 396, 80);
        assert_eq!(crate::geometry::frame_screen_offset(region, &frame), crate::stitch::FrameScreenOffset { x: 202, y: 102 });
        // Moving left by ten logical pixels must move the canvas by twenty pixels.
        let moved = region_at(91, 51, 298, 198);
        assert_eq!(crate::geometry::frame_screen_offset(moved, &frame), crate::stitch::FrameScreenOffset { x: 182, y: 102 });
    }

    #[test]
    fn prepare_capture_region_insets_single_output_selection() {
        let outputs = vec![crate::geometry::OutputInfo {
            global_name: 7,
            logical: crate::geometry::LogicalRect { x: 1920, y: 0, width: 1920, height: 1080 },
            scale: 1,
        }];
        let rect = crate::geometry::LogicalRect { x: 2000, y: 100, width: 300, height: 200 };
        let region = prepare_capture_region(rect, &outputs).expect("single-output selection maps");
        assert_eq!(region.output_name, 7);
        // Output-local coordinates, inset one logical pixel per side.
        assert_eq!(region.region, Region { x: 80 + 1, y: 100 + 1, width: 298, height: 198 });
    }

    #[test]
    fn prepare_capture_region_rejects_spanning_selections() {
        let outputs = vec![
            crate::geometry::OutputInfo {
                global_name: 1,
                logical: crate::geometry::LogicalRect { x: 0, y: 0, width: 1920, height: 1080 },
                scale: 1,
            },
            crate::geometry::OutputInfo {
                global_name: 2,
                logical: crate::geometry::LogicalRect { x: 1920, y: 0, width: 1920, height: 1080 },
                scale: 1,
            },
        ];
        let spanning = crate::geometry::LogicalRect { x: 1800, y: 10, width: 300, height: 100 };
        assert!(prepare_capture_region(spanning, &outputs).is_none());
        // A selection off every output is equally unmappable.
        let outside = crate::geometry::LogicalRect { x: -500, y: -500, width: 10, height: 10 };
        assert!(prepare_capture_region(outside, &outputs).is_none());
    }

    #[test]
    fn capture_region_logical_rect_maps_inset_region_back_to_screen() {
        // The preview must map stitched content through the region frames
        // actually came from: output at (1920,0), inset buffer rect
        // (101,201) 298x398 must land at logical (2021,201) 298x398.
        let outputs = vec![crate::geometry::OutputInfo {
            global_name: 1,
            logical: crate::geometry::LogicalRect { x: 1920, y: 0, width: 1920, height: 1080 },
            scale: 1,
        }];
        let region = region_at(101, 201, 298, 398);
        assert_eq!(
            capture_region_logical_rect(region, &outputs),
            Some(crate::geometry::LogicalRect { x: 2021, y: 201, width: 298, height: 398 })
        );
        // Unknown output: unmappable.
        assert!(capture_region_logical_rect(region, &[]).is_none());
    }

    /// The preview window is the exact canvas range the overlay can address.
    /// It used to be three viewports tall whatever the box position, so at 4K it
    /// converted 25 MP per accepted frame where the overlay reads one screen.
    #[test]
    fn preview_reach_covers_exactly_the_margin_around_the_box() {
        use crate::geometry::LogicalRect;
        let output = LogicalRect { x: 0, y: 0, width: 1920, height: 1080 };
        // A 400x300 box at (100,200), capture at the same density: the overlay
        // addresses canvas columns origin-100 .. origin+1820 and rows
        // origin-200 .. origin+880, plus one pixel of slack per side.
        let viewport = LogicalRect { x: 100, y: 200, width: 400, height: 300 };
        assert_eq!(preview_reach(400, 300, viewport, output), (101, 201, 1421, 581));
        // The same box on a second output: only output-local offsets matter.
        let second = LogicalRect { x: 1920, y: 0, width: 1920, height: 1080 };
        let shifted = LogicalRect { x: 2020, y: 200, width: 400, height: 300 };
        assert_eq!(preview_reach(400, 300, shifted, second), (101, 201, 1421, 581));
        // A box that fills the output reaches nothing but the slack.
        let full = LogicalRect { x: 0, y: 0, width: 1920, height: 1080 };
        assert_eq!(preview_reach(1920, 1080, full, output), (1, 1, 1, 1));
        // Fractional scale: the capture is denser than the logical grid, so the
        // same logical margin is more canvas pixels.
        let scaled = LogicalRect { x: 0, y: 0, width: 1280, height: 720 };
        assert_eq!(
            preview_reach(1920, 1080, scaled, output),
            (1, 1, 961, 541),
            "a full-output box on a 1.5x output"
        );
        // A box 100 logical px from the left edge, capture at 1.5x.
        let inset = LogicalRect { x: 100, y: 200, width: 400, height: 300 };
        assert_eq!(preview_reach(600, 450, inset, output), (151, 301, 2131, 871));
    }

    #[test]
    fn identical_frames_with_same_region_are_skipped() {
        let mut dedup = RawFrameDedup::default();
        let region = region_at(10, 10, 8, 8);
        let frame = solid(8, 8, 100);
        assert!(!dedup.should_skip(region, &frame));
        assert!(dedup.should_skip(region, &frame));
    }

    #[test]
    fn identical_frames_with_changed_region_are_not_skipped() {
        // The static-footer workflow: after extending the selection box the
        // frame content is nearly identical, but the new strip must be kept.
        let mut dedup = RawFrameDedup::default();
        let frame = solid(8, 8, 100);
        for region in [
            region_at(10, 10, 8, 8),
            region_at(10, 10, 8, 12),
            region_at(12, 10, 8, 12),
        ] {
            assert!(!dedup.should_skip(region, &frame));
            assert_eq!(dedup.region, Some(region));
            assert!(dedup.should_skip(region, &frame));
        }
    }

    #[test]
    fn changed_frame_layout_is_not_skipped() {
        let mut dedup = RawFrameDedup::default();
        let region = region_at(10, 10, 8, 8);
        let mut frame = solid(9, 8, 100);
        let mut padded = solid(9, 8, 100);
        padded.stride += 3;
        padded.data.resize((padded.stride * padded.height) as usize, 100);
        assert!(!dedup.should_skip(region, &solid(10, 8, 100)));
        assert!(!dedup.should_skip(region, &frame));
        assert!(!dedup.should_skip(region, &padded));
        assert!(dedup.should_skip(region, &padded));
        frame.height = 7;
        assert!(!dedup.should_skip(region, &solid(9, 8, 100)));
        assert!(!dedup.should_skip(region, &frame));
    }

    #[test]
    fn sampled_dedup_matches_full_frame_comparison_at_the_threshold() {
        let mut dedup = RawFrameDedup::default();
        for width in [1u32, 7, 8, 9, 17, 31, 65, 257] {
            for height in [1u32, 7, 8, 9, 17, 31, 65, 137] {
                let region = region_at(10, 10, width as i32, height as i32);
                for padding in [0, 1, 7, 32] {
                    let mut previous = solid(width, height, 100);
                    previous.stride += padding;
                    previous
                        .data
                        .resize((previous.stride * height) as usize, 100);
                    let channels = (width.div_ceil(8) * height.div_ceil(8) * 3) as usize;
                    let cutoff = channels.div_ceil(2);
                    for diff in [0, cutoff - 1, cutoff, cutoff + 1, channels * 19] {
                        let mut current = previous.clone();
                        // Only the sampled BGR bytes agree closely. The rest,
                        // including alpha, padding and a trailing byte, must not matter.
                        current.data.fill(220);
                        current.data.push(220);
                        let mut channel = 0;
                        for y in (0..height as usize).step_by(8) {
                            for x in (0..width as usize).step_by(8) {
                                let offset = y * previous.stride as usize + x * 4;
                                for byte in &mut current.data[offset..offset + 3] {
                                    let change = (diff / channels
                                        + usize::from(channel < diff % channels))
                                        as u8;
                                    *byte = if channel % 2 == 0 {
                                        100 + change
                                    } else {
                                        100 - change
                                    };
                                    channel += 1;
                                }
                            }
                        }
                        let expected = raw_frame_nearly_identical(&previous, &current);
                        assert_eq!(expected, diff * 2 < channels);
                        dedup.should_skip(region, &previous);
                        assert_eq!(
                            dedup.should_skip(region, &current),
                            expected,
                            "{width}x{height}, padding {padding}, total difference {diff}",
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn empty_truncated_and_short_stride_frames_keep_dedup_safe() {
        let region = region_at(10, 10, 9, 9);
        let mut dedup = RawFrameDedup::default();
        let valid = solid(9, 9, 100);
        let mut truncated = valid.clone();
        truncated.data.pop(); // All samples exist, but the original size check fails.
        for frame in [solid(0, 9, 100), solid(9, 0, 100), truncated] {
            dedup.should_skip(region, &valid);
            assert!(!dedup.should_skip(region, &frame));
            assert_eq!(dedup.region, Some(region));
            assert!(!raw_frame_nearly_identical(&frame, &frame));
            assert!(!dedup.should_skip(region, &frame));
            assert!(!dedup.should_skip(region, &valid));
        }

        let mut short_stride = valid;
        short_stride.stride = 32;
        short_stride.data.truncate(8 * 32 + 8 * 4 + 3);
        // The last sample is readable (without its alpha byte), even across
        // a row boundary. Preserve the old comparison for this layout too.
        assert!(!dedup.should_skip(region, &short_stride));
        assert!(raw_frame_nearly_identical(&short_stride, &short_stride));
        assert!(dedup.should_skip(region, &short_stride));
        short_stride.data.pop();
        // The old comparison could index out of bounds here. An unreadable
        // sample is not a match and cannot become a comparison reference.
        assert!(!dedup.should_skip(region, &short_stride));
        assert!(!dedup.should_skip(region, &short_stride));
        short_stride.data.push(100);
        assert!(!dedup.should_skip(region, &short_stride));
        assert!(dedup.should_skip(region, &short_stride));
    }

    #[test]
    fn skipped_frames_leave_the_reference_and_its_allocation_in_place() {
        let region = region_at(10, 10, 17, 9);
        let mut dedup = RawFrameDedup::default();
        let a = solid(17, 9, 100);
        let mut b = a.clone();
        for pixel in b.data.chunks_exact_mut(4) {
            pixel[0] += 1;
        }
        let mut c = b.clone();
        for pixel in c.data.chunks_exact_mut(4) {
            pixel[1] += 1;
        }

        assert!(!dedup.should_skip(region, &a));
        let allocation = dedup.samples.as_ptr();
        let mut previous = &a;
        for (frame, skipped) in [(&b, true), (&b, true), (&c, false), (&b, true), (&a, false)] {
            assert_eq!(raw_frame_nearly_identical(previous, frame), skipped);
            assert_eq!(dedup.should_skip(region, frame), skipped);
            assert_eq!(dedup.samples.as_ptr(), allocation);
            if !skipped {
                // This gate's reference advances even if stitching refuses the frame.
                previous = frame;
            }
        }
    }
}

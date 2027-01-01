use std::collections::{hash_map::Entry, HashMap};
use std::error::Error;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};

use tempfile::tempfile;
use wayland_client::backend::WaylandError;
use wayland_client::protocol::{
    wl_buffer::WlBuffer,
    wl_callback::{self, WlCallback},
    wl_output::Transform,
    wl_registry::{self, WlRegistry},
    wl_shm::{Format, WlShm},
    wl_shm_pool::WlShmPool,
};
use wayland_client::{
    delegate_noop, event_created_child, Connection, Dispatch, EventQueue, QueueHandle, WEnum,
};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
    ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1, Options},
    ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
};

use crate::image::Image;

const CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);

/// Capture each distinct niri window ID into straight-alpha BGRA, without drawing a cursor.
/// The deadline covers Wayland discovery and the entire batch of capture requests.
pub(crate) fn capture_windows(ids: &[u64]) -> Result<HashMap<u64, Image>, Box<dyn Error>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }

    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    let mut state = State::default();
    let deadline = Instant::now() + CAPTURE_TIMEOUT;
    let display = conn.display();
    display.get_registry(&qh, ());
    display.sync(&qh, ());
    wait_until(
        &mut queue,
        &mut state,
        deadline,
        "Wayland globals",
        |state| Ok(state.synced.then_some(())),
    )?;

    let shm = state
        .shm
        .clone()
        .ok_or("compositor does not advertise wl_shm")?;
    let sources = state.sources.clone().ok_or(
        "compositor does not advertise ext_foreign_toplevel_image_capture_source_manager_v1",
    )?;
    let copies = state
        .copies
        .clone()
        .ok_or("compositor does not advertise ext_image_copy_capture_manager_v1")?;
    if !state.has_toplevel_list {
        return Err("compositor does not advertise ext_foreign_toplevel_list_v1".into());
    }

    // The registry sync follows get_registry, but the list bind is sent while
    // dispatching its globals. A second sync waits for that bind's initial list.
    state.synced = false;
    display.sync(&qh, ());
    wait_until(
        &mut queue,
        &mut state,
        deadline,
        "the window list",
        |state| Ok(state.synced.then_some(())),
    )?;
    for &id in ids {
        if !state.windows.contains_key(&id) {
            return Err(format!("niri window {id} is not listed (it may have closed)").into());
        }
    }

    capture_all(ids, |id| {
        let window = state.windows.get(&id).ok_or("window closed")?;
        state.capture = Some(ActiveCapture::new(id));
        let source = sources.create_source(window, &qh, ());
        let session = copies.create_session(&source, Options::empty(), &qh, id);
        let result = capture_one(&mut queue, &mut state, &shm, &session, id, deadline);
        session.destroy();
        source.destroy();
        state.capture = None;
        result
    })
}

fn capture_all(
    ids: &[u64],
    mut capture: impl FnMut(u64) -> Result<Image, Box<dyn Error>>,
) -> Result<HashMap<u64, Image>, Box<dyn Error>> {
    let mut images = HashMap::new();
    for &id in ids {
        if let Entry::Vacant(slot) = images.entry(id) {
            let image =
                capture(id).map_err(|err| format!("could not capture niri window {id}: {err}"))?;
            slot.insert(image);
        }
    }
    Ok(images)
}

fn capture_one(
    queue: &mut EventQueue<State>,
    state: &mut State,
    shm: &WlShm,
    session: &ExtImageCopyCaptureSessionV1,
    id: u64,
    deadline: Instant,
) -> Result<Image, Box<dyn Error>> {
    let spec = wait_until(
        queue,
        state,
        deadline,
        "window buffer constraints",
        |state| Ok(state.capture_state(id)?.constraints()?),
    )?;
    let file = tempfile()?;
    file.set_len(spec.len as u64)?;

    let qh = queue.handle();
    let pool = shm.create_pool(file.as_fd(), spec.len, &qh, ());
    let buffer = pool.create_buffer(
        0,
        spec.width,
        spec.height,
        spec.stride,
        Format::Argb8888,
        &qh,
        (),
    );
    pool.destroy();
    let frame = session.create_frame(&qh, id);
    frame.attach_buffer(&buffer);
    frame.damage_buffer(0, 0, spec.width, spec.height);
    frame.capture();

    let result = (|| {
        wait_until(queue, state, deadline, "window capture frame", |state| {
            state.capture_state(id)?.ready()
        })?;
        spec.read_image(&file)
    })();
    frame.destroy();
    buffer.destroy();
    result
}

fn wait_until<T>(
    queue: &mut EventQueue<State>,
    state: &mut State,
    deadline: Instant,
    description: &str,
    ready: impl Fn(&State) -> Result<Option<T>, Box<dyn Error>>,
) -> Result<T, Box<dyn Error>> {
    loop {
        queue.dispatch_pending(state)?;
        if let Some(result) = ready(state)? {
            return Ok(result);
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(format!("timed out waiting for {description}").into());
        };

        let mut events = libc::POLLIN;
        match queue.flush() {
            Ok(()) => (),
            Err(WaylandError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => {
                events |= libc::POLLOUT
            }
            Err(err) => return Err(err.into()),
        }
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let mut fd = libc::pollfd {
            fd: guard.connection_fd().as_raw_fd(),
            events,
            revents: 0,
        };
        let timeout_ms = remaining.as_millis() as i32 + 1;
        // The guard owns the descriptor borrow until poll/read or cancellation.
        let polled = unsafe { libc::poll(&mut fd, 1, timeout_ms) };
        if polled < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err.into());
            }
        } else if fd.revents & libc::POLLNVAL != 0 {
            return Err("invalid Wayland connection descriptor".into());
        } else if fd.revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) != 0 {
            match guard.read() {
                Ok(_) => (),
                Err(WaylandError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => (),
                Err(err) => return Err(err.into()),
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct BufferSpec {
    width: i32,
    height: i32,
    stride: i32,
    len: i32,
}

impl BufferSpec {
    fn new(width: u32, height: u32) -> Result<Self, &'static str> {
        if width == 0 || height == 0 {
            return Err("window buffer has a zero dimension");
        }
        let width = i32::try_from(width).map_err(|_| "window buffer width overflow")?;
        let height = i32::try_from(height).map_err(|_| "window buffer height overflow")?;
        let stride = width
            .checked_mul(4)
            .ok_or("window buffer stride overflow")?;
        let len = stride
            .checked_mul(height)
            .ok_or("window buffer exceeds the wl_shm pool size limit")?;
        Ok(Self {
            width,
            height,
            stride,
            len,
        })
    }

    fn read_image(self, file: &File) -> Result<Image, Box<dyn Error>> {
        let mut data = Vec::new();
        data.try_reserve_exact(self.len as usize)?;
        data.resize(self.len as usize, 0);
        file.read_exact_at(&mut data, 0)?;
        // wl_shm stores premultiplied BGRA. Image's PNG and collage paths
        // consume straight alpha; keep the alpha byte when restoring colour.
        for pixel in data.chunks_exact_mut(4) {
            let alpha = u16::from(pixel[3]);
            if alpha == 0 {
                pixel[..3].fill(0);
            } else if alpha != 255 {
                for channel in &mut pixel[..3] {
                    *channel = ((u16::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
                }
            }
        }
        Ok(Image {
            width: self.width as u32,
            height: self.height as u32,
            stride: self.stride as u32,
            format: Format::Argb8888,
            data,
        })
    }
}

#[derive(Default)]
struct Constraints {
    size: Option<(u32, u32)>,
    argb8888: bool,
}

impl Constraints {
    fn offer_format(&mut self, format: WEnum<Format>) {
        self.argb8888 |= format == WEnum::Value(Format::Argb8888);
    }

    fn buffer_spec(self) -> Result<BufferSpec, &'static str> {
        if !self.argb8888 {
            return Err("window capture does not offer ARGB8888 shared memory");
        }
        let (width, height) = self
            .size
            .ok_or("window capture did not advertise a buffer size")?;
        BufferSpec::new(width, height)
    }
}

struct ActiveCapture {
    id: u64,
    pending: Constraints,
    spec: Option<Result<BufferSpec, &'static str>>,
    transform: Option<WEnum<Transform>>,
    frame_result: Option<Result<(), WEnum<ext_image_copy_capture_frame_v1::FailureReason>>>,
    stopped: bool,
}

impl ActiveCapture {
    fn new(id: u64) -> Self {
        Self {
            id,
            pending: Constraints::default(),
            spec: None,
            transform: None,
            frame_result: None,
            stopped: false,
        }
    }

    fn commit_constraints(&mut self) {
        self.spec = Some(std::mem::take(&mut self.pending).buffer_spec());
    }

    fn constraints(&self) -> Result<Option<BufferSpec>, &'static str> {
        if self.stopped {
            return Err("window capture session stopped");
        }
        self.spec.transpose()
    }

    fn ready(&self) -> Result<Option<()>, Box<dyn Error>> {
        if let Some(Err(reason)) = self.frame_result {
            return Err(format!("window capture frame failed: {reason:?}").into());
        }
        if self.stopped {
            return Err("window capture session stopped".into());
        }
        if self.frame_result.is_none() {
            return Ok(None);
        }
        if self.transform != Some(WEnum::Value(Transform::Normal)) {
            return Err(
                format!("unsupported window capture transform: {:?}", self.transform).into(),
            );
        }
        Ok(Some(()))
    }

    fn on_frame(&mut self, event: ext_image_copy_capture_frame_v1::Event) {
        use ext_image_copy_capture_frame_v1::Event;
        match event {
            Event::Transform { transform } => self.transform = Some(transform),
            Event::Ready => self.frame_result = Some(Ok(())),
            Event::Failed { reason } => self.frame_result = Some(Err(reason)),
            _ => (),
        }
    }
}

#[derive(Default)]
struct State {
    shm: Option<WlShm>,
    sources: Option<ExtForeignToplevelImageCaptureSourceManagerV1>,
    copies: Option<ExtImageCopyCaptureManagerV1>,
    has_toplevel_list: bool,
    synced: bool,
    pending_ids: HashMap<ExtForeignToplevelHandleV1, u64>,
    windows: HashMap<u64, ExtForeignToplevelHandleV1>,
    capture: Option<ActiveCapture>,
}

impl State {
    fn capture_state(&self, id: u64) -> Result<&ActiveCapture, &'static str> {
        if !self.windows.contains_key(&id) {
            return Err("window closed");
        }
        self.capture
            .as_ref()
            .filter(|capture| capture.id == id)
            .ok_or("missing window capture session")
    }
}

fn parse_identifier(identifier: &str) -> Option<u64> {
    if !identifier.bytes().all(|byte| byte.is_ascii_digit())
        || (identifier.len() > 1 && identifier.starts_with('0'))
    {
        return None;
    }
    identifier.parse().ok()
}

impl Dispatch<WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = event
        {
            match interface.as_str() {
                "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
                "ext_foreign_toplevel_list_v1" if !state.has_toplevel_list => {
                    registry.bind::<ExtForeignToplevelListV1, _, _>(name, 1, qh, ());
                    state.has_toplevel_list = true;
                }
                "ext_foreign_toplevel_image_capture_source_manager_v1" => {
                    state.sources = Some(registry.bind(name, 1, qh, ()))
                }
                "ext_image_copy_capture_manager_v1" => {
                    state.copies = Some(registry.bind(name, 1, qh, ()))
                }
                _ => (),
            }
        }
    }
}

impl Dispatch<WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.synced = true;
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for State {
    fn event(
        _: &mut Self,
        list: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_foreign_toplevel_list_v1::Event::Finished = event {
            list.destroy();
        }
    }

    event_created_child!(State, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ())
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        window: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_foreign_toplevel_handle_v1::Event;
        match event {
            Event::Identifier { identifier } => {
                if let Some(id) = parse_identifier(&identifier) {
                    state.pending_ids.insert(window.clone(), id);
                }
            }
            Event::Done => {
                if let Some(id) = state.pending_ids.remove(window) {
                    state.windows.insert(id, window.clone());
                }
            }
            Event::Closed => {
                state.pending_ids.remove(window);
                state.windows.retain(|_, handle| handle != window);
                window.destroy();
            }
            _ => (),
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, u64> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        id: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event;
        let Some(capture) = state.capture.as_mut().filter(|capture| capture.id == *id) else {
            return;
        };
        match event {
            Event::BufferSize { width, height } => capture.pending.size = Some((width, height)),
            Event::ShmFormat { format } => capture.pending.offer_format(format),
            Event::Done => capture.commit_constraints(),
            Event::Stopped => capture.stopped = true,
            _ => (),
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, u64> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        id: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(capture) = state.capture.as_mut().filter(|capture| capture.id == *id) {
            capture.on_frame(event);
        }
    }
}

delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlShmPool);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: ignore ExtForeignToplevelImageCaptureSourceManagerV1);
delegate_noop!(State: ignore ExtImageCaptureSourceV1);
delegate_noop!(State: ignore ExtImageCopyCaptureManagerV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_captures_each_requested_id_once() {
        let mut calls = Vec::new();
        let images = capture_all(&[42, 7, 42], |id| {
            calls.push(id);
            Ok(Image {
                width: 1,
                height: 1,
                stride: 4,
                format: Format::Argb8888,
                data: vec![id as u8, 0, 0, 255],
            })
        })
        .unwrap();
        assert_eq!(calls, [42, 7]);
        assert_eq!(images.len(), 2);
        assert_eq!(images[&42].data, [42, 0, 0, 255]);
        assert_eq!(images[&7].data, [7, 0, 0, 255]);
    }

    #[test]
    fn mock_reports_the_failed_id_without_returning_partial_images() {
        let err = capture_all(&[42, 7, 5], |id| match id {
            42 => Ok(Image {
                width: 1,
                height: 1,
                stride: 4,
                format: Format::Argb8888,
                data: vec![0; 4],
            }),
            7 => Err("window closed".into()),
            _ => panic!("capture continued after an error"),
        })
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "could not capture niri window 7: window closed"
        );
    }

    #[test]
    fn empty_request_does_not_connect() {
        assert!(capture_windows(&[]).unwrap().is_empty());
    }

    #[test]
    fn identifier_must_be_a_canonical_decimal_niri_id() {
        assert_eq!(parse_identifier("42"), Some(42));
        assert_eq!(parse_identifier("18446744073709551615"), Some(u64::MAX));
        for invalid in ["+42", "042", "42 ", "0x2a", "18446744073709551616"] {
            assert_eq!(parse_identifier(invalid), None);
        }
    }

    #[test]
    fn only_argb8888_is_accepted_and_constraint_batches_are_independent() {
        let mut state = ActiveCapture::new(42);
        state.pending.size = Some((20, 10));
        state.pending.offer_format(WEnum::Unknown(999));
        state.pending.offer_format(WEnum::Value(Format::Xrgb8888));
        state.commit_constraints();
        assert!(state.constraints().unwrap_err().contains("ARGB8888"));

        state.pending.offer_format(WEnum::Value(Format::Argb8888));
        state.pending.size = Some((4, 2));
        state.commit_constraints();
        assert_eq!(state.constraints().unwrap().unwrap().len, 32);

        state.pending.size = Some((8, 2));
        assert_eq!(state.constraints().unwrap().unwrap().len, 32);
        state.commit_constraints();
        assert!(state.constraints().is_err());
    }

    #[test]
    fn stopped_and_failed_sessions_report_the_reason() {
        use ext_image_copy_capture_frame_v1::{Event, FailureReason};
        let mut capture = ActiveCapture::new(42);
        assert!(capture.constraints().unwrap().is_none());
        assert!(capture.ready().unwrap().is_none());
        capture.stopped = true;
        assert_eq!(
            capture.constraints().unwrap_err(),
            "window capture session stopped"
        );
        assert!(capture
            .ready()
            .unwrap_err()
            .to_string()
            .contains("session stopped"));
        capture.on_frame(Event::Failed {
            reason: WEnum::Value(FailureReason::Stopped),
        });
        assert!(capture
            .ready()
            .unwrap_err()
            .to_string()
            .contains("frame failed: Value(Stopped)"));
    }

    #[test]
    fn ready_requires_a_normal_transform() {
        use ext_image_copy_capture_frame_v1::Event;
        let mut capture = ActiveCapture::new(42);
        capture.on_frame(Event::Ready);
        assert!(capture
            .ready()
            .unwrap_err()
            .to_string()
            .contains("transform"));

        let mut capture = ActiveCapture::new(42);
        capture.on_frame(Event::Transform {
            transform: WEnum::Value(Transform::Normal),
        });
        assert!(capture.ready().unwrap().is_none());
        capture.on_frame(Event::Ready);
        assert!(capture.ready().unwrap().is_some());
    }

    #[test]
    fn unresponsive_wayland_socket_times_out() {
        use std::os::unix::net::UnixStream;
        let (client, _server) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(client).unwrap();
        let mut queue = conn.new_event_queue::<State>();
        conn.display().sync(&queue.handle(), ());

        let deadline = Instant::now() + Duration::from_millis(5);
        let err = wait_until(
            &mut queue,
            &mut State::default(),
            deadline,
            "test sync",
            |state| Ok(state.synced.then_some(())),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "timed out waiting for test sync");
    }

    #[test]
    fn invalid_dimensions_do_not_fit_wayland_shm_arguments() {
        for (width, height) in [
            (0, 1),
            (1, 0),
            (u32::MAX, 1),
            (1, u32::MAX),
            (1 << 29, 1),
            (1 << 28, 2),
        ] {
            assert!(BufferSpec::new(width, height).is_err());
        }
        assert_eq!(BufferSpec::new(3840, 2160).unwrap().stride, 15_360);
    }

    #[test]
    fn shm_image_preserves_alpha_in_straight_bgra() {
        let file = tempfile().unwrap();
        file.write_all_at(&[10, 20, 30, 255, 5, 15, 30, 51, 0, 0, 0, 0], 0)
            .unwrap();
        let image = BufferSpec::new(3, 1).unwrap().read_image(&file).unwrap();
        assert_eq!(image.format, Format::Argb8888);
        assert_eq!((image.width, image.height, image.stride), (3, 1, 12));
        assert_eq!(image.data, [10, 20, 30, 255, 25, 75, 150, 51, 0, 0, 0, 0]);
    }
}

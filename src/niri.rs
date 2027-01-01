//! Window identity, geometry and navigation via niri's JSON IPC socket.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error;
use std::io::{BufRead, BufReader, ErrorKind, Write};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::geometry::LogicalRect;
#[cfg(feature = "window-ipc-capture")]
use crate::image::{self, Image};
use crate::image::{WindowCollage, WindowPixels};
use crate::niri_appearance::{Appearance, NiriAppearance, WindowFacts};
use crate::wayland::selection::{badge, WindowBadge, WindowNavigation};
use crate::wayland::selection::{NativeHighlight, PickerLayout};

const IPC_TIMEOUT: Duration = Duration::from_secs(5);
const PICKER_SETTLE_TIME: Duration = Duration::from_millis(350);
const PICKER_LAYERS_TIMEOUT: Duration = Duration::from_millis(100);

pub(crate) struct NiriIpc {
    path: PathBuf,
    commands: BufReader<UnixStream>,
}

#[derive(Deserialize)]
enum Response {
    Version(String),
    OverviewState { is_open: bool },
    Outputs(HashMap<String, Output>),
    Workspaces(Vec<Workspace>),
    Windows(Vec<Window>),
    Layers(Vec<LayerSurface>),
    Handled,
}

#[derive(Deserialize)]
struct LayerSurface {
    namespace: String,
    output: String,
    layer: String,
}

#[derive(Deserialize)]
struct Output {
    logical: Option<LogicalOutput>,
}

#[derive(Deserialize)]
struct LogicalOutput {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    scale: f64,
}

impl LogicalOutput {
    fn rect(&self) -> LogicalRect {
        LogicalRect {
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
        }
    }
}

#[derive(Deserialize)]
struct Workspace {
    id: u64,
    idx: u8,
    output: Option<String>,
    is_active: bool,
    is_focused: bool,
    active_window_id: Option<u64>,
    name: Option<String>,
}

#[derive(Deserialize)]
struct Window {
    id: u64,
    workspace_id: Option<u64>,
    layout: WindowLayout,
    app_id: Option<String>,
    title: Option<String>,
    #[serde(default)]
    is_floating: bool,
    #[serde(default)]
    is_urgent: bool,
}

impl Window {
    fn is_interactively_moving(&self) -> bool {
        // niri removes the tile from its workspace while the pointer holds it.
        self.workspace_id.is_none() && self.layout.tile_pos_in_workspace_view.is_none()
    }

    fn tiled_column(&self) -> Option<(u64, usize)> {
        if self.is_floating {
            return None;
        }
        Some((self.workspace_id?, self.layout.pos_in_scrolling_layout?.0))
    }
}

#[derive(Deserialize)]
struct WindowLayout {
    tile_pos_in_workspace_view: Option<(f64, f64)>,
    tile_size: (f64, f64),
    window_size: (u32, u32),
    pos_in_scrolling_layout: Option<(usize, usize)>,
}

pub(crate) struct WindowLayoutSnapshot {
    outputs: HashMap<String, Output>,
    workspaces: Vec<Workspace>,
    windows: Vec<Window>,
    overview: bool,
}

#[derive(Default)]
pub(crate) struct PickerMotion {
    windows: HashMap<u64, WindowMotion>,
}

struct WindowMotion {
    placement: WindowPlacement,
    settles_at: Option<Instant>,
}

#[derive(PartialEq)]
struct WindowPlacement {
    workspace: Option<u64>,
    visible_output_origin: Option<(i32, i32)>,
    tile: Option<(f64, f64)>,
}

pub(crate) struct LayoutEvents {
    stream: BufReader<UnixStream>,
    line: Vec<u8>,
}

pub(crate) struct PickerAppearance {
    source: Option<AppearanceSource>,
    pub(crate) current: Option<NiriAppearance>,
}

struct AppearanceSource {
    path: PathBuf,
    system_fallback: Option<PathBuf>,
    home: Option<PathBuf>,
}

#[derive(Default)]
struct ConfigEnvironment {
    config: Option<PathBuf>,
    config_home: Option<PathBuf>,
    home: Option<PathBuf>,
}

impl ConfigEnvironment {
    fn local() -> Self {
        let path = |key| {
            std::env::var_os(key)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        Self {
            config: path("NIRI_CONFIG"),
            config_home: path("XDG_CONFIG_HOME"),
            home: std::env::home_dir(),
        }
    }

    fn from_process(process: &Path, explicit: bool) -> std::io::Result<Self> {
        // /proc exposes the initial environment, even after niri removes
        // NIRI_CONFIG from what it passes to children. Retain only path values.
        let mut stream = BufReader::new(std::fs::File::open(process.join("environ"))?);
        let mut paths = Self::default();
        let mut entry = Vec::new();
        while stream.read_until(0, &mut entry)? != 0 {
            let value = |key: &[u8]| {
                let bytes = entry.strip_prefix(key)?;
                let bytes = bytes.strip_suffix(b"\0").unwrap_or(bytes);
                (!bytes.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
            };
            paths.home = paths.home.or_else(|| value(b"HOME="));
            if explicit && paths.home.is_some() {
                break;
            }
            if !explicit {
                paths.config = paths.config.or_else(|| value(b"NIRI_CONFIG="));
                paths.config_home = paths.config_home.or_else(|| value(b"XDG_CONFIG_HOME="));
                if paths.home.is_some() && paths.config.is_some() && paths.config_home.is_some() {
                    break;
                }
            }
            entry.clear();
        }
        Ok(paths)
    }

    fn appearance_source(
        self,
        cli: Option<PathBuf>,
        cwd: impl FnOnce() -> Option<PathBuf>,
    ) -> Option<AppearanceSource> {
        let home = self.home.filter(|path| path.is_absolute());
        if let Some(path) = cli.or(self.config) {
            let path = if path.is_absolute() {
                path
            } else {
                cwd()?.join(path)
            };
            return Some(AppearanceSource {
                path,
                system_fallback: None,
                home,
            });
        }

        let system = PathBuf::from("/etc/niri/config.kdl");
        let config_home = self
            .config_home
            .filter(|path| path.is_absolute())
            .or_else(|| home.as_ref().map(|path| path.join(".config")));
        let (path, system_fallback) = match config_home {
            Some(dir) => (dir.join("niri/config.kdl"), Some(system)),
            None => (system, None),
        };
        Some(AppearanceSource {
            path,
            system_fallback,
            home,
        })
    }
}

impl AppearanceSource {
    fn load(&self) -> Result<NiriAppearance, Box<dyn Error>> {
        let path = match &self.system_fallback {
            Some(system) if !self.path.try_exists()? => system,
            _ => &self.path,
        };
        NiriAppearance::load_with_home(path, self.home.as_deref())
    }
}

fn config_argument(cmdline: &[u8]) -> Option<PathBuf> {
    let mut args = cmdline
        .strip_suffix(b"\0")
        .unwrap_or(cmdline)
        .split(|byte| *byte == 0)
        .skip(1);
    while let Some(arg) = args.next() {
        if arg == b"--" {
            break;
        }
        let value = if arg == b"-c" || arg == b"--config" {
            args.next()
        } else {
            arg.strip_prefix(b"--config=").or_else(|| {
                let value = arg.strip_prefix(b"-c")?;
                Some(value.strip_prefix(b"=").unwrap_or(value))
            })
        };
        if let Some(value) = value {
            return Some(PathBuf::from(std::ffi::OsStr::from_bytes(value)));
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn peer_process(socket: &UnixStream) -> Option<PathBuf> {
    // Use the kernel-reported PID so a socket symlink or a stale name cannot
    // point discovery at an unrelated process's command line or environment.
    let mut peer: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of_val(&peer) as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut peer as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    (result == 0 && peer.pid > 0).then(|| PathBuf::from(format!("/proc/{}", peer.pid)))
}

impl NiriIpc {
    pub(crate) fn picker_appearance(&self, explicit: Option<&Path>) -> PickerAppearance {
        let source = if let Some(path) = explicit {
            Some(AppearanceSource {
                path: path.to_owned(),
                system_fallback: None,
                home: std::env::home_dir().filter(|path| path.is_absolute()),
            })
        } else {
            self.discover_appearance_source()
        };
        PickerAppearance {
            source,
            current: None,
        }
    }

    fn discover_appearance_source(&self) -> Option<AppearanceSource> {
        #[cfg(target_os = "linux")]
        if let Some(process) = peer_process(self.commands.get_ref()) {
            if let Ok(cmdline) = std::fs::read(process.join("cmdline")) {
                let cli = config_argument(&cmdline);
                // Once the process's choice is known, a broken path is not
                // permission to read somebody else's config instead.
                let environment = ConfigEnvironment::from_process(&process, cli.is_some());
                if environment.is_ok() || cli.is_some() {
                    return environment.unwrap_or_default().appearance_source(cli, || {
                        std::fs::read_link(process.join("cwd"))
                            .ok()
                            .filter(|cwd| cwd.is_absolute())
                    });
                }
            }
        }
        // An IPC path switch (load-config-file --path) isn't exposed in the
        // event stream. Discovery can only recover the launch configuration.
        ConfigEnvironment::local().appearance_source(None, || std::env::current_dir().ok())
    }

    pub(crate) fn connect() -> Result<Self, Box<dyn Error>> {
        let path = PathBuf::from(
            std::env::var_os("NIRI_SOCKET")
                .ok_or("window capture needs a running niri session ($NIRI_SOCKET is not set)")?,
        );
        let mut commands = open_socket(&path)?;
        let Response::Version(version) = request(&mut commands, json!("Version"))? else {
            return Err("unexpected niri Version reply".into());
        };
        require_picker_version(&version)?;
        Ok(Self { path, commands })
    }

    pub(crate) fn layout(&mut self) -> Result<WindowLayoutSnapshot, Box<dyn Error>> {
        let overview = match request(&mut self.commands, json!("OverviewState"))? {
            Response::OverviewState { is_open } => is_open,
            _ => return Err("unexpected niri OverviewState reply".into()),
        };
        let Response::Outputs(outputs) = request(&mut self.commands, json!("Outputs"))? else {
            return Err("unexpected niri Outputs reply".into());
        };
        let Response::Workspaces(workspaces) = request(&mut self.commands, json!("Workspaces"))?
        else {
            return Err("unexpected niri Workspaces reply".into());
        };
        let Response::Windows(windows) = request(&mut self.commands, json!("Windows"))? else {
            return Err("unexpected niri Windows reply".into());
        };
        Ok(WindowLayoutSnapshot {
            outputs,
            workspaces,
            windows,
            overview,
        })
    }

    pub(crate) fn picker_layout(
        &mut self,
        motion: &mut PickerMotion,
        config: Option<&NiriAppearance>,
        now: Instant,
    ) -> Result<PickerLayout, Box<dyn Error>> {
        let layout = self.layout()?;
        Ok(motion.update_with_layers(&layout, config, now, |output| {
            self.picker_layers_are_clear(output).unwrap_or(false)
        }))
    }

    fn picker_layers_are_clear(&self, output: &str) -> Result<bool, Box<dyn Error>> {
        // A slow optional query must not delay interaction for the full IPC
        // timeout or leave an unmatched reply on the regular command socket.
        let mut socket = open_socket(&self.path)?;
        socket
            .get_ref()
            .set_read_timeout(Some(PICKER_LAYERS_TIMEOUT))?;
        socket
            .get_ref()
            .set_write_timeout(Some(PICKER_LAYERS_TIMEOUT))?;
        let Response::Layers(layers) = request(&mut socket, json!("Layers"))? else {
            return Err("unexpected niri Layers reply".into());
        };
        Ok(layers.iter().all(|layer| {
            layer.output != output
                || (layer.namespace == "screenshot-selection" && layer.layer == "Overlay")
        }))
    }

    fn event_stream(&self) -> Result<BufReader<UnixStream>, Box<dyn Error>> {
        let mut events = open_socket(&self.path)?;
        if !matches!(
            request(&mut events, json!("EventStream"))?,
            Response::Handled
        ) {
            return Err("unexpected niri EventStream reply".into());
        }
        Ok(events)
    }

    pub(crate) fn watch_layout(&self) -> Result<LayoutEvents, Box<dyn Error>> {
        let stream = self.event_stream()?;
        stream.get_ref().set_nonblocking(true)?;
        Ok(LayoutEvents {
            stream,
            line: Vec::new(),
        })
    }

    pub(crate) fn navigate(&mut self, direction: WindowNavigation) -> Result<(), Box<dyn Error>> {
        let action = match direction {
            WindowNavigation::Left => "FocusColumnOrMonitorLeft",
            WindowNavigation::Right => "FocusColumnOrMonitorRight",
            WindowNavigation::Up => "FocusWorkspaceUp",
            WindowNavigation::Down => "FocusWorkspaceDown",
        };
        request(&mut self.commands, json!({"Action": {(action): {}}}))?;
        Ok(())
    }

    #[cfg(feature = "window-ipc-capture")]
    pub(crate) fn capture_windows(
        &mut self,
        ids: &[u64],
    ) -> Result<HashMap<u64, Image>, Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let directory_path = directory.path().canonicalize()?;
        // A separate connection receives completion events; the action reply
        // only acknowledges dispatch, while niri encodes the PNG asynchronously.
        let mut events = self.event_stream()?;

        let mut images = HashMap::new();
        for &id in ids {
            let path = directory_path.join(format!("window-{id}.png"));
            let path_str = path.to_str().ok_or("niri needs a UTF-8 temporary path")?;
            let action = json!({ "Action": { "ScreenshotWindow": {
                "id": id,
                "write_to_disk": true,
                "show_pointer": false,
                "send_notification": false,
                "path": path_str,
            } } });
            let result = request(&mut self.commands, action).and_then(|response| {
                if !matches!(response, Response::Handled) {
                    return Err("unexpected niri ScreenshotWindow reply".into());
                }
                wait_for_screenshot(&mut events, path_str)?;
                image::read_rgba_png(&path)
            });
            let image =
                result.map_err(|err| format!("could not capture niri window {id}: {err}"))?;
            images.insert(id, image);
        }
        Ok(images)
    }
}

impl LayoutEvents {
    pub(crate) fn changed(
        &mut self,
        appearance: &mut PickerAppearance,
    ) -> Result<bool, Box<dyn Error>> {
        let mut changed = false;
        let mut config_failed = None;
        loop {
            match self.stream.read_until(b'\n', &mut self.line) {
                Ok(0) => return Err("niri closed the layout event stream".into()),
                Ok(_) => {
                    let event: Value = serde_json::from_slice(&self.line)?;
                    self.line.clear();
                    if let Some(failed) = event["ConfigLoaded"]["failed"].as_bool() {
                        config_failed = Some(failed);
                    }
                    changed |= [
                        "WindowsChanged",
                        "WindowOpenedOrChanged",
                        "WindowClosed",
                        "WindowLayoutsChanged",
                        "WorkspacesChanged",
                        "WorkspaceActivated",
                        "WorkspaceActiveWindowChanged",
                        "OverviewOpenedOrClosed",
                    ]
                    .iter()
                    .any(|kind| event.get(kind).is_some());
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(err.into()),
            }
        }
        // The first ConfigLoaded event reports the compositor's last load
        // attempt. If more are queued, only the newest reports on-disk state.
        // A failed compositor reload or a local read error keeps the last good
        // snapshot. An ordinary layout refresh never reads the configuration.
        if config_failed == Some(false) {
            if let Some(config) = appearance
                .source
                .as_ref()
                .and_then(|source| source.load().ok())
            {
                appearance.current = Some(config);
                changed = true;
            }
        }
        Ok(changed)
    }
}

fn open_socket(path: &Path) -> Result<BufReader<UnixStream>, Box<dyn Error>> {
    let socket =
        UnixStream::connect(path).map_err(|err| format!("could not connect to niri IPC: {err}"))?;
    socket.set_read_timeout(Some(IPC_TIMEOUT))?;
    socket.set_write_timeout(Some(IPC_TIMEOUT))?;
    Ok(BufReader::new(socket))
}

fn require_picker_version(version: &str) -> Result<(), Box<dyn Error>> {
    let release = version.split_whitespace().next().unwrap_or_default();
    let mut parts = release.split('.').map(str::parse::<u32>);
    // niri 26.04 has native window capture, but does not report tiled positions.
    if matches!((parts.next(), parts.next()), (Some(Ok(year)), Some(Ok(month))) if (year, month) >= (26, 12))
    {
        Ok(())
    } else {
        Err(format!("window capture requires niri 26.12 or newer (running {version})").into())
    }
}

fn request(socket: &mut BufReader<UnixStream>, request: Value) -> Result<Response, Box<dyn Error>> {
    writeln!(socket.get_mut(), "{request}")?;
    let reply: Result<Response, String> = serde_json::from_str(&read_line(socket)?)?;
    reply.map_err(Into::into)
}

fn read_line(socket: &mut BufReader<UnixStream>) -> Result<String, Box<dyn Error>> {
    let mut line = String::new();
    if socket.read_line(&mut line)? == 0 {
        return Err("niri closed the IPC connection".into());
    }
    Ok(line)
}

#[cfg(any(test, feature = "window-ipc-capture"))]
fn wait_for_screenshot(
    events: &mut BufReader<UnixStream>,
    path: &str,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + IPC_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("timed out waiting for niri to save the window PNG".into());
        }
        events.get_ref().set_read_timeout(Some(remaining))?;
        let event: Value = serde_json::from_str(&read_line(events)?)?;
        if event["ScreenshotCaptured"]["path"].as_str() == Some(path) {
            return Ok(());
        }
    }
}

impl PickerMotion {
    #[cfg(test)]
    fn update(
        &mut self,
        layout: &WindowLayoutSnapshot,
        config: Option<&NiriAppearance>,
        now: Instant,
    ) -> PickerLayout {
        self.update_with_layers(layout, config, now, |_| false)
    }

    fn update_with_layers(
        &mut self,
        layout: &WindowLayoutSnapshot,
        config: Option<&NiriAppearance>,
        now: Instant,
        layers_are_clear: impl FnOnce(&str) -> bool,
    ) -> PickerLayout {
        let visible_output_origins: HashMap<_, _> = layout
            .workspaces
            .iter()
            .filter(|workspace| workspace.is_active)
            .filter_map(|workspace| {
                let output = layout.output(workspace)?;
                Some((workspace.id, (output.x, output.y)))
            })
            .collect();
        self.windows = layout
            .windows
            .iter()
            .map(|window| {
                let placement = WindowPlacement {
                    workspace: window.workspace_id,
                    visible_output_origin: window
                        .workspace_id
                        .and_then(|id| visible_output_origins.get(&id).copied()),
                    tile: window.layout.tile_pos_in_workspace_view,
                };
                // IPC reports resting positions even while niri animates. After
                // a move, drop, or arrival from a hidden workspace, wait for a
                // quiet interval and a fresh snapshot before drawing the tile.
                let settles_at = self
                    .windows
                    .get(&window.id)
                    .filter(|_| {
                        placement.visible_output_origin.is_some() && placement.tile.is_some()
                    })
                    .and_then(|previous| {
                        if previous.placement != placement {
                            Some(now + PICKER_SETTLE_TIME)
                        } else {
                            previous.settles_at.filter(|&deadline| now < deadline)
                        }
                    });
                (
                    window.id,
                    WindowMotion {
                        placement,
                        settles_at,
                    },
                )
            })
            .collect();

        // The workspace can report a replacement active window during the move.
        // Its outline could be drawn over the tile held by the pointer.
        layout.picker_layout(
            config.filter(|_| !layout.has_interactive_move()),
            |id| {
                self.windows.get(&id).is_some_and(|window| {
                    window.placement.visible_output_origin.is_some() && window.settles_at.is_none()
                })
            },
            layers_are_clear,
        )
    }

    pub(crate) fn refresh_due(&self, now: Instant) -> bool {
        self.windows
            .values()
            .any(|window| window.settles_at.is_some_and(|deadline| now >= deadline))
    }
}

impl WindowLayoutSnapshot {
    pub(crate) fn has_window(&self, id: u64) -> bool {
        self.windows.iter().any(|window| window.id == id)
    }

    pub(crate) fn has_interactive_move(&self) -> bool {
        // A tiled window outside the viewport still belongs to a workspace.
        self.windows.iter().any(Window::is_interactively_moving)
    }

    pub(crate) fn active_window(&self) -> Option<u64> {
        // The picker owns the Wayland keyboard, so FocusedWindow can be null.
        // The layout still reports the activity of each workspace separately.
        self.workspaces
            .iter()
            .find(|workspace| workspace.is_focused)?
            .active_window_id
            .filter(|&id| self.has_window(id))
    }

    fn appearance(
        &self,
        config: &NiriAppearance,
        workspace: &Workspace,
        window: &Window,
    ) -> Appearance {
        let active = workspace.active_window_id == Some(window.id);
        config.for_window(
            workspace.name.as_deref(),
            &WindowFacts {
                app_id: window.app_id.as_deref(),
                title: window.title.as_deref(),
                focused: active && workspace.is_focused,
                active: active && workspace.is_focused,
                active_in_column: self.active_in_column(workspace, window),
                floating: window.is_floating,
                urgent: window.is_urgent,
            },
        )
    }

    fn active_in_column(&self, workspace: &Workspace, window: &Window) -> Option<bool> {
        if window.is_floating {
            return Some(true);
        }
        let column = window.tiled_column()?;
        if workspace.active_window_id == Some(window.id) {
            return Some(true);
        }
        let mut others = self
            .windows
            .iter()
            .filter(|other| other.id != window.id && other.tiled_column() == Some(column))
            .peekable();
        if others.peek().is_none() {
            return Some(true);
        }
        // The workspace only reveals the active tile of its own active
        // column, and reveals no active tiled column when a float has focus.
        others
            .any(|other| workspace.active_window_id == Some(other.id))
            .then_some(false)
    }

    fn picker_layout(
        &self,
        config: Option<&NiriAppearance>,
        show_window: impl Fn(u64) -> bool,
        layers_are_clear: impl FnOnce(&str) -> bool,
    ) -> PickerLayout {
        if self.overview {
            return PickerLayout::default();
        }
        let highlights = config.and_then(|config| {
            let workspace = self
                .workspaces
                .iter()
                .find(|workspace| workspace.is_focused)?;
            let id = workspace.active_window_id.filter(|&id| show_window(id))?;
            let window = self
                .windows
                .iter()
                .find(|window| window.id == id && window.workspace_id == Some(workspace.id))?;
            let output = self.output(workspace)?;
            let (x, y) = window.layout.tile_pos_in_workspace_view?;
            let (w, h) = window.layout.tile_size;
            // niri suppresses the ring on a fullscreen/maximized tile. IPC
            // does not expose that state here, but an output-sized tile has no
            // exposed outside ring (and should not pick up a synthetic one).
            if x <= 0. && y <= 0. && w >= f64::from(output.width) && h >= f64::from(output.height) {
                return None;
            }
            let mut appearance = self.appearance(config, workspace, window);
            if window.is_urgent
                || !appearance.needs_ring_background()
                || !self.outer_ring_is_clear(workspace.id, window, output, appearance.ring.width)
                || !workspace.output.as_deref().is_some_and(layers_are_clear)
            {
                appearance.workspace_background = None;
            }
            Some(NativeHighlight {
                output: output.rect(),
                tile: [x as f32, y as f32, w as f32, h as f32],
                appearance,
                urgent: window.is_urgent,
            })
        });
        PickerLayout {
            badges: self.badges(show_window),
            highlight: highlights,
        }
    }

    fn outer_ring_is_clear(
        &self,
        workspace: u64,
        window: &Window,
        output: &LogicalOutput,
        width: f32,
    ) -> bool {
        let Some((x, y)) = window.layout.tile_pos_in_workspace_view else {
            return false;
        };
        let (w, h) = window.layout.tile_size;
        if w <= 0. || h <= 0. || !output.scale.is_finite() || output.scale <= 0. {
            return false;
        }
        let width = (f64::from(width) * output.scale).round().max(1.) / output.scale;
        let right = x + w;
        let bottom = y + h;
        let [left, top, far_right, far_bottom] =
            [x - width, y - width, right + width, bottom + width];
        let ring = [
            [left, top, far_right, y],
            [left, bottom, far_right, far_bottom],
            [left, y, x, bottom],
            [right, y, far_right, bottom],
        ];
        let visible = ring.into_iter().filter_map(|[l, t, r, b]| {
            let [l, t, r, b] = [
                l.max(0.),
                t.max(0.),
                r.min(output.width.into()),
                b.min(output.height.into()),
            ];
            (l < r && t < b).then_some([l, t, r, b])
        });
        let mut any_visible = false;
        for [l, t, r, b] in visible {
            any_visible = true;
            let intersects = self.windows.iter().any(|other| {
                if other.id == window.id || other.workspace_id != Some(workspace) {
                    return false;
                }
                // IPC only bounds tiles, not their client popups or pixels
                // outside window geometry. Offscreen tiles omit a position.
                other
                    .layout
                    .tile_pos_in_workspace_view
                    .is_some_and(|(x, y)| {
                        let (w, h) = other.layout.tile_size;
                        x < r && l < x + w && y < b && t < y + h
                    })
            });
            if intersects {
                return false;
            }
        }
        any_visible
    }

    pub(crate) fn capture_corners(
        &self,
        ids: &HashSet<u64>,
        config: &NiriAppearance,
    ) -> HashMap<u64, (WindowPixels, [f32; 4])> {
        self.windows
            .iter()
            .filter(|window| ids.contains(&window.id))
            .filter_map(|window| {
                let workspace = self
                    .workspaces
                    .iter()
                    .find(|workspace| Some(workspace.id) == window.workspace_id)?;
                let output = self.output(workspace)?;
                let (width, height) = window.layout.window_size;
                // Match niri's unclipped fullscreen path when the window fills the output.
                if width >= output.width as u32 && height >= output.height as u32 {
                    return None;
                }
                let appearance = self.appearance(config, workspace, window);
                (appearance.clip && appearance.radii != [0.; 4]).then_some((
                    window.id,
                    (
                        WindowPixels {
                            width,
                            height,
                            scale: output.scale,
                        },
                        appearance.radii,
                    ),
                ))
            })
            .collect()
    }

    fn output(&self, workspace: &Workspace) -> Option<&LogicalOutput> {
        self.outputs
            .get(workspace.output.as_ref()?)?
            .logical
            .as_ref()
    }

    fn badges(&self, show_window: impl Fn(u64) -> bool) -> Vec<WindowBadge> {
        let active: HashMap<_, _> = self
            .workspaces
            .iter()
            .filter(|ws| ws.is_active)
            .filter_map(|ws| Some((ws.id, (ws, self.output(ws)?))))
            .collect();
        let mut columns = HashMap::<_, Vec<_>>::new();
        for window in &self.windows {
            if let Some(column) = window.tiled_column() {
                columns.entry(column).or_default().push(window);
            }
        }
        let needs_active: HashSet<_> = columns
            .into_iter()
            .filter_map(|(column, windows)| {
                if windows.len() == 1 {
                    return None;
                }
                // Tabbed tiles share a Y origin even if their widths and X
                // positions differ. If only one tile reports a position, its
                // sibling could be a differently sized tab just off screen.
                let mut tops = windows
                    .iter()
                    .filter_map(|window| window.layout.tile_pos_in_workspace_view.map(|(_, y)| y));
                let stacked = tops.next().is_some_and(|top| tops.any(|y| y != top));
                (!stacked).then_some(column)
            })
            .collect();
        let mut windows: Vec<_> = self.windows.iter().filter(|w| show_window(w.id)).collect();
        windows.sort_unstable_by_key(|window| window.id);
        let mut badges = Vec::<WindowBadge>::new();
        for window in windows {
            let Some((workspace, output)) = window.workspace_id.and_then(|id| active.get(&id))
            else {
                continue;
            };
            if Some(window.id) != workspace.active_window_id
                && window
                    .tiled_column()
                    .is_some_and(|column| needs_active.contains(&column))
            {
                continue;
            }
            let Some((x, y)) = window.layout.tile_pos_in_workspace_view else {
                continue;
            };
            let (width, height) = window.layout.tile_size;
            let left = x.max(0.0);
            let top = y.max(0.0);
            let right = (x + width).min(f64::from(output.width));
            let bottom = (y + height).min(f64::from(output.height));
            let diameter = badge::diameter(output.rect());
            let size = (right - left)
                .min(bottom - top)
                .min(f64::from(diameter))
                .floor() as i32;
            if size < 8 {
                continue;
            }
            let x = output.x + ((left + right - f64::from(size)) / 2.0).round() as i32;
            let max_y = output.y + bottom.floor() as i32 - size;
            let y = (output.y + top.ceil() as i32 + 10).min(max_y);
            let mut rect = LogicalRect {
                x,
                y,
                width: size,
                height: size,
            };
            // Windows can overlap (floating windows, for example). Keep their
            // controls independently reachable if there is room in the tile.
            while badges
                .iter()
                .any(|badge| badge.rect.intersection(rect).is_some())
            {
                rect.y += size + 3;
            }
            if rect.y <= max_y {
                badges.push(WindowBadge {
                    id: window.id,
                    rect,
                });
            }
        }
        badges
    }

    pub(crate) fn collage(&self, ids: &HashSet<u64>) -> WindowCollage {
        let mut screens = BTreeMap::<_, (_, Vec<_>)>::new();
        let mut pixels = HashMap::new();
        for workspace in &self.workspaces {
            let Some(output) = self.output(workspace) else {
                continue;
            };
            let selected: Vec<_> = self
                .windows
                .iter()
                .filter(|window| {
                    window.workspace_id == Some(workspace.id) && ids.contains(&window.id)
                })
                .collect();
            if !selected.is_empty() {
                for window in &selected {
                    let (width, height) = window.layout.window_size;
                    pixels.insert(
                        window.id,
                        WindowPixels {
                            width,
                            height,
                            scale: output.scale,
                        },
                    );
                }
                screens
                    .entry(
                        workspace
                            .output
                            .as_deref()
                            .expect("workspace has an output"),
                    )
                    .or_insert_with(|| (output.rect(), Vec::new()))
                    .1
                    .push((workspace.idx, workspace_collage(selected)));
            }
        }
        let groups: Vec<_> = screens
            .into_values()
            .map(|(rect, mut workspaces)| {
                workspaces.sort_by_key(|(index, _)| *index);
                let group =
                    WindowCollage::Column(workspaces.into_iter().map(|(_, group)| group).collect());
                (rect, group)
            })
            .collect();
        if pixels.len() > 1 {
            WindowCollage::Screens {
                layout: Box::new(arrange_screens(groups)),
                pixels,
            }
        } else {
            WindowCollage::Column(groups.into_iter().map(|(_, group)| group).collect())
        }
    }
}

/// Split monitors along their actual horizontal/vertical separations. The
/// split direction is retained, but the distance between monitors is removed.
fn arrange_screens(mut screens: Vec<(LogicalRect, WindowCollage)>) -> WindowCollage {
    if screens.len() == 1 {
        return screens.pop().unwrap().1;
    }
    let axis = |r: LogicalRect, horizontal| {
        if horizontal {
            (r.x, r.right())
        } else {
            (r.y, r.bottom())
        }
    };
    let mut best = None;
    for horizontal in [true, false] {
        let mut spans: Vec<_> = screens
            .iter()
            .map(|(rect, _)| axis(*rect, horizontal))
            .collect();
        spans.sort_unstable();
        let mut end = spans[0].1;
        for (i, &(start, next_end)) in spans.iter().enumerate().skip(1) {
            if start >= end {
                let score = (i.min(spans.len() - i), start - end);
                if best.is_none_or(|(previous, _, _)| score > previous) {
                    best = Some((score, horizontal, start));
                }
            }
            end = end.max(next_end);
        }
    }
    let (horizontal, groups) = if let Some((_, horizontal, cut)) = best {
        let (first, second) = screens
            .into_iter()
            .partition(|(rect, _)| axis(*rect, horizontal).0 < cut);
        (
            horizontal,
            vec![arrange_screens(first), arrange_screens(second)],
        )
    } else {
        // Overlapping/clone layouts have no separating line. Retain each
        // capture and order it by output origin instead of painting over one.
        screens.sort_by_key(|(rect, _)| (rect.x, rect.y));
        (true, screens.into_iter().map(|(_, group)| group).collect())
    };
    if horizontal {
        WindowCollage::Row(groups)
    } else {
        WindowCollage::Column(groups)
    }
}

fn workspace_collage(windows: Vec<&Window>) -> WindowCollage {
    let mut columns = BTreeMap::<usize, Vec<_>>::new();
    let mut floating = Vec::new();
    for window in windows {
        if let Some((column, tile)) = window.layout.pos_in_scrolling_layout {
            columns.entry(column).or_default().push((tile, window));
        } else {
            floating.push(window);
        }
    }
    let mut groups: Vec<_> = columns
        .into_values()
        .map(|mut column| {
            column.sort_by_key(|(tile, _)| *tile);
            let x = column
                .iter()
                .find_map(|(_, win)| win.layout.tile_pos_in_workspace_view.map(|(x, _)| x));
            let group = WindowCollage::Column(
                column
                    .into_iter()
                    .map(|(_, win)| WindowCollage::Window(win.id))
                    .collect(),
            );
            (x, group)
        })
        .collect();
    for (x, group) in floating_columns(&floating) {
        // A tile outside the viewport has no x coordinate. Leave tiled
        // columns in niri's order, inserting floats next to the visible ones.
        let index = groups
            .iter()
            .position(|(other, _)| other.is_some_and(|other| other > x))
            .unwrap_or(groups.len());
        groups.insert(index, (Some(x), group));
    }
    WindowCollage::Row(groups.into_iter().map(|(_, group)| group).collect())
}

/// Floating windows have no column index. Pack vertically when their bodies
/// are above/below one another and their horizontal centers share a column.
fn floating_columns(windows: &[&Window]) -> Vec<(f64, WindowCollage)> {
    let mut positions: Vec<_> = windows
        .iter()
        .map(|window| {
            let (x, y) = window.layout.tile_pos_in_workspace_view.unwrap_or_default();
            let (width, height) = window.layout.tile_size;
            (x, y, x + width / 2.0, y + height, window.id)
        })
        .collect();
    positions.sort_by(|a, b| {
        a.1.total_cmp(&b.1)
            .then_with(|| a.0.total_cmp(&b.0))
            .then(a.4.cmp(&b.4))
    });

    let mut columns: Vec<(f64, f64, f64, Vec<WindowCollage>)> = Vec::new();
    for (left, top, center, bottom, id) in positions {
        let column = columns.iter_mut().find(|(x, anchor, last_bottom, _)| {
            *last_bottom <= top && left <= *anchor && *x <= center
        });
        if let Some((_, _, last_bottom, windows)) = column {
            *last_bottom = bottom;
            windows.push(WindowCollage::Window(id));
        } else {
            columns.push((left, center, bottom, vec![WindowCollage::Window(id)]));
        }
    }
    columns.sort_by(|a, b| a.0.total_cmp(&b.0));
    columns
        .into_iter()
        .map(|(x, _, _, windows)| (x, WindowCollage::Column(windows)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(
        id: u64,
        workspace_id: u64,
        pos: Option<(f64, f64)>,
        column: usize,
        tile: usize,
    ) -> Window {
        Window {
            id,
            workspace_id: Some(workspace_id),
            app_id: None,
            title: None,
            is_floating: false,
            is_urgent: false,
            layout: WindowLayout {
                tile_pos_in_workspace_view: pos,
                tile_size: (40.0, 50.0),
                window_size: (40, 50),
                pos_in_scrolling_layout: Some((column, tile)),
            },
        }
    }

    fn picker_snapshot(windows: Vec<Window>, active_window_id: u64) -> WindowLayoutSnapshot {
        WindowLayoutSnapshot {
            outputs: serde_json::from_value(json!({
                "screen": { "logical": { "x": 0, "y": 0, "width": 240, "height": 180, "scale": 1.5 } },
            }))
            .unwrap(),
            workspaces: vec![Workspace {
                id: 1,
                idx: 1,
                output: Some("screen".into()),
                is_active: true,
                is_focused: true,
                active_window_id: Some(active_window_id),
                name: None,
            }],
            windows,
            overview: false,
        }
    }

    fn badge_ids(layout: &PickerLayout) -> Vec<u64> {
        layout.badges.iter().map(|badge| badge.id).collect()
    }

    #[test]
    fn compositor_config_uses_explicit_paths_before_its_default_directory() {
        let environment = || ConfigEnvironment {
            config: Some("from-environment.kdl".into()),
            config_home: Some("/from-xdg".into()),
            home: Some("/from-home".into()),
        };
        for cmdline in [
            &b"niri\0-c\0some dir/config.kdl\0"[..],
            b"niri\0--config\0some dir/config.kdl\0",
            b"niri\0--config=some dir/config.kdl\0",
            b"niri\0-csome dir/config.kdl\0",
        ] {
            let source = environment()
                .appearance_source(config_argument(cmdline), || Some("/launch".into()))
                .unwrap();
            assert_eq!(source.path, Path::new("/launch/some dir/config.kdl"));
            assert!(source.system_fallback.is_none());
        }
        let cli = config_argument(b"niri\0--session\0--\0other\0--config=ignored\0");
        let source = environment()
            .appearance_source(cli, || Some("/launch".into()))
            .unwrap();
        assert_eq!(source.path, Path::new("/launch/from-environment.kdl"));
        assert!(environment().appearance_source(None, || None).is_none());
        let source = ConfigEnvironment {
            config: None,
            ..environment()
        }
        .appearance_source(None, || None)
        .unwrap();
        assert_eq!(source.path, Path::new("/from-xdg/niri/config.kdl"));
        assert_eq!(
            source.system_fallback.as_deref(),
            Some(Path::new("/etc/niri/config.kdl"))
        );
    }

    #[test]
    fn picker_updates_and_captures_from_the_same_last_successful_config() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("picker.kdl");
        let (mut server, client) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        let ipc = NiriIpc {
            path: "unused.sock".into(),
            commands: BufReader::new(client.try_clone().unwrap()),
        };
        let mut events = LayoutEvents {
            stream: BufReader::new(client),
            line: Vec::new(),
        };
        let mut appearance = ipc.picker_appearance(Some(&path));
        let mut send = |appearance: &mut PickerAppearance, event: Value| {
            writeln!(server, "{event}").unwrap();
            events.changed(appearance).unwrap()
        };
        let config_event = |failed| json!({"ConfigLoaded": {"failed": failed}});
        let snapshot = picker_snapshot(vec![window(1, 1, Some((10., 10.)), 1, 1)], 1);
        let mut motion = PickerMotion::default();
        let now = Instant::now();
        let write = |color, radius| {
            std::fs::write(
                &path,
                format!(
                    "layout {{ focus-ring {{ active-color \"{color}\"; }}; }}\n\
                     window-rule {{ clip-to-geometry true; geometry-corner-radius {radius}; }}"
                ),
            )
            .unwrap();
        };
        let color = |picker: &PickerLayout| {
            picker
                .highlight
                .as_ref()
                .unwrap()
                .appearance
                .ring
                .active
                .from
                .to_rgba8()
        };

        write("red", 3);
        assert!(!send(&mut appearance, config_event(true))); // Initial load failed.
        let picker = motion.update(&snapshot, appearance.current.as_ref(), now);
        assert_eq!(badge_ids(&picker), vec![1]);
        assert!(picker.highlight.is_none());
        std::fs::remove_file(&path).unwrap();
        assert!(!send(&mut appearance, config_event(false))); // Explicit path is absent.
        assert!(appearance.current.is_none());

        write("red", 3);
        assert!(send(&mut appearance, config_event(false)));
        let first = motion.update(&snapshot, appearance.current.as_ref(), now);
        assert_eq!(color(&first), [255, 0, 0, 255]);

        write("blue", 9);
        assert!(send(
            &mut appearance,
            json!({"WindowLayoutsChanged": {"changes": []}})
        ));
        assert!(!send(&mut appearance, config_event(true)));
        let held = motion.update(&snapshot, appearance.current.as_ref(), now);
        assert_eq!(first.highlight, held.highlight);
        assert!(send(&mut appearance, config_event(false))); // Only style changed.
        let updated = motion.update(&snapshot, appearance.current.as_ref(), now);
        assert_eq!(first.badges, updated.badges);
        assert_eq!(color(&updated), [0, 0, 255, 255]);

        std::fs::write(path, "include \"missing.kdl\"").unwrap();
        assert!(!send(&mut appearance, config_event(false)));
        let held = motion.update(&snapshot, appearance.current.as_ref(), now);
        assert_eq!(updated.highlight, held.highlight);
        let corners =
            snapshot.capture_corners(&HashSet::from([1]), appearance.current.as_ref().unwrap());
        assert_eq!(corners[&1].1, [9.; 4]);
    }

    #[test]
    fn picker_only_checks_layers_when_the_visible_ring_can_use_a_background() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.kdl");
        let load = |config| {
            std::fs::write(&path, config).unwrap();
            NiriAppearance::load(&path).unwrap()
        };
        let translucent = load(
            r##"
                layout { background-color "#404040"; focus-ring { active-color "#ff000080"; }; }
                window-rule { clip-to-geometry true; }
            "##,
        );
        let opaque = load("window-rule { clip-to-geometry true; }");
        let unclipped = load(
            r##"
                prefer-no-csd
                layout { background-color "#404040"; focus-ring { active-color "#ff000080"; }; }
            "##,
        );
        let inactive_clear = load(
            r##"
                layout { focus-ring { active-color "#ff000080"; inactive-color "transparent"; }; }
                window-rule { clip-to-geometry true; }
            "##,
        );
        let mut snapshot = picker_snapshot(
            vec![
                window(1, 1, Some((10., 10.)), 1, 1),
                window(2, 1, Some((80., 10.)), 2, 1),
            ],
            1,
        );
        let now = Instant::now();
        let mut motion = PickerMotion::default();
        let background =
            |picker: PickerLayout| picker.highlight.unwrap().appearance.workspace_background;
        for config in [&opaque, &unclipped, &inactive_clear] {
            assert_eq!(
                background(
                    motion.update_with_layers(&snapshot, Some(config), now, |_| {
                        panic!("layout cannot use the background and must not query Layers")
                    })
                ),
                None
            );
        }
        assert_eq!(
            background(motion.update(&snapshot, Some(&translucent), now)),
            None
        );
        assert_eq!(
            background(
                motion.update_with_layers(&snapshot, Some(&translucent), now, |output| {
                    assert_eq!(output, "screen");
                    true
                })
            ),
            Some([64. / 255.; 3])
        );
        assert_eq!(
            background(motion.update_with_layers(&snapshot, Some(&translucent), now, |_| false)),
            None
        );

        // The second tile intersects only the outer strip, not the active tile.
        snapshot.windows[1].layout.tile_pos_in_workspace_view = Some((52., 10.));
        assert_eq!(
            background(
                motion.update_with_layers(&snapshot, Some(&translucent), now, |_| {
                    panic!("another tile already intersects the ring")
                })
            ),
            None
        );
    }

    #[test]
    fn layer_ipc_accepts_only_the_picker_overlay_on_the_highlighted_output() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("niri.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let (commands, _) = UnixStream::pair().unwrap();
        let ipc = NiriIpc {
            path,
            commands: BufReader::new(commands),
        };
        let own =
            json!({"output": "screen", "layer": "Overlay", "namespace": "screenshot-selection"});
        let wallpaper =
            json!({"output": "screen", "layer": "Background", "namespace": "wallpaper"});
        for (reply, expected) in [
            (
                json!({"Ok": {"Layers": [own, {"output": "other", "layer": "Background", "namespace": "wallpaper"}]}}),
                Some(true),
            ),
            (json!({"Ok": {"Layers": [own, wallpaper]}}), Some(false)),
            (
                json!({"Ok": {"Layers": [{"output": "screen", "layer": "Bottom", "namespace": "screenshot-selection"}]}}),
                Some(false),
            ),
            (json!({"Err": "Layers unavailable"}), None),
        ] {
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let (socket, _) = listener.accept().unwrap();
                    let mut socket = BufReader::new(socket);
                    assert_eq!(read_line(&mut socket).unwrap().trim(), r#""Layers""#);
                    writeln!(socket.get_mut(), "{reply}").unwrap();
                });
                assert_eq!(ipc.picker_layers_are_clear("screen").ok(), expected);
            });
        }
    }

    #[test]
    fn picker_requires_niri_with_tiled_window_positions() {
        for version in ["26.04", "26.04.1", "26.11", "unknown"] {
            assert!(require_picker_version(version)
                .unwrap_err()
                .to_string()
                .contains("requires niri 26.12"));
        }
        for version in ["26.12", "26.12.1", "26.12 (0123456)", "27.01"] {
            assert!(require_picker_version(version).is_ok(), "{version}");
        }
    }

    #[test]
    fn picker_waits_for_only_the_moved_window_to_settle() {
        let mut snapshot = picker_snapshot(
            vec![
                window(2, 1, Some((85., 10.)), 2, 1),
                window(1, 1, Some((10., 10.)), 1, 1),
            ],
            1,
        );
        let config = NiriAppearance::default();
        let mut motion = PickerMotion::default();
        let start = Instant::now();
        let first = motion.update(&snapshot, Some(&config), start);
        assert_eq!(badge_ids(&first), [1, 2]);
        assert!(first.highlight.is_some());

        snapshot.windows[1].title = Some("New title".into());
        let before = motion.update(&snapshot, Some(&config), start + Duration::from_millis(10));
        assert_eq!(before.badges, first.badges);
        assert!(before.highlight.is_some());

        snapshot.windows.reverse();
        snapshot.windows[0].layout.tile_pos_in_workspace_view = Some((20., 10.));
        let moved = start + Duration::from_millis(30);
        let hidden = motion.update(&snapshot, Some(&config), moved);
        assert_eq!(hidden.badges, first.badges[1..]);
        assert!(hidden.highlight.is_none());
        assert!(!motion.refresh_due(moved));

        snapshot.windows[0].layout.tile_pos_in_workspace_view = Some((30., 10.));
        let moved_again = moved + PICKER_SETTLE_TIME / 2;
        let still_hidden = motion.update(&snapshot, Some(&config), moved_again);
        assert_eq!(still_hidden.badges, hidden.badges);
        assert!(!motion.refresh_due(moved + PICKER_SETTLE_TIME));

        let settled = moved_again + PICKER_SETTLE_TIME;
        assert!(motion.refresh_due(settled));
        let restored = motion.update(&snapshot, Some(&config), settled);
        assert_eq!(badge_ids(&restored), [1, 2]);
        assert_eq!(restored.highlight.unwrap().tile[0], 30.);
        assert_eq!(restored.badges[1], first.badges[1]);
        assert!(!motion.refresh_due(settled));
    }

    #[test]
    fn interactive_move_suppresses_the_replacement_highlight_until_drop() {
        let mut snapshot = picker_snapshot(
            vec![
                window(1, 1, Some((10., 10.)), 1, 1),
                window(2, 1, Some((85., 10.)), 2, 1),
            ],
            1,
        );
        let mut motion = PickerMotion::default();
        let config = NiriAppearance::default();
        let start = Instant::now();
        let first = motion.update(&snapshot, Some(&config), start);
        assert_eq!(badge_ids(&first), [1, 2]);
        assert!(!snapshot.has_interactive_move());

        let grabbed = start + Duration::from_millis(100);
        snapshot.windows[0].workspace_id = None;
        snapshot.windows[0].layout.tile_pos_in_workspace_view = None;
        snapshot.windows[0].layout.pos_in_scrolling_layout = None;
        snapshot.workspaces[0].active_window_id = Some(2);
        assert!(snapshot.has_interactive_move());
        let hidden = motion.update(&snapshot, Some(&config), grabbed);
        assert_eq!(hidden.badges, first.badges[1..]);
        assert!(hidden.highlight.is_none());

        let dropped = grabbed + Duration::from_secs(10);
        assert!(!motion.refresh_due(dropped));
        let still_hidden = motion.update(&snapshot, Some(&config), dropped);
        assert_eq!(still_hidden.badges, hidden.badges);
        assert!(still_hidden.highlight.is_none());

        snapshot.windows[0] = window(1, 1, Some((10., 10.)), 1, 1);
        snapshot.workspaces[0].active_window_id = Some(1);
        assert!(!snapshot.has_interactive_move());
        let after_drop = motion.update(&snapshot, Some(&config), dropped);
        assert_eq!(after_drop.badges, hidden.badges);
        assert!(after_drop.highlight.is_none());
        let settled = dropped + PICKER_SETTLE_TIME;
        assert!(motion.refresh_due(settled));
        let restored = motion.update(&snapshot, Some(&config), settled);
        assert_eq!(restored.badges, first.badges);
        assert!(restored.highlight.is_some());
    }

    #[test]
    fn overview_and_an_offscreen_tile_do_not_count_as_an_interactive_move() {
        let mut snapshot = picker_snapshot(
            vec![
                window(1, 1, Some((10., 10.)), 1, 1),
                window(2, 1, None, 2, 1),
            ],
            1,
        );
        let mut motion = PickerMotion::default();
        let config = NiriAppearance::default();
        let now = Instant::now();
        assert!(!snapshot.has_interactive_move());
        let visible = motion.update(&snapshot, Some(&config), now);
        assert_eq!(badge_ids(&visible), [1]);
        assert!(visible.highlight.is_some());

        snapshot.overview = true;
        assert!(!snapshot.has_interactive_move());
        let overview = motion.update(&snapshot, Some(&config), now);
        assert!(overview.badges.is_empty());
        assert!(overview.highlight.is_none());
        snapshot.overview = false;
        let closed = motion.update(&snapshot, Some(&config), now);
        assert_eq!(closed.badges, visible.badges);
        assert!(closed.highlight.is_some());
        assert!(!motion.refresh_due(now + Duration::from_secs(1)));
    }

    #[test]
    fn tabbed_column_only_offers_the_workspace_active_tab() {
        let mut float = window(5, 1, Some((150., 10.)), 0, 0);
        float.is_floating = true;
        float.layout.pos_in_scrolling_layout = None;
        let mut snapshot = picker_snapshot(
            vec![
                window(1, 1, Some((16., 10.)), 1, 1),
                window(2, 1, Some((10., 10.)), 1, 2),
                window(3, 1, Some((70., 10.)), 2, 1),
                window(4, 1, Some((70., 70.)), 2, 2),
                float,
            ],
            2,
        );
        snapshot.windows[1].layout.tile_size = (52., 80.);
        let mut motion = PickerMotion::default();
        let now = Instant::now();
        assert_eq!(
            badge_ids(&motion.update(&snapshot, None, now)),
            [2, 3, 4, 5]
        );
        snapshot.workspaces[0].active_window_id = Some(1);
        assert_eq!(
            badge_ids(&motion.update(&snapshot, None, now)),
            [1, 3, 4, 5]
        );

        snapshot.workspaces[0].active_window_id = Some(5);
        assert_eq!(badge_ids(&motion.update(&snapshot, None, now)), [3, 4, 5]);
        snapshot.windows[0].layout.tile_pos_in_workspace_view = None;
        assert_eq!(badge_ids(&motion.update(&snapshot, None, now)), [3, 4, 5]);
        assert_eq!(snapshot.collage(&HashSet::from([1, 2])).ids(), [1, 2]);
    }

    #[test]
    fn active_in_column_does_not_require_workspace_focus() {
        let mut snapshot = picker_snapshot(
            vec![
                window(1, 1, None, 1, 1),
                window(2, 1, Some((70., 10.)), 2, 1),
                window(3, 1, Some((70., 70.)), 2, 2),
                window(4, 1, Some((130., 10.)), 3, 1),
                window(5, 1, Some((130., 70.)), 3, 2),
            ],
            2,
        );
        snapshot.workspaces[0].is_focused = false;
        let workspace = &snapshot.workspaces[0];
        let facts: Vec<_> = snapshot
            .windows
            .iter()
            .map(|window| snapshot.active_in_column(workspace, window))
            .collect();
        assert_eq!(facts, [Some(true), Some(true), Some(false), None, None]);
    }

    #[test]
    fn same_screen_collage_sends_geometry_only_for_multiple_windows() {
        use crate::image::{self, Image};

        let snapshot = picker_snapshot(
            vec![
                window(1, 1, Some((10., 10.)), 1, 1),
                window(2, 1, Some((85., 10.)), 2, 1),
            ],
            1,
        );
        let single = snapshot.collage(&HashSet::from([1]));
        assert_eq!(single.ids(), [1]);
        assert!(!matches!(single, WindowCollage::Screens { .. }));
        let mut padded = Image {
            width: 64,
            height: 79,
            stride: 64 * 4,
            format: wayland_client::protocol::wl_shm::Format::Argb8888,
            data: [0, 0, 0, 25].repeat(64 * 79),
        };
        for row in padded.data.chunks_exact_mut(64 * 4).skip(2).take(75) {
            for pixel in row.chunks_exact_mut(4).skip(2).take(60) {
                pixel.copy_from_slice(&[80, 120, 200, 255]);
            }
        }
        let single_image =
            image::compose_windows(&single, HashMap::from([(1, padded.clone())])).unwrap();
        assert_eq!((single_image.width, single_image.height), (64, 79));
        assert_eq!(single_image.data, padded.data);

        let WindowCollage::Screens { layout, pixels } = snapshot.collage(&HashSet::from([1, 2]))
        else {
            panic!("same-screen multi-window collage needs geometry to trim shadow padding");
        };
        assert_eq!(layout.ids(), [1, 2]);
        assert_eq!(
            pixels,
            HashMap::from([1, 2].map(|id| (
                id,
                WindowPixels {
                    width: 40,
                    height: 50,
                    scale: 1.5,
                },
            )))
        );
    }

    #[test]
    fn badges_only_show_on_visible_tiles_but_collage_keeps_other_workspaces() {
        let outputs = serde_json::from_value(json!({
            "left": { "logical": { "x": -100, "y": 0, "width": 100, "height": 100, "scale": 1.0 } },
            "right": { "logical": { "x": 0, "y": 0, "width": 100, "height": 100, "scale": 1.5 } },
        }))
        .unwrap();
        let workspaces = serde_json::from_value(json!([
            { "id": 1, "idx": 1, "output": "left", "is_active": true, "is_focused": false, "active_window_id": 5 },
            { "id": 2, "idx": 1, "output": "right", "is_active": true, "is_focused": true, "active_window_id": 20 },
            { "id": 3, "idx": 2, "output": "right", "is_active": false, "is_focused": false, "active_window_id": 30 },
        ]))
        .unwrap();
        let windows = vec![
            window(20, 2, Some((0.0, 0.0)), 1, 1),
            window(5, 1, Some((40.0, 50.0)), 2, 2),
            window(9, 1, Some((40.0, 0.0)), 2, 1),
            window(30, 3, Some((0.0, 0.0)), 1, 1),
            window(40, 1, None, 1, 1),
            window(50, 1, Some((100.0, 0.0)), 3, 1),
        ];
        let mut layout = WindowLayoutSnapshot {
            outputs,
            workspaces,
            windows,
            overview: false,
        };
        let mut motion = PickerMotion::default();
        let now = Instant::now();
        let badges = motion.update(&layout, None, now).badges;
        assert_eq!(layout.active_window(), Some(20));
        assert_eq!(
            badges.iter().map(|badge| badge.id).collect::<Vec<_>>(),
            [5, 9, 20]
        );
        assert!(badges
            .iter()
            .filter(|badge| badge.id != 20)
            .all(|badge| badge.rect.right() <= 0));
        let plan = layout.collage(&HashSet::from([5, 9, 20, 30, 40]));
        assert_eq!(plan.ids(), [40, 9, 5, 20, 30]);
        let WindowCollage::Screens { pixels, .. } = plan else {
            panic!("multi-output plan")
        };
        assert_eq!(
            pixels[&40],
            WindowPixels {
                width: 40,
                height: 50,
                scale: 1.0
            }
        );
        assert_eq!(
            pixels[&20],
            WindowPixels {
                width: 40,
                height: 50,
                scale: 1.5
            }
        );

        // The destination workspace's tile moves onto the right output even
        // though its workspace-local coordinates did not change.
        layout.workspaces[1].is_active = false;
        layout.workspaces[1].is_focused = false;
        layout.workspaces[2].is_active = true;
        layout.workspaces[2].is_focused = true;
        assert_eq!(motion.update(&layout, None, now).badges, badges[..2]);
        let settled = now + PICKER_SETTLE_TIME;
        assert!(motion.refresh_due(settled));
        assert_eq!(
            badge_ids(&motion.update(&layout, None, settled)),
            [5, 9, 30]
        );
    }

    #[test]
    fn floating_windows_above_one_another_are_stacked() {
        let floating = |id, x, y| Window {
            id,
            workspace_id: Some(1),
            app_id: None,
            title: None,
            is_floating: true,
            is_urgent: false,
            layout: WindowLayout {
                tile_pos_in_workspace_view: Some((x, y)),
                tile_size: (80.0, 40.0),
                window_size: (80, 40),
                pos_in_scrolling_layout: None,
            },
        };
        let lower = floating(1, 22.0, 100.0);
        let right = floating(2, 151.0, 10.0);
        let upper = floating(3, 25.0, 10.0);
        assert_eq!(
            workspace_collage(vec![&lower, &right, &upper]),
            WindowCollage::Row(vec![
                WindowCollage::Column(vec![WindowCollage::Window(3), WindowCollage::Window(1)]),
                WindowCollage::Column(vec![WindowCollage::Window(2)]),
            ])
        );
    }

    #[test]
    fn screens_staggered_in_x_are_still_stacked_when_one_is_above_the_other() {
        let top = LogicalRect {
            x: -240,
            y: -1080,
            width: 1920,
            height: 1080,
        };
        let bottom = LogicalRect {
            x: 0,
            y: 30,
            width: 2560,
            height: 1440,
        };
        let right = LogicalRect {
            x: 2640,
            y: -400,
            width: 1920,
            height: 1080,
        };
        use WindowCollage::{Column, Row, Window};
        assert_eq!(
            arrange_screens(vec![
                (bottom, Window(2)),
                (right, Window(3)),
                (top, Window(1))
            ]),
            Row(vec![Column(vec![Window(1), Window(2)]), Window(3)])
        );
    }

    #[test]
    fn completion_waits_for_our_path_and_ignores_unrelated_events() {
        let (mut server, client) = UnixStream::pair().unwrap();
        let mut client = BufReader::new(client);
        server
            .write_all(
                br#"{"WindowsChanged":{"windows":[]}}
{"ScreenshotCaptured":{"path":null}}
{"ScreenshotCaptured":{"path":"/tmp/another.png"}}
{"ScreenshotCaptured":{"path":"/tmp/window-42.png"}}
{"ScreenshotCaptured":{"path":"/tmp/after.png"}}
"#,
            )
            .unwrap();
        wait_for_screenshot(&mut client, "/tmp/window-42.png").unwrap();
        assert!(read_line(&mut client).unwrap().contains("after.png"));
    }
}

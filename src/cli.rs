use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::wayland::selection::CaptureAction;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Long,
    Window,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardMode {
    ImagePng,
    FileUri,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Screenshot(Args),
    ClipboardProvider(ClipboardProviderArgs),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    pub help: bool,
    pub mode: Mode,
    pub clipboard_mode: ClipboardMode,
    pub output_path: PathBuf,
    pub niri_config: Option<PathBuf>,
    /// Explicit `--fps` override; `None` falls back to the config file's
    /// `max_fps` (and the hardcoded default when no config exists).
    pub max_frame_rate: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardProviderArgs {
    pub path: PathBuf,
    pub mode: ClipboardMode,
}

/// Upper bound accepted for `--fps`.
pub use crate::config::MAX_FRAME_RATE_LIMIT;

pub const HELP: &str = "screenshot — Wayland screenshot tool: region, full-screen, and long/scroll capture

Usage: screenshot [OPTIONS] [PATH]

Options:
  -h, --help           Show this help text
  -V, --version        Show version information
      --long           Interactive long/scroll screenshot mode
      --window         Start with the live niri window picker (niri 26.12+)
      --niri-config PATH  Use PATH for window appearance, overriding niri_config
      --fps N          Long-capture frame-rate cap in fps (default: 30, range: 1-240;
                       overrides the max_fps setting in the configuration file)
      --file [PATH]    Save to PATH, or to the Pictures/Screenshots directory when omitted
  -o, --output PATH    Save to PATH instead of a temporary file
      --name NAME      Output filename; adds .png when missing, timestamped when omitted
      --url            Put a file URI on the clipboard instead of the image

Interaction (default shortcuts):
  Drag                 Select a region; release saves and copies to the clipboard
  1-9                  Capture a full screen; screens are numbered left to right
  0                    Capture all screens immediately
  S                    Open the numbered screen picker
  Click screen numbers Toggle entire screens; Enter captures the selection
  H                    Toggle the cursor in the output (cursor hidden by default)
  W                    Toggle niri window mode; click window badges, then press Enter
                       With no windows selected, confirmation captures the active window
  Arrow keys           Browse columns and workspaces in window mode
  L                    Switch the selected region to long/scroll capture
  C                    Toggle selection-box adjustment; drag an edge to resize or
                       drag inside to move. Adjustment blocks scroll; Enter or Space captures
  E / P                Confirm with an edit or pin notification, respectively.
                       Use while dragging a region, after adjusting it with C, with
                       screens selected in S, in W window mode, or during long capture
  Scroll               Scroll the content inside the region during long capture
  Up / Down            Hint the vertical scroll direction for better stitching
  Left / Right         Hint the horizontal scroll direction during long capture
  Enter or Space       Finish long capture and stitch
  R                    Toggle the stitched canvas view during long capture
  Esc                  Cancel at any time

Configuration: $XDG_CONFIG_HOME/screenshot/config (default: ~/.config/screenshot/config).
  Use max_threads = 4 to cap threads per long-capture image-processing pass,
  including the calling thread (range: 1-4; default: 4).
  Use shortcut.ACTION = KEY to remap physical keys inside the app, e.g.
  shortcut.window_mode = F2 or shortcut.pin = Q. See README for all actions.
  Use niri_config = PATH for window appearance; relative paths here are relative
  to this file. Relative --niri-config paths are relative to the working directory.

Without --file or --output, the PNG is written under $XDG_RUNTIME_DIR (or
/tmp/screenshot-rust-<uid>) and the clipboard receives the image itself,
or a file URI with --url.

On success, prints saved PATH, e PATH (edit), or p PATH (pin) to stdout, followed
by a newline. PATH is everything after the first ASCII space up to the final
newline, with the original path bytes preserved.
";

pub(crate) fn write_capture_result(
    mut out: impl Write,
    action: CaptureAction,
    path: &Path,
) -> io::Result<()> {
    let prefix: &[u8] = match action {
        CaptureAction::Save => b"saved ",
        CaptureAction::Edit => b"e ",
        CaptureAction::Pin => b"p ",
    };
    out.write_all(prefix)?;
    out.write_all(path.as_os_str().as_bytes())?;
    out.write_all(b"\n")
}

impl Command {
    pub fn parse() -> Result<Self, Box<dyn Error>> {
        Self::parse_from(std::env::args_os().skip(1).collect())
    }

    fn parse_from(raw: Vec<OsString>) -> Result<Self, Box<dyn Error>> {
        if raw.first().is_some_and(|arg| arg == "--clipboard-provider") {
            parse_clipboard_provider(raw)
        } else {
            Args::parse_from(raw).map(Self::Screenshot)
        }
    }
}

impl Args {
    fn parse_from(raw: Vec<OsString>) -> Result<Self, Box<dyn Error>> {
        let mut help = false;
        let mut long = false;
        let mut window = false;
        let mut niri_config = None;
        let mut max_frame_rate: Option<u32> = None;
        let mut clipboard_mode = ClipboardMode::ImagePng;
        let mut output_path = None;
        let mut file_requested = false;
        let mut file_path = None;
        let mut generated_name = None;

        let mut index = 0;
        while index < raw.len() {
            let arg = &raw[index];
            if arg == "-h" || arg == "--help" {
                help = true;
                index += 1;
            } else if arg == "-V" || arg == "--version" {
                println!("screenshot {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            } else if arg == "--long" {
                long = true;
                index += 1;
            } else if arg == "--window" {
                window = true;
                index += 1;
            } else if arg == "--niri-config" {
                let value = raw
                    .get(index + 1)
                    .filter(|value| !is_option(value))
                    .ok_or("--niri-config requires a path")?;
                niri_config = Some(parse_niri_config(value)?);
                index += 2;
            } else if let Some(value) = strip_os_prefix(arg, "--niri-config=") {
                niri_config = Some(parse_niri_config(value)?);
                index += 1;
            } else if arg == "--fps" {
                index += 1;
                let value = raw.get(index).ok_or("--fps requires a frame rate")?;
                max_frame_rate = Some(parse_frame_rate(value)?);
                index += 1;
            } else if let Some(value) = strip_os_prefix(arg, "--fps=") {
                max_frame_rate = Some(parse_frame_rate(value)?);
                index += 1;
            } else if arg == "--url" {
                clipboard_mode = ClipboardMode::FileUri;
                index += 1;
            } else if arg == "--name" {
                index += 1;
                let value = raw.get(index).ok_or("--name requires a filename")?;
                generated_name = Some(parse_output_name(value)?);
                index += 1;
            } else if let Some(value) = strip_os_prefix(arg, "--name=") {
                generated_name = Some(parse_output_name(value)?);
                index += 1;
            } else if arg == "--file" {
                file_requested = true;
                if let Some(next) = raw.get(index + 1) {
                    if !is_option(next) {
                        index += 1;
                        file_path = Some(PathBuf::from(&raw[index]));
                    }
                }
                index += 1;
            } else if let Some(value) = strip_os_prefix(arg, "--file=") {
                file_requested = true;
                file_path = Some(PathBuf::from(value));
                index += 1;
            } else if arg == "-o" || arg == "--output" {
                index += 1;
                let value = raw.get(index).ok_or("--output requires a path")?;
                output_path = Some(PathBuf::from(value));
                index += 1;
            } else if let Some(value) = strip_os_prefix(arg, "--output=") {
                output_path = Some(PathBuf::from(value));
                index += 1;
            } else if is_option(arg) {
                return Err(format!("unexpected argument: {}", arg.to_string_lossy()).into());
            } else {
                if output_path.is_some() || file_path.is_some() {
                    return Err(format!("unexpected argument: {}", arg.to_string_lossy()).into());
                }
                file_requested = true;
                file_path = Some(PathBuf::from(arg));
                index += 1;
            }
        }

        if output_path.is_some() && file_requested {
            return Err("--output and --file cannot be used together".into());
        }
        if long && window {
            return Err("--long and --window cannot be used together".into());
        }

        let output_path = if let Some(path) = output_path {
            resolve_explicit_output_path(path, generated_name.as_deref())
        } else if file_requested {
            resolve_file_output_path(file_path, generated_name.as_deref())
        } else {
            resolve_temp_output_path(generated_name.as_deref())?
        };

        Ok(Self {
            help,
            mode: match (long, window) {
                (true, _) => Mode::Long,
                (_, true) => Mode::Window,
                _ => Mode::Normal,
            },
            clipboard_mode,
            output_path,
            niri_config,
            max_frame_rate,
        })
    }
}

fn parse_niri_config(value: &OsStr) -> Result<PathBuf, Box<dyn Error>> {
    if value.is_empty() {
        return Err("--niri-config requires a path".into());
    }
    Ok(PathBuf::from(value))
}

fn parse_frame_rate(value: &OsStr) -> Result<u32, Box<dyn Error>> {
    let text = value.to_str().ok_or("--fps must be a number")?;
    let fps = text
        .parse::<u32>()
        .map_err(|_| format!("--fps must be a whole number of frames per second, got {text:?}"))?;
    if fps == 0 || fps > MAX_FRAME_RATE_LIMIT {
        return Err(format!(
            "--fps must be between 1 and {MAX_FRAME_RATE_LIMIT}, got {fps}"
        )
        .into());
    }
    Ok(fps)
}

fn parse_clipboard_provider(raw: Vec<OsString>) -> Result<Command, Box<dyn Error>> {
    let mut path = None;
    let mut mode = None;
    let mut index = 1;
    while index < raw.len() {
        let arg = &raw[index];
        if arg == "--clipboard-path" {
            index += 1;
            path = Some(PathBuf::from(raw.get(index).ok_or("--clipboard-path requires a path")?));
            index += 1;
        } else if arg == "--clipboard-mode" {
            index += 1;
            mode = Some(parse_clipboard_mode(raw.get(index).ok_or("--clipboard-mode requires a value")?)?);
            index += 1;
        } else {
            return Err(format!("unexpected clipboard argument: {}", arg.to_string_lossy()).into());
        }
    }
    Ok(Command::ClipboardProvider(ClipboardProviderArgs {
        path: path.ok_or("--clipboard-path is required")?,
        mode: mode.ok_or("--clipboard-mode is required")?,
    }))
}

fn parse_clipboard_mode(value: &OsStr) -> Result<ClipboardMode, Box<dyn Error>> {
    match value.to_str() {
        Some("image") => Ok(ClipboardMode::ImagePng),
        Some("url") => Ok(ClipboardMode::FileUri),
        _ => Err("--clipboard-mode must be image or url".into()),
    }
}

fn strip_os_prefix<'a>(value: &'a OsStr, prefix: &str) -> Option<&'a OsStr> {
    value
        .as_bytes()
        .strip_prefix(prefix.as_bytes())
        .map(OsStr::from_bytes)
}

fn is_option(value: &OsStr) -> bool {
    value.as_bytes().starts_with(b"-") && value != "-"
}

fn parse_output_name(value: &OsStr) -> Result<String, Box<dyn Error>> {
    let name = value.to_str().ok_or("--name must be valid UTF-8")?.to_owned();
    if name.is_empty() || name.contains('/') {
        return Err("--name must be a filename without slashes".into());
    }
    Ok(name)
}

fn output_filename(name: Option<&str>) -> String {
    match name {
        Some(name) if name.ends_with(".png") => name.to_owned(),
        Some(name) => format!("{name}.png"),
        None => make_timestamped_filename(),
    }
}

fn make_timestamped_filename() -> String {
    let duration = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let time = duration.as_secs() as libc::time_t;
    let mut tm = unsafe { std::mem::zeroed::<libc::tm>() };
    unsafe {
        libc::localtime_r(&time, &mut tm);
    }
    format!(
        "screenshot-{:04}{:02}{:02}-{:02}{:02}{:02}-{:09}.png",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        duration.subsec_nanos()
    )
}

fn resolve_temp_output_path(name: Option<&str>) -> Result<PathBuf, Box<dyn Error>> {
    let filename = output_filename(name);
    if let Some(runtime_dir) = non_empty_env_path("XDG_RUNTIME_DIR") {
        return Ok(runtime_dir.join(filename));
    }

    let dir = PathBuf::from("/tmp").join(format!("screenshot-rust-{}", unsafe { libc::getuid() }));
    ensure_private_dir(&dir)?;
    Ok(dir.join(filename))
}

fn resolve_file_output_path(path: Option<PathBuf>, name: Option<&str>) -> PathBuf {
    match path {
        Some(path) => resolve_explicit_output_path(path, name),
        None => default_screenshot_dir().join(output_filename(name)),
    }
}

fn resolve_explicit_output_path(path: PathBuf, name: Option<&str>) -> PathBuf {
    if path_has_trailing_slash(&path) || path.is_dir() {
        path.join(output_filename(name))
    } else {
        path
    }
}

fn path_has_trailing_slash(path: &Path) -> bool {
    path.as_os_str().as_bytes().ends_with(b"/")
}

fn default_screenshot_dir() -> PathBuf {
    if let Some(path) = non_empty_env_path("XDG_PICTURES_DIR") {
        return path.join("Screenshots");
    }
    if let Some(home) = non_empty_env_path("HOME") {
        return home.join("Pictures").join("Screenshots");
    }
    PathBuf::from("Pictures").join("Screenshots")
}

fn non_empty_env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from)
}

fn ensure_private_dir(path: &Path) -> Result<(), Box<dyn Error>> {
    match fs::create_dir(path) {
        Ok(()) => {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            return Ok(());
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err.into()),
    }

    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.uid() != unsafe { libc::getuid() } {
        return Err(format!("refusing unsafe temporary output directory {}", path.display()).into());
    }
    if metadata.permissions().mode() & 0o077 != 0 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_result_uses_the_action_prefix() {
        let path = Path::new("capture.png");
        for (action, expected) in [
            (CaptureAction::Save, "saved capture.png\n"),
            (CaptureAction::Edit, "e capture.png\n"),
            (CaptureAction::Pin, "p capture.png\n"),
        ] {
            let mut out = Vec::new();
            write_capture_result(&mut out, action, path).unwrap();
            assert_eq!(out, expected.as_bytes());
        }
    }

    #[test]
    fn capture_result_preserves_spaces_and_non_ascii_path_bytes() {
        let mut out = Vec::new();
        let path = Path::new(" 截图 1.png");
        write_capture_result(&mut out, CaptureAction::Edit, path).unwrap();
        assert_eq!(out, "e  截图 1.png\n".as_bytes());
    }

    #[test]
    fn capture_result_preserves_non_utf8_path_bytes() {
        let mut out = Vec::new();
        let path = Path::new(OsStr::from_bytes(b"capture \xff.png"));
        write_capture_result(&mut out, CaptureAction::Pin, path).unwrap();
        assert_eq!(out, b"p capture \xff.png\n");
    }

    #[test]
    fn capture_result_propagates_write_errors() {
        for capacity in [0, b"saved ".len(), b"saved capture.png".len()] {
            let mut out = vec![0; capacity];
            let err = write_capture_result(
                out.as_mut_slice(),
                CaptureAction::Save,
                Path::new("capture.png"),
            )
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::WriteZero);
        }
    }

    #[test]
    fn name_appends_png_and_rejects_slashes() {
        assert_eq!(parse_output_name(OsStr::new("capture")).unwrap(), "capture");
        assert_eq!(output_filename(Some("capture")), "capture.png");
        assert_eq!(output_filename(Some("capture.png")), "capture.png");
        assert!(parse_output_name(OsStr::new("nested/capture")).is_err());
    }

    #[test]
    fn file_without_path_uses_pictures_screenshots() {
        let args = Args::parse_from(vec![OsString::from("--file"), OsString::from("--name=test")]).unwrap();
        assert!(args.output_path.ends_with(Path::new("Pictures/Screenshots/test.png")));
    }

    #[test]
    fn output_and_file_are_exclusive() {
        let err = Args::parse_from(vec![OsString::from("--file"), OsString::from("--output"), OsString::from("out.png")]).unwrap_err();
        assert!(err.to_string().contains("cannot be used together"));
    }

    #[test]
    fn long_is_parsed_as_long_mode() {
        let args = Args::parse_from(vec![OsString::from("--long")]).unwrap();
        assert_eq!(args.mode, Mode::Long);
    }

    #[test]
    fn niri_config_accepts_both_forms_for_window_mode() {
        let parse = |raw: &[&str]| Args::parse_from(raw.iter().map(OsString::from).collect());
        let args = parse(&["--window", "--niri-config", "relative/config.kdl"]).unwrap();
        assert_eq!(args.mode, Mode::Window);
        assert_eq!(args.niri_config.as_deref(), Some(Path::new("relative/config.kdl")));
        // A normal start can still enter the window picker with W.
        let args = parse(&["--niri-config=other config.kdl"]).unwrap();
        assert_eq!(args.mode, Mode::Normal);
        assert_eq!(args.niri_config.as_deref(), Some(Path::new("other config.kdl")));
        for raw in [&["--niri-config"][..], &["--niri-config="], &["--niri-config", "--window"]] {
            assert!(parse(raw).is_err());
        }
    }

    #[test]
    fn cli_niri_config_takes_precedence_in_both_window_entry_paths() {
        use crate::config::Config;

        let config = Config::parse("niri_config = /other/niri.kdl");
        for mode in [&[][..], &["--window"][..]] {
            let parse = |extra: &[&str]| {
                Args::parse_from(mode.iter().chain(extra).copied().map(OsString::from).collect())
                    .unwrap()
            };
            let args = parse(&["--niri-config=cli/niri.kdl"]);
            assert_eq!(
                config.niri_config_path(args.niri_config.as_deref()),
                Some(Path::new("cli/niri.kdl")),
            );
            let args = parse(&[]);
            assert_eq!(
                config.niri_config_path(args.niri_config.as_deref()),
                Some(Path::new("/other/niri.kdl")),
            );
            assert_eq!(Config::default().niri_config_path(args.niri_config.as_deref()), None);
        }
    }

    #[test]
    fn fps_defaults_to_unset_for_config_resolution() {
        let args = Args::parse_from(vec![]).unwrap();
        assert_eq!(args.max_frame_rate, None);
    }

    #[test]
    fn fps_accepts_flag_and_equals_forms() {
        let args = Args::parse_from(vec![OsString::from("--fps"), OsString::from("30")]).unwrap();
        assert_eq!(args.max_frame_rate, Some(30));
        let args = Args::parse_from(vec![OsString::from("--fps=120")]).unwrap();
        assert_eq!(args.max_frame_rate, Some(120));
    }

    #[test]
    fn fps_rejects_missing_out_of_range_and_non_numeric_values() {
        assert!(Args::parse_from(vec![OsString::from("--fps")]).is_err());
        assert!(Args::parse_from(vec![OsString::from("--fps"), OsString::from("0")]).is_err());
        assert!(Args::parse_from(vec![OsString::from("--fps"), OsString::from("241")]).is_err());
        assert!(Args::parse_from(vec![OsString::from("--fps"), OsString::from("fast")]).is_err());
        assert!(Args::parse_from(vec![OsString::from("--fps"), OsString::from("--file")]).is_err());
    }
}

use std::path::{Path, PathBuf};

pub(crate) mod shortcuts;
use shortcuts::Shortcuts;

/// Hardcoded default long-capture frame-rate cap (fps).
pub const DEFAULT_MAX_FRAME_RATE: u32 = 30;
/// Default and upper bound for threads per parallel image-processing pass.
const DEFAULT_MAX_THREADS: usize = 4;
/// Hardcoded default selection-border thickness in logical pixels.
pub const DEFAULT_BORDER_WIDTH: i32 = 3;
/// Upper bound accepted for `--fps`.
pub const MAX_FRAME_RATE_LIMIT: u32 = 240;

/// User configuration loaded from `$XDG_CONFIG_HOME/screenshot/config`
/// (default `~/.config/screenshot/config`). Simple `key = value` lines,
/// `#` comments. Unknown settings and malformed values are ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Long-capture frame-rate cap used when `--fps` is not given.
    pub max_fps: u32,
    /// Threads per parallel image-processing pass, including the caller.
    pub max_threads: usize,
    /// Visible selection-border thickness in logical pixels.
    pub border_width: i32,
    /// Explicit niri appearance file, used only when entering the window picker.
    pub niri_config: Option<PathBuf>,
    pub(crate) shortcuts: Shortcuts,
}

pub const BORDER_WIDTH_MIN: i32 = 1;
pub const BORDER_WIDTH_MAX: i32 = 16;

impl Default for Config {
    fn default() -> Self {
        Self {
            max_fps: DEFAULT_MAX_FRAME_RATE,
            max_threads: DEFAULT_MAX_THREADS,
            border_width: DEFAULT_BORDER_WIDTH,
            niri_config: None,
            shortcuts: Shortcuts::default(),
        }
    }
}

impl Config {
    /// Loads the config file, falling back to defaults when it is missing.
    pub fn load() -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute());
        let config_home = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
        config_path(config_home.as_deref(), home.as_deref())
            .and_then(|path| Self::load_from(&path, home.as_deref()))
            .unwrap_or_default()
    }

    fn load_from(path: &Path, home: Option<&Path>) -> Option<Self> {
        let text = std::fs::read_to_string(path).ok()?;
        Some(Self::parse_with(&text, |value| {
            let value = parse_path(value)?;
            if let Ok(relative) = value.strip_prefix("~") {
                Some(home?.join(relative))
            } else {
                Some(path.parent()?.join(value))
            }
        }))
    }

    /// Parses config text without resolving paths against a file or home directory.
    pub fn parse(text: &str) -> Self {
        Self::parse_with(text, |value| parse_path(value).map(Path::to_path_buf))
    }

    /// The CLI wins over the file. `None` leaves discovery to the window picker.
    pub(crate) fn niri_config_path<'a>(&'a self, cli: Option<&'a Path>) -> Option<&'a Path> {
        cli.or(self.niri_config.as_deref())
    }

    fn parse_with(text: &str, niri_path: impl Fn(&str) -> Option<PathBuf>) -> Self {
        let mut config = Self::default();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            let value = value.trim();
            match key {
                "max_fps" => {
                    if let Ok(fps) = value.parse::<u32>() {
                        if (1..=MAX_FRAME_RATE_LIMIT).contains(&fps) {
                            config.max_fps = fps;
                        }
                    }
                }
                "max_threads" => {
                    if let Ok(threads) = value.parse::<usize>() {
                        if (1..=DEFAULT_MAX_THREADS).contains(&threads) {
                            config.max_threads = threads;
                        }
                    }
                }
                "border_width" => {
                    if let Ok(width) = value.parse::<i32>() {
                        if (BORDER_WIDTH_MIN..=BORDER_WIDTH_MAX).contains(&width) {
                            config.border_width = width;
                        }
                    }
                }
                "niri_config" => {
                    if let Some(path) = niri_path(value) {
                        config.niri_config = Some(path);
                    }
                }
                _ => {
                    if let Some(action) = key.strip_prefix("shortcut.") {
                        config.shortcuts.set(action, value);
                    }
                }
            }
        }
        config.shortcuts.resolve_conflicts();
        config
    }
}

fn parse_path(value: &str) -> Option<&Path> {
    let value = if value.starts_with('"') || value.ends_with('"') {
        value.strip_prefix('"')?.strip_suffix('"')?
    } else {
        value
    };
    (!value.is_empty() && !value.contains('\0')).then(|| Path::new(value))
}

fn config_path(config_home: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    // XDG paths must be absolute. Never load settings from the launch directory.
    let dir = match config_home.filter(|path| path.is_absolute()) {
        Some(dir) => dir.to_owned(),
        None => home.filter(|path| path.is_absolute())?.join(".config"),
    };
    Some(dir.join("screenshot/config"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use shortcuts::{KEY_ENTER, KEY_ESC, KEY_H, KEY_P, KEY_W};

    #[test]
    fn defaults_apply_without_a_file() {
        assert_eq!(Config::parse(""), Config::default());
        assert_eq!(Config::default().max_fps, 30);
        assert_eq!(Config::default().max_threads, 4);
        assert_eq!(Config::default().border_width, 3);
    }

    #[test]
    fn parses_known_keys_with_comments_and_padding() {
        let config = Config::parse(
            "# screenshot config\n\n  max_fps = 15\nmax_threads = 2\nborder_width=5\nunknown = thing\n",
        );
        assert_eq!(config.max_fps, 15);
        assert_eq!(config.max_threads, 2);
        assert_eq!(config.border_width, 5);
    }

    #[test]
    fn out_of_range_values_keep_defaults() {
        let config = Config::parse("max_fps = 0\nmax_threads = 0\nborder_width = 99\n");
        assert_eq!(config, Config::default());
        let config = Config::parse("max_fps = 241\nmax_threads = 5\nborder_width = 0\n");
        assert_eq!(config, Config::default());
    }

    #[test]
    fn non_numeric_and_garbage_lines_keep_defaults() {
        let config =
            Config::parse("max_fps = fast\nmax_threads = many\nborder_width\n= 3\nno equals\n");
        assert_eq!(config, Config::default());
    }

    #[test]
    fn max_threads_accepts_every_value_from_one_through_four() {
        for threads in 1..=4 {
            let config = Config::parse(&format!("max_threads = {threads}\n"));
            assert_eq!(config.max_threads, threads);
        }
    }

    #[test]
    fn config_uses_xdg_before_the_home_default() {
        let home = Some(Path::new("/home/example"));
        assert_eq!(
            config_path(Some(Path::new("/custom")), home).as_deref(),
            Some(Path::new("/custom/screenshot/config")),
        );
        assert_eq!(
            config_path(None, home).as_deref(),
            Some(Path::new("/home/example/.config/screenshot/config")),
        );
        assert_eq!(
            config_path(Some(Path::new("relative")), home),
            config_path(None, home)
        );
        assert_eq!(config_path(None, None), None);
        assert_eq!(config_path(Some(Path::new("")), Some(Path::new("."))), None);
    }

    #[test]
    fn file_resolves_niri_path_without_opening_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        assert!(Config::load_from(&path, None).is_none());
        let home = dir.path().join("home");
        for (value, expected) in [
            ("profiles/work.kdl", dir.path().join("profiles/work.kdl")),
            (
                "\"../niri/my work #1.kdl\"",
                dir.path().join("../niri/my work #1.kdl"),
            ),
            ("~/work.kdl", home.join("work.kdl")),
            ("/etc/niri/work.kdl", PathBuf::from("/etc/niri/work.kdl")),
        ] {
            std::fs::write(&path, format!("niri_config = {value}\n")).unwrap();
            let config = Config::load_from(&path, Some(&home)).unwrap();
            assert_eq!(config.niri_config, Some(expected));
        }
        std::fs::write(&path, "niri_config = ~/work.kdl\nborder_width = 4\n").unwrap();
        let config = Config::load_from(&path, None).unwrap();
        assert_eq!(config.niri_config, None);
        assert_eq!(config.border_width, 4);
    }

    #[test]
    fn invalid_niri_paths_are_ignored() {
        let config = Config::parse(
            "niri_config = \nniri_config = \"\"\nniri_config = \"broken\nniri_config = a\0b\n",
        );
        assert_eq!(config.niri_config, None);
    }

    #[test]
    fn shortcuts_allow_swaps_and_last_valid_entries() {
        for values in [
            "shortcut.cancel = ENTER\nshortcut.confirm = Escape\n",
            "shortcut.confirm = esc\nshortcut.cancel = Return\n",
        ] {
            let config = Config::parse(&format!(
                "{values}shortcut.cancel = Ctrl+F1\nshortcut.pin = F12\n"
            ));
            assert_eq!(config.shortcuts.command_key(KEY_ENTER), Some(KEY_ESC));
            assert_eq!(config.shortcuts.command_key(KEY_ESC), Some(KEY_ENTER));
            assert_eq!(config.shortcuts.command_key(KEY_P), None);
            assert_eq!(config.shortcuts.command_key(88), Some(KEY_P));
        }
    }

    #[test]
    fn only_conflicting_shortcuts_fall_back_even_when_defaults_cascade() {
        let config = Config::parse(
            "\
            shortcut.confirm = H\n\
            shortcut.window_mode = Esc\n\
            shortcut.cancel = H\n\
            shortcut.pin = F2\n\
            shortcut.unknown = F2\n\
            shortcut.debug_canvas = F13\n\
            max_fps = 40\n",
        );
        for key in [KEY_ENTER, KEY_H, KEY_ESC, KEY_W] {
            assert_eq!(config.shortcuts.command_key(key), Some(key));
        }
        assert_eq!(config.shortcuts.command_key(60), Some(KEY_P));
        assert_eq!(config.max_fps, 40);
    }
}

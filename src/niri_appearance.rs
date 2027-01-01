//! Read the visual subset of niri's KDL configuration. Keep config loading
//! independent of the compositor connection and never write its files.

use std::collections::HashSet;
use std::error::Error;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use csscolorparser::Color;
use knuffel::ast::{Literal, Node, Value};
use knuffel::span::Span;
use regex::Regex;

type Entry = Node<Span>;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Paint {
    pub(crate) from: Color,
    pub(crate) to: Color,
    pub(crate) angle: f32,
    pub(crate) workspace_relative: bool,
    pub(crate) space: ColorSpace,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum ColorSpace {
    #[default]
    Srgb,
    Linear,
    Oklab,
    Oklch(Hue),
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum Hue {
    #[default]
    Shorter,
    Longer,
    Increasing,
    Decreasing,
}

impl Paint {
    fn solid(color: Color) -> Self {
        Self {
            from: color.clone(),
            to: color,
            angle: 180.,
            workspace_relative: false,
            space: ColorSpace::Srgb,
        }
    }

    fn gradient(node: &Entry) -> Option<Self> {
        let prop = |name: &str| {
            node.properties
                .iter()
                .find_map(|(key, val)| (&***key == name).then_some(val))
        };
        let space = match prop("in")
            .and_then(text)
            .unwrap_or("srgb")
            .split_whitespace()
            .collect::<Vec<_>>()
            .as_slice()
        {
            ["srgb"] => ColorSpace::Srgb,
            ["srgb-linear"] => ColorSpace::Linear,
            ["oklab"] => ColorSpace::Oklab,
            ["oklch"] | ["oklch", "shorter", "hue"] => ColorSpace::Oklch(Hue::Shorter),
            ["oklch", "longer", "hue"] => ColorSpace::Oklch(Hue::Longer),
            ["oklch", "increasing", "hue"] => ColorSpace::Oklch(Hue::Increasing),
            ["oklch", "decreasing", "hue"] => ColorSpace::Oklch(Hue::Decreasing),
            _ => return None,
        };
        Some(Self {
            from: csscolorparser::parse(text(prop("from")?)?).ok()?.clamp(),
            to: csscolorparser::parse(text(prop("to")?)?).ok()?.clamp(),
            angle: prop("angle").and_then(number).unwrap_or(180.),
            workspace_relative: prop("relative-to").and_then(text) == Some("workspace-view"),
            space,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Decoration {
    pub(crate) enabled: bool,
    pub(crate) width: f32,
    pub(crate) active: Paint,
    inactive: Paint,
    pub(crate) urgent: Paint,
}

#[derive(Clone, Default)]
struct DecorationRule {
    enabled: Option<bool>,
    width: Option<f32>,
    active: Option<Paint>,
    inactive: Option<Paint>,
    urgent: Option<Paint>,
}

impl DecorationRule {
    fn parse(node: &Entry) -> Result<Self, &'static str> {
        let get = |name| child(node, name);
        let enabled = if get("on").is_some() {
            Some(true)
        } else if get("off").is_some() {
            Some(false)
        } else {
            None
        };
        let paint = |gradient, color_name| -> Result<_, &'static str> {
            let solid = get(color_name)
                .map(|node| {
                    color(node)
                        .map(Paint::solid)
                        .ok_or("invalid niri decoration color")
                })
                .transpose()?;
            let gradient = get(gradient)
                .map(|node| Paint::gradient(node).ok_or("invalid niri decoration gradient"))
                .transpose()?;
            Ok(gradient.or(solid))
        };
        Ok(Self {
            enabled,
            width: get("width")
                .map(|node| {
                    argument(node)
                        .and_then(number)
                        .filter(|width| (0. ..=65535.).contains(width))
                        .ok_or("invalid niri decoration width")
                })
                .transpose()?,
            active: paint("active-gradient", "active-color")?,
            inactive: paint("inactive-gradient", "inactive-color")?,
            urgent: paint("urgent-gradient", "urgent-color")?,
        })
    }

    fn apply(&self, style: &mut Decoration) {
        if let Some(enabled) = self.enabled {
            style.enabled = enabled;
        }
        if let Some(width) = self.width {
            style.width = width;
        }
        if let Some(paint) = &self.active {
            style.active = paint.clone();
        }
        if let Some(paint) = &self.inactive {
            style.inactive = paint.clone();
        }
        if let Some(paint) = &self.urgent {
            style.urgent = paint.clone();
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Appearance {
    pub(crate) ring: Decoration,
    pub(crate) border: Decoration,
    pub(crate) radii: [f32; 4],
    pub(crate) clip: bool,
    pub(crate) background: Option<bool>,
    // The configured solid fill; the picker must clear it when the scene
    // can put other content above that fill and below the decoration.
    pub(crate) workspace_background: Option<[f32; 3]>,
    shadow_enabled: bool,
    tab_indicator_customized: bool,
}

impl Default for Appearance {
    fn default() -> Self {
        let decoration = |enabled, r, g, b| Decoration {
            enabled,
            width: 4.,
            active: Paint::solid(Color::from_rgba8(r, g, b, 255)),
            inactive: Paint::solid(Color::from_rgba8(80, 80, 80, 255)),
            urgent: Paint::solid(Color::from_rgba8(155, 0, 0, 255)),
        };
        Self {
            ring: decoration(true, 127, 200, 255),
            border: decoration(false, 255, 200, 127),
            radii: [0.; 4],
            clip: false,
            background: None,
            // niri-config/src/appearance.rs: DEFAULT_BACKGROUND_COLOR.
            workspace_background: Some([0.25; 3]),
            shadow_enabled: false,
            tab_indicator_customized: false,
        }
    }
}

impl Appearance {
    pub(crate) fn needs_ring_background(&self) -> bool {
        let ring = &self.ring;
        self.workspace_background.is_some()
            && ring.enabled
            && ring.width > 0.
            && (ring.active.from.a < 1. || ring.active.to.a < 1.)
            // With a transparent inactive ring there is nothing to remove;
            // the overlay can already blend over the real underlying pixels.
            && (ring.inactive.from.a > 0. || ring.inactive.to.a > 0.)
    }
}

#[derive(Default)]
struct AppearanceRule {
    ring: DecorationRule,
    border: DecorationRule,
    radii: Option<[f32; 4]>,
    clip: Option<bool>,
    background: Option<bool>,
    shadow_enabled: Option<bool>,
}

impl AppearanceRule {
    fn parse(node: &Entry) -> Result<Self, &'static str> {
        let flag = |name| {
            child(node, name)
                .map(|entry| {
                    argument(entry)
                        .and_then(boolean)
                        .ok_or("invalid niri appearance flag")
                })
                .transpose()
        };
        let radii = child(node, "geometry-corner-radius")
            .map(|entry| {
                let radii = entry
                    .arguments
                    .iter()
                    .map(|value| number(value).filter(|radius| *radius >= 0.))
                    .collect::<Option<Vec<_>>>()
                    .ok_or("invalid niri corner radius")?;
                match radii.as_slice() {
                    [radius] => Ok([*radius; 4]),
                    &[a, b, c, d] => Ok([a, b, c, d]),
                    _ => Err("invalid niri corner radius"),
                }
            })
            .transpose()?;
        Ok(Self {
            ring: child(node, "focus-ring")
                .map(DecorationRule::parse)
                .transpose()?
                .unwrap_or_default(),
            border: child(node, "border")
                .map(DecorationRule::parse)
                .transpose()?
                .unwrap_or_default(),
            radii,
            clip: flag("clip-to-geometry")?,
            background: flag("draw-border-with-background")?,
            shadow_enabled: child(node, "shadow").and_then(|shadow| {
                if child(shadow, "off").is_some() {
                    Some(false)
                } else {
                    child(shadow, "on").map(|_| true)
                }
            }),
        })
    }

    fn apply(&self, style: &mut Appearance) {
        self.ring.apply(&mut style.ring);
        self.border.apply(&mut style.border);
        if let Some(radii) = self.radii {
            style.radii = radii;
        }
        if let Some(clip) = self.clip {
            style.clip = clip;
        }
        if let Some(background) = self.background {
            style.background = Some(background);
        }
        if let Some(enabled) = self.shadow_enabled {
            style.shadow_enabled = enabled;
        }
    }

    fn affects_coverage(&self) -> bool {
        self.ring.enabled.is_some()
            || self.ring.width.is_some()
            || self.border.enabled.is_some()
            || self.border.width.is_some()
            || self.radii.is_some()
            || self.clip.is_some()
            || self.shadow_enabled.is_some()
    }
}

struct LayoutRule {
    appearance: AppearanceRule,
    background: Option<Option<[f32; 3]>>,
    tab_indicator_customized: bool,
}

impl LayoutRule {
    fn parse(node: &Entry) -> Result<Self, &'static str> {
        Ok(Self {
            appearance: AppearanceRule::parse(node)?,
            // An explicitly transparent or unreadable fill must mask an
            // inherited opaque color rather than fall back to it.
            background: child(node, "background-color").map(|entry| {
                if !matches!(entry.arguments.len(), 1 | 4)
                    || entry.type_name.is_some()
                    || entry.arguments.iter().any(|arg| arg.type_name.is_some())
                    || !entry.properties.is_empty()
                    || entry.children().next().is_some()
                {
                    return None;
                }
                let [r, g, b, alpha] = color(entry)?.to_array();
                (alpha == 1. && [r, g, b].into_iter().all(f32::is_finite)).then_some([r, g, b])
            }),
            tab_indicator_customized: child(node, "tab-indicator").is_some_and(|tab| {
                ["gap", "position", "place-within-column"]
                    .into_iter()
                    .any(|name| child(tab, name).is_some())
            }),
        })
    }

    fn apply(&self, style: &mut Appearance) {
        self.appearance.apply(style);
        if let Some(background) = self.background {
            style.workspace_background = background;
        }
        style.tab_indicator_customized |= self.tab_indicator_customized;
    }
}

pub(crate) struct WindowFacts<'a> {
    pub(crate) app_id: Option<&'a str>,
    pub(crate) title: Option<&'a str>,
    pub(crate) focused: bool,
    pub(crate) active: bool,
    pub(crate) active_in_column: Option<bool>,
    pub(crate) floating: bool,
    pub(crate) urgent: bool,
}

enum Criterion {
    AppId(Regex),
    Title(Regex),
    Focused(bool),
    Active(bool),
    ActiveInColumn(bool),
    Floating(bool),
    Urgent(bool),
    Unavailable,
}

impl Criterion {
    fn parse(key: &str, value: &Value<Span>) -> Option<Self> {
        Some(match key {
            "app-id" => Self::AppId(Regex::new(text(value)?).ok()?),
            "title" => Self::Title(Regex::new(text(value)?).ok()?),
            "is-focused" => Self::Focused(boolean(value)?),
            "is-active" => Self::Active(boolean(value)?),
            "is-active-in-column" => Self::ActiveInColumn(boolean(value)?),
            "is-floating" => Self::Floating(boolean(value)?),
            "is-urgent" => Self::Urgent(boolean(value)?),
            _ => Self::Unavailable,
        })
    }

    fn matches(&self, window: &WindowFacts<'_>) -> Option<bool> {
        Some(match self {
            Self::AppId(regex) => window.app_id.is_some_and(|app| regex.is_match(app)),
            Self::Title(regex) => window.title.is_some_and(|title| regex.is_match(title)),
            Self::Focused(value) => window.focused == *value,
            Self::Active(value) => window.active == *value,
            Self::ActiveInColumn(value) => window.active_in_column? == *value,
            Self::Floating(value) => window.floating == *value,
            Self::Urgent(value) => window.urgent == *value,
            Self::Unavailable => return None,
        })
    }
}

struct WindowRule {
    matches: Vec<Vec<Criterion>>,
    excludes: Vec<Vec<Criterion>>,
    appearance: AppearanceRule,
}

impl WindowRule {
    fn parse(node: &Entry) -> Result<Self, &'static str> {
        let criteria = |name| {
            node.children()
                .filter(|entry| &**entry.node_name == name)
                .map(|entry| {
                    entry
                        .properties
                        .iter()
                        .map(|(key, value)| {
                            Criterion::parse(key, value).unwrap_or(Criterion::Unavailable)
                        })
                        .collect()
                })
                .collect()
        };
        Ok(Self {
            matches: criteria("match"),
            excludes: criteria("exclude"),
            appearance: AppearanceRule::parse(node)?,
        })
    }

    fn applies(&self, window: &WindowFacts<'_>, allow_unknown: bool) -> bool {
        let matches = |group: &Vec<Criterion>, unknown| {
            group
                .iter()
                .all(|criterion| criterion.matches(window).unwrap_or(unknown))
        };
        (self.matches.is_empty()
            || self
                .matches
                .iter()
                .any(|group| matches(group, allow_unknown)))
            && !self
                .excludes
                .iter()
                .any(|group| matches(group, !allow_unknown))
    }
}

#[derive(Default)]
pub(crate) struct NiriAppearance {
    layout: Appearance,
    workspaces: Vec<(String, LayoutRule)>,
    windows: Vec<WindowRule>,
    output_overrides: bool,
}

impl NiriAppearance {
    #[cfg(test)]
    pub(crate) fn load(path: &Path) -> Result<Self, Box<dyn Error>> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        Self::load_with_home(path, home.as_deref())
    }

    pub(crate) fn load_with_home(path: &Path, home: Option<&Path>) -> Result<Self, Box<dyn Error>> {
        let mut config = Self::default();
        config.read(path, home, false, &mut HashSet::new())?;
        Ok(config)
    }

    fn read(
        &mut self,
        path: &Path,
        home: Option<&Path>,
        optional: bool,
        stack: &mut HashSet<PathBuf>,
    ) -> Result<(), Box<dyn Error>> {
        let canonical = match path.canonicalize() {
            Ok(path) => path,
            Err(err) if optional && err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        };
        // Match niri's ten-level limit. Canonical paths also detect loops
        // through symlinks without changing the base for relative includes.
        if stack.len() >= 10 || !stack.insert(canonical.clone()) {
            return Err("recursive niri config include".into());
        }
        let read = || {
            if !canonical.metadata()?.is_file() {
                return Err(std::io::Error::new(
                    ErrorKind::InvalidInput,
                    "niri config is not a regular file",
                ));
            }
            std::fs::read_to_string(&canonical)
        };
        let contents = match read() {
            Ok(contents) => contents,
            Err(err) if optional && err.kind() == ErrorKind::NotFound => {
                stack.remove(&canonical);
                return Ok(());
            }
            Err(err) => return Err(err.into()),
        };
        let doc = knuffel::parse_ast::<Span>(&path.to_string_lossy(), &contents)?;
        for entry in &doc.nodes {
            match &**entry.node_name {
                "include" => {
                    let [value] = entry.arguments.as_slice() else {
                        return Err("niri include requires one path".into());
                    };
                    let include =
                        Path::new(text(value).ok_or("niri include path is not a string")?);
                    if entry.type_name.is_some()
                        || value.type_name.is_some()
                        || entry.children().next().is_some()
                    {
                        return Err("invalid niri include".into());
                    }
                    let mut optional = false;
                    for (key, value) in &entry.properties {
                        if &***key != "optional" || value.type_name.is_some() {
                            return Err("invalid niri include property".into());
                        }
                        optional =
                            boolean(value).ok_or("niri include optional must be a boolean")?;
                    }
                    let include = if let Ok(relative) = include.strip_prefix("~") {
                        home.ok_or("niri include needs a known home directory")?
                            .join(relative)
                    } else {
                        path.parent()
                            .unwrap_or_else(|| Path::new("."))
                            .join(include)
                    };
                    if include.file_name().is_none() {
                        return Err("niri include path has no file name".into());
                    }
                    self.read(&include, home, optional, stack)?;
                }
                "layout" => LayoutRule::parse(entry)?.apply(&mut self.layout),
                "output" => {
                    // We do not resolve per-output appearance (which can
                    // match by make/model/serial as well as connector).
                    self.output_overrides |= child(entry, "background-color").is_some()
                        || child(entry, "layout").is_some_and(|layout| {
                            [
                                "background-color",
                                "focus-ring",
                                "border",
                                "shadow",
                                "tab-indicator",
                            ]
                            .into_iter()
                            .any(|name| child(layout, name).is_some())
                        });
                }
                "workspace" => {
                    if let (Some(name), Some(layout)) =
                        (argument(entry).and_then(text), child(entry, "layout"))
                    {
                        self.workspaces
                            .push((name.to_owned(), LayoutRule::parse(layout)?));
                    }
                }
                "window-rule" => self.windows.push(WindowRule::parse(entry)?),
                // Known sections outside the visual subset. niri validates
                // their contents; an unrecognized file cannot supply defaults.
                "animations"
                | "binds"
                | "blur"
                | "clipboard"
                | "config-notification"
                | "cursor"
                | "debug"
                | "environment"
                | "gestures"
                | "hotkey-overlay"
                | "input"
                | "layer-rule"
                | "overview"
                | "prefer-no-csd"
                | "recent-windows"
                | "screenshot-path"
                | "spawn-at-startup"
                | "spawn-sh-at-startup"
                | "switch-events"
                | "xwayland-satellite" => {}
                _ => return Err("unrecognized niri config section".into()),
            }
        }
        stack.remove(&canonical);
        Ok(())
    }

    pub(crate) fn for_window(
        &self,
        workspace: Option<&str>,
        window: &WindowFacts<'_>,
    ) -> Appearance {
        let mut appearance = self.layout.clone();
        for (name, rule) in &self.workspaces {
            if workspace.is_some_and(|workspace| name.eq_ignore_ascii_case(workspace)) {
                rule.apply(&mut appearance);
            }
        }
        let mut picker_appearance = appearance.clone();
        let picker_window = WindowFacts {
            focused: false,
            active: false,
            ..*window
        };
        let mut uncertain_coverage = false;
        for rule in &self.windows {
            for (window, style) in [
                (window, &mut appearance),
                (&picker_window, &mut picker_appearance),
            ] {
                if rule.applies(window, false) {
                    rule.appearance.apply(style);
                } else if rule.appearance.affects_coverage() && rule.applies(window, true) {
                    uncertain_coverage = true;
                }
            }
        }
        // Focus-dependent rules can change when the overlay takes the keyboard.
        if self.output_overrides
            || uncertain_coverage
            || appearance.shadow_enabled
            || picker_appearance.shadow_enabled
            || appearance.ring.width != picker_appearance.ring.width
            || appearance.ring.enabled != picker_appearance.ring.enabled
            || appearance.border.width != picker_appearance.border.width
            || appearance.border.enabled != picker_appearance.border.enabled
            || appearance.radii != picker_appearance.radii
            // prefer-no-csd requests server decoration and/or tiled state;
            // only clipping bounds what the client actually draws.
            || !appearance.clip
            || !picker_appearance.clip
            // Customized tab indicators can appear along any of the edges.
            || (!window.floating && appearance.tab_indicator_customized)
        {
            appearance.workspace_background = None;
        }
        appearance.ring.inactive = picker_appearance.ring.inactive;
        appearance
    }
}

fn child<'a>(node: &'a Entry, name: &str) -> Option<&'a Entry> {
    node.children()
        .find(|entry| &**entry.node_name == name)
        .map(|entry| &**entry)
}

fn argument(node: &Entry) -> Option<&Value<Span>> {
    node.arguments.first()
}

fn text(value: &Value<Span>) -> Option<&str> {
    match &*value.literal {
        Literal::String(text) => Some(text),
        _ => None,
    }
}

fn boolean(value: &Value<Span>) -> Option<bool> {
    match *value.literal {
        Literal::Bool(value) => Some(value),
        _ => None,
    }
}

fn number(value: &Value<Span>) -> Option<f32> {
    match &*value.literal {
        Literal::Int(value) => i64::try_from(value).ok().map(|value| value as f32),
        Literal::Decimal(value) => f32::try_from(value).ok().filter(|value| value.is_finite()),
        _ => None,
    }
}

fn color(node: &Entry) -> Option<Color> {
    if let [r, g, b, a] = node.arguments.as_slice() {
        let byte = |value: &Value<Span>| match &*value.literal {
            Literal::Int(value) => u8::try_from(value).ok(),
            _ => None,
        };
        return Some(Color::from_rgba8(byte(r)?, byte(g)?, byte(b)?, byte(a)?));
    }
    csscolorparser::parse(text(argument(node)?)?)
        .ok()
        .map(|color| color.clamp())
}

/// Same opposing-radius constraint as the compositor, in the caller's units.
pub(crate) fn fit_radii(radii: [f32; 4], width: f32, height: f32) -> [f32; 4] {
    let [tl, tr, br, bl] = radii;
    let scale = 1.0f32
        .min(width / (tl + tr))
        .min(width / (bl + br))
        .min(height / (tl + bl))
        .min(height / (tr + br));
    radii.map(|radius| radius * scale)
}

/// Coverage of a buffer pixel centered at (x, y). Both callers use
/// pixel-aligned rectangular bounds; only the circular corners need sampling.
pub(crate) fn rounded_coverage(
    [x, y]: [f32; 2],
    [width, height]: [f32; 2],
    radii: [f32; 4],
) -> f32 {
    if x < 0. || y < 0. || x >= width || y >= height {
        return 0.;
    }
    let corners = [
        (x, y),
        (width - x, y),
        (width - x, height - y),
        (x, height - y),
    ];
    let mut coverage = 1.;
    for ((x, y), radius) in corners.into_iter().zip(radii) {
        if x - 0.5 < radius && y - 0.5 < radius && radius > 0. {
            coverage -= corner_cutout(f64::from(x), f64::from(y), f64::from(radius));
        }
    }
    coverage.clamp(0., 1.) as f32
}

/// Area removed from a pixel by one corner. Measure the pixel's intersection
/// with the corner square, then subtract what lies inside the quarter circle.
fn corner_cutout(x: f64, y: f64, radius: f64) -> f64 {
    let u0 = (radius - x - 0.5).max(0.);
    let u1 = (radius - x + 0.5).min(radius);
    let v0 = (radius - y - 0.5).max(0.);
    let v1 = (radius - y + 0.5).min(radius);
    let squared = radius * radius;
    if u1 * u1 + v1 * v1 <= squared {
        return 0.;
    }
    let area = (u1 - u0) * (v1 - v0);
    if u0 * u0 + v0 * v0 >= squared {
        return area;
    }

    // Along this interval the circle covers a partial column of the pixel.
    let circle_height = |u: f64| (squared - u * u).max(0.).sqrt();
    let start = circle_height(v1).clamp(u0, u1);
    let end = circle_height(v0).clamp(start, u1);
    let integral = |u: f64| 0.5 * (u * circle_height(u) + squared * (u / radius).asin());
    let covered = (start - u0) * (v1 - v0) + integral(end) - integral(start) - v0 * (end - start);
    (area - covered).clamp(0., area)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coverage_uses_the_area_of_the_corner_that_crosses_a_pixel() {
        let size = [20., 14.];
        let corner = [0.5, 0.5];
        let expected = std::f32::consts::FRAC_PI_4;
        for radius in [0.25, 0.5, 1.] {
            let alpha = rounded_coverage(corner, size, [radius, 0., 0., 0.]);
            assert!((alpha - (1. - radius * radius * (1. - expected))).abs() < 0.000_001);
        }
        assert_eq!(rounded_coverage(corner, size, [0.; 4]), 1.);
        assert_eq!(rounded_coverage([19.5, 0.5], size, [6., 0., 0., 0.]), 1.);
    }

    #[test]
    fn workspace_background_follows_niri_defaults_and_layout_overrides() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.kdl");
        let window = WindowFacts {
            app_id: None,
            title: None,
            focused: true,
            active: true,
            active_in_column: Some(true),
            floating: false,
            urgent: false,
        };
        let load = |config: &str| {
            std::fs::write(&path, config).unwrap();
            NiriAppearance::load(&path).unwrap()
        };
        let default = load("window-rule { clip-to-geometry true; }");
        assert_eq!(
            default.for_window(None, &window).workspace_background,
            Some([0.25; 3])
        );

        let configured = load(
            r##"
                layout { background-color "#404040"; }
                workspace "Work" { layout { background-color 64 128 192 255; }; }
                workspace "Glass" { layout { background-color "#40404080"; }; }
                workspace "Clear" { layout { background-color "transparent"; }; }
                workspace "Invalid" { layout { background-color "#404040" 1; }; }
                window-rule { clip-to-geometry true; }
            "##,
        );
        assert_eq!(
            configured.for_window(None, &window).workspace_background,
            Some([64. / 255.; 3])
        );
        assert_eq!(
            configured
                .for_window(Some("work"), &window)
                .workspace_background,
            Some([64., 128., 192.].map(|part| part / 255.))
        );
        for workspace in ["Glass", "Clear", "Invalid"] {
            assert_eq!(
                configured
                    .for_window(Some(workspace), &window)
                    .workspace_background,
                None
            );
        }
    }

    #[test]
    fn a_configuration_that_can_obscure_the_background_disables_flattening() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.kdl");
        let window = WindowFacts {
            app_id: None,
            title: None,
            focused: true,
            active: true,
            active_in_column: Some(true),
            floating: false,
            urgent: false,
        };
        for config in [
            "window-rule { clip-to-geometry false; }",
            "layout { shadow { on; }; }",
            "window-rule { match is-active=false; shadow { on; }; }",
            "window-rule { match is-focused=false; focus-ring { off; }; }",
            "window-rule { match is-window-cast-target=true; shadow { on; }; }",
            "layout { tab-indicator { gap 0; }; }",
            "output \"DP-1\" { layout { background-color \"black\"; }; }",
        ] {
            std::fs::write(
                &path,
                format!("window-rule {{ clip-to-geometry true; }}\n{config}"),
            )
            .unwrap();
            let appearance = NiriAppearance::load(&path)
                .unwrap()
                .for_window(None, &window);
            assert_eq!(appearance.workspace_background, None, "{config}");
        }
    }

    #[test]
    fn required_includes_must_exist_and_parse() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.kdl");
        for bad in [
            "include",
            "include 7",
            "include \"child.kdl\" optional=\"yes\"",
            "include \"child.kdl\"",
        ] {
            std::fs::write(&path, bad).unwrap();
            assert!(NiriAppearance::load(&path).is_err(), "{bad}");
        }
        let child = directory.path().join("child.kdl");
        std::fs::write(&child, "layout {").unwrap();
        assert!(NiriAppearance::load(&path).is_err());
        std::fs::write(&child, "unrelated-config").unwrap();
        assert!(NiriAppearance::load(&path).is_err());
        std::fs::write(
            &child,
            "layout { focus-ring { active-color \"not a color\"; }; }",
        )
        .unwrap();
        assert!(NiriAppearance::load(&path).is_err());
        std::fs::write(&path, "include \"child.kdl\" optional=true").unwrap();
        assert!(NiriAppearance::load(&path).is_err());
    }

    #[test]
    fn relative_includes_use_the_link_location_and_tilde_uses_home() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let target = root.join("target");
        let home = root.join("home");
        std::fs::create_dir(&target).unwrap();
        std::fs::create_dir(&home).unwrap();
        std::fs::write(
            target.join("config.kdl"),
            "include \"child.kdl\"\ninclude \"~/home.kdl\"",
        )
        .unwrap();
        std::fs::write(
            root.join("child.kdl"),
            "layout { focus-ring { width 2; }; }",
        )
        .unwrap();
        std::fs::write(
            home.join("home.kdl"),
            "layout { focus-ring { active-color \"red\"; }; }",
        )
        .unwrap();
        let path = root.join("config.kdl");
        std::os::unix::fs::symlink("target/config.kdl", &path).unwrap();
        let config = NiriAppearance::load_with_home(&path, Some(&home)).unwrap();
        assert_eq!(config.layout.ring.width, 2.);
        assert_eq!(config.layout.ring.active.from.to_rgba8(), [255, 0, 0, 255]);
    }

    #[test]
    fn includes_and_matching_rules_change_only_the_fields_they_set() {
        let directory = tempfile::tempdir().unwrap();
        let main = directory.path().join("config.kdl");
        std::fs::write(
            &main,
            r##"
layout {
    focus-ring { width 2; active-gradient from="#ff6b9d" to="#ffd1dc" angle=45; }
    border { off; }
}
include "layout.kdl"
include "missing.kdl" optional=true
window-rule { geometry-corner-radius 14; clip-to-geometry true; }
window-rule {
    match app-id="^org\\.test$"
    exclude title="dialog"
    focus-ring { active-color "limegreen"; }
    geometry-corner-radius 6 8 10 12
}
window-rule {
    match title="^square$"
    geometry-corner-radius 0
}
window-rule {
    match title="^unclipped$"
    clip-to-geometry false
}
"##,
        )
        .unwrap();
        std::fs::write(
            directory.path().join("layout.kdl"),
            r#"
layout { focus-ring { width 3; }; }
workspace "work" { layout { focus-ring { width 5; }; }; }
"#,
        )
        .unwrap();
        let config = NiriAppearance::load(&main).unwrap();
        let window = WindowFacts {
            app_id: Some("org.test"),
            title: Some("dialog"),
            focused: true,
            active: true,
            active_in_column: Some(true),
            floating: false,
            urgent: false,
        };
        let style = config.for_window(Some("work"), &window);
        assert_eq!(style.ring.width, 5.);
        assert_eq!(style.ring.active.angle, 45.);
        assert_eq!(style.ring.active.from.to_rgba8(), [255, 107, 157, 255]);
        assert!(!style.border.enabled);
        assert_eq!(style.radii, [14.; 4]);
        assert!(style.clip);

        let style = config.for_window(
            None,
            &WindowFacts {
                title: Some("main"),
                ..window
            },
        );
        assert_eq!(style.ring.width, 3.);
        assert_eq!(style.ring.active.from, style.ring.active.to);
        assert_eq!(style.ring.active.from.to_rgba8(), [50, 205, 50, 255]);
        assert_eq!(style.radii, [6., 8., 10., 12.]);
        let square = config.for_window(
            None,
            &WindowFacts {
                title: Some("square"),
                ..window
            },
        );
        assert_eq!(square.radii, [0.; 4]);
        assert!(square.clip);
        let unclipped = config.for_window(
            None,
            &WindowFacts {
                title: Some("unclipped"),
                ..window
            },
        );
        assert!(!unclipped.clip);
    }
}

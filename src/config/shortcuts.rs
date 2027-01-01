// Wayland sends Linux input-event codes. Use the same physical positions as
// the default shortcuts, independent of the active layout and modifiers.
pub(crate) const KEY_ESC: u32 = 1;
pub(crate) const KEY_DIGIT_FIRST: u32 = 2;
pub(crate) const KEY_DIGIT_LAST: u32 = 10;
pub(crate) const KEY_ZERO: u32 = 11;
pub(crate) const KEY_W: u32 = 17;
pub(crate) const KEY_E: u32 = 18;
pub(crate) const KEY_R: u32 = 19;
pub(crate) const KEY_P: u32 = 25;
pub(crate) const KEY_ENTER: u32 = 28;
pub(crate) const KEY_S: u32 = 31;
pub(crate) const KEY_H: u32 = 35;
pub(crate) const KEY_L: u32 = 38;
pub(crate) const KEY_C: u32 = 46;
pub(crate) const KEY_SPACE: u32 = 57;
pub(crate) const KEY_KPENTER: u32 = 96;
pub(crate) const KEY_UP: u32 = 103;
pub(crate) const KEY_LEFT: u32 = 105;
pub(crate) const KEY_RIGHT: u32 = 106;
pub(crate) const KEY_DOWN: u32 = 108;

const BINDINGS: &[(&str, u32)] = &[
    ("cancel", KEY_ESC),
    ("confirm", KEY_ENTER),
    ("confirm_region", KEY_SPACE),
    ("confirm_picker", KEY_KPENTER),
    ("screen_picker", KEY_S),
    ("window_mode", KEY_W),
    ("long_mode", KEY_L),
    ("toggle_cursor", KEY_H),
    ("adjust_region", KEY_C),
    ("edit", KEY_E),
    ("pin", KEY_P),
    ("debug_canvas", KEY_R),
    ("up", KEY_UP),
    ("down", KEY_DOWN),
    ("left", KEY_LEFT),
    ("right", KEY_RIGHT),
    ("screen_0", KEY_ZERO),
    ("screen_1", KEY_DIGIT_FIRST),
    ("screen_2", KEY_DIGIT_FIRST + 1),
    ("screen_3", KEY_DIGIT_FIRST + 2),
    ("screen_4", KEY_DIGIT_FIRST + 3),
    ("screen_5", KEY_DIGIT_FIRST + 4),
    ("screen_6", KEY_DIGIT_FIRST + 5),
    ("screen_7", KEY_DIGIT_FIRST + 6),
    ("screen_8", KEY_DIGIT_FIRST + 7),
    ("screen_9", KEY_DIGIT_LAST),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Shortcuts([u32; BINDINGS.len()]);

impl Default for Shortcuts {
    fn default() -> Self {
        Self(std::array::from_fn(|index| BINDINGS[index].1))
    }
}

impl Shortcuts {
    pub(super) fn set(&mut self, action: &str, value: &str) {
        let Some(index) = BINDINGS.iter().position(|&(name, _)| name == action) else {
            return;
        };
        if let Some(key) = parse_key(value) {
            self.0[index] = key;
        }
    }

    /// Validate the completed map so swaps work regardless of file order.
    /// If restoring a default creates another collision, restore that one too.
    pub(super) fn resolve_conflicts(&mut self) {
        loop {
            let proposed = self.0;
            for (index, (_, default)) in BINDINGS.iter().copied().enumerate() {
                let key = proposed[index];
                if proposed.iter().filter(|&&other| key == other).count() > 1 {
                    self.0[index] = default;
                }
            }
            if self.0 == proposed {
                break;
            }
        }
    }

    /// Map a physical key to its original command key before the mode decides
    /// whether that command is active. Unbound old shortcuts no longer fire.
    pub(crate) fn command_key(&self, key: u32) -> Option<u32> {
        self.0
            .iter()
            .position(|&binding| binding == key)
            .map(|index| BINDINGS[index].1)
    }
}

fn parse_key(value: &str) -> Option<u32> {
    // QWERTY rows and their first Linux input-event code.
    const ROWS: [(&str, u32); 3] = [("qwertyuiop", 16), ("asdfghjkl", 30), ("zxcvbnm", 44)];
    let value = value.to_ascii_lowercase();
    match value.as_str() {
        "esc" | "escape" => Some(KEY_ESC),
        "enter" | "return" => Some(KEY_ENTER),
        "space" => Some(KEY_SPACE),
        "kpenter" | "kp_enter" => Some(KEY_KPENTER),
        "up" => Some(KEY_UP),
        "down" => Some(KEY_DOWN),
        "left" => Some(KEY_LEFT),
        "right" => Some(KEY_RIGHT),
        "f11" => Some(87),
        "f12" => Some(88),
        value => match value.as_bytes() {
            b"0" => Some(KEY_ZERO),
            [digit @ b'1'..=b'9'] => Some(KEY_DIGIT_FIRST + u32::from(*digit - b'1')),
            [b'a'..=b'z'] => ROWS
                .iter()
                .find_map(|&(row, start)| row.find(value).map(|index| start + index as u32)),
            [b'f', digit @ b'1'..=b'9'] => Some(59 + u32::from(*digit - b'1')),
            b"f10" => Some(68),
            _ => None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn example_lists_each_default_shortcut() {
        let example = include_str!("../../examples/screenshot.config");
        assert_eq!(Config::parse(example), Config::default());
        let entries = example
            .lines()
            .filter_map(|line| line.strip_prefix("shortcut."))
            .filter_map(|line| line.split_once('='))
            .collect::<Vec<_>>();
        assert_eq!(entries.len(), BINDINGS.len());
        for &(action, key) in BINDINGS {
            let value = entries
                .iter()
                .find_map(|(name, value)| (name.trim() == action).then_some(value.trim()));
            assert_eq!(value.and_then(parse_key), Some(key), "{action}");
            assert_eq!(Shortcuts::default().command_key(key), Some(key));
        }
    }
}

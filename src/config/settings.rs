//! What the settings panel offers, and how a change made there is written back
//! to the TOML file.
//!
//! The file stays the one source of truth: the panel reads it, and every
//! change re-reads it from disk, edits the one key it is about with
//! `toml_edit` (so comments, ordering and any keys the panel knows nothing of
//! survive), checks the result still loads, and writes it back. The file
//! watcher then reloads it like any other edit. Nothing here touches `AppKit`,
//! so it is all testable without a screen.

use toml_edit::{Array, DocumentMut, Item, Table, TableLike, Value};

/// A tab of the settings panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    General,
    Layout,
    Appearance,
    Trackpad,
    Shortcuts,
}

impl Section {
    pub const ALL: [Section; 5] = [
        Section::General,
        Section::Layout,
        Section::Appearance,
        Section::Trackpad,
        Section::Shortcuts,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Section::General => "General",
            Section::Layout => "Layout",
            Section::Appearance => "Appearance",
            Section::Trackpad => "Trackpad",
            Section::Shortcuts => "Shortcuts",
        }
    }
}

/// One choice of a [`Kind::Choice`]: what it writes to the file.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Choice {
    /// Removes the key, leaving blink's default.
    Unset,
    Int(i64),
    Text(&'static str),
}

/// What sort of value a setting holds, and so which control edits it.
#[derive(Clone, Copy, Debug)]
pub enum Kind {
    Toggle {
        default: bool,
    },
    Integer {
        min: i64,
        max: i64,
    },
    Number {
        min: f64,
        max: f64,
    },
    Choice {
        options: &'static [(&'static str, Choice)],
        /// The option shown while the key is not in the file.
        default: usize,
    },
    /// A `#RRGGBB` colour.
    Color {
        default: &'static str,
    },
    /// A list of numbers, written as `a, b, c`.
    Numbers {
        min: f64,
        max: f64,
    },
    /// Modifier keys, like `ctrl + alt`.
    Modifiers,
    /// One or more key chords, like `ctrl + alt - h`, separated by commas.
    Shortcut,
}

/// One entry of the settings panel, and the TOML key it edits.
#[derive(Clone, Copy, Debug)]
pub struct Setting {
    pub section: Section,
    /// The key's path from the top of the file, e.g. `["swipe", "snap"]`.
    pub path: &'static [&'static str],
    pub label: &'static str,
    /// A short explanation shown under the control.
    pub help: &'static str,
    pub kind: Kind,
    /// Shown in an empty text field: what blink uses while the key is unset.
    pub placeholder: &'static str,
}

const fn toggle(
    section: Section,
    path: &'static [&'static str],
    label: &'static str,
    help: &'static str,
    default: bool,
) -> Setting {
    Setting {
        section,
        path,
        label,
        help,
        kind: Kind::Toggle { default },
        placeholder: "",
    }
}

const fn field(
    section: Section,
    path: &'static [&'static str],
    label: &'static str,
    help: &'static str,
    kind: Kind,
    placeholder: &'static str,
) -> Setting {
    Setting {
        section,
        path,
        label,
        help,
        kind,
        placeholder,
    }
}

const fn shortcut(path: &'static [&'static str], label: &'static str) -> Setting {
    Setting {
        section: Section::Shortcuts,
        path,
        label,
        help: "",
        kind: Kind::Shortcut,
        placeholder: "none",
    }
}

const FINGERS: &[(&str, Choice)] = &[
    ("Off", Choice::Unset),
    ("3 fingers", Choice::Int(3)),
    ("4 fingers", Choice::Int(4)),
];
const DIRECTION: &[(&str, Choice)] = &[
    ("Natural", Choice::Text("Natural")),
    ("Reversed", Choice::Text("Reversed")),
];
const COLUMNS: &[(&str, Choice)] = &[
    ("1 column", Choice::Int(1)),
    ("2 columns", Choice::Int(2)),
    ("3 columns", Choice::Int(3)),
    ("4 columns", Choice::Int(4)),
];

use Section::{Appearance, General, Layout, Trackpad};

/// Everything the panel shows, in order. The file can hold far more; what is
/// not here is left untouched and stays editable by hand.
pub static SETTINGS: &[Setting] = &[
    // General
    toggle(
        General,
        &["options", "focus_follows_mouse"],
        "Focus follows mouse",
        "Hovering a window focuses it, without clicking.",
        true,
    ),
    toggle(
        General,
        &["options", "mouse_follows_focus"],
        "Mouse follows focus",
        "The pointer jumps to the window you switch to.",
        true,
    ),
    toggle(
        General,
        &["options", "auto_center"],
        "Centre focused column",
        "Scroll the strip so the focused window sits in the middle.",
        false,
    ),
    toggle(
        General,
        &["options", "compact_workspaces"],
        "Compact workspaces",
        "Remove empty workspaces and keep the numbers consecutive.",
        false,
    ),
    toggle(
        General,
        &["options", "insert_windows_mid_strip"],
        "Keep moved windows in place",
        "A window sent to another workspace lands where it was on screen.",
        false,
    ),
    toggle(
        General,
        &["options", "disable_native_tabs"],
        "Ignore native tabs",
        "Never merge a new window into a same-app tab group.",
        false,
    ),
    toggle(
        General,
        &["restore", "enabled"],
        "Restore layout on start",
        "Put windows back where they were when blink last quit.",
        true,
    ),
    // Layout
    toggle(
        Layout,
        &["options", "auto_fill_width"],
        "Fill the screen",
        "One window fills the screen; a second splits it 50/50.",
        false,
    ),
    field(
        Layout,
        &["columns", "builtin"],
        "Columns on built-in screen",
        "Until you pick a count for a workspace in the menu bar.",
        Kind::Choice {
            options: COLUMNS,
            default: 1,
        },
        "",
    ),
    field(
        Layout,
        &["columns", "external"],
        "Columns on external screen",
        "",
        Kind::Choice {
            options: COLUMNS,
            default: 1,
        },
        "",
    ),
    field(
        Layout,
        &["options", "preset_column_widths"],
        "Preset widths",
        "Fractions of the screen the Resize shortcut cycles through.",
        Kind::Numbers {
            min: 0.05,
            max: 4.0,
        },
        "0.25, 0.33333, 0.5, 0.66667, 0.75, 1, 1.5, 2",
    ),
    field(
        Layout,
        &["options", "window_width_step"],
        "Width step",
        "Fraction of the screen Wider / Narrower add or take away.",
        Kind::Number {
            min: 0.01,
            max: 1.0,
        },
        "0.05",
    ),
    field(
        Layout,
        &["options", "window_height_step"],
        "Height step",
        "Fraction of the screen Taller / Shorter add or take away.",
        Kind::Number {
            min: 0.01,
            max: 1.0,
        },
        "0.1",
    ),
    field(
        Layout,
        &["padding", "top"],
        "Screen padding top",
        "Pixels kept clear at each screen edge.",
        Kind::Integer { min: 0, max: 500 },
        "0",
    ),
    field(
        Layout,
        &["padding", "bottom"],
        "Screen padding bottom",
        "",
        Kind::Integer { min: 0, max: 500 },
        "0",
    ),
    field(
        Layout,
        &["padding", "left"],
        "Screen padding left",
        "",
        Kind::Integer { min: 0, max: 500 },
        "0",
    ),
    field(
        Layout,
        &["padding", "right"],
        "Screen padding right",
        "",
        Kind::Integer { min: 0, max: 500 },
        "0",
    ),
    // Appearance
    field(
        Appearance,
        &["options", "animation_speed"],
        "Animation speed",
        "Empty is instant. 8–20 slides fluidly; higher is faster.",
        Kind::Number {
            min: 0.0,
            max: 1000.0,
        },
        "instant",
    ),
    toggle(
        Appearance,
        &["options", "virtual_workspace_animations"],
        "Animate workspace switches",
        "Slide between workspaces instead of switching at once.",
        false,
    ),
    toggle(
        Appearance,
        &["decorations", "active", "border", "enabled"],
        "Border around focused window",
        "A window filling the screen never gets one.",
        false,
    ),
    field(
        Appearance,
        &["decorations", "active", "border", "color"],
        "Border colour",
        "",
        Kind::Color { default: "#FFFFFF" },
        "",
    ),
    field(
        Appearance,
        &["decorations", "active", "border", "width"],
        "Border width",
        "",
        Kind::Number {
            min: 0.0,
            max: 50.0,
        },
        "2",
    ),
    field(
        Appearance,
        &["decorations", "active", "border", "opacity"],
        "Border opacity",
        "",
        Kind::Number { min: 0.0, max: 1.0 },
        "1",
    ),
    field(
        Appearance,
        &["decorations", "inactive", "dim", "opacity"],
        "Dim other windows",
        "0 is off, 1 is black.",
        Kind::Number { min: 0.0, max: 1.0 },
        "0",
    ),
    toggle(
        Appearance,
        &["decorations", "minimap", "enabled"],
        "Strip minimap",
        "Shown briefly while you move around the strip.",
        false,
    ),
    toggle(
        Appearance,
        &["decorations", "minimap", "interactive"],
        "Clickable minimap",
        "Click an icon in the minimap to focus its window.",
        true,
    ),
    // Trackpad
    field(
        Trackpad,
        &["swipe", "gesture", "fingers_count"],
        "Swipe the strip with",
        "macOS uses three fingers for Spaces unless you turn that off.",
        Kind::Choice {
            options: FINGERS,
            default: 0,
        },
        "",
    ),
    field(
        Trackpad,
        &["swipe", "gesture", "direction"],
        "Swipe direction",
        "",
        Kind::Choice {
            options: DIRECTION,
            default: 0,
        },
        "",
    ),
    toggle(
        Trackpad,
        &["swipe", "gesture", "haptics"],
        "Haptic feedback",
        "",
        true,
    ),
    toggle(
        Trackpad,
        &["swipe", "snap"],
        "Snap after a swipe",
        "Come to rest with a window flush left, centred or flush right.",
        false,
    ),
    toggle(
        Trackpad,
        &["swipe", "continuous"],
        "Free scrolling",
        "Off keeps the strip against the screen edges.",
        true,
    ),
    field(
        Trackpad,
        &["swipe", "sensitivity"],
        "Sensitivity",
        "",
        Kind::Number {
            min: 0.01,
            max: 10.0,
        },
        "0.35",
    ),
    field(
        Trackpad,
        &["swipe", "deceleration"],
        "Deceleration",
        "",
        Kind::Number {
            min: 0.01,
            max: 100.0,
        },
        "4",
    ),
    field(
        Trackpad,
        &["swipe", "scroll", "modifier"],
        "Scroll the strip with",
        "Hold these and scroll, e.g. ctrl + alt.",
        Kind::Modifiers,
        "alt",
    ),
    // Shortcuts
    shortcut(&["bindings", "window_focus_west"], "Focus left"),
    shortcut(&["bindings", "window_focus_east"], "Focus right"),
    shortcut(
        &["bindings", "window_virtualopen_north"],
        "Previous workspace",
    ),
    shortcut(&["bindings", "window_virtualopen_south"], "Next workspace"),
    shortcut(&["bindings", "window_focus_first"], "Focus first"),
    shortcut(&["bindings", "window_focus_last"], "Focus last"),
    shortcut(&["bindings", "window_swap_west"], "Move left"),
    shortcut(&["bindings", "window_swap_east"], "Move right"),
    shortcut(
        &["bindings", "window_swap_north"],
        "Move to previous workspace",
    ),
    shortcut(&["bindings", "window_swap_south"], "Move to next workspace"),
    shortcut(&["bindings", "window_swap_first"], "Move to start"),
    shortcut(&["bindings", "window_swap_last"], "Move to end"),
    shortcut(&["bindings", "window_center"], "Centre"),
    shortcut(&["bindings", "window_resize"], "Cycle widths"),
    shortcut(&["bindings", "window_fullwidth"], "Full width"),
    shortcut(&["bindings", "window_taller"], "Taller"),
    shortcut(&["bindings", "window_shorter"], "Shorter"),
    shortcut(&["bindings", "window_equalize"], "Equal heights"),
    shortcut(&["bindings", "window_manage"], "Float / tile"),
    shortcut(&["bindings", "window_stack"], "Stack"),
    shortcut(&["bindings", "window_unstack"], "Unstack"),
    shortcut(&["bindings", "window_tabbeddisplay"], "Show column as tabs"),
    shortcut(&["bindings", "window_nextdisplay"], "Next display"),
    shortcut(&["bindings", "window_pin_left"], "Pin left"),
    shortcut(&["bindings", "window_virtualnum_1"], "Workspace 1"),
    shortcut(&["bindings", "window_virtualnum_2"], "Workspace 2"),
    shortcut(&["bindings", "window_virtualnum_3"], "Workspace 3"),
    shortcut(&["bindings", "window_virtualnum_4"], "Workspace 4"),
    shortcut(&["bindings", "window_virtualnum_5"], "Workspace 5"),
    shortcut(&["bindings", "window_virtualnum_6"], "Workspace 6"),
    shortcut(&["bindings", "window_virtualnum_7"], "Workspace 7"),
    shortcut(&["bindings", "window_virtualnum_8"], "Workspace 8"),
    shortcut(&["bindings", "window_virtualnum_9"], "Workspace 9"),
    shortcut(
        &["bindings", "window_virtualmovenum_1"],
        "Move to workspace 1",
    ),
    shortcut(
        &["bindings", "window_virtualmovenum_2"],
        "Move to workspace 2",
    ),
    shortcut(
        &["bindings", "window_virtualmovenum_3"],
        "Move to workspace 3",
    ),
    shortcut(
        &["bindings", "window_virtualmovenum_4"],
        "Move to workspace 4",
    ),
    shortcut(
        &["bindings", "window_virtualmovenum_5"],
        "Move to workspace 5",
    ),
    shortcut(
        &["bindings", "window_virtualmovenum_6"],
        "Move to workspace 6",
    ),
    shortcut(
        &["bindings", "window_virtualmovenum_7"],
        "Move to workspace 7",
    ),
    shortcut(
        &["bindings", "window_virtualmovenum_8"],
        "Move to workspace 8",
    ),
    shortcut(
        &["bindings", "window_virtualmovenum_9"],
        "Move to workspace 9",
    ),
    shortcut(&["bindings", "quit"], "Quit blink"),
];

/// A value from the panel, ready to be written to the file.
#[derive(Clone, Debug, PartialEq)]
pub enum Input {
    /// Remove the key, so blink falls back to its default.
    Unset,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Floats(Vec<f64>),
    /// A shortcut: one chord is written as a string, several as a list.
    Chords(Vec<String>),
}

/// What a control should show for a setting, read from the file.
#[derive(Clone, Debug, PartialEq)]
pub enum Shown {
    Bool(bool),
    /// The selected option of a [`Kind::Choice`].
    Index(usize),
    /// A text field's contents; empty while the key is unset.
    Text(String),
}

/// Reads what the file says for `setting`.
pub fn shown(doc: &DocumentMut, setting: &Setting) -> Shown {
    let value = lookup(doc.as_table(), setting.path).and_then(Item::as_value);
    match setting.kind {
        Kind::Toggle { default } => Shown::Bool(value.and_then(Value::as_bool).unwrap_or(default)),
        Kind::Choice { options, default } => {
            let index = value.and_then(|value| {
                options.iter().position(|(_, choice)| match choice {
                    Choice::Unset => false,
                    Choice::Int(int) => value.as_integer() == Some(*int),
                    Choice::Text(text) => value.as_str() == Some(*text),
                })
            });
            Shown::Index(index.unwrap_or(default))
        }
        Kind::Color { default } => {
            Shown::Text(value.and_then(Value::as_str).unwrap_or(default).to_string())
        }
        Kind::Integer { .. }
        | Kind::Number { .. }
        | Kind::Numbers { .. }
        | Kind::Modifiers
        | Kind::Shortcut => Shown::Text(value.map(text_of).unwrap_or_default()),
    }
}

/// A value as a text field shows it: numbers as typed, lists joined by
/// commas, strings without their quotes.
fn text_of(value: &Value) -> String {
    match value {
        Value::String(text) => text.value().clone(),
        Value::Integer(int) => int.value().to_string(),
        Value::Float(float) => format_float(*float.value()),
        Value::Boolean(flag) => flag.value().to_string(),
        Value::Array(array) => array.iter().map(text_of).collect::<Vec<_>>().join(", "),
        other => other.to_string().trim().to_string(),
    }
}

fn format_float(float: f64) -> String {
    // `{}` prints `1` for 1.0, which reads better in a field than `1.0`.
    format!("{float}")
}

/// Turns what was typed into a text field for `setting` into an [`Input`], or
/// says what is wrong with it. An empty field unsets the key.
pub fn parse_text(setting: &Setting, text: &str) -> Result<Input, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(Input::Unset);
    }
    let label = setting.label;
    match setting.kind {
        Kind::Integer { min, max } => {
            let int: i64 = text
                .parse()
                .map_err(|_| format!("{label}: “{text}” is not a whole number"))?;
            if !(min..=max).contains(&int) {
                return Err(format!("{label}: must be between {min} and {max}"));
            }
            Ok(Input::Int(int))
        }
        Kind::Number { min, max } => Ok(Input::Float(parse_number(label, text, min, max)?)),
        Kind::Numbers { min, max } => {
            let numbers = text
                .split([',', ' '])
                .filter(|part| !part.trim().is_empty())
                .map(|part| parse_number(label, part.trim(), min, max))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Input::Floats(numbers))
        }
        Kind::Color { .. } => {
            let hex = text.trim_start_matches('#');
            if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err(format!("{label}: use a colour like #5AC5C9"));
            }
            Ok(Input::Text(format!("#{}", hex.to_ascii_uppercase())))
        }
        Kind::Modifiers => {
            super::parse_modifiers(text).map_err(|err| format!("{label}: {err}"))?;
            Ok(Input::Text(text.to_string()))
        }
        Kind::Shortcut => Ok(Input::Chords(
            text.split(',')
                .map(str::trim)
                .filter(|chord| !chord.is_empty())
                .map(str::to_string)
                .collect(),
        )),
        Kind::Toggle { .. } | Kind::Choice { .. } => Err(format!("{label}: not edited as text")),
    }
}

fn parse_number(label: &str, text: &str, min: f64, max: f64) -> Result<f64, String> {
    let number: f64 = text
        .parse()
        .map_err(|_| format!("{label}: “{text}” is not a number"))?;
    if !number.is_finite() || number < min || number > max {
        return Err(format!("{label}: must be between {min} and {max}"));
    }
    Ok(number)
}

/// The [`Input`] for picking option `index` of a [`Kind::Choice`].
pub fn choice_input(setting: &Setting, index: usize) -> Option<Input> {
    let Kind::Choice { options, .. } = setting.kind else {
        return None;
    };
    Some(match options.get(index)?.1 {
        Choice::Unset => Input::Unset,
        Choice::Int(int) => Input::Int(int),
        Choice::Text(text) => Input::Text(text.to_string()),
    })
}

/// Checks each chord of a shortcut names keys this keyboard has, with
/// `keymap` from the current layout. A mistyped key would otherwise be
/// dropped from the loaded configuration with only a log line to show for it.
pub fn check_chords(label: &str, chords: &[String], keymap: &[(String, u8)]) -> Result<(), String> {
    for chord in chords {
        let binding: super::Keybinding = Value::from(chord.as_str())
            .to_string()
            .parse::<toml::Value>()
            .ok()
            .and_then(|value| value.try_into().ok())
            .ok_or_else(|| format!("{label}: “{chord}” is not a shortcut like ctrl + alt - h"))?;
        if super::keycode_for_key_name(&binding.key, keymap).is_none() {
            return Err(format!("{label}: there is no key called “{}”", binding.key));
        }
    }
    Ok(())
}

/// Checks `text` still loads as a configuration, so a change the panel makes
/// can never leave blink with a file it refuses. Main thread only: resolving
/// key names reads the keyboard layout.
pub fn validate(text: &str) -> Result<(), String> {
    super::InnerConfig::new(text)
        .map(drop)
        .map_err(|err| format!("the change would not load: {err}"))
}

/// The current keyboard's key names, for [`check_chords`]. Main thread only.
pub fn keymap() -> Vec<(String, u8)> {
    super::generate_virtual_keymap()
}

/// A `#RRGGBB` colour's components, 0–1.
pub fn color_components(hex: &str) -> (f64, f64, f64) {
    super::parse_hex_color(hex)
}

/// `#RRGGBB` for components in 0–1.
pub fn hex_color(red: f64, green: f64, blue: f64) -> String {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let byte = |component: f64| (component.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{:02X}{:02X}{:02X}", byte(red), byte(green), byte(blue))
}

/// Sets (or, for [`Input::Unset`], removes) the key at `path` in `source`,
/// returning the new file text. Everything else in the file, comments
/// included, is kept as it was.
pub fn apply(source: &str, path: &[&str], input: &Input) -> Result<String, String> {
    let mut doc: DocumentMut = source
        .parse()
        .map_err(|err| format!("the configuration file does not parse: {err}"))?;
    let Some((key, parents)) = path.split_last() else {
        return Err("empty setting path".to_string());
    };

    if *input == Input::Unset {
        if let Some(table) = lookup_table_mut(doc.as_table_mut(), parents) {
            table.remove(key);
        }
        return Ok(doc.to_string());
    }

    let table = ensure_table(doc.as_table_mut(), parents)?;
    let mut value = to_value(input);
    // Keep a comment trailing the old value (`key = 1  # why`).
    if let Some(old) = table.get(key).and_then(Item::as_value) {
        *value.decor_mut() = old.decor().clone();
    }
    match table.get_mut(key) {
        Some(item) if item.is_value() => *item = Item::Value(value),
        _ => {
            table.insert(key, Item::Value(value));
        }
    }
    Ok(doc.to_string())
}

fn to_value(input: &Input) -> Value {
    match input {
        Input::Unset => unreachable!("an unset input removes the key"),
        Input::Bool(flag) => Value::from(*flag),
        Input::Int(int) => Value::from(*int),
        Input::Float(float) => Value::from(*float),
        Input::Text(text) => Value::from(text.as_str()),
        Input::Floats(floats) => Value::Array(floats.iter().copied().collect::<Array>()),
        Input::Chords(chords) => match chords.as_slice() {
            [one] => Value::from(one.as_str()),
            many => Value::Array(many.iter().map(String::as_str).collect::<Array>()),
        },
    }
}

fn lookup<'a>(table: &'a Table, path: &[&str]) -> Option<&'a Item> {
    let (key, parents) = path.split_last()?;
    let mut current: &dyn TableLike = table;
    for parent in parents {
        current = current.get(parent)?.as_table_like()?;
    }
    current.get(key)
}

fn lookup_table_mut<'a>(table: &'a mut Table, path: &[&str]) -> Option<&'a mut dyn TableLike> {
    let mut current: &mut dyn TableLike = table;
    for key in path {
        current = current.get_mut(key)?.as_table_like_mut()?;
    }
    Some(current)
}

/// The table at `path`, creating any that are missing. New tables are
/// implicit, so setting `decorations.active.border.width` in a file without
/// any of them adds one `[decorations.active.border]` header, not three.
fn ensure_table<'a>(table: &'a mut Table, path: &[&str]) -> Result<&'a mut dyn TableLike, String> {
    let mut current: &mut dyn TableLike = table;
    for key in path {
        if !current.contains_key(key) {
            let mut table = Table::new();
            table.set_implicit(true);
            current.insert(key, Item::Table(table));
        }
        current = current
            .get_mut(key)
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| format!("“{key}” in the configuration file is not a table"))?;
    }
    Ok(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setting(path: &[&str]) -> &'static Setting {
        SETTINGS
            .iter()
            .find(|setting| setting.path == path)
            .expect("a known setting")
    }

    #[test]
    fn every_setting_path_is_unique_and_loads() {
        for (index, setting) in SETTINGS.iter().enumerate() {
            assert!(
                SETTINGS[..index]
                    .iter()
                    .all(|other| other.path != setting.path),
                "{:?} is listed twice",
                setting.path
            );
        }
        // Every shortcut names a command blink knows.
        for setting in SETTINGS.iter().filter(|s| s.section == Section::Shortcuts) {
            let argv = setting.path[1].split('_').collect::<Vec<_>>();
            assert!(
                super::super::parse_command(&argv).is_ok(),
                "{} is no command",
                setting.path[1]
            );
        }
    }

    #[test]
    fn setting_a_value_keeps_comments_and_other_keys() {
        let source =
            "# top comment\n[options]\n# why\nauto_center = false  # trailing\nother = 1\n";
        let out = apply(source, &["options", "auto_center"], &Input::Bool(true)).unwrap();
        assert_eq!(
            out,
            "# top comment\n[options]\n# why\nauto_center = true  # trailing\nother = 1\n"
        );
    }

    #[test]
    fn a_new_key_goes_into_its_table() {
        let source = "[options]\nauto_center = true\n\n[bindings]\nquit = \"alt - q\"\n";
        let out = apply(source, &["options", "animation_speed"], &Input::Float(12.0)).unwrap();
        assert_eq!(
            out,
            "[options]\nauto_center = true\nanimation_speed = 12.0\n\n[bindings]\nquit = \"alt - q\"\n"
        );
    }

    #[test]
    fn missing_tables_are_created_with_one_header() {
        let out = apply(
            "[options]\n",
            &["decorations", "active", "border", "width"],
            &Input::Float(1.5),
        )
        .unwrap();
        assert_eq!(
            out,
            "[options]\n\n[decorations.active.border]\nwidth = 1.5\n"
        );
        // And it reads back.
        let doc: DocumentMut = out.parse().unwrap();
        assert_eq!(
            shown(&doc, setting(&["decorations", "active", "border", "width"])),
            Shown::Text("1.5".into())
        );
    }

    #[test]
    fn dotted_and_inline_tables_are_edited_in_place() {
        let out = apply(
            "[swipe]\ngesture = { fingers_count = 3 }\n",
            &["swipe", "gesture", "fingers_count"],
            &Input::Int(4),
        )
        .unwrap();
        assert_eq!(out, "[swipe]\ngesture = { fingers_count = 4 }\n");
    }

    #[test]
    fn unset_removes_the_key_and_leaves_the_rest() {
        let source = "[options]\nauto_center = true\nanimation_speed = 12\n";
        let out = apply(source, &["options", "animation_speed"], &Input::Unset).unwrap();
        assert_eq!(out, "[options]\nauto_center = true\n");
        // Unsetting something that is not there changes nothing.
        let same = apply(&out, &["swipe", "snap"], &Input::Unset).unwrap();
        assert_eq!(same, out);
    }

    #[test]
    fn shown_falls_back_to_defaults() {
        let doc: DocumentMut = "[options]\nfocus_follows_mouse = false\n".parse().unwrap();
        assert_eq!(
            shown(&doc, setting(&["options", "focus_follows_mouse"])),
            Shown::Bool(false)
        );
        assert_eq!(
            shown(&doc, setting(&["options", "mouse_follows_focus"])),
            Shown::Bool(true)
        );
        assert_eq!(
            shown(&doc, setting(&["columns", "builtin"])),
            Shown::Index(1)
        );
        assert_eq!(
            shown(&doc, setting(&["swipe", "gesture", "fingers_count"])),
            Shown::Index(0)
        );
        assert_eq!(
            shown(&doc, setting(&["options", "animation_speed"])),
            Shown::Text(String::new())
        );
    }

    #[test]
    fn shortcuts_read_and_write_one_or_many_chords() {
        let path = &["bindings", "quit"];
        let quit = setting(path);
        let input = parse_text(quit, "ctrl + alt - q, alt - escape").unwrap();
        let out = apply("[bindings]\n", path, &input).unwrap();
        assert_eq!(
            out,
            "[bindings]\nquit = [\"ctrl + alt - q\", \"alt - escape\"]\n"
        );
        let doc: DocumentMut = out.parse().unwrap();
        assert_eq!(
            shown(&doc, quit),
            Shown::Text("ctrl + alt - q, alt - escape".into())
        );

        let one = parse_text(quit, "alt - q").unwrap();
        let out = apply(&out, path, &one).unwrap();
        assert_eq!(out, "[bindings]\nquit = \"alt - q\"\n");
    }

    #[test]
    fn text_is_checked_before_it_is_written() {
        let padding = setting(&["padding", "top"]);
        assert_eq!(parse_text(padding, " 8 ").unwrap(), Input::Int(8));
        assert!(parse_text(padding, "eight").is_err());
        assert!(parse_text(padding, "-1").is_err());
        assert_eq!(parse_text(padding, "").unwrap(), Input::Unset);

        let widths = setting(&["options", "preset_column_widths"]);
        assert_eq!(
            parse_text(widths, "0.5, 1 1.5").unwrap(),
            Input::Floats(vec![0.5, 1.0, 1.5])
        );
        assert!(parse_text(widths, "0.5, nope").is_err());

        let color = setting(&["decorations", "active", "border", "color"]);
        assert_eq!(
            parse_text(color, "5ac5c9").unwrap(),
            Input::Text("#5AC5C9".into())
        );
        assert!(parse_text(color, "#12345").is_err());

        let modifier = setting(&["swipe", "scroll", "modifier"]);
        assert!(parse_text(modifier, "ctrl + alt").is_ok());
        assert!(parse_text(modifier, "ctrl + hyper").is_err());
    }

    #[test]
    fn colours_round_trip() {
        let (red, green, blue) = color_components("#5AC5C9");
        assert_eq!(hex_color(red, green, blue), "#5AC5C9");
        assert_eq!(hex_color(2.0, -1.0, 0.5), "#FF0080");
    }

    #[test]
    fn chords_must_name_real_keys() {
        let keymap = vec![("q".to_string(), 12u8)];
        assert!(check_chords("Quit", &["ctrl + alt - q".into()], &keymap).is_ok());
        assert!(check_chords("Quit", &["ctrl + alt - qq".into()], &keymap).is_err());
        assert!(check_chords("Quit", &["ctrl - alt - q".into()], &keymap).is_err());
    }

    #[test]
    fn the_example_configuration_round_trips_untouched() {
        let example = include_str!("../../blink.example.toml");
        let doc: DocumentMut = example.parse().unwrap();
        assert_eq!(doc.to_string(), example);
        // Every setting reads from it, and writing back what it shows for a
        // toggle leaves the text alone.
        for setting in SETTINGS {
            if let (Shown::Bool(flag), true) = (
                shown(&doc, setting),
                lookup(doc.as_table(), setting.path).is_some(),
            ) {
                assert_eq!(
                    apply(example, setting.path, &Input::Bool(flag)).unwrap(),
                    example,
                    "{:?}",
                    setting.path
                );
            }
        }
    }
}

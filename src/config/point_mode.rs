//! The `[point_mode]` table: how point mode opens, how it looks, and the
//! keys that name the cells of its grid. The arrow keys nudge the pointer.

use serde::Deserialize;

use crate::errors::{Error, Result};

/// The grid's rows, top to bottom: the three letter rows of the keyboard,
/// one key per cell.
const DEFAULT_ROWS: [&str; 3] = ["qwertyuiop", "asdfghjkl;", "zxcvbnm,./"];
const DEFAULT_NUDGE: i32 = 10;
const DEFAULT_DIM: f64 = 0.0;
const DEFAULT_TAP_TIMEOUT_MS: u64 = 300;
const DEFAULT_HINT_CHARACTERS: &str = "asdfghjkl";
const DEFAULT_GRID_KEYS: &str = "rtyfghvbn";

/// The modifier whose tap on its own starts point mode.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(rename_all = "snake_case")]
pub enum PointTrigger {
    /// The left Command key.
    #[default]
    Lcmd,
    /// The right Command key.
    Rcmd,
    /// No tap; start point mode with a `mouse_point` binding instead.
    None,
}

/// What point mode shows first; Tab switches to the other.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(rename_all = "snake_case")]
pub enum PointOverlay {
    /// A label on each clickable thing in the focused window, read off its
    /// accessibility tree; the grid when it has none to show.
    #[default]
    Hints,
    /// The grid of letters over the whole display.
    Grid,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct PointModeOptions {
    /// The modifier tapped alone to start point mode. Default: `lcmd`.
    pub trigger: Option<PointTrigger>,
    /// How quickly the trigger has to be released to count as a tap.
    pub tap_timeout_ms: Option<u64>,
    /// The grid's rows of keys, top to bottom, all the same length.
    pub rows: Option<Vec<String>>,
    /// Whether the grid's lines and letters are drawn. Default: true.
    pub show_grid: Option<bool>,
    /// How dark the display goes, from 0 (not at all) to 1 (black).
    /// Default: 0, no dim.
    pub dim: Option<f64>,
    /// How far a tapped arrow key moves the pointer, in points. Default: 10.
    pub nudge: Option<i32>,
    /// The recursive grid's keys, one per cell of its 3 × 3, row by row, as
    /// Neru's `recursive_grid.keys`. Default: `rtyfghvbn`.
    pub grid_keys: Option<String>,
    /// What shows first: `hints` or `grid`. Default: hints.
    pub overlay: Option<PointOverlay>,
    /// The letters hint labels are made of, as Neru's `hint_characters`.
    /// Default: the home row, `asdfghjkl`.
    pub hint_characters: Option<String>,
}

impl PointModeOptions {
    pub fn trigger(&self) -> PointTrigger {
        self.trigger.unwrap_or_default()
    }

    pub fn tap_timeout_ms(&self) -> u64 {
        self.tap_timeout_ms.unwrap_or(DEFAULT_TAP_TIMEOUT_MS)
    }

    pub fn nudge(&self) -> i32 {
        self.nudge.unwrap_or(DEFAULT_NUDGE).max(1)
    }

    pub fn show_grid(&self) -> bool {
        self.show_grid.unwrap_or(true)
    }

    pub fn grid_keys(&self) -> Vec<char> {
        let keys: Vec<char> = self
            .grid_keys
            .as_deref()
            .unwrap_or(DEFAULT_GRID_KEYS)
            .chars()
            .map(|c| c.to_ascii_lowercase())
            .filter(|c| !c.is_whitespace())
            .collect();
        // Nine different keys, or the default.
        let distinct = keys.iter().enumerate().all(|(i, c)| !keys[..i].contains(c));
        if keys.len() == 9 && distinct {
            keys
        } else {
            DEFAULT_GRID_KEYS.chars().collect()
        }
    }

    pub fn overlay(&self) -> PointOverlay {
        self.overlay.unwrap_or_default()
    }

    pub fn hint_characters(&self) -> Vec<char> {
        self.hint_characters
            .as_deref()
            .unwrap_or(DEFAULT_HINT_CHARACTERS)
            .chars()
            .map(|c| c.to_ascii_lowercase())
            .filter(|c| !c.is_whitespace())
            .collect()
    }

    pub fn dim(&self) -> f64 {
        unit(self.dim, DEFAULT_DIM)
    }
}

/// `value`, or `default` if unset or not a number, kept within 0 to 1.
fn unit(value: Option<f64>, default: f64) -> f64 {
    value
        .filter(|value| value.is_finite())
        .unwrap_or(default)
        .clamp(0.0, 1.0)
}

/// The grid's keys, resolved to keycodes when the config is loaded.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PointKeys {
    /// Cells across.
    pub cols: usize,
    /// Every cell's key, row by row: its label and keycode.
    pub cells: Vec<(char, u8)>,
}

impl PointKeys {
    /// Resolves the configured (or default) rows with `resolve`, which maps a
    /// key name (`"a"`, `"comma"`) to its keycode.
    pub(crate) fn resolve(
        options: Option<&PointModeOptions>,
        resolve: impl Fn(&str) -> Option<u8>,
    ) -> Result<Self> {
        let rows: Vec<&str> = match options.and_then(|o| o.rows.as_ref()) {
            Some(rows) => rows.iter().map(String::as_str).collect(),
            None => DEFAULT_ROWS.to_vec(),
        };
        let mut cells = Vec::new();
        let mut cols = None;
        for row in &rows {
            let keys: Vec<char> = row.chars().filter(|c| !c.is_whitespace()).collect();
            if keys.is_empty() || cols.is_some_and(|cols| cols != keys.len()) {
                return Err(Error::InvalidConfig(
                    "point_mode.rows: every row needs the same number of keys".into(),
                ));
            }
            cols = Some(keys.len());
            for key in keys {
                let code = resolve(&key_name(key)).ok_or_else(|| {
                    Error::InvalidConfig(format!("point_mode.rows: no key types '{key}'"))
                })?;
                if cells.iter().any(|(_, seen)| *seen == code) {
                    return Err(Error::InvalidConfig(format!(
                        "point_mode.rows: '{key}' appears twice"
                    )));
                }
                cells.push((key.to_ascii_lowercase(), code));
            }
        }
        let cols = cols.ok_or_else(|| {
            Error::InvalidConfig("point_mode.rows: needs at least one row".into())
        })?;
        Ok(PointKeys { cols, cells })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    /// Cells down.
    #[cfg(test)]
    pub fn rows(&self) -> usize {
        self.cells.len().checked_div(self.cols).unwrap_or(0)
    }
}

/// The key name the keymap knows a typed character by.
fn key_name(c: char) -> String {
    match c {
        ',' => "comma".into(),
        '.' => "period".into(),
        ';' => "semicolon".into(),
        '/' => "slash".into(),
        '\'' => "quote".into(),
        '[' => "leftbracket".into(),
        ']' => "rightbracket".into(),
        '-' => "minus".into(),
        '=' => "equal".into(),
        '`' => "grave".into(),
        '\\' => "backslash".into(),
        c => c.to_ascii_lowercase().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Distinct fake keycodes for every name the defaults use.
    fn fake(name: &str) -> Option<u8> {
        match name {
            "comma" => Some(100),
            "period" => Some(101),
            "semicolon" => Some(102),
            "slash" => Some(103),
            name => {
                let c = name.chars().next()?;
                (name.len() == 1 && c.is_ascii_lowercase()).then(|| c as u8 - b'a')
            }
        }
    }

    #[test]
    fn defaults_are_the_keyboards_three_letter_rows() {
        let keys = PointKeys::resolve(None, fake).unwrap();
        assert_eq!((keys.rows(), keys.cols), (3, 10));
        assert_eq!(keys.cells[0], ('q', fake("q").unwrap()));
        assert_eq!(keys.cells[19], (';', fake("semicolon").unwrap()));
        assert_eq!(keys.cells[29], ('/', fake("slash").unwrap()));
    }

    #[test]
    fn rows_must_match_and_no_key_twice() {
        let ragged = PointModeOptions {
            rows: Some(vec!["qwe".into(), "as".into()]),
            ..PointModeOptions::default()
        };
        assert!(PointKeys::resolve(Some(&ragged), fake).is_err());
        let twice = PointModeOptions {
            rows: Some(vec!["qwe".into(), "asq".into()]),
            ..PointModeOptions::default()
        };
        assert!(PointKeys::resolve(Some(&twice), fake).is_err());
        let small = PointModeOptions {
            rows: Some(vec!["we r".into(), "sdf".into()]),
            ..PointModeOptions::default()
        };
        let keys = PointKeys::resolve(Some(&small), fake).unwrap();
        assert_eq!((keys.rows(), keys.cols), (2, 3));
    }

    #[test]
    fn the_table_parses_from_toml() {
        // Parsed against the layout-independent keymap: the live one goes
        // through TIS, which aborts off the main thread.
        let inner = crate::config::InnerConfig::parse_config_with_virtual_keys(
            "[point_mode]\ntrigger = \"rcmd\"\nnudge = 25\ntap_timeout_ms = 250\nshow_grid = false\ndim = 0.5\ngrid_keys = \"qweasdzxc\"\noverlay = \"grid\"\n",
            &[],
        )
        .unwrap();
        let config = crate::config::Config {
            inner: std::sync::Arc::new(arc_swap::ArcSwap::from_pointee(inner)),
        };
        assert_eq!(config.point_mode_trigger(), PointTrigger::Rcmd);
        assert_eq!(config.point_mode_nudge(), 25);
        assert_eq!(
            config.point_mode_tap_timeout(),
            std::time::Duration::from_millis(250)
        );
        assert_eq!(config.point_mode_keys().cells.len(), 30);
        assert!(!config.point_mode_show_grid());
        assert_eq!(config.point_mode_dim(), 0.5);
        assert_eq!(
            config.point_mode_grid_keys(),
            "qweasdzxc".chars().collect::<Vec<_>>()
        );
        assert_eq!(config.point_mode_overlay(), PointOverlay::Grid);

        let bare = crate::config::Config::try_from("").unwrap();
        assert_eq!(
            bare.point_mode_trigger(),
            PointTrigger::Lcmd,
            "on by default"
        );
        assert_eq!(bare.point_mode_nudge(), 10);
        assert!(bare.point_mode_show_grid());
        assert_eq!(
            bare.point_mode_grid_keys(),
            "rtyfghvbn".chars().collect::<Vec<_>>()
        );
        assert_eq!(bare.point_mode_overlay(), PointOverlay::Hints);
        assert_eq!(bare.point_mode_dim(), DEFAULT_DIM);
    }
}

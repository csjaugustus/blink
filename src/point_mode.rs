//! Point mode: drive the pointer from the keyboard, with a grid (the
//! default) or hints (a label on each clickable thing of the focused
//! window). The grid works as in Mouseless: the display cut into cells with
//! two-letter labels, the first letter a row and the second a column. Two
//! letters pick a cell and take the pointer to its middle; the cell is then
//! cut like the keyboard (`qwertyuiop / asdfghjkl; / zxcvbnm,./`), and a
//! third key clicks its spot. Backspace backs out a step. The arrow keys
//! move the pointer anywhere on the display, Space left-clicks and leaves,
//! ⌘-Space (either ⌘) right-clicks and leaves, and Escape backs out of a
//! label, or leaves.
//!
//! The event tap hands point mode every key while it is on
//! ([`crate::platform::input::set_point_capture`]); this module holds the
//! pure model, the system that runs it, and the `AppKit` indicator.

use bevy::ecs::entity::Entity;
use bevy::ecs::message::MessageReader;
use bevy::ecs::query::Has;
use bevy::ecs::query::{Added, With};
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{NonSendMut, Query, Res, ResMut, SystemParam};
use bevy::math::{DVec2, IRect, IVec2};
use bevy::time::Time;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSBezierPath, NSFont, NSFontWeightSemibold, NSPanel, NSScreenSaverWindowLevel, NSShadow,
    NSView, NSWindowAnimationBehavior, NSWindowCollectionBehavior,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::CGDirectDisplayID;
use objc2_foundation::{
    NSArray, NSAttributedString, NSDictionary, NSMutableAttributedString, NSNumber, NSObject,
    NSPoint, NSRect, NSSize, NSString, ns_string,
};
use objc2_quartz_core::{
    CABasicAnimation, CACurrentMediaTime, CAKeyframeAnimation, CALayer, CAMediaTiming, CATextLayer,
    CATransaction, kCAAnimationDiscrete, kCAFilterNearest,
};
use tracing::debug;

use crate::commands::{Command, MouseMove};
use crate::config::Config;
use crate::config::point_mode::PointKeys;
pub use crate::config::point_mode::{PointOverlay, PointTheme};
use crate::ecs::ActiveDisplayMarker;
use crate::ecs::FocusedMarker;
use crate::ecs::focus::{LastPointer, StripMotion, WindowMotion, at_rest};
use crate::events::Event;
use crate::hints::{Hints, labels};
use crate::manager::Window;
use crate::manager::{Display, Origin, WindowManager, origin_from};
use crate::minimap::hex;
use crate::platform::input::set_point_capture;

const KEYCODE_SPACE: u8 = 0x31;
const KEYCODE_ESCAPE: u8 = 0x35;
const KEYCODE_BACKSPACE: u8 = 0x33;
const KEYCODE_LEFT: u8 = 0x7B;
const KEYCODE_RIGHT: u8 = 0x7C;
const KEYCODE_DOWN: u8 = 0x7D;
const KEYCODE_UP: u8 = 0x7E;

// ── Model ───────────────────────────────────────────────────────────────

/// Cell `index` (row by row) of `frame` cut into `rows` × `cols`. Cells tile
/// `frame` exactly, the rounding spread across them.
pub(crate) fn cell_rect(frame: IRect, rows: usize, cols: usize, index: usize) -> IRect {
    let count = |n: usize| i64::try_from(n.max(1)).unwrap_or(i64::MAX);
    let edge = |min: i32, span: i32, at: usize, of: usize| {
        let at = i64::try_from(at).unwrap_or(i64::MAX);
        min + i32::try_from(i64::from(span) * at / count(of)).unwrap_or(span)
    };
    let (row, col) = (index / cols.max(1), index % cols.max(1));
    IRect::new(
        edge(frame.min.x, frame.width(), col, cols),
        edge(frame.min.y, frame.height(), row, rows),
        edge(frame.min.x, frame.width(), col + 1, cols),
        edge(frame.min.y, frame.height(), row + 1, rows),
    )
}

/// The grid's letters: this size at most, smaller in small cells, and none
/// in a cell too small for this size. A letter is narrower than it is tall:
/// half the cell's height, and its width a little over this share of the
/// size (plus a point of pill either side).
const LABEL_SIZE: f64 = 13.0;
const LABEL_MIN_SIZE: f64 = 8.0;
const LABEL_WIDTH: f64 = 0.65;

/// The size of the letter in `cell`, if it has room for one.
pub(crate) fn label_size(cell: IRect) -> Option<f64> {
    let size = LABEL_SIZE
        .min(f64::from(cell.height()) * 0.5)
        .min(f64::from(cell.width() - 2) / LABEL_WIDTH);
    (size >= LABEL_MIN_SIZE).then_some(size)
}

/// The size, in points, the grid's cells are at least: room for a label,
/// and cut ten across and three down by the keyboard, spots of at least
/// 14 × 16, room for their letters.
const GRID_CELL: IVec2 = IVec2::new(140, 48);

/// The two-letter grid over a display: as many rows and columns as fit
/// cells of at least [`GRID_CELL`], at most one per letter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LetterGrid {
    /// The letters labels are made of: a row's is its first, a column's its
    /// second.
    pub letters: Vec<char>,
    pub cols: usize,
    pub rows: usize,
}

impl LetterGrid {
    pub(crate) fn over(frame: IRect, letters: Vec<char>) -> Self {
        let most = letters.len().max(1);
        let fit = |span: i32, cell: i32| usize::try_from(span / cell).unwrap_or(1).clamp(1, most);
        LetterGrid {
            cols: fit(frame.width(), GRID_CELL.x),
            rows: fit(frame.height(), GRID_CELL.y),
            letters,
        }
    }

    /// Cell `index` (row by row) of the grid over `frame`.
    pub(crate) fn cell(&self, frame: IRect, index: usize) -> IRect {
        cell_rect(frame, self.rows, self.cols, index)
    }

    /// Cell `index`'s label: its row's letter, then its column's.
    pub(crate) fn label(&self, index: usize) -> String {
        [index / self.cols.max(1), index % self.cols.max(1)]
            .iter()
            .filter_map(|at| self.letters.get(*at))
            .collect()
    }

    pub(crate) fn len(&self) -> usize {
        self.cols * self.rows
    }
}

/// `point` moved by `delta`, kept on `frame`.
pub(crate) fn nudge(point: Origin, delta: IVec2, frame: IRect) -> Origin {
    (point + delta).clamp(frame.min, frame.max - IVec2::ONE)
}

/// What a key does in point mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointAction {
    /// Jump to a cell's middle.
    Zone(usize),
    /// Move by one step in a direction (each component -1, 0 or 1).
    Nudge(IVec2),
    /// Click where the pointer is, and leave.
    Click,
    /// Right-click where the pointer is, and leave.
    RightClick,
    /// Leave, the pointer where it is.
    Exit,
    /// Widen the grid back by one step.
    Back,
    /// Not one of point mode's keys; swallowed all the same.
    Ignore,
}

/// What `keycode` (typed with ⌘ held if `cmd`) does.
pub(crate) fn action_for(keys: &PointKeys, keycode: u8, cmd: bool) -> PointAction {
    match keycode {
        KEYCODE_SPACE if cmd => return PointAction::RightClick,
        // ⌘ with a letter: the letter, its click a right click.
        _ if cmd => {
            return (keys.cells.iter().position(|(_, code)| *code == keycode))
                .map_or(PointAction::Ignore, PointAction::Zone);
        }
        KEYCODE_SPACE => return PointAction::Click,
        KEYCODE_ESCAPE => return PointAction::Exit,
        KEYCODE_BACKSPACE => return PointAction::Back,
        _ => (),
    }
    if let Some(zone) = keys.cells.iter().position(|(_, code)| *code == keycode) {
        return PointAction::Zone(zone);
    }
    match keycode {
        KEYCODE_LEFT => PointAction::Nudge(IVec2::NEG_X),
        KEYCODE_RIGHT => PointAction::Nudge(IVec2::X),
        KEYCODE_UP => PointAction::Nudge(IVec2::NEG_Y),
        KEYCODE_DOWN => PointAction::Nudge(IVec2::Y),
        _ => PointAction::Ignore,
    }
}

/// A hint just jumped to, its label lit while the pointer stays put.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lit {
    /// The hint's index.
    pub zone: usize,
    /// Where the jump put the pointer.
    pub at: Origin,
}

/// A clickable thing of the focused window, and the label that jumps to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hint {
    pub label: String,
    pub rect: IRect,
}

/// The focused window's hints, as far as they are known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HintTargets {
    /// Being read off its accessibility tree.
    Loading,
    Ready(Vec<Hint>),
    /// It has none to show (or none were asked for).
    Unavailable,
}

/// Point mode while it is on, on one display.
#[derive(Clone, Debug, PartialEq)]
pub struct ActivePoint {
    pub display: CGDirectDisplayID,
    /// The whole display, menu bar included, in screen coordinates.
    pub frame: IRect,
    /// The keys point mode knows: the keyboard's letter rows.
    pub keys: PointKeys,
    /// The two-letter grid over the display.
    pub grid: LetterGrid,
    /// The grid's cell picked by its two letters, cut like the keyboard.
    pub cell: Option<usize>,
    /// Whether the grid is drawn.
    pub show_grid: bool,
    /// How the grid looks.
    pub theme: PointTheme,
    /// How dark the display goes, from 0 to 1.
    pub dim: f64,
    /// The hint last jumped to, until the pointer moves off the spot.
    pub lit: Option<Lit>,
    /// Hints or the grid.
    pub overlay: PointOverlay,
    pub hints: HintTargets,
    /// The start of a hint's (or the grid's) label, typed so far.
    pub typed: String,
    /// The letters hint labels are made of.
    pub hint_alphabet: Vec<char>,
    /// The window the hints are (being read) for.
    pub hinted: Option<Entity>,
}

#[derive(Debug, Default, Resource)]
pub struct PointMode {
    pub active: Option<ActivePoint>,
    /// A window focus moved to with hints showing, and when: its hints are
    /// read once it sits still there.
    pub rehint: Option<(Entity, std::time::Duration)>,
    /// Where point mode last clicked as it left: a picked cell glitches out
    /// from there.
    pub clicked: Option<Origin>,
}

/// What a key does on the grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GridStep {
    /// A row's letter, typed: the column's comes next.
    Row,
    /// A cell picked: the pointer goes to its middle, and the keyboard cuts
    /// it.
    Cell(Origin),
    /// A spot of the picked cell, by its key: click it.
    Click(Origin),
}

/// `letter` typed on the grid: a row's letter, then a column's (which picks
/// the cell), then a key of the keyboard (which picks the spot in the cell).
/// `None` for a letter that does none of these.
pub(crate) fn grid_key(active: &mut ActivePoint, letter: char) -> Option<GridStep> {
    let (frame, grid) = (active.frame, &active.grid);
    if let Some(cell) = active.cell {
        let keys = &active.keys;
        let key = keys.cells.iter().position(|(key, _)| *key == letter)?;
        let spot = cell_rect(grid.cell(frame, cell), keys.rows(), keys.cols, key);
        return Some(GridStep::Click(spot.center()));
    }
    let at = grid.letters.iter().position(|c| *c == letter)?;
    let Some(row) = active.typed.chars().next() else {
        (at < grid.rows).then_some(())?;
        active.typed.push(letter);
        return Some(GridStep::Row);
    };
    (at < grid.cols).then_some(())?;
    let row = grid.letters.iter().position(|c| *c == row)?;
    let index = row * grid.cols + at;
    let middle = grid.cell(frame, index).center();
    active.typed.clear();
    active.cell = Some(index);
    Some(GridStep::Cell(middle))
}

/// Backs out a step on the grid: from the picked cell to its row, or from
/// the row to nothing typed.
pub(crate) fn grid_back(active: &mut ActivePoint) {
    let grid = &active.grid;
    active.typed = match active.cell.take() {
        Some(cell) => grid
            .letters
            .get(cell / grid.cols.max(1))
            .into_iter()
            .collect(),
        None => String::new(),
    };
}

/// The rows, or a row's cells, a grid step takes away or brings back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pieces {
    /// Every row but row `kept`.
    Rows { kept: usize },
    /// Every cell of `row` but the one in column `kept`.
    Columns { row: usize, kept: usize },
    /// Every row, as the grid comes up: from the middle out.
    All,
    /// Every spot of the picked cell, as point mode clicks spot `from`:
    /// from there out.
    Spots { from: usize },
}

/// A grid step that glitches: narrowing takes the pieces away (`out`),
/// backing out brings them back (the same frames backwards).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Glitch {
    pub pieces: Pieces,
    pub out: bool,
}

/// How the grid shown as `from` changes to `to`, if it glitches: a row's
/// letter typed, a cell picked, or backing out of either (by Backspace or
/// Escape). Hints, or a grid not drawn, and nothing does.
pub(crate) fn grid_glitch(from: &ActivePoint, to: &ActivePoint) -> Option<Glitch> {
    let same = from.frame == to.frame && from.grid == to.grid;
    let grids = from.overlay == PointOverlay::Grid && to.overlay == PointOverlay::Grid;
    if !(same && grids && from.show_grid && to.show_grid) {
        return None;
    }
    let grid = &to.grid;
    let cols = grid.cols.max(1);
    let row_of = |typed: &str| {
        let letter = typed.chars().next()?;
        grid.letters.iter().position(|c| *c == letter)
    };
    let (pieces, out) = match (from.cell, from.typed.len(), to.cell, to.typed.len()) {
        // The whole grid, then a row's letter.
        (None, 0, None, 1) => (
            Pieces::Rows {
                kept: row_of(&to.typed)?,
            },
            true,
        ),
        // The row, then its cell.
        (None, 1, Some(cell), _) => (
            Pieces::Columns {
                row: cell / cols,
                kept: cell % cols,
            },
            true,
        ),
        // Back from the row to the whole grid.
        (None, 1, None, 0) => (
            Pieces::Rows {
                kept: row_of(&from.typed)?,
            },
            false,
        ),
        // Back from the cell to its row...
        (Some(cell), _, None, 1) => (
            Pieces::Columns {
                row: cell / cols,
                kept: cell % cols,
            },
            false,
        ),
        // ... or (Escape) to the whole grid.
        (Some(cell), _, None, 0) => (Pieces::Rows { kept: cell / cols }, false),
        _ => return None,
    };
    Some(Glitch { pieces, out })
}

/// The grid coming up as point mode starts glitches in, from its middle
/// rows out, as backing out to it does.
pub(crate) fn grid_opening(active: &ActivePoint) -> Option<Glitch> {
    let fresh = active.typed.is_empty() && active.cell.is_none();
    (active.overlay == PointOverlay::Grid && active.show_grid && fresh).then_some(Glitch {
        pieces: Pieces::All,
        out: false,
    })
}

/// Point mode leaving with a click at `at`, over the grid as `shown`: with
/// a cell picked and the click on one of its spots, the cell glitches out
/// from that spot.
pub(crate) fn click_glitch(shown: &ActivePoint, at: Origin) -> Option<Glitch> {
    let cell = shown.cell?;
    if shown.overlay != PointOverlay::Grid || !shown.show_grid {
        return None;
    }
    let (keys, cell) = (&shown.keys, shown.grid.cell(shown.frame, cell));
    let from = (0..keys.cells.len()).find(|spot| {
        let rect = cell_rect(cell, keys.rows(), keys.cols, *spot);
        rect.contains(at) && at.x < rect.max.x && at.y < rect.max.y
    })?;
    Some(Glitch {
        pieces: Pieces::Spots { from },
        out: true,
    })
}

/// How soon spot `at` of a cell cut `rows` × `cols` goes once spot `from` is
/// clicked, as a distance for [`glitch_frames`]: the clicked spot first (1,
/// as if the farthest), the spot farthest from it last (0).
pub(crate) fn away_from_click(rows: usize, cols: usize, from: usize, at: usize) -> f64 {
    let cols = cols.max(1);
    let float = |n: usize| f64::from(u32::try_from(n).unwrap_or(u32::MAX));
    let distance = |a: usize, b: usize| {
        let (dr, dc) = (
            float(a / cols) - float(b / cols),
            float(a % cols) - float(b % cols),
        );
        dr.hypot(dc)
    };
    let farthest = (0..rows * cols)
        .map(|spot| distance(from, spot))
        .fold(0.0, f64::max);
    if farthest > 0.0 {
        1.0 - distance(from, at) / farthest
    } else {
        1.0
    }
}

/// The glitch, all of it: snappy, so it never holds anything up (and keys
/// typed during it act at once all the same).
pub(crate) const GLITCH_DURATION: f64 = 0.15;
/// Its frames over that time, about one a screen refresh.
pub(crate) const GLITCH_FRAMES: usize = 9;
/// The share of the glitch each piece spends breaking up, the outermost
/// first and the one next to what is kept last.
const GLITCH_WINDOW: f64 = 0.5;
/// The pixel blocks a piece breaks into, in points (half that for a
/// cell's small spots), and the most of them a piece jitters sideways by.
pub(crate) const GLITCH_BLOCK: i32 = 8;
pub(crate) const GLITCH_SPOT_BLOCK: i32 = 4;
const GLITCH_SHIFT: f64 = 3.0;

/// One frame of a piece's glitch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GlitchFrame {
    /// Whether it shows at all (it flickers).
    pub shown: bool,
    /// How far sideways, in points: whole blocks.
    pub shift: i32,
    /// Which of its blocks show, row by row.
    pub mask: Vec<bool>,
}

/// A number in `0..1` from `seed`, `frame` and `at`, the same each time.
pub(crate) fn noise(seed: u64, frame: usize, at: usize) -> f64 {
    let mut x = seed
        ^ (frame as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (at as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    f64::from(u32::try_from(x >> 40).unwrap_or(0)) / f64::from(1u32 << 24)
}

/// A piece's frames as it goes, whole to gone: `away` is how far it is from
/// what is kept (0 next to it, 1 the farthest), `blocks` how many it breaks
/// into, `block` their size in points. It starts breaking up at once if it is the farthest, and is gone
/// by the end if it is the nearest; while it breaks up it flickers, jitters
/// sideways and loses ever more blocks.
pub(crate) fn glitch_frames(away: f64, blocks: usize, block: i32, seed: u64) -> Vec<GlitchFrame> {
    frames_in_window(GLITCH_WINDOW, away, blocks, block, seed)
}

/// A lone piece's frames, whole to gone, breaking up over the whole glitch
/// rather than its share of it: an overlay coming or going by itself.
pub(crate) fn whole_frames(blocks: usize, block: i32, seed: u64) -> Vec<GlitchFrame> {
    frames_in_window(1.0, 1.0, blocks, block, seed)
}

/// [`glitch_frames`], each piece breaking up over `window` of the glitch.
fn frames_in_window(
    window: f64,
    away: f64,
    blocks: usize,
    block: i32,
    seed: u64,
) -> Vec<GlitchFrame> {
    let gone = window + (1.0 - window) * (1.0 - away.clamp(0.0, 1.0));
    let frames = f64::from(u32::try_from(GLITCH_FRAMES).unwrap_or(1));
    (0..GLITCH_FRAMES)
        .map(|frame| {
            let at = f64::from(u32::try_from(frame).unwrap_or(0)) / frames;
            let broken = ((at - (gone - window)) / window).clamp(0.0, 1.0);
            if broken <= 0.0 {
                return GlitchFrame {
                    shown: true,
                    shift: 0,
                    mask: vec![true; blocks],
                };
            }
            let shift =
                ((noise(seed, frame, usize::MAX) * 2.0 - 1.0) * GLITCH_SHIFT * broken).round();
            GlitchFrame {
                shown: broken < 1.0 && noise(seed, frame, usize::MAX - 1) >= 0.3 * broken,
                // At most a few blocks: the cast cannot truncate.
                #[allow(clippy::cast_possible_truncation)]
                shift: shift as i32 * block,
                mask: (0..blocks)
                    .map(|block| noise(seed, frame, block) >= 0.85 * broken)
                    .collect(),
            }
        })
        .collect()
}

/// How far piece `at` of a line of `len` is from its middle: 0 at the
/// middle, 1 at either end.
pub(crate) fn away_from_middle(len: usize, at: usize) -> f64 {
    let float = |n: usize| f64::from(u32::try_from(n).unwrap_or(u32::MAX));
    let middle = float(len.saturating_sub(1)) / 2.0;
    if middle > 0.0 {
        (float(at) - middle).abs() / middle
    } else {
        0.0
    }
}

/// How far piece `at` of a line of `len` is from `kept`: 0 next to it, 1
/// the farthest.
pub(crate) fn away(len: usize, kept: usize, at: usize) -> f64 {
    let farthest = kept.max(len.saturating_sub(1).saturating_sub(kept));
    let float = |n: usize| f64::from(u32::try_from(n).unwrap_or(u32::MAX));
    if farthest > 1 {
        float(kept.abs_diff(at).saturating_sub(1)) / float(farthest - 1)
    } else {
        0.0
    }
}

/// Types `letter` toward a hint's label: kept if some label goes on that
/// way, dropped if none does. A whole label typed jumps to its hint: its
/// index and middle.
pub(crate) fn type_hint(active: &mut ActivePoint, letter: char) -> Option<(usize, Origin)> {
    let HintTargets::Ready(hints) = &active.hints else {
        return None;
    };
    let mut typed = active.typed.clone();
    typed.push(letter);
    if !hints.iter().any(|hint| hint.label.starts_with(&typed)) {
        return None;
    }
    if let Some(index) = hints.iter().position(|hint| hint.label == typed) {
        active.typed.clear();
        return Some((index, hints[index].rect.center()));
    }
    active.typed = typed;
    None
}

/// Types the letter of `key` toward a hint's label, and jumps to the hint
/// once its whole label is typed.
fn hint_key(
    active: &mut ActivePoint,
    key: usize,
    window_manager: &WindowManager,
    last: &mut LastPointer,
) {
    let letter = active.keys.cells[key].0;
    if let Some((zone, at)) = type_hint(active, letter) {
        window_manager.warp_mouse(at);
        last.warped(at);
        active.lit = Some(Lit { zone, at });
    }
}

/// The letters hint labels are made of: the configured ones point mode has
/// keys for, each once, or (fewer than two of those) the grid's letter keys.
pub(crate) fn hint_alphabet(characters: &[char], keys: &PointKeys) -> Vec<char> {
    let mut alphabet: Vec<char> = Vec::new();
    for c in characters {
        if keys.cells.iter().any(|(key, _)| key == c) && !alphabet.contains(c) {
            alphabet.push(*c);
        }
    }
    if alphabet.len() < 2 {
        alphabet = keys
            .cells
            .iter()
            .map(|(key, _)| *key)
            .filter(char::is_ascii_alphabetic)
            .collect();
    }
    alphabet
}

/// Reads hints for the focused window.
#[derive(SystemParam)]
pub(crate) struct HintSource<'w, 's> {
    hints: ResMut<'w, Hints>,
    focused: Query<'w, 's, (Entity, &'static Window), With<FocusedMarker>>,
}

impl HintSource<'_, '_> {
    /// Starts reading the focused window's hints for `active`, or, with no
    /// window to read them off, switches it to the grid.
    fn request(&mut self, active: &mut ActivePoint) {
        active.typed.clear();
        let focused = self.focused.single().ok();
        active.hinted = focused.map(|(entity, _)| entity);
        let target = focused.and_then(|(_, window)| {
            let visible = active.frame.intersect(window.frame());
            let pid = window.pid().ok()?;
            (!visible.is_empty()).then_some((pid, window.id(), visible))
        });
        if let Some((pid, window, visible)) = target {
            self.hints.request(pid, window, visible);
            active.hints = HintTargets::Loading;
        } else {
            active.hints = HintTargets::Unavailable;
            active.overlay = PointOverlay::Grid;
        }
    }
}

/// Takes in the focused window's hints once they are read, labelled. None
/// to show, and point mode falls back to the grid.
pub(crate) fn receive_hints(mut hints: ResMut<Hints>, mut mode: ResMut<PointMode>) {
    let Some(reply) = hints.reply() else {
        return;
    };
    let Some(active) = mode.active.as_mut() else {
        return;
    };
    if active.hints != HintTargets::Loading {
        return;
    }
    let labels = labels(reply.targets.len(), &active.hint_alphabet);
    if labels.is_empty() {
        debug!("point mode: no hints, so the grid");
        active.hints = HintTargets::Unavailable;
        active.overlay = PointOverlay::Grid;
        return;
    }
    active.hints = HintTargets::Ready(
        labels
            .into_iter()
            .zip(reply.targets)
            .map(|(label, rect)| Hint { label, rect })
            .collect(),
    );
}

/// How long a newly focused window has to be in place before its hints are
/// read (its app may still be moving it), and how long that is waited for at
/// most.
const REHINT_SETTLE: std::time::Duration = std::time::Duration::from_millis(80);
const REHINT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// With hints showing, focus moving to another window (a ⌃⌥-arrow, say)
/// takes the hints with it: the old ones go at once, and the new window's
/// are read once it is in place (see `rehint_settled`).
pub(crate) fn hints_follow_focus(
    focused: Query<Entity, Added<FocusedMarker>>,
    mut mode: ResMut<PointMode>,
    mut hints: ResMut<Hints>,
    time: Res<Time>,
) {
    let Some(entity) = focused.iter().last() else {
        return;
    };
    let Some(active) = mode.active.as_mut() else {
        return;
    };
    // Focus given again to the window the hints are for is no move.
    if active.overlay != PointOverlay::Hints || active.hinted == Some(entity) {
        return;
    }
    active.hinted = Some(entity);
    active.hints = HintTargets::Loading;
    active.typed.clear();
    active.lit = None;
    hints.abandon();
    mode.rehint = Some((entity, time.elapsed()));
}

/// Reads the hints of the window focus moved to, once it is in place.
pub(crate) fn rehint_settled(
    mut mode: ResMut<PointMode>,
    time: Res<Time>,
    motion: WindowMotion,
    strips: StripMotion,
    mut source: HintSource,
) {
    let Some((entity, since)) = mode.rehint else {
        return;
    };
    let waited = time.elapsed().saturating_sub(since);
    if waited < REHINT_SETTLE || !at_rest(entity, &motion, &strips) && waited < REHINT_TIMEOUT {
        return;
    }
    mode.rehint = None;
    if let Some(active) = mode.active.as_mut()
        && active.overlay == PointOverlay::Hints
    {
        source.request(active);
    }
}

/// Puts the lit letter out if the pointer is no longer where the jump put
/// it. Reads through `Deref` first and writes only when it does unlight, so
/// pointer motion alone does not mark `PointMode` changed and redraw the
/// indicator.
fn unlight_unless_at(mode: &mut ResMut<PointMode>, pointer: Origin) {
    let stale = mode
        .active
        .as_ref()
        .and_then(|active| active.lit)
        .is_some_and(|lit| lit.at != pointer);
    if stale && let Some(active) = mode.active.as_mut() {
        active.lit = None;
    }
}

/// A held nudge key does one nudge at once, then, after this long, starts the
/// pointer gliding.
const HOLD_DELAY: f64 = 0.12;
/// Gliding starts at this speed, in points a second...
const GLIDE_START: f64 = 350.0;
/// ... and gathers pace to this one over `GLIDE_RAMP` seconds.
const GLIDE_MAX: f64 = 2400.0;
const GLIDE_RAMP: f64 = 0.8;
/// How the pace gathers: above 1 it starts gently, so short holds stay easy
/// to aim; below 2 it does not dawdle there, so long ones get going.
const GLIDE_CURVE: f64 = 1.6;

/// How fast a nudge key held for `held_for` seconds moves the pointer, in
/// points a second.
pub(crate) fn glide_speed(held_for: f64) -> f64 {
    if held_for < HOLD_DELAY {
        return 0.0;
    }
    let ramp = ((held_for - HOLD_DELAY) / GLIDE_RAMP).clamp(0.0, 1.0);
    GLIDE_START + (GLIDE_MAX - GLIDE_START) * ramp.powf(GLIDE_CURVE)
}

/// A nudge key that is down.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Held {
    keycode: u8,
    direction: IVec2,
    /// When it went down, in seconds of app time.
    since: f64,
}

/// The nudge keys being held, and the fraction of a point the glide still
/// owes the pointer.
#[derive(Debug, Default, Resource)]
pub struct PointGlide {
    held: Vec<Held>,
    carry: DVec2,
}

impl PointGlide {
    /// Whether the pointer is (or is about to start) gliding, so frames have
    /// to keep coming.
    pub fn gliding(&self) -> bool {
        !self.held.is_empty()
    }

    /// The pointer's velocity at `now`, in points a second. A direction held
    /// on both hands counts once, as the longer-held key.
    fn velocity(&self, now: f64) -> DVec2 {
        let mut directions: Vec<(IVec2, f64)> = Vec::new();
        for held in &self.held {
            match directions.iter_mut().find(|(d, _)| *d == held.direction) {
                Some((_, since)) => *since = since.min(held.since),
                None => directions.push((held.direction, held.since)),
            }
        }
        directions
            .into_iter()
            .map(|(direction, since)| direction.as_dvec2() * glide_speed(now - since))
            .sum()
    }

    /// The whole points to move the pointer by over the `dt` seconds up to
    /// `now`; the fraction left over is kept for the next frame.
    fn step(&mut self, now: f64, dt: f64) -> IVec2 {
        let travel = self.velocity(now) * dt + self.carry;
        let whole = travel.trunc();
        self.carry = travel - whole;
        whole.as_ivec2()
    }
}

// ── System ──────────────────────────────────────────────────────────────

/// Turns point mode on and off and follows its keys. One system, so the
/// command that starts it and the keys typed right after are taken in the
/// order they came.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn drive_point_mode(
    mut messages: MessageReader<Event>,
    mut mode: ResMut<PointMode>,
    mut glide: ResMut<PointGlide>,
    displays: Query<(&Display, Has<ActiveDisplayMarker>)>,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    time: Res<Time>,
    mut last: ResMut<LastPointer>,
    mut source: HintSource,
) {
    let leave = |mode: &mut PointMode, glide: &mut PointGlide| {
        mode.active = None;
        *glide = PointGlide::default();
        set_point_capture(false);
    };
    for event in messages.read() {
        match event {
            Event::Command {
                command: Command::Mouse(MouseMove::Point),
            } => {
                // Starts it; already on, it stays on (only Space and Escape
                // end it). Tab switches between hints and the grid.
                if mode.active.is_none() {
                    mode.active = start(&displays, &window_manager, &config);
                    mode.clicked = None;
                    if let Some(active) = mode.active.as_mut()
                        && active.overlay == PointOverlay::Hints
                    {
                        source.request(active);
                    }
                }
                // Nowhere to point: give the keyboard straight back.
                set_point_capture(mode.active.is_some());
            }
            Event::Command {
                command: Command::Mouse(MouseMove::PointOff),
            } if mode.active.is_some() => leave(&mut mode, &mut glide),
            Event::PointKey { keycode, cmd } => {
                let Some(active) = mode.active.clone() else {
                    // Point mode is over; whatever still holds the keyboard
                    // has to let go.
                    set_point_capture(false);
                    continue;
                };
                let cursor = window_manager.cursor_position().map(origin_from);
                match action_for(&active.keys, *keycode, *cmd) {
                    PointAction::Zone(key) if active.overlay == PointOverlay::Hints => {
                        if let Some(active) = mode.active.as_mut() {
                            hint_key(active, key, &window_manager, &mut last);
                        }
                    }
                    PointAction::Zone(key) => {
                        let letter = active.keys.cells[key].0;
                        match mode
                            .active
                            .as_mut()
                            .and_then(|active| grid_key(active, letter))
                        {
                            Some(GridStep::Cell(at)) => {
                                window_manager.warp_mouse(at);
                                last.warped(at);
                            }
                            Some(GridStep::Click(at)) => {
                                window_manager.warp_mouse(at);
                                last.warped(at);
                                leave(&mut mode, &mut glide);
                                mode.clicked = Some(at);
                                if *cmd {
                                    debug!("point mode: grid right click at {at}");
                                    window_manager.right_click(at);
                                } else {
                                    debug!("point mode: grid click at {at}");
                                    window_manager.left_click(at);
                                }
                            }
                            Some(GridStep::Row) | None => (),
                        }
                    }
                    PointAction::Back => {
                        if let Some(active) = mode.active.as_mut()
                            && active.overlay == PointOverlay::Grid
                        {
                            grid_back(active);
                        }
                    }
                    PointAction::Nudge(direction) => {
                        let from = cursor.unwrap_or_else(|| active.frame.center());
                        let step = direction * config.point_mode_nudge();
                        let to = nudge(from, step, active.frame);
                        window_manager.warp_mouse(to);
                        last.warped(to);
                        unlight_unless_at(&mut mode, to);
                        // Fine-tuning by hand: no second letter is coming.
                        if !active.typed.is_empty()
                            && let Some(active) = mode.active.as_mut()
                        {
                            active.typed.clear();
                        }
                        // Held on, it glides; see `glide_pointer`.
                        if !glide.held.iter().any(|held| held.keycode == *keycode) {
                            glide.held.push(Held {
                                keycode: *keycode,
                                direction,
                                since: time.elapsed_secs_f64(),
                            });
                        }
                    }
                    PointAction::Click => {
                        leave(&mut mode, &mut glide);
                        mode.clicked = cursor;
                        if let Some(cursor) = cursor {
                            debug!("point mode: click at {cursor}");
                            window_manager.left_click(cursor);
                        }
                    }
                    PointAction::RightClick => {
                        leave(&mut mode, &mut glide);
                        mode.clicked = cursor;
                        if let Some(cursor) = cursor {
                            debug!("point mode: right click at {cursor}");
                            window_manager.right_click(cursor);
                        }
                    }
                    PointAction::Exit if !active.typed.is_empty() || active.cell.is_some() => {
                        // Back out of what is typed of a label (or the cell
                        // it picked), staying on. The tap let go of the
                        // keyboard on Escape; take it back.
                        if let Some(active) = mode.active.as_mut() {
                            active.typed.clear();
                            active.cell = None;
                        }
                        set_point_capture(true);
                    }
                    PointAction::Exit => leave(&mut mode, &mut glide),
                    PointAction::Ignore => (),
                }
            }
            Event::PointKeyUp { keycode } => {
                glide.held.retain(|held| held.keycode != *keycode);
                if glide.held.is_empty() {
                    glide.carry = DVec2::ZERO;
                }
            }
            // The mouse itself moved the pointer off the jumped-to spot.
            Event::MouseMoved { point, .. } => unlight_unless_at(&mut mode, origin_from(*point)),
            // The screen changed under it, or the user went for the mouse.
            Event::MouseDown { .. }
            | Event::SpaceChanged
            | Event::DisplayAdded { .. }
            | Event::DisplayRemoved { .. }
            | Event::DisplayMoved { .. }
            | Event::DisplayResized { .. }
            | Event::DisplayChanged
            | Event::MissionControlShowAllWindows
            | Event::MissionControlShowFrontWindows
            | Event::MissionControlShowDesktop
                if mode.active.is_some() =>
            {
                leave(&mut mode, &mut glide);
            }
            _ => (),
        }
    }
}

/// Glides the pointer while nudge keys are held, faster the longer they are.
pub(crate) fn glide_pointer(
    mut mode: ResMut<PointMode>,
    mut glide: ResMut<PointGlide>,
    window_manager: Res<WindowManager>,
    time: Res<Time>,
    mut last: ResMut<LastPointer>,
) {
    let Some(frame) = mode.active.as_ref().map(|active| active.frame) else {
        *glide = PointGlide::default();
        return;
    };
    let delta = glide.step(time.elapsed_secs_f64(), time.delta_secs_f64());
    if delta == IVec2::ZERO {
        return;
    }
    let Some(cursor) = window_manager.cursor_position().map(origin_from) else {
        return;
    };
    let to = nudge(cursor, delta, frame);
    window_manager.warp_mouse(to);
    last.warped(to);
    unlight_unless_at(&mut mode, to);
}

/// Point mode on the display with the cursor, or failing that the active one.
fn start(
    displays: &Query<(&Display, Has<ActiveDisplayMarker>)>,
    window_manager: &WindowManager,
    config: &Config,
) -> Option<ActivePoint> {
    let cursor = window_manager.cursor_position().map(origin_from);
    let (display, _) = cursor
        .and_then(|cursor| {
            displays
                .iter()
                .find(|(display, _)| display.frame().contains(cursor))
        })
        .or_else(|| displays.iter().find(|(_, active)| *active))?;
    let keys = config.point_mode_keys();
    if keys.is_empty() {
        return None;
    }
    let alphabet = hint_alphabet(&config.point_mode_hint_characters(), &keys);
    let grid = LetterGrid::over(
        display.frame(),
        hint_alphabet(&config.point_mode_grid_characters(), &keys),
    );
    Some(ActivePoint {
        display: display.id(),
        frame: display.frame(),
        keys,
        show_grid: config.point_mode_show_grid(),
        theme: config.point_mode_theme(),
        dim: config.point_mode_dim(),
        grid,
        cell: None,
        lit: None,
        overlay: config.point_mode_overlay(),
        hints: HintTargets::Unavailable,
        typed: String::new(),
        hint_alphabet: alphabet,
        hinted: None,
    })
}

/// Shows or hides the indicator to match point mode.
pub(crate) fn update_point_indicator(
    mode: Res<PointMode>,
    manager: Option<NonSendMut<PointIndicatorManager>>,
) {
    let Some(mut manager) = manager else {
        return;
    };
    match &mode.active {
        Some(active) => manager.show(active),
        None => manager.hide(mode.clicked),
    }
}

// ── AppKit ──────────────────────────────────────────────────────────────

/// The dim's colour, if `dim` is set above 0.
const DIM_COLOR: u32 = 0x0000_0000;

pub(crate) fn cg_color(rgb: u32, alpha: f64) -> Retained<objc2_core_graphics::CGColor> {
    crate::minimap::hex(rgb, alpha).CGColor()
}

/// How the grid looks: its area washed flat (lightly over the display or a
/// row, more over a picked cell, whose spots are small), hairlines (the cut,
/// and an outline round a typed row or a picked cell, all alike), and SF Mono
/// letters with nothing behind them.
struct GridLook {
    wash: u32,
    wash_alpha: f64,
    cell_wash_alpha: f64,
    line: (u32, f64),
    text: u32,
    /// The row's letter, once typed, in each of its labels.
    typed: (u32, f64),
    /// A glow round each letter, in this colour.
    glow: Option<u32>,
    /// Code falling behind the grid.
    rain: bool,
}

const GRID_WHITE: u32 = 0x00FF_FFFF;
/// Terminal green, and a darker one.
pub(crate) const MATRIX_GREEN: u32 = 0x0000_FF41;
pub(crate) const MATRIX_DIM: u32 = 0x0000_B32C;

static TURQUOISE: GridLook = GridLook {
    wash: 0x0008_91B2,
    wash_alpha: 0.3,
    cell_wash_alpha: 0.55,
    line: (GRID_WHITE, 0.5),
    text: GRID_WHITE,
    typed: (GRID_WHITE, 0.55),
    glow: None,
    rain: false,
};

static MATRIX: GridLook = GridLook {
    wash: 0x0000_0000,
    wash_alpha: 0.55,
    cell_wash_alpha: 0.72,
    line: (MATRIX_GREEN, 0.4),
    text: MATRIX_GREEN,
    typed: (MATRIX_DIM, 0.8),
    glow: Some(MATRIX_GREEN),
    rain: false,
};

static MATRIX_RAIN: GridLook = GridLook {
    wash: 0x0000_0000,
    wash_alpha: 0.6,
    cell_wash_alpha: 0.78,
    line: (MATRIX_GREEN, 0.4),
    text: MATRIX_GREEN,
    typed: (MATRIX_DIM, 0.8),
    glow: Some(MATRIX_GREEN),
    rain: true,
};

fn look(theme: PointTheme) -> &'static GridLook {
    match theme {
        PointTheme::Turquoise => &TURQUOISE,
        PointTheme::Matrix => &MATRIX,
        PointTheme::MatrixRain => &MATRIX_RAIN,
    }
}

/// The first layer's labels.
const GRID_LABEL_SIZE: f64 = 12.0;

/// A label's pill: its fill, and a hairline round it, as colour and
/// opacity.
#[derive(Clone, Copy)]
struct Pill {
    fill: (u32, f64),
    stroke: Option<(u32, f64)>,
}

struct Label {
    text: Retained<NSAttributedString>,
    /// The cell, in the view's coordinates.
    cell: NSRect,
    /// A pill behind the text.
    pill: Option<Pill>,
}

struct GridViewIvars {
    /// The grid's area, washed flat in this colour and opacity.
    wash: Option<(NSRect, u32, f64)>,
    /// The hairlines' colour and opacity.
    line: (u32, f64),
    /// The cut, and the outline round a typed row or a picked cell.
    lines: Vec<NSRect>,
    labels: Vec<Label>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "BlinkPointGridView"]
    #[ivars = GridViewIvars]
    struct GridView;

    impl GridView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty_rect: NSRect) {
            let ivars = self.ivars();
            if let Some((area, rgb, alpha)) = ivars.wash {
                hex(rgb, alpha).setFill();
                NSBezierPath::fillRect(area);
            }
            hex(ivars.line.0, ivars.line.1).setFill();
            for line in &ivars.lines {
                NSBezierPath::fillRect(*line);
            }
            for label in &ivars.labels {
                let size: NSSize = unsafe { msg_send![&*label.text, size] };
                let origin = NSPoint::new(
                    label.cell.origin.x + (label.cell.size.width - size.width) / 2.0,
                    label.cell.origin.y + (label.cell.size.height - size.height) / 2.0,
                );
                if let Some(Pill { fill, stroke }) = label.pill {
                    // Narrower in a narrow cell, to keep within it.
                    let room = (label.cell.size.width - size.width) / 2.0;
                    let pad = NSSize::new(room.clamp(1.0, 4.5), 1.5);
                    let pill = NSRect::new(
                        NSPoint::new(origin.x - pad.width, origin.y - pad.height),
                        NSSize::new(size.width + 2.0 * pad.width, size.height + 2.0 * pad.height),
                    );
                    let radius = (pill.size.height / 2.0).min(5.0);
                    let path =
                        NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(pill, radius, radius);
                    hex(fill.0, fill.1).setFill();
                    path.fill();
                    if let Some((rgb, alpha)) = stroke {
                        hex(rgb, alpha).setStroke();
                        path.setLineWidth(1.0);
                        path.stroke();
                    }
                }
                let _: () = unsafe { msg_send![&*label.text, drawAtPoint: origin] };
            }
        }
    }
);

impl GridView {
    fn new(mtm: MainThreadMarker, frame: NSRect, ivars: GridViewIvars) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ivars);
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }
}

fn label(text: &str, rgb: u32, alpha: f64, size: f64) -> Retained<NSAttributedString> {
    glowing(text, rgb, alpha, size, None)
}

/// `text` in SF Mono, with a glow round it in `glow`'s colour, if any.
pub(crate) fn glowing(
    text: &str,
    rgb: u32,
    alpha: f64,
    size: f64,
    glow: Option<u32>,
) -> Retained<NSAttributedString> {
    let font = NSFont::monospacedSystemFontOfSize_weight(size, unsafe { NSFontWeightSemibold });
    let color = hex(rgb, alpha);
    let shadow = glow.map(|glow| {
        let shadow = NSShadow::new();
        shadow.setShadowBlurRadius(4.0);
        shadow.setShadowOffset(NSSize::new(0.0, 0.0));
        shadow.setShadowColor(Some(&hex(glow, 0.9)));
        shadow
    });
    let (font_key, color_key, shadow_key) = (
        NSString::from_str("NSFont"),
        NSString::from_str("NSColor"),
        NSString::from_str("NSShadow"),
    );
    let mut keys = vec![&*font_key, &*color_key];
    let mut objects = vec![&*font as &AnyObject, &*color as &AnyObject];
    if let Some(shadow) = &shadow {
        keys.push(&*shadow_key);
        objects.push(&**shadow as &AnyObject);
    }
    let attributes = NSDictionary::from_slices(&keys, &objects);
    unsafe {
        msg_send![
            NSAttributedString::alloc(),
            initWithString: &*NSString::from_str(text),
            attributes: &*attributes
        ]
    }
}

/// Hairlines cutting `area` (in screen coordinates) into `rows` × `cols`,
/// as rects in the view's coordinates by `local`.
fn grid_lines(
    area: IRect,
    rows: usize,
    cols: usize,
    local: &impl Fn(IRect) -> NSRect,
) -> Vec<NSRect> {
    let hairline = 1.0;
    let whole = local(area);
    let mut lines = Vec::new();
    for row in 1..rows {
        let y = local(cell_rect(area, rows, cols, row * cols));
        lines.push(NSRect::new(
            NSPoint::new(whole.origin.x, y.origin.y + y.size.height - hairline / 2.0),
            NSSize::new(whole.size.width, hairline),
        ));
    }
    for col in 1..cols {
        let x = local(cell_rect(area, rows, cols, col)).origin.x;
        lines.push(NSRect::new(
            NSPoint::new(x - hairline / 2.0, whole.origin.y),
            NSSize::new(hairline, whole.size.height),
        ));
    }
    lines
}

/// The part of `active`'s display the grid washes, and how strongly: the
/// whole display before anything is typed, the typed row's band across it,
/// or the picked cell.
fn grid_wash(active: &ActivePoint) -> (IRect, f64) {
    let (frame, grid, look) = (active.frame, &active.grid, look(active.theme));
    if let Some(cell) = active.cell {
        return (grid.cell(frame, cell), look.cell_wash_alpha);
    }
    let area = match active.typed.chars().next() {
        Some(row) => {
            let row = grid.letters.iter().position(|c| *c == row).unwrap_or(0);
            let cell = grid.cell(frame, row * grid.cols);
            IRect::new(frame.min.x, cell.min.y, frame.max.x, cell.max.y)
        }
        None => frame,
    };
    (area, look.wash_alpha)
}

/// From `frame`'s screen coordinates (y down) to a view's over it (y up).
fn local_to(frame: IRect) -> impl Fn(IRect) -> NSRect {
    move |rect: IRect| {
        NSRect::new(
            NSPoint::new(
                f64::from(rect.min.x - frame.min.x),
                f64::from(frame.max.y - rect.max.y),
            ),
            NSSize::new(f64::from(rect.width()), f64::from(rect.height())),
        )
    }
}

/// The grid over `active`'s display, in a view of `size`. Before anything
/// is typed: the whole display, cut by hairlines, each cell with its
/// two-letter label. Once a row's letter is typed: that row alone, outlined,
/// its letter faded in each label. Once a cell is picked: that cell alone,
/// outlined and washed more strongly, cut like the keyboard, a key's letter
/// in each spot. With rain, the wash is the rain view's, under this one.
fn grid_view(mtm: MainThreadMarker, active: &ActivePoint, size: NSSize) -> Retained<GridView> {
    let frame = active.frame;
    let local = local_to(frame);
    let (grid, look) = (&active.grid, look(active.theme));
    let (area, alpha) = grid_wash(active);
    let whole = local(area);
    let (mut lines, labels): (Vec<NSRect>, Vec<Label>) = if active.cell.is_none() {
        let rows = if active.typed.is_empty() {
            grid.rows
        } else {
            1
        };
        let typed = active.typed.len();
        let labels = (0..grid.len())
            .filter_map(|index| {
                let text = grid.label(index);
                text.starts_with(&active.typed).then(|| Label {
                    text: grid_text(&text, typed, look),
                    cell: local(grid.cell(frame, index)),
                    pill: None,
                })
            })
            .collect();
        (grid_lines(area, rows, grid.cols, &local), labels)
    } else {
        let keys = &active.keys;
        let labels = keys
            .cells
            .iter()
            .enumerate()
            .filter_map(|(index, (key, _))| {
                let spot = cell_rect(area, keys.rows(), keys.cols, index);
                label_size(spot).map(|size| Label {
                    text: glowing(
                        &key.to_ascii_uppercase().to_string(),
                        look.text,
                        1.0,
                        size,
                        look.glow,
                    ),
                    cell: local(spot),
                    pill: None,
                })
            })
            .collect();
        (grid_lines(area, keys.rows(), keys.cols, &local), labels)
    };
    // A row or a cell stands alone: outlined.
    if !active.typed.is_empty() || active.cell.is_some() {
        lines.extend(outline(whole));
    }
    GridView::new(
        mtm,
        NSRect::new(NSPoint::new(0.0, 0.0), size),
        GridViewIvars {
            wash: (!look.rain).then_some((whole, look.wash, alpha)),
            line: look.line,
            lines,
            labels,
        },
    )
}

/// A grid label: its first `typed` letters faded, the rest in full.
fn grid_text(text: &str, typed: usize, look: &GridLook) -> Retained<NSAttributedString> {
    let text = text.to_ascii_uppercase();
    let (head, tail) = text.split_at(typed.min(text.len()));
    let whole = NSMutableAttributedString::new();
    for (part, (rgb, alpha)) in [(head, look.typed), (tail, (look.text, 1.0))] {
        if !part.is_empty() {
            whole.appendAttributedString(&glowing(part, rgb, alpha, GRID_LABEL_SIZE, look.glow));
        }
    }
    Retained::into_super(whole)
}

/// The rain's glyphs, and how they are set: columns of them falling down
/// the grid's area, over its wash.
const RAIN_GLYPHS: &str = "ｱｲｳｴｵｶｷｸｹｺｻｼｽｾｿﾀﾁﾂﾃﾄﾅﾆﾇﾈﾉﾊﾋﾌﾍﾎﾏﾐﾑﾒﾓﾔﾕﾖﾗﾘﾙﾚﾛﾜﾝ0123456789";
const RAIN_SIZE: f64 = 11.0;
const RAIN_LINE: f64 = 13.5;
const RAIN_COLUMN: f64 = 13.0;

/// The rain over `area` (in the view's coordinates), washed in `wash`.
/// Each column is a text layer sliding down on a repeating Core Animation,
/// which the window server plays: once built, nothing in blink is redrawn
/// or recomputed while it falls.
fn rain_view(
    mtm: MainThreadMarker,
    area: NSRect,
    wash: (u32, f64),
    scale: f64,
) -> Retained<NSView> {
    let view = NSView::initWithFrame(NSView::alloc(mtm), area);
    view.setWantsLayer(true);
    let Some(root) = view.layer() else {
        return view;
    };
    root.setMasksToBounds(true);
    root.setBackgroundColor(Some(&cg_color(wash.0, wash.1)));
    let glyphs: Vec<char> = RAIN_GLYPHS.chars().collect();
    // A different fall each time it comes up.
    let mut seed = CACurrentMediaTime().to_bits() | 1;
    let mut next = move |below: usize| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(seed >> 33).unwrap_or(0) % below.max(1)
    };
    let (width, height) = (area.size.width, area.size.height);
    let mut x = 2.0;
    while x < width {
        let count = 4 + next(12);
        let text: Vec<String> = (0..count)
            .map(|_| glyphs[next(glyphs.len())].to_string())
            .collect();
        let alpha = 0.12 + f64::from(u32::try_from(next(20)).unwrap_or(0)) / 100.0;
        let string = label(&text.join("\n"), MATRIX_GREEN, alpha, RAIN_SIZE);
        let column = f64::from(u32::try_from(count).unwrap_or(4)) * RAIN_LINE;
        let layer = CATextLayer::new();
        // Just above the top, falling to just below the bottom.
        layer.setFrame(CGRect::new(
            CGPoint::new(x, height),
            CGSize::new(RAIN_COLUMN, column),
        ));
        layer.setContentsScale(scale);
        let string: &AnyObject = &string;
        unsafe { layer.setString(Some(string)) };
        let fall = height + column;
        let pace = 50.0 + f64::from(u32::try_from(next(110)).unwrap_or(0));
        let duration = fall / pace;
        let animation =
            CABasicAnimation::animationWithKeyPath(Some(ns_string!("transform.translation.y")));
        let (from, to) = (NSNumber::new_f64(0.0), NSNumber::new_f64(-fall));
        let (from, to): (&AnyObject, &AnyObject) = (&from, &to);
        unsafe {
            animation.setFromValue(Some(from));
            animation.setToValue(Some(to));
        }
        animation.setDuration(duration);
        animation.setRepeatCount(f32::INFINITY);
        // Mid-fall from the start.
        let into = f64::from(u32::try_from(next(1000)).unwrap_or(0)) / 1000.0;
        animation.setTimeOffset(duration * into);
        layer.addAnimation_forKey(&animation, Some(ns_string!("rain")));
        root.addSublayer(&layer);
        x += RAIN_COLUMN + f64::from(u32::try_from(next(6)).unwrap_or(0));
    }
    view
}

/// Hairlines round `whole`, inside it.
fn outline(whole: NSRect) -> Vec<NSRect> {
    let (x, y, w, h) = (
        whole.origin.x,
        whole.origin.y,
        whole.size.width,
        whole.size.height,
    );
    let line = |x, y, w, h| NSRect::new(NSPoint::new(x, y), NSSize::new(w, h));
    vec![
        line(x, y, w, 1.0),
        line(x, y + h - 1.0, w, 1.0),
        line(x, y, 1.0, h),
        line(x + w - 1.0, y, 1.0, h),
    ]
}

/// `rect` moved by `by`.
fn moved(rect: NSRect, by: NSPoint) -> NSRect {
    NSRect::new(
        NSPoint::new(rect.origin.x + by.x, rect.origin.y + by.y),
        rect.size,
    )
}

/// Piece `at` of `pieces`, as the wider of the two steps shows it (a row of
/// the whole grid, or a cell of a typed row): its area on screen, and its
/// hairlines and labels in the display view's coordinates.
fn glitch_piece(
    active: &ActivePoint,
    pieces: Pieces,
    at: usize,
) -> (IRect, Vec<NSRect>, Vec<Label>, f64) {
    let (frame, grid, look) = (active.frame, &active.grid, look(active.theme));
    let local = local_to(frame);
    match pieces {
        Pieces::Rows { .. } | Pieces::All => {
            let first = grid.cell(frame, at * grid.cols);
            let band = IRect::new(frame.min.x, first.min.y, frame.max.x, first.max.y);
            let mut lines = grid_lines(band, 1, grid.cols, &local);
            // Its share of the cut between the rows.
            let whole = local(band);
            lines.push(NSRect::new(
                whole.origin,
                NSSize::new(whole.size.width, 1.0),
            ));
            let labels = (0..grid.cols)
                .map(|col| at * grid.cols + col)
                .map(|index| Label {
                    text: grid_text(&grid.label(index), 0, look),
                    cell: local(grid.cell(frame, index)),
                    pill: None,
                })
                .collect();
            (band, lines, labels, look.wash_alpha)
        }
        Pieces::Columns { row, .. } => {
            let index = row * grid.cols + at;
            let cell = grid.cell(frame, index);
            let label = Label {
                text: grid_text(&grid.label(index), 1, look),
                cell: local(cell),
                pill: None,
            };
            (cell, outline(local(cell)), vec![label], look.wash_alpha)
        }
        Pieces::Spots { .. } => {
            let (keys, cell) = (&active.keys, active.cell.unwrap_or(0));
            let spot = cell_rect(grid.cell(frame, cell), keys.rows(), keys.cols, at);
            let label = keys.cells.get(at).and_then(|(key, _)| {
                label_size(spot).map(|size| Label {
                    text: glowing(
                        &key.to_ascii_uppercase().to_string(),
                        look.text,
                        1.0,
                        size,
                        look.glow,
                    ),
                    cell: local(spot),
                    pill: None,
                })
            });
            let lines = outline(local(spot));
            (
                spot,
                lines,
                label.into_iter().collect(),
                look.cell_wash_alpha,
            )
        }
    }
}

/// The glitch of a grid step, in a view over the display (of `size`): each
/// piece the step takes away flickers, jitters sideways and breaks into
/// blocks, the outermost first, or, backing out, comes back so (the same
/// frames backwards) while the piece kept shows as it will. Core Animation
/// plays it all; every piece is hidden once it ends.
fn glitch_view(
    mtm: MainThreadMarker,
    active: &ActivePoint,
    glitch: Glitch,
    size: NSSize,
) -> Retained<NSView> {
    let look = look(active.theme);
    let local = local_to(active.frame);
    let view = NSView::initWithFrame(
        NSView::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), size),
    );
    view.setWantsLayer(true);
    let (len, kept) = match glitch.pieces {
        Pieces::Rows { kept } => (active.grid.rows, Some(kept)),
        Pieces::Columns { kept, .. } => (active.grid.cols, Some(kept)),
        Pieces::All => (active.grid.rows, None),
        Pieces::Spots { .. } => (active.keys.cells.len(), None),
    };
    let block_size = match glitch.pieces {
        Pieces::Spots { .. } => GLITCH_SPOT_BLOCK,
        _ => GLITCH_BLOCK,
    };
    let seed = CACurrentMediaTime().to_bits();
    for at in 0..len {
        if kept == Some(at) && glitch.out {
            continue;
        }
        let (area, lines, labels, wash) = glitch_piece(active, glitch.pieces, at);
        let whole = local(area);
        // Drawn in the piece's own coordinates.
        let back = NSPoint::new(-whole.origin.x, -whole.origin.y);
        let piece = GridView::new(
            mtm,
            whole,
            GridViewIvars {
                wash: Some((moved(whole, back), look.wash, wash)),
                line: look.line,
                lines: lines.into_iter().map(|line| moved(line, back)).collect(),
                labels: labels
                    .into_iter()
                    .map(|label| Label {
                        cell: moved(label.cell, back),
                        ..label
                    })
                    .collect(),
            },
        );
        piece.setWantsLayer(true);
        // Hidden but for the animations.
        piece.setAlphaValue(0.0);
        view.addSubview(&piece);
        let Some(layer) = piece.layer() else {
            continue;
        };
        if kept == Some(at) {
            hold(&layer, 1.0);
            continue;
        }
        let blocks = |span: f64| {
            let span = (span / f64::from(block_size)).ceil().max(1.0);
            // A display's width in blocks: the cast cannot truncate.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let span = span as usize;
            span
        };
        let (cols, rows) = (blocks(whole.size.width), blocks(whole.size.height));
        let away = match (glitch.pieces, kept) {
            (Pieces::Spots { from }, _) => {
                away_from_click(active.keys.rows(), active.keys.cols, from, at)
            }
            (_, Some(kept)) => away(len, kept, at),
            (_, None) => away_from_middle(len, at),
        };
        let mut frames = glitch_frames(away, cols * rows, block_size, seed ^ at as u64);
        if !glitch.out {
            frames.reverse();
        }
        play_glitch(&layer, &frames, (cols, rows), block_size);
    }
    view
}

/// Plays `frames` on a piece's `layer`: shown or not, shifted sideways, and
/// masked to the blocks (`cols` × `rows` of `block_size` points) that show.
pub(crate) fn play_glitch(
    layer: &CALayer,
    frames: &[GlitchFrame],
    (cols, rows): (usize, usize),
    block_size: i32,
) {
    let mask = CALayer::new();
    let block = f64::from(block_size);
    mask.setFrame(CGRect::new(
        CGPoint::new(0.0, 0.0),
        CGSize::new(
            block * f64::from(u32::try_from(cols).unwrap_or(1)),
            block * f64::from(u32::try_from(rows).unwrap_or(1)),
        ),
    ));
    mask.setMagnificationFilter(unsafe { kCAFilterNearest });
    let images: Vec<Retained<AnyObject>> = frames
        .iter()
        .filter_map(|frame| mask_image(&frame.mask, cols, rows))
        .collect();
    if images.len() != frames.len() {
        return;
    }
    unsafe { mask.setContents(images.first().map(|image| &**image)) };
    unsafe { layer.setMask(Some(&mask)) };
    let number = |value: f64| -> Retained<AnyObject> {
        unsafe { Retained::cast_unchecked(NSNumber::new_f64(value)) }
    };
    let shown = frames
        .iter()
        .map(|frame| number(if frame.shown { 1.0 } else { 0.0 }))
        .collect();
    let shift = frames
        .iter()
        .map(|frame| number(f64::from(frame.shift)))
        .collect();
    keyframes(layer, ns_string!("opacity"), shown);
    keyframes(layer, ns_string!("transform.translation.x"), shift);
    keyframes(&mask, ns_string!("contents"), images);
}

/// A mask of `cols` × `rows` blocks: opaque where `mask` shows a block,
/// clear where it does not.
pub(crate) fn mask_image(mask: &[bool], cols: usize, rows: usize) -> Option<Retained<AnyObject>> {
    let pixels: Vec<[u8; 4]> = (0..cols * rows)
        .map(|at| {
            [if mask.get(at).copied().unwrap_or(true) {
                255
            } else {
                0
            }; 4]
        })
        .collect();
    pixel_image(&pixels, cols, rows)
}

/// A `cols` by `rows` image of premultiplied RGBA `pixels`, row by row from
/// the top, as a `CGImage` for a layer's contents.
pub(crate) fn pixel_image(
    pixels: &[[u8; 4]],
    cols: usize,
    rows: usize,
) -> Option<Retained<AnyObject>> {
    use objc2_core_foundation::CFData;
    use objc2_core_graphics::{
        CGBitmapInfo, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGImage,
        CGImageAlphaInfo,
    };
    if pixels.len() != cols * rows {
        return None;
    }
    let bytes: Vec<u8> = pixels.iter().flatten().copied().collect();
    let data = CFData::from_bytes(&bytes);
    let provider = CGDataProvider::with_cf_data(Some(&data))?;
    let space = CGColorSpace::new_device_rgb()?;
    let image = unsafe {
        CGImage::new(
            cols,
            rows,
            8,
            32,
            cols * 4,
            Some(&space),
            CGBitmapInfo(CGImageAlphaInfo::PremultipliedLast.0),
            Some(&provider),
            std::ptr::null(),
            false,
            CGColorRenderingIntent::RenderingIntentDefault,
        )
    }?;
    let image: *const CGImage = std::ptr::from_ref(&*image);
    unsafe { Retained::retain(image.cast::<AnyObject>().cast_mut()) }
}

/// Plays `values` on `layer`'s `path` over the glitch, a frame each.
pub(crate) fn keyframes(layer: &CALayer, path: &NSString, values: Vec<Retained<AnyObject>>) {
    let count = f64::from(u32::try_from(values.len()).unwrap_or(1).max(1));
    // One more time than values: each value holds until the next time.
    let times: Vec<Retained<NSNumber>> = (0..=values.len())
        .map(|at| NSNumber::new_f64(f64::from(u32::try_from(at).unwrap_or(0)) / count))
        .collect();
    let animation = CAKeyframeAnimation::animationWithKeyPath(Some(path));
    unsafe { animation.setValues(Some(&NSArray::from_retained_slice(&values))) };
    animation.setKeyTimes(Some(&NSArray::from_retained_slice(&times)));
    animation.setCalculationMode(unsafe { kCAAnimationDiscrete });
    animation.setDuration(GLITCH_DURATION);
    layer.addAnimation_forKey(&animation, Some(path));
}

/// Holds `layer` at `opacity` for as long as the glitch lasts.
fn hold(layer: &CALayer, opacity: f64) {
    let animation = CABasicAnimation::animationWithKeyPath(Some(ns_string!("opacity")));
    let value = NSNumber::new_f64(opacity);
    let value: &AnyObject = &value;
    unsafe {
        animation.setFromValue(Some(value));
        animation.setToValue(Some(value));
    }
    animation.setDuration(GLITCH_DURATION);
    layer.addAnimation_forKey(&animation, Some(ns_string!("hold")));
}

/// Hint labels: a blue pill each with a lighter blue hairline round it and
/// white letters, just below the middle of its element (as Neru places
/// them). Once some of a label is typed, only the labels that go on that way
/// show, the typed letters faded to light blue. The hint just jumped to turns
/// white with blue letters.
const HINT_LABEL_SIZE: f64 = 11.0;
const HINT_BLUE: u32 = 0x0025_63EB;
const HINT_BLUE_ALPHA: f64 = 0.94;
const HINT_EDGE: u32 = 0x0093_C5FD;
const HINT_EDGE_ALPHA: f64 = 0.9;
const HINT_TEXT: u32 = 0x00FF_FFFF;
/// The letters already typed.
const HINT_TYPED_TEXT: u32 = 0x00BF_DBFE;
/// How far below its element a hint's label sits.
const HINT_GAP: i32 = 2;

/// `typed` in `HINT_TYPED_TEXT`, then the rest of `label` in `rest`.
fn hint_text(label: &str, typed: usize, rest: u32) -> Retained<NSAttributedString> {
    let label = label.to_ascii_uppercase();
    let (head, tail) = label.split_at(typed.min(label.len()));
    let whole = NSMutableAttributedString::new();
    for (part, rgb) in [(head, HINT_TYPED_TEXT), (tail, rest)] {
        if !part.is_empty() {
            whole.appendAttributedString(&self::label(part, rgb, 1.0, HINT_LABEL_SIZE));
        }
    }
    Retained::into_super(whole)
}

/// The hints over `active`'s display, in a view of `size`.
fn hints_view(
    mtm: MainThreadMarker,
    active: &ActivePoint,
    hints: &[Hint],
    size: NSSize,
) -> Retained<GridView> {
    let frame = active.frame;
    let local = |rect: IRect| {
        NSRect::new(
            NSPoint::new(
                f64::from(rect.min.x - frame.min.x),
                f64::from(frame.max.y - rect.max.y),
            ),
            NSSize::new(f64::from(rect.width()), f64::from(rect.height())),
        )
    };
    let lit = active.lit.map(|lit| lit.zone);
    let typed = active.typed.len();
    let labels = hints
        .iter()
        .enumerate()
        .filter(|(_, hint)| hint.label.starts_with(&active.typed))
        .map(|(index, hint)| {
            let (text, pill) = if lit == Some(index) {
                (
                    hint_text(&hint.label, 0, HINT_BLUE),
                    Pill {
                        fill: (HINT_TEXT, 1.0),
                        stroke: Some((HINT_BLUE, 1.0)),
                    },
                )
            } else {
                (
                    hint_text(&hint.label, typed, HINT_TEXT),
                    Pill {
                        fill: (HINT_BLUE, HINT_BLUE_ALPHA),
                        stroke: Some((HINT_EDGE, HINT_EDGE_ALPHA)),
                    },
                )
            };
            // A strip as tall as a label, just under the element, kept on
            // the display.
            let height = 16;
            let top = (hint.rect.max.y + HINT_GAP).min(frame.max.y - height);
            let under = IRect::new(hint.rect.min.x, top, hint.rect.max.x, top + height);
            Label {
                text,
                cell: local(under),
                pill: Some(pill),
            }
        })
        .collect();
    GridView::new(
        mtm,
        NSRect::new(NSPoint::new(0.0, 0.0), size),
        GridViewIvars {
            wash: None,
            line: (GRID_WHITE, 0.0),
            lines: Vec::new(),
            labels,
        },
    )
}

/// Owns the panel that draws the grid or the hints (and the dim, if any).
pub struct PointIndicatorManager {
    mtm: MainThreadMarker,
    panel: Option<Retained<NSPanel>>,
    /// The grid drawn now, swapped for a new one when a letter lights up or
    /// goes out.
    grid: Option<Retained<NSView>>,
    /// What is shown, if anything.
    shown: Option<ActivePoint>,
    /// The last grid step's glitch, playing or played out.
    glitch: Option<Retained<NSView>>,
}

impl PointIndicatorManager {
    pub fn new(mtm: MainThreadMarker) -> Self {
        Self {
            mtm,
            panel: None,
            grid: None,
            shown: None,
            glitch: None,
        }
    }

    fn show(&mut self, active: &ActivePoint) {
        if self.shown.as_ref() == Some(active) {
            return;
        }
        // Back before a click's glitch has played out: keep the panel up.
        if let Some(panel) = &self.panel {
            unsafe {
                let _: () = msg_send![
                    <NSObject as objc2::ClassType>::class(),
                    cancelPreviousPerformRequestsWithTarget: &**panel
                ];
            }
        }
        // On screen at once: no implicit fades as layers and views go in.
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        self.draw(active);
        CATransaction::commit();
    }

    fn draw(&mut self, active: &ActivePoint) {
        let display = active.frame;
        let size = NSSize::new(f64::from(display.width()), f64::from(display.height()));
        let mtm = self.mtm;
        let same_display = self
            .shown
            .as_ref()
            .is_some_and(|shown| shown.frame == display);
        if !same_display {
            // From screen coordinates (y down) to Cocoa's (y up).
            let screen_height = crate::overlay::primary_screen_height(mtm);
            let frame = NSRect::new(
                NSPoint::new(
                    f64::from(display.min.x),
                    screen_height - f64::from(display.max.y),
                ),
                size,
            );
            let panel = self.panel.get_or_insert_with(|| {
                let panel = crate::minimap::make_panel(mtm, frame);
                // Over the menu bar, the Dock and native fullscreen apps.
                panel.setLevel(NSScreenSaverWindowLevel);
                panel.setCollectionBehavior(
                    NSWindowCollectionBehavior::Transient
                        | NSWindowCollectionBehavior::IgnoresCycle
                        | NSWindowCollectionBehavior::CanJoinAllSpaces
                        | NSWindowCollectionBehavior::Stationary
                        | NSWindowCollectionBehavior::FullScreenAuxiliary,
                );
                panel.setIgnoresMouseEvents(true);
                // No zoom or fade as it comes up.
                panel.setAnimationBehavior(NSWindowAnimationBehavior::None);
                panel
            });
            // A fresh container each time it comes up, sized to the display.
            let container = NSView::initWithFrame(
                NSView::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, 0.0), size),
            );
            container.setWantsLayer(true);
            if let Some(backdrop) = backdrop_view(mtm, size, active.dim) {
                container.addSubview(&backdrop);
            }
            panel.setContentView(Some(&container));
            panel.setFrame_display(frame, true);
            panel.orderFrontRegardless();
            self.grid = None;
        }
        // Only the grid changes when a letter lights up or goes out.
        if let Some(old) = self.grid.take() {
            old.removeFromSuperview();
        }
        // A step cuts short the last one's glitch.
        if let Some(old) = self.glitch.take() {
            old.removeFromSuperview();
        }
        let glitch = match &self.shown {
            Some(shown) => grid_glitch(shown, active),
            None => grid_opening(active),
        };
        if let Some(glitch) = glitch
            && let Some(container) = self.panel.as_ref().and_then(|panel| panel.contentView())
        {
            let view = glitch_view(mtm, active, glitch, size);
            container.addSubview(&view);
            self.glitch = Some(view);
        }
        let view: Option<Retained<NSView>> = match (&active.overlay, &active.hints) {
            (PointOverlay::Hints, HintTargets::Ready(hints)) => {
                Some(Retained::into_super(hints_view(mtm, active, hints, size)))
            }
            // Still reading them: nothing, for the moment it takes.
            (PointOverlay::Hints, _) => None,
            (PointOverlay::Grid, _) if !active.show_grid => None,
            (PointOverlay::Grid, _) => {
                let grid = Retained::into_super(grid_view(mtm, active, size));
                let look = look(active.theme);
                if look.rain {
                    // The rain under the grid, the two in one view.
                    let (area, alpha) = grid_wash(active);
                    let scale =
                        (self.panel.as_ref()).map_or(2.0, |panel| panel.backingScaleFactor());
                    let both = NSView::initWithFrame(
                        NSView::alloc(mtm),
                        NSRect::new(NSPoint::new(0.0, 0.0), size),
                    );
                    let area = local_to(active.frame)(area);
                    both.addSubview(&rain_view(mtm, area, (look.wash, alpha), scale));
                    both.addSubview(&grid);
                    Some(both)
                } else {
                    Some(grid)
                }
            }
        };
        if let Some(view) = view
            && let Some(container) = self.panel.as_ref().and_then(|panel| panel.contentView())
        {
            container.addSubview(&view);
            // Backing out, the pieces glitch in first.
            if glitch.is_some_and(|glitch| !glitch.out) {
                view.setWantsLayer(true);
                if let Some(layer) = view.layer() {
                    hold(&layer, 0.0);
                }
            }
            self.grid = Some(view);
        }
        self.shown = Some(active.clone());
    }

    /// Takes the grid or the hints down: at once, or, as point mode clicks
    /// at `clicked` on a picked cell, once the cell has glitched out from
    /// the clicked spot (all else going at once).
    fn hide(&mut self, clicked: Option<Origin>) {
        let Some(shown) = self.shown.take() else {
            return;
        };
        let Some(panel) = &self.panel else {
            return;
        };
        self.grid = None;
        self.glitch = None;
        let glitch = clicked.and_then(|at| click_glitch(&shown, at));
        let Some(glitch) = glitch else {
            panel.orderOut(None::<&AnyObject>);
            // Drop the views.
            panel.setContentView(None);
            return;
        };
        let size = NSSize::new(
            f64::from(shown.frame.width()),
            f64::from(shown.frame.height()),
        );
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        let view = glitch_view(self.mtm, &shown, glitch, size);
        panel.setContentView(Some(&view));
        CATransaction::commit();
        // Down once it has played out; the views go with the next showing.
        unsafe {
            let _: () = msg_send![
                &**panel,
                performSelector: objc2::sel!(orderOut:),
                withObject: None::<&AnyObject>,
                afterDelay: GLITCH_DURATION
            ];
        }
    }
}

/// The dim over a display of `size`, if `dim_level` is above 0.
fn backdrop_view(mtm: MainThreadMarker, size: NSSize, dim_level: f64) -> Option<Retained<NSView>> {
    if dim_level <= 0.0 {
        return None;
    }
    let bounds = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(size.width, size.height));
    let view = NSView::initWithFrame(NSView::alloc(mtm), bounds);
    view.setWantsLayer(true);
    let dim = CALayer::layer();
    dim.setFrame(bounds);
    dim.setBackgroundColor(Some(&cg_color(DIM_COLOR, dim_level)));
    view.layer()?.addSublayer(&dim);
    Some(view)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: IRect = IRect {
        min: Origin::new(0, 0),
        max: Origin::new(1200, 900),
    };

    fn keys() -> PointKeys {
        // Three rows of ten, keycodes standing in as cell numbers.
        PointKeys {
            cols: 10,
            cells: (0..30).map(|code| ('x', code)).collect(),
        }
    }

    #[test]
    fn cells_tile_a_display_away_from_the_origin() {
        let frame = IRect::new(-1920, -1080, 0, 0);
        assert_eq!(cell_rect(frame, 3, 3, 0).min, frame.min);
        assert_eq!(cell_rect(frame, 3, 3, 8).max, frame.max);
        for index in 1..3 {
            assert_eq!(
                cell_rect(frame, 3, 3, index - 1).max.x,
                cell_rect(frame, 3, 3, index).min.x
            );
        }
    }

    fn alphabet() -> Vec<char> {
        ('a'..='z').collect()
    }

    #[test]
    fn the_grid_has_cells_of_at_least_140_by_48_and_a_row_and_column_per_letter_at_most() {
        let shape = |w, h| {
            let grid = LetterGrid::over(IRect::new(0, 0, w, h), alphabet());
            (grid.cols, grid.rows)
        };
        assert_eq!(shape(1440, 900), (10, 18));
        assert_eq!(shape(1200, 900), (8, 18));
        // 29 rows would fit: one per letter.
        assert_eq!(shape(2560, 1400), (18, 26));
        let few = LetterGrid::over(FRAME, vec!['a', 's', 'd']);
        assert_eq!((few.cols, few.rows), (3, 3));
    }

    #[test]
    fn a_cells_label_is_its_rows_letter_then_its_columns() {
        let grid = LetterGrid::over(FRAME, alphabet());
        assert_eq!(grid.label(0), "aa");
        assert_eq!(grid.label(1), "ab");
        assert_eq!(grid.label(grid.cols), "ba");
        assert_eq!(
            grid.label(grid.len() - 1),
            "rh",
            "1200 × 900: 18 rows, 8 columns"
        );
        assert_eq!(grid.cell(FRAME, grid.len() - 1).max, FRAME.max);
    }

    #[test]
    fn the_keyboard_cuts_a_cell_into_spots_with_room_for_their_letters() {
        // 1440 × 900: cells of 144 × 50, spots of 14 × 16 with an 8 pt letter.
        let display = IRect::new(0, 0, 1440, 900);
        let grid = LetterGrid::over(display, alphabet());
        let cell = grid.cell(display, 0);
        assert_eq!((cell.width(), cell.height()), (144, 50));
        let spot = cell_rect(cell, 3, 10, 0);
        assert_eq!((spot.width(), spot.height()), (14, 16));
        assert!(label_size(spot).is_some());
    }

    #[test]
    fn letters_fit_cells_narrower_than_they_are_tall() {
        let cell = |w, h| IRect::new(0, 0, w, h);
        assert_eq!(label_size(cell(100, 100)), Some(LABEL_SIZE));
        assert_eq!(label_size(cell(10, 17)), Some(8.5), "tall and narrow");
        assert_eq!(label_size(cell(40, 15)), None, "too short");
        assert_eq!(label_size(cell(7, 40)), None, "too narrow");
    }

    #[test]
    fn nudges_stay_on_the_display() {
        assert_eq!(
            nudge(Origin::new(10, 10), IVec2::new(-40, 0), FRAME),
            Origin::new(0, 10)
        );
        assert_eq!(
            nudge(Origin::new(1190, 890), IVec2::new(40, 40), FRAME),
            Origin::new(1199, 899)
        );
        assert_eq!(
            nudge(Origin::new(500, 500), IVec2::new(0, -40), FRAME),
            Origin::new(500, 460)
        );
    }

    #[test]
    fn a_held_key_waits_then_eases_up_to_a_cap() {
        assert_eq!(glide_speed(0.0), 0.0);
        assert_eq!(glide_speed(HOLD_DELAY - 0.01), 0.0);
        assert_eq!(glide_speed(HOLD_DELAY), GLIDE_START);
        let mut last = GLIDE_START;
        for tenth in 1..=8 {
            let speed = glide_speed(HOLD_DELAY + f64::from(tenth) / 10.0);
            assert!(speed > last, "keeps speeding up");
            last = speed;
        }
        assert_eq!(glide_speed(HOLD_DELAY + GLIDE_RAMP), GLIDE_MAX);
        assert_eq!(glide_speed(60.0), GLIDE_MAX, "capped");
    }

    #[test]
    fn gliding_keeps_the_fractions_and_counts_a_direction_once() {
        let mut glide = PointGlide::default();
        let left = |keycode| Held {
            keycode,
            direction: IVec2::NEG_X,
            since: 0.0,
        };
        glide.held = vec![left(1), left(2)];
        // At the start speed, this frame owes half a point: nothing yet,
        // then a whole point the frame after.
        let now = HOLD_DELAY;
        assert_eq!(glide.step(now, 0.5 / GLIDE_START), IVec2::ZERO);
        assert_eq!(glide.step(now, 0.5 / GLIDE_START), IVec2::NEG_X);
        // Left and up at once: diagonal.
        glide.held.push(Held {
            keycode: 3,
            direction: IVec2::NEG_Y,
            since: 0.0,
        });
        glide.carry = DVec2::ZERO;
        // A tenth of a second at the start speed, both ways.
        let tenth = DVec2::splat(-GLIDE_START / 10.0).trunc().as_ivec2();
        assert_eq!(glide.step(now, 0.1), tenth);
    }

    #[test]
    fn keys_map_to_their_actions() {
        let keys = keys();
        let action_for = |keys: &PointKeys, keycode| action_for(keys, keycode, false);
        assert_eq!(action_for(&keys, 3), PointAction::Zone(3));
        assert_eq!(action_for(&keys, 29), PointAction::Zone(29));
        assert_eq!(
            action_for(&keys, KEYCODE_LEFT),
            PointAction::Nudge(IVec2::NEG_X)
        );
        assert_eq!(
            action_for(&keys, KEYCODE_RIGHT),
            PointAction::Nudge(IVec2::X)
        );
        assert_eq!(
            action_for(&keys, KEYCODE_UP),
            PointAction::Nudge(IVec2::NEG_Y)
        );
        assert_eq!(
            action_for(&keys, KEYCODE_DOWN),
            PointAction::Nudge(IVec2::Y)
        );
        assert_eq!(action_for(&keys, KEYCODE_SPACE), PointAction::Click);
        assert_eq!(action_for(&keys, KEYCODE_ESCAPE), PointAction::Exit);
        assert_eq!(action_for(&keys, 40), PointAction::Ignore);
    }

    fn on_the_grid() -> ActivePoint {
        ActivePoint {
            display: 1,
            frame: FRAME,
            grid: LetterGrid::over(FRAME, alphabet()),
            keys: keys(),
            cell: None,
            show_grid: true,
            theme: PointTheme::Turquoise,
            dim: 0.0,
            lit: None,
            overlay: PointOverlay::Grid,
            hints: HintTargets::Unavailable,
            typed: String::new(),
            hint_alphabet: alphabet(),
            hinted: None,
        }
    }

    #[test]
    fn narrowing_glitches_pieces_out_and_backing_out_glitches_them_in() {
        let whole = on_the_grid();
        let mut row = whole.clone();
        assert_eq!(grid_key(&mut row, 'c'), Some(GridStep::Row));
        let mut cell = row.clone();
        assert!(matches!(grid_key(&mut cell, 'e'), Some(GridStep::Cell(_))));
        let rows = Pieces::Rows { kept: 2 };
        let cols = Pieces::Columns { row: 2, kept: 4 };
        let glitch = |pieces, out| Some(Glitch { pieces, out });
        assert_eq!(grid_glitch(&whole, &row), glitch(rows, true));
        assert_eq!(grid_glitch(&row, &cell), glitch(cols, true));
        // Backspace, a step at a time.
        let mut back = cell.clone();
        grid_back(&mut back);
        assert_eq!(grid_glitch(&cell, &back), glitch(cols, false));
        assert_eq!(grid_glitch(&row, &whole), glitch(rows, false));
        // Escape, from the cell straight to the whole grid.
        assert_eq!(grid_glitch(&cell, &whole), glitch(rows, false));
    }

    #[test]
    fn hints_and_a_hidden_grid_do_not_glitch() {
        let whole = on_the_grid();
        let mut row = whole.clone();
        grid_key(&mut row, 'c');
        let hidden = |mut active: ActivePoint| {
            active.show_grid = false;
            active
        };
        assert_eq!(
            grid_glitch(&hidden(whole.clone()), &hidden(row.clone())),
            None
        );
        let mut hints = whole.clone();
        hints.overlay = PointOverlay::Hints;
        let mut typed = hints.clone();
        typed.typed.push('c');
        assert_eq!(grid_glitch(&hints, &typed), None);
    }

    #[test]
    fn the_farthest_piece_breaks_up_first_and_every_piece_is_gone_by_the_end() {
        let whole =
            |frame: &GlitchFrame| frame.shown && frame.shift == 0 && frame.mask.iter().all(|b| *b);
        let far = glitch_frames(1.0, 40, GLITCH_BLOCK, 7);
        let near = glitch_frames(0.0, 40, GLITCH_BLOCK, 7);
        assert_eq!(far.len(), GLITCH_FRAMES);
        assert!(whole(&far[0]) && whole(&near[0]), "both start whole");
        let broken_at = |frames: &[GlitchFrame]| frames.iter().position(|f| !whole(f));
        assert!(
            broken_at(&far) < broken_at(&near),
            "the farthest goes first"
        );
        // Gone: hidden in the last frame, or broken up and then dropped
        // as the glitch ends.
        assert!(far.iter().skip(GLITCH_FRAMES * 2 / 3).all(|f| !f.shown));
        assert!(!whole(&near[GLITCH_FRAMES - 1]));
        assert_eq!(
            glitch_frames(0.5, 40, GLITCH_BLOCK, 7),
            glitch_frames(0.5, 40, GLITCH_BLOCK, 7),
            "the same each time"
        );
        assert!(
            near.iter().all(|f| f.shift % GLITCH_BLOCK == 0),
            "by whole blocks"
        );
    }

    #[test]
    fn a_lone_overlay_breaks_up_over_the_whole_glitch() {
        let whole =
            |frame: &GlitchFrame| frame.shown && frame.shift == 0 && frame.mask.iter().all(|b| *b);
        let frames = whole_frames(60, GLITCH_BLOCK, 11);
        assert_eq!(frames.len(), GLITCH_FRAMES);
        assert!(whole(&frames[0]), "it starts whole");
        assert!(
            frames.iter().skip(1).all(|frame| !whole(frame)),
            "and breaks up from the next frame to the last"
        );
        let showing = |frame: &GlitchFrame| frame.mask.iter().filter(|b| **b).count();
        assert!(
            showing(&frames[GLITCH_FRAMES - 1]) < showing(&frames[1]),
            "losing blocks as it goes"
        );
        assert!(
            frames.iter().all(|f| f.shift % GLITCH_BLOCK == 0),
            "jittering by whole blocks"
        );
    }

    #[test]
    fn the_grid_glitches_in_from_its_middle_as_point_mode_starts() {
        let whole = on_the_grid();
        let opening = Some(Glitch {
            pieces: Pieces::All,
            out: false,
        });
        assert_eq!(grid_opening(&whole), opening);
        let mut hints = whole.clone();
        hints.overlay = PointOverlay::Hints;
        assert_eq!(grid_opening(&hints), None);
        let mut hidden = whole;
        hidden.show_grid = false;
        assert_eq!(grid_opening(&hidden), None);
        assert_eq!(away_from_middle(5, 2), 0.0);
        assert_eq!(away_from_middle(5, 0), 1.0);
        assert_eq!(away_from_middle(5, 3), 0.5);
        assert_eq!(away_from_middle(4, 1), away_from_middle(4, 2));
        assert_eq!(away_from_middle(1, 0), 0.0);
    }

    #[test]
    fn a_click_on_a_picked_cell_glitches_it_out_from_the_clicked_spot() {
        let mut cell = on_the_grid();
        grid_key(&mut cell, 'c');
        grid_key(&mut cell, 'e');
        let picked = cell.grid.cell(FRAME, 2 * cell.grid.cols + 4);
        let spot = cell_rect(picked, 3, 10, 13);
        assert_eq!(
            click_glitch(&cell, spot.center()),
            Some(Glitch {
                pieces: Pieces::Spots { from: 13 },
                out: true,
            })
        );
        // Off the cell, or with no cell picked, nothing glitches.
        assert_eq!(click_glitch(&cell, picked.max + IVec2::ONE), None);
        let mut row = on_the_grid();
        grid_key(&mut row, 'c');
        assert_eq!(click_glitch(&row, picked.center()), None);
    }

    #[test]
    fn the_clicked_spot_goes_first_and_the_farthest_last() {
        assert_eq!(away_from_click(3, 10, 0, 0), 1.0);
        assert_eq!(away_from_click(3, 10, 0, 29), 0.0);
        assert!(away_from_click(3, 10, 0, 1) > away_from_click(3, 10, 0, 2));
        assert_eq!(away_from_click(1, 1, 0, 0), 1.0);
    }

    #[test]
    fn a_pieces_distance_runs_from_next_to_the_kept_one_to_the_farthest() {
        assert_eq!(away(5, 1, 0), 0.0);
        assert_eq!(away(5, 1, 2), 0.0);
        assert_eq!(away(5, 1, 3), 0.5);
        assert_eq!(away(5, 1, 4), 1.0);
        assert_eq!(away(2, 0, 1), 0.0);
    }

    #[test]
    fn cmd_space_right_clicks_cmd_letters_are_letters_and_other_cmd_keys_do_nothing() {
        let keys = keys();
        assert_eq!(
            action_for(&keys, KEYCODE_SPACE, true),
            PointAction::RightClick
        );
        assert_eq!(action_for(&keys, 3, true), PointAction::Zone(3));
        assert_eq!(action_for(&keys, KEYCODE_LEFT, true), PointAction::Ignore);
    }
}

//! Point mode: drive the pointer from the keyboard, with a recursive grid
//! (the default) or hints (a label on each clickable thing of the focused
//! window). The grid works as in Neru: the display cut into a cell per grid
//! key (4 × 3 by default, `er ui / df jk / cv m,`); a key narrows the grid to
//! its cell (cut the same way again) and takes the pointer to its middle,
//! Backspace widens it back. Each cell shows the next cut faintly, so the
//! key after next can be read off before the grid gets there. The arrow keys move the pointer
//! anywhere on the display, Space left-clicks and leaves, ⌘-Space (either ⌘)
//! right-clicks and leaves, Tab switches between hints and the grid, and
//! Escape leaves.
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
    NSBezierPath, NSFont, NSFontWeightSemibold, NSGradient, NSPanel, NSScreenSaverWindowLevel,
    NSView, NSWindowAnimationBehavior, NSWindowCollectionBehavior,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::CGDirectDisplayID;
use objc2_foundation::{
    NSAttributedString, NSDictionary, NSMutableAttributedString, NSPoint, NSRect, NSSize, NSString,
};
use objc2_quartz_core::{CALayer, CATransaction};
use tracing::debug;

use crate::commands::{Command, MouseMove};
use crate::config::Config;
pub use crate::config::point_mode::PointOverlay;
use crate::config::point_mode::{GridKeys, PointKeys};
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
const KEYCODE_TAB: u8 = 0x30;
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

/// Cells no smaller than this, either way: the grid stops narrowing there.
const MIN_CELL: i32 = 6;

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

/// `area`'s cell `index` in `grid`'s cut, row by row.
pub(crate) fn grid_cell(area: IRect, grid: &GridKeys, index: usize) -> IRect {
    cell_rect(area, grid.rows(), grid.cols, index)
}

/// Whether `grid`'s cut over `area` would have room for its letters: if
/// not, `area` is as far as the grid goes. How many steps that takes depends
/// on the display's size in points (its "looks like" resolution).
pub(crate) fn labelled(area: IRect, grid: &GridKeys) -> bool {
    label_size(grid_cell(area, grid, 0)).is_some()
}

/// `area` narrowed to its cell `index` of `grid`, or `None` if that cell
/// would be too small to narrow to.
pub(crate) fn narrow(area: IRect, grid: &GridKeys, index: usize) -> Option<IRect> {
    let cell = grid_cell(area, grid, index);
    (cell.width() >= MIN_CELL && cell.height() >= MIN_CELL).then_some(cell)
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
    /// Switch between hints and the grid.
    Switch,
    /// Not one of point mode's keys; swallowed all the same.
    Ignore,
}

/// What `keycode` (typed with ⌘ held if `cmd`) does.
pub(crate) fn action_for(keys: &PointKeys, keycode: u8, cmd: bool) -> PointAction {
    match keycode {
        KEYCODE_SPACE if cmd => return PointAction::RightClick,
        _ if cmd => return PointAction::Ignore,
        KEYCODE_SPACE => return PointAction::Click,
        KEYCODE_ESCAPE => return PointAction::Exit,
        KEYCODE_TAB => return PointAction::Switch,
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
    /// The recursive grid's keys, one per cell, row by row, and its shape.
    pub grid_keys: GridKeys,
    /// The part of the display the grid covers now, and the wider ones it
    /// narrowed from (for Backspace).
    pub area: IRect,
    pub areas: Vec<IRect>,
    /// Whether the grid is drawn.
    pub show_grid: bool,
    /// How dark the display goes, from 0 to 1.
    pub dim: f64,
    /// The hint last jumped to, until the pointer moves off the spot.
    pub lit: Option<Lit>,
    /// Hints or the grid.
    pub overlay: PointOverlay,
    pub hints: HintTargets,
    /// The start of a hint's label, typed so far.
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
}

/// What a grid key does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GridStep {
    /// The grid narrowed to the key's cell; the pointer goes to its middle.
    Narrowed(Origin),
    /// The key's cell is as far as the grid goes (cut again, its letters
    /// would be too small to read): click its middle.
    Last(Origin),
}

/// The grid key `letter` narrows the grid to its cell, or, at the last
/// step, picks it. `None` for a letter that is no grid key.
pub(crate) fn grid_key(active: &mut ActivePoint, letter: char) -> Option<GridStep> {
    let grid = &active.grid_keys;
    let index = grid.keys.iter().position(|key| *key == letter)?;
    let cell = narrow(active.area, grid, index)?;
    if !labelled(cell, grid) {
        return Some(GridStep::Last(cell.center()));
    }
    active.areas.push(active.area);
    active.area = cell;
    Some(GridStep::Narrowed(cell.center()))
}

/// Widens the grid back one step: the pointer's new spot, its middle.
pub(crate) fn grid_back(active: &mut ActivePoint) -> Option<Origin> {
    active.area = active.areas.pop()?;
    Some(active.area.center())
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

/// Switches `active` to the other overlay, reading hints afresh when it
/// switches to them.
fn switch_overlay(active: &mut ActivePoint, source: &mut HintSource) {
    active.area = active.frame;
    active.areas.clear();
    active.typed.clear();
    active.lit = None;
    match active.overlay {
        PointOverlay::Hints => active.overlay = PointOverlay::Grid,
        PointOverlay::Grid => {
            active.overlay = PointOverlay::Hints;
            source.request(active);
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
                            Some(GridStep::Narrowed(at)) => {
                                window_manager.warp_mouse(at);
                                last.warped(at);
                            }
                            Some(GridStep::Last(at)) => {
                                window_manager.warp_mouse(at);
                                last.warped(at);
                                leave(&mut mode, &mut glide);
                                debug!("point mode: grid click at {at}");
                                window_manager.left_click(at);
                            }
                            None => (),
                        }
                    }
                    PointAction::Back => {
                        if let Some(active) = mode.active.as_mut()
                            && active.overlay == PointOverlay::Grid
                            && let Some(at) = grid_back(active)
                        {
                            window_manager.warp_mouse(at);
                            last.warped(at);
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
                        if let Some(cursor) = cursor {
                            debug!("point mode: click at {cursor}");
                            window_manager.left_click(cursor);
                        }
                    }
                    PointAction::RightClick => {
                        leave(&mut mode, &mut glide);
                        if let Some(cursor) = cursor {
                            debug!("point mode: right click at {cursor}");
                            window_manager.right_click(cursor);
                        }
                    }
                    PointAction::Exit if !active.typed.is_empty() => {
                        // Back out of what is typed of a label, staying on.
                        // The tap let go of the keyboard on Escape; take it
                        // back.
                        if let Some(active) = mode.active.as_mut() {
                            active.typed.clear();
                        }
                        set_point_capture(true);
                    }
                    PointAction::Switch => {
                        if let Some(active) = mode.active.as_mut() {
                            switch_overlay(active, &mut source);
                        }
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
    Some(ActivePoint {
        display: display.id(),
        frame: display.frame(),
        keys,
        show_grid: config.point_mode_show_grid(),
        dim: config.point_mode_dim(),
        grid_keys: config.point_mode_grid_keys(),
        area: display.frame(),
        areas: Vec::new(),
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
        None => manager.hide(),
    }
}

// ── AppKit ──────────────────────────────────────────────────────────────

/// The dim's colour, if `dim` is set above 0.
const DIM_COLOR: u32 = 0x0000_0000;
/// Turquoise: the edge glow, and the letter just jumped to.
const ACCENT_COLOR: u32 = 0x0030_D5C8;
/// The glow round the display's edges that says point mode is on: how far
/// in it fades out, and how bright it is at the edge.
const GLOW_RADIUS: f64 = 22.0;
const GLOW_OPACITY: f32 = 0.6;
/// Matches the rounded corners of a Mac's screen.
const GLOW_CORNER_RADIUS: f64 = 12.0;

fn cg_color(rgb: u32, alpha: f64) -> Retained<objc2_core_graphics::CGColor> {
    crate::minimap::hex(rgb, alpha).CGColor()
}

/// The grid in the hints' blue: its area washed in a gradient, its hairlines
/// and outline (once it has narrowed) a light blue, and its letters white on
/// blue pills, as hint labels are.
const GRID_TINT_TOP: f64 = 0.22;
const GRID_TINT_BOTTOM: f64 = 0.08;
const GRID_LINE_ALPHA: f64 = 0.5;
/// The next cut, inside each cell: fainter than the grid's own lines.
const PREVIEW_LINE_ALPHA: f64 = 0.2;
const OUTLINE_ALPHA: f64 = 0.95;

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
    /// Washed in a blue gradient, stronger at the top: the grid's area.
    tint: Option<NSRect>,
    lines: Vec<NSRect>,
    /// The next cut in each cell, fainter.
    preview: Vec<NSRect>,
    /// The outline round the grid, once it has narrowed, in turquoise.
    outline: Vec<NSRect>,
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
            if let Some(tint) = ivars.tint
                && let Some(gradient) = NSGradient::initWithStartingColor_endingColor(
                    NSGradient::alloc(),
                    &hex(HINT_BLUE, GRID_TINT_TOP),
                    &hex(HINT_BLUE, GRID_TINT_BOTTOM),
                )
            {
                gradient.drawInRect_angle(tint, -90.0);
            }
            hex(HINT_EDGE, PREVIEW_LINE_ALPHA).setFill();
            for line in &ivars.preview {
                NSBezierPath::fillRect(*line);
            }
            hex(HINT_EDGE, GRID_LINE_ALPHA).setFill();
            for line in &ivars.lines {
                NSBezierPath::fillRect(*line);
            }
            hex(HINT_EDGE, OUTLINE_ALPHA).setFill();
            for line in &ivars.outline {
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
    let font = NSFont::monospacedSystemFontOfSize_weight(size, unsafe { NSFontWeightSemibold });
    let color = hex(rgb, alpha);
    let keys = [
        &*NSString::from_str("NSFont"),
        &*NSString::from_str("NSColor"),
    ];
    let objects = [&*font as &AnyObject, &*color as &AnyObject];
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

/// The recursive grid over `active`'s display, in a view of `size`: the
/// part it covers now cut a cell per key by faint hairlines, each cell with
/// its key's letter (smaller as the cells get smaller) and, where a key would
/// narrow to it, the next cut fainter still; once it has narrowed, a
/// turquoise outline round it.
fn grid_view(mtm: MainThreadMarker, active: &ActivePoint, size: NSSize) -> Retained<GridView> {
    let frame = active.frame;
    // From screen coordinates (y down) to the view's (y up).
    let local = |rect: IRect| {
        NSRect::new(
            NSPoint::new(
                f64::from(rect.min.x - frame.min.x),
                f64::from(frame.max.y - rect.max.y),
            ),
            NSSize::new(f64::from(rect.width()), f64::from(rect.height())),
        )
    };
    let area = active.area;
    let grid = &active.grid_keys;
    let lines = grid_lines(area, grid.rows(), grid.cols, &local);
    // Only cells the grid would go on into: the key that reaches any other
    // clicks.
    let preview = (0..grid.keys.len())
        .filter_map(|index| narrow(area, grid, index))
        .filter(|cell| labelled(*cell, grid))
        .flat_map(|cell| grid_lines(cell, grid.rows(), grid.cols, &local))
        .collect();
    let outline = if active.areas.is_empty() {
        Vec::new()
    } else {
        let whole = local(area);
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
    };
    let labels = grid
        .keys
        .iter()
        .enumerate()
        .filter_map(|(index, key)| {
            let cell = grid_cell(area, grid, index);
            label_size(cell).map(|size| Label {
                text: label(&key.to_ascii_uppercase().to_string(), HINT_TEXT, 1.0, size),
                cell: local(cell),
                pill: Some(Pill {
                    fill: (HINT_BLUE, HINT_BLUE_ALPHA),
                    stroke: Some((HINT_EDGE, HINT_EDGE_ALPHA)),
                }),
            })
        })
        .collect();
    GridView::new(
        mtm,
        NSRect::new(NSPoint::new(0.0, 0.0), size),
        GridViewIvars {
            tint: Some(local(area)),
            lines,
            preview,
            outline,
            labels,
        },
    )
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
            tint: None,
            lines: Vec::new(),
            preview: Vec::new(),
            outline: Vec::new(),
            labels,
        },
    )
}

/// Owns the panel that draws the edge glow and the grid (and the dim, if
/// any).
pub struct PointIndicatorManager {
    mtm: MainThreadMarker,
    panel: Option<Retained<NSPanel>>,
    /// The grid drawn now, swapped for a new one when a letter lights up or
    /// goes out.
    grid: Option<Retained<GridView>>,
    /// What is shown, if anything.
    shown: Option<ActivePoint>,
}

impl PointIndicatorManager {
    pub fn new(mtm: MainThreadMarker) -> Self {
        Self {
            mtm,
            panel: None,
            grid: None,
            shown: None,
        }
    }

    fn show(&mut self, active: &ActivePoint) {
        if self.shown.as_ref() == Some(active) {
            return;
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
        let view = match (&active.overlay, &active.hints) {
            (PointOverlay::Hints, HintTargets::Ready(hints)) => {
                Some(hints_view(mtm, active, hints, size))
            }
            // Still reading them: the glow alone, for the moment it takes.
            (PointOverlay::Hints, _) => None,
            (PointOverlay::Grid, _) => active.show_grid.then(|| grid_view(mtm, active, size)),
        };
        if let Some(view) = view
            && let Some(container) = self.panel.as_ref().and_then(|panel| panel.contentView())
        {
            container.addSubview(&view);
            self.grid = Some(view);
        }
        self.shown = Some(active.clone());
    }

    fn hide(&mut self) {
        if self.shown.take().is_some()
            && let Some(panel) = &self.panel
        {
            panel.orderOut(None::<&AnyObject>);
            // Drop the views.
            panel.setContentView(None);
            self.grid = None;
        }
    }
}

/// The glow round the edges of a display of `size`, over a dim if
/// `dim_level` is above 0.
fn backdrop_view(mtm: MainThreadMarker, size: NSSize, dim_level: f64) -> Option<Retained<NSView>> {
    let bounds = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(size.width, size.height));
    let view = NSView::initWithFrame(NSView::alloc(mtm), bounds);
    view.setWantsLayer(true);
    let root = view.layer()?;
    if dim_level > 0.0 {
        let dim = CALayer::layer();
        dim.setFrame(bounds);
        dim.setBackgroundColor(Some(&cg_color(DIM_COLOR, dim_level)));
        root.addSublayer(&dim);
    }
    root.addSublayer(&edge_glow(bounds));
    Some(view)
}

/// A glow that fades in from `bounds`' edges: the shadow of a thick ring
/// that sits just outside them, so only the shadow's inner half shows.
fn edge_glow(bounds: CGRect) -> Retained<CALayer> {
    let band = GLOW_RADIUS * 2.0;
    let ring = CALayer::layer();
    ring.setFrame(CGRect::new(
        CGPoint::new(-band, -band),
        CGSize::new(
            bounds.size.width + 2.0 * band,
            bounds.size.height + 2.0 * band,
        ),
    ));
    ring.setBorderWidth(band);
    ring.setCornerRadius(band + GLOW_CORNER_RADIUS);
    ring.setBorderColor(Some(&cg_color(ACCENT_COLOR, 1.0)));
    ring.setShadowColor(Some(&cg_color(ACCENT_COLOR, 1.0)));
    ring.setShadowOpacity(GLOW_OPACITY);
    ring.setShadowRadius(GLOW_RADIUS);
    ring.setShadowOffset(CGSize::new(0.0, 0.0));
    ring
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

    /// Neru's 3 × 3.
    fn square() -> GridKeys {
        GridKeys {
            keys: "rtyfghvbn".chars().collect(),
            cols: 3,
        }
    }

    fn default_grid() -> GridKeys {
        Config::default().point_mode_grid_keys()
    }

    #[test]
    fn the_grid_narrows_a_third_each_way_until_cells_are_tiny() {
        let grid = square();
        // 1200 × 900: the middle cell is 400 × 300, its middle 133 × 100.
        let middle = narrow(FRAME, &grid, 4).unwrap();
        assert_eq!(middle, IRect::new(400, 300, 800, 600));
        let centre = narrow(middle, &grid, 4).unwrap().center();
        assert!(
            (centre - FRAME.center()).abs().max_element() <= 1,
            "{centre}"
        );
        // The top right corner, narrowed down as far as it goes.
        let mut area = FRAME;
        let mut steps = 0;
        while let Some(cell) = narrow(area, &grid, 2) {
            assert_eq!(cell.max.x, FRAME.max.x, "always the right edge");
            assert_eq!(cell.min.y, FRAME.min.y, "always the top");
            area = cell;
            steps += 1;
        }
        assert!(area.width() >= MIN_CELL && area.height() >= MIN_CELL);
        assert_eq!(steps, 4, "1200 × 900, cut by three until under {MIN_CELL}");
    }

    #[test]
    fn the_default_grid_is_four_across_three_down() {
        let grid = default_grid();
        assert_eq!((grid.rows(), grid.cols), (3, 4));
        // 1200 × 900: `f`, second row's second cell.
        let f = grid.keys.iter().position(|key| *key == 'f').unwrap();
        assert_eq!(
            narrow(FRAME, &grid, f).unwrap(),
            IRect::new(300, 300, 600, 600)
        );
    }

    /// The cells the grid narrows through, all the way, and the last one,
    /// which its key clicks.
    fn cells_down(display: IRect, grid: &GridKeys, index: usize) -> Vec<IRect> {
        let mut cells = vec![display];
        while labelled(*cells.last().unwrap(), grid) {
            cells.push(narrow(*cells.last().unwrap(), grid, index).unwrap());
        }
        cells.split_off(1)
    }

    #[test]
    fn how_deep_the_grid_goes_follows_the_display_size_in_points() {
        let size = |cell: &IRect| (cell.width(), cell.height());
        let (grid, neru) = (default_grid(), square());
        // 2560 × 1400: three keys narrow, the fourth clicks, within a
        // 10 × 17 cell (3 × 3: 32 × 17).
        let big = IRect::new(0, 0, 2560, 1400);
        let cells = cells_down(big, &grid, 5);
        assert_eq!(cells.len(), 4);
        assert_eq!(size(cells.last().unwrap()), (10, 17));
        let cells = cells_down(big, &neru, 4);
        assert_eq!(cells.len(), 4);
        assert_eq!(size(cells.last().unwrap()), (32, 17));
        // A 1440 × 900 laptop: one step fewer, within 23 × 33 (3 × 3: 53 × 33).
        let laptop = IRect::new(0, 0, 1440, 900);
        let cells = cells_down(laptop, &grid, 5);
        assert_eq!(cells.len(), 3);
        assert_eq!(size(cells.last().unwrap()), (23, 33));
        assert_eq!(cells_down(laptop, &neru, 4).len(), 3);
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

    #[test]
    fn cmd_space_right_clicks_and_other_cmd_keys_do_nothing() {
        let keys = keys();
        assert_eq!(
            action_for(&keys, KEYCODE_SPACE, true),
            PointAction::RightClick
        );
        assert_eq!(action_for(&keys, 3, true), PointAction::Ignore);
        assert_eq!(action_for(&keys, KEYCODE_LEFT, true), PointAction::Ignore);
    }
}

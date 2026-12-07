//! The strip minimap: a panel of app-icon cards along the bottom of the screen,
//! one per column of the current workspace, labelled with its number. Moving
//! around the strip shows the workspace you are on; stepping up or down
//! through workspaces stacks a row for every workspace with windows. It comes
//! up briefly while navigating (`[decorations.minimap] enabled`) and stays up
//! while toggled on with `strip_show`. Clicking an icon focuses that column,
//! or switches to its workspace.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::Duration;

use bevy::ecs::change_detection::DetectChanges;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::Remove;
use bevy::ecs::message::MessageReader;
use bevy::ecs::observer::On;
use bevy::ecs::query::{Added, Changed, Has, With};
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{Local, NonSendMut, Populated, Query, Res, ResMut};
use bevy::math::IRect;
use bevy::time::{Time, Timer, TimerMode};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSBackingStoreType, NSBezierPath, NSColor, NSCompositingOperation, NSEvent,
    NSFloatingWindowLevel, NSGraphicsContext, NSImage, NSImageSymbolConfiguration, NSPanel,
    NSRunningApplication, NSShadow, NSView, NSWindingRule, NSWindowCollectionBehavior,
    NSWindowStyleMask, NSWorkspace,
};
use objc2_foundation::{NSArray, NSAttributedString, NSPoint, NSRect, NSSize, NSString};

use crate::commands::{Command, Direction, Operation};
use crate::config::Config;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, Bounds, DockPosition, FocusedMarker,
    NativeFullscreenMarker, Position, RepositionMarker, Scrolling,
};
use crate::events::{Event, EventSender};
use crate::manager::{Display, Window};
use crate::motion::Animated;
use crate::platform::Pid;
use crate::platform::WorkspaceId;
use crate::point_mode::{GLITCH_DURATION, MATRIX_DIM, MATRIX_GREEN, glowing};

/// Height of one workspace's row: the panel's height with a single row.
const ROW_HEIGHT: f64 = 70.0;
/// Gap between the minimap and the bottom of the usable screen area.
pub(crate) const MINIMAP_BOTTOM_MARGIN: f64 = 24.0;
/// The minimap never grows past this share of the display width.
const MAX_WIDTH_RATIO: f64 = 0.8;
/// Room at the left of each row for its workspace number, from the panel's
/// edge: the panel's padding, then the number.
const LABEL_WIDTH: f64 = PANEL_PADDING + 18.0;
const LABEL_FONT_SIZE: f64 = 11.0;
/// Each column's room in a row: its card, and the gap beside it.
const SLOT_WIDTH: f64 = 77.0;
/// The panel's padding, inside its edge.
const PANEL_PADDING: f64 = 5.0;
/// Space after the last slot: the panel's padding.
const TRAILING_PADDING: f64 = PANEL_PADDING;
const ICON_SIZE: f64 = 30.0;
/// A column's card, and the marker over the focused one, sit this far
/// inside the row from its top and bottom ...
const MARKER_INSET: f64 = 9.5;
/// ... and this far inside its slot from either side: half the gap
/// between cards.
const SLOT_INSET: f64 = 4.5;
/// Squarer than a macOS HUD, as a terminal's corners are.
pub(crate) const PANEL_RADIUS: f64 = 6.0;
pub(crate) const CARD_RADIUS: f64 = 4.0;
/// The focused card's glowing green border.
pub(crate) const FOCUS_LINE: f64 = 1.5;
/// Room around the panel for its shadow and the rise it enters with.
const SHADOW_MARGIN: f64 = 24.0;
/// Icon strength for a column that is off screen, or on another workspace.
const OFF_SCREEN_ICON_ALPHA: f64 = 0.4;
/// The pinned-window colour: an orange that reads apart from the green.
const PIN_RED: f64 = 1.0;
const PIN_GREEN: f64 = 0.62;
const PIN_BLUE: f64 = 0.04;
/// Height of the lock drawn on the pinned window's slot.
const PIN_LOCK_HEIGHT: f64 = 11.0;

/// How the panel moves, as rough durations in seconds: the marker fades in
/// as it first shows, its leading edge outruns its trailing one so it
/// stretches towards where it is going, and the row's width follows. The
/// panel itself glitches in and out (`GLITCH_DURATION`).
const ENTER_SECONDS: f64 = 0.14;
const MARKER_LEAD_SECONDS: f64 = 0.16;
const MARKER_TRAIL_SECONDS: f64 = 0.21;
const WIDTH_SECONDS: f64 = 0.15;
/// The longest step the panel's motion takes in one frame.
const MAX_STEP_SECONDS: f64 = 1.0 / 60.0;

/// One column of a strip, in absolute screen x.
#[derive(Clone, Debug, PartialEq)]
pub struct MinimapColumn {
    pub pid: Option<Pid>,
    pub x: i32,
    pub width: i32,
    pub focused: bool,
    /// The window pinned to an edge of the viewport, outside the columns.
    pub pinned: bool,
    /// A window of this strip in native fullscreen, on a Space of its own:
    /// past the strip's right end, where moving right from the last column
    /// goes.
    pub fullscreen: bool,
}

/// One workspace's strip.
#[derive(Clone, Debug, PartialEq)]
pub struct MinimapRow {
    pub virtual_index: u32,
    /// The workspace on screen.
    pub active: bool,
    /// The workspace is current, but one of its fullscreen windows is in
    /// front of it rather than its strip.
    pub away: bool,
    pub columns: Vec<MinimapColumn>,
}

/// What the minimap shows: a row per workspace, top to bottom, and the
/// visible range in absolute screen x.
#[derive(Clone, Debug, PartialEq)]
pub struct MinimapSnapshot {
    pub rows: Vec<MinimapRow>,
    pub viewport: (i32, i32),
    /// Each column as wide as it is, rather than one icon each.
    pub layouts: bool,
}

/// Where everything lands inside the panel, in points from its bottom left.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MinimapGeometry {
    /// Per row, top to bottom: the row's bottom edge and `(x, width)` of each
    /// column's slot, gap included.
    pub rows: Vec<(f64, Vec<(f64, f64)>)>,
    pub width: f64,
    pub height: f64,
}

/// Gives every column a [`SLOT_WIDTH`] slot, whatever its width, shrinking
/// the slots when the longest row would make the minimap wider than
/// `max_width`. Rows stack downwards from the top, each with room for its
/// workspace number at the left. Points are from the panel's bottom left.
pub(crate) fn minimap_geometry(snapshot: &MinimapSnapshot, max_width: f64) -> MinimapGeometry {
    if snapshot.layouts {
        return layouts_geometry(snapshot, max_width);
    }
    let longest = snapshot
        .rows
        .iter()
        .map(|row| row.columns.len())
        .max()
        .unwrap_or(0)
        .max(1);
    #[allow(clippy::cast_precision_loss)]
    let longest = longest as f64;
    let available = (max_width - LABEL_WIDTH - TRAILING_PADDING).max(1.0);
    let slot = SLOT_WIDTH.min(available / longest);
    #[allow(clippy::cast_precision_loss)]
    let height = snapshot.rows.len() as f64 * ROW_HEIGHT;
    MinimapGeometry {
        rows: snapshot
            .rows
            .iter()
            .enumerate()
            .map(|(row_index, row)| {
                #[allow(clippy::cast_precision_loss)]
                let bottom = height - (row_index + 1) as f64 * ROW_HEIGHT;
                #[allow(clippy::cast_precision_loss)]
                let tiles = (0..row.columns.len())
                    .map(|index| (LABEL_WIDTH + index as f64 * slot, slot))
                    .collect();
                (bottom, tiles)
            })
            .collect(),
        width: LABEL_WIDTH + longest * slot + TRAILING_PADDING,
        height,
    }
}

/// With the layouts style, how wide a whole screen's width of strip is drawn.
const SCREEN_WIDTH: f64 = 3.0 * SLOT_WIDTH;
/// ... and the narrowest a column's tile gets, so its icon still shows.
const MIN_TILE_WIDTH: f64 = 22.0;

/// The layouts style: each column's slot as wide as the column is, a
/// [`SCREEN_WIDTH`] per screen's width, scaled down together when the longest
/// row would make the minimap wider than `max_width`.
fn layouts_geometry(snapshot: &MinimapSnapshot, max_width: f64) -> MinimapGeometry {
    let screen = f64::from((snapshot.viewport.1 - snapshot.viewport.0).max(1));
    let widths = snapshot
        .rows
        .iter()
        .map(|row| {
            row.columns
                .iter()
                .map(|column| (f64::from(column.width) / screen * SCREEN_WIDTH).max(MIN_TILE_WIDTH))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let longest = widths
        .iter()
        .map(|row| row.iter().sum::<f64>())
        .fold(SLOT_WIDTH, f64::max);
    let available = (max_width - LABEL_WIDTH - TRAILING_PADDING).max(1.0);
    let scale = (available / longest).min(1.0);
    #[allow(clippy::cast_precision_loss)]
    let height = snapshot.rows.len() as f64 * ROW_HEIGHT;
    MinimapGeometry {
        rows: widths
            .iter()
            .enumerate()
            .map(|(row_index, row)| {
                #[allow(clippy::cast_precision_loss)]
                let bottom = height - (row_index + 1) as f64 * ROW_HEIGHT;
                let mut x = LABEL_WIDTH;
                let tiles = row
                    .iter()
                    .map(|width| {
                        let slot = (x, width * scale);
                        x += width * scale;
                        slot
                    })
                    .collect();
                (bottom, tiles)
            })
            .collect(),
        width: LABEL_WIDTH + longest * scale + TRAILING_PADDING,
        height,
    }
}

/// Where screen x `x` falls in a row laid out by [`layouts_geometry`]:
/// proportionally inside the column it is in, at the start of the next
/// column in a gap, and clamped to the row's ends. The pinned window is left
/// out, being no part of the strip that scrolls.
fn strip_x_to_slot(row: &MinimapRow, slots: &[(f64, f64)], x: i32) -> Option<f64> {
    let columns = row
        .columns
        .iter()
        .zip(slots)
        .filter(|(column, _)| !column.pinned && !column.fullscreen)
        .collect::<Vec<_>>();
    let &(first, &(first_x, _)) = columns.first()?;
    let &(last, &(last_x, last_width)) = columns.last()?;
    if x <= first.x {
        return Some(first_x);
    }
    if x >= last.x + last.width {
        return Some(last_x + last_width);
    }
    columns.iter().find_map(|&(column, &(slot_x, slot_width))| {
        if x < column.x {
            return Some(slot_x);
        }
        (x <= column.x + column.width)
            .then(|| slot_x + f64::from(x - column.x) / f64::from(column.width.max(1)) * slot_width)
    })
}

/// Where the marker sits, in the same points as [`MinimapGeometry`]: around
/// the focused column, or with the layouts style around the part of the
/// strip on screen, or the fullscreen window in front; nowhere without
/// either.
pub(crate) fn marker_rect(
    snapshot: &MinimapSnapshot,
    geometry: &MinimapGeometry,
) -> Option<NSRect> {
    snapshot
        .rows
        .iter()
        .zip(&geometry.rows)
        .find(|(row, _)| row.active)
        .and_then(|(row, (bottom, slots))| {
            let in_front = row
                .columns
                .iter()
                .zip(slots)
                .find(|(column, _)| column.fullscreen && column.focused);
            let (left, right) = if let Some((_, &(x, width))) = in_front
                && snapshot.layouts
            {
                (x + TILE_INSET, x + width - TILE_INSET)
            } else if snapshot.layouts {
                let pinned = row
                    .columns
                    .iter()
                    .zip(slots)
                    .find(|(column, _)| column.pinned)
                    .map(|(_, &(x, _))| x);
                let left = strip_x_to_slot(row, slots, snapshot.viewport.0)?;
                let right = strip_x_to_slot(row, slots, snapshot.viewport.1)?;
                (pinned.unwrap_or(left).min(left), right)
            } else {
                let index = row.columns.iter().position(|column| column.focused)?;
                let &(x, width) = slots.get(index)?;
                (x + SLOT_INSET, x + width - SLOT_INSET)
            };
            Some(NSRect::new(
                NSPoint::new(left, bottom + MARKER_INSET),
                NSSize::new((right - left).max(0.0), ROW_HEIGHT - 2.0 * MARKER_INSET),
            ))
        })
}

/// Whether most of `column` is inside the visible range `viewport`. A pinned
/// window always is; a fullscreen one only while it is in front.
pub(crate) fn column_on_screen(column: &MinimapColumn, viewport: (i32, i32)) -> bool {
    if column.pinned {
        return true;
    }
    if column.fullscreen {
        return column.focused;
    }
    let (view_min, view_max) = viewport;
    let overlap = (column.x + column.width).min(view_max) - column.x.max(view_min);
    overlap * 2 >= column.width.max(1)
}

/// What the minimap is showing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum MinimapMode {
    /// Moving around the strip: the current workspace's row.
    #[default]
    Strip,
    /// Stepping up or down through workspaces: a row for every workspace
    /// with windows, kept up across the switch.
    Workspaces,
}

/// When the minimap is up, and why.
#[derive(Debug, Default, Resource)]
pub struct MinimapState {
    /// Counts down from the last navigation; `None` when not navigating.
    timer: Option<Timer>,
    /// Toggled by `strip_show`: stays up until toggled off.
    pinned: bool,
    mode: MinimapMode,
    /// The panel's height while it is on screen. It can be due (`visible`)
    /// yet hidden, e.g. on an empty strip.
    on_screen: Option<f64>,
    /// The panel is still moving: coming in, going, or its marker travelling.
    animating: bool,
    /// The workspace it showed is gone from the screen: take it down at
    /// once rather than fade out a strip that is no longer there.
    gone_at_once: bool,
}

impl MinimapState {
    /// The panel's height while it is drawn, which is what anything laid out
    /// around it has to go by.
    pub fn on_screen(&self) -> Option<f64> {
        self.on_screen
    }

    /// Records whether, and how tall, the panel is drawn, touching the state
    /// (and so its change detection) only when that changes.
    fn set_on_screen(state: &mut ResMut<Self>, on_screen: Option<f64>) {
        if state.on_screen != on_screen {
            state.on_screen = on_screen;
        }
    }

    /// Whether the minimap shows every workspace's row, as when stepping up
    /// or down through them, rather than just the current one.
    pub fn shows_every_workspace(&self) -> bool {
        self.mode == MinimapMode::Workspaces && !self.pinned
    }

    pub fn visible(&self) -> bool {
        self.pinned
            || self
                .timer
                .as_ref()
                .is_some_and(|timer| !timer.is_finished())
    }

    /// Whether the panel is still moving, so frames keep coming.
    pub fn animating(&self) -> bool {
        self.animating
    }

    fn poke(&mut self, config: &Config, mode: MinimapMode) {
        let duration = Duration::from_secs_f64(config.minimap_duration());
        self.timer = Some(Timer::new(duration, TimerMode::Once));
        self.mode = mode;
    }
}

/// What a batch of commands asks of the minimap.
enum MinimapRequest {
    Show(MinimapMode),
    /// A jump straight to a workspace: no strip, and any still up goes.
    Dismiss,
}

/// Shows the minimap for left and right navigation and for stepping up or
/// down through workspaces; a jump straight to a workspace takes it down.
pub(crate) fn minimap_on_command(
    mut messages: MessageReader<Event>,
    config: Res<Config>,
    mut state: ResMut<MinimapState>,
) {
    let request = messages.read().fold(None, |request, event| {
        let Event::Command {
            command: Command::Window(operation),
        } = event
        else {
            return request;
        };
        if steps_through_workspaces(operation) {
            Some(MinimapRequest::Show(MinimapMode::Workspaces))
        } else if navigates_strip(operation) {
            request.or(Some(MinimapRequest::Show(MinimapMode::Strip)))
        } else if jumps_to_workspace(operation) {
            request.or(Some(MinimapRequest::Dismiss))
        } else {
            request
        }
    });
    match request {
        Some(MinimapRequest::Show(mode)) => state.poke(&config, mode),
        Some(MinimapRequest::Dismiss) if state.timer.is_some() => {
            state.timer = None;
            state.gone_at_once = true;
        }
        _ => (),
    }
}

/// Whether `operation` moves left or right along the strip, or pins a window
/// to (or off) one of its ends.
fn navigates_strip(operation: &Operation) -> bool {
    matches!(
        operation,
        Operation::Focus(
            Direction::West
                | Direction::East
                | Direction::First
                | Direction::Last
                | Direction::Nth(_)
        ) | Operation::Swap(
            Direction::West
                | Direction::East
                | Direction::First
                | Direction::Last
                | Direction::Nth(_)
        ) | Operation::Pin
    )
}

/// Whether `operation` jumps straight to a workspace, by number or a new one.
fn jumps_to_workspace(operation: &Operation) -> bool {
    matches!(
        operation,
        Operation::VirtualNumber(_) | Operation::VirtualAdd | Operation::VirtualMoveNumber(_, _)
    )
}

/// Whether `operation` steps up or down through the workspaces. A jump to a
/// numbered workspace (`⌥ N`, the menu) is no stepping: it shows only the
/// workspace it lands on.
fn steps_through_workspaces(operation: &Operation) -> bool {
    matches!(
        operation,
        Operation::VirtualOccupied(_)
            | Operation::Virtual(_)
            | Operation::FocusOrVirtual(_)
            | Operation::VirtualMove(_, _)
    )
}

/// The active strip, while a swipe or scroll is moving it.
type SwipedStrip<'w, 's> = Populated<
    'w,
    's,
    (),
    (
        With<ActiveWorkspaceMarker>,
        With<Scrolling>,
        Changed<Position>,
    ),
>;

/// Shows the minimap while the strip is swiped or scrolled.
pub(crate) fn minimap_on_swipe(
    _swiped: SwipedStrip,
    config: Res<Config>,
    mut state: ResMut<MinimapState>,
) {
    state.poke(&config, MinimapMode::Strip);
}

/// Keeps the minimap up when a window closes or its app quits while it is
/// showing: the strip closes up and its marker moves to whatever takes focus,
/// rather than the panel timing out under it. A close while it is down does
/// not bring it up.
pub(crate) fn minimap_on_window_removed(
    _trigger: On<Remove, Window>,
    config: Res<Config>,
    mut state: ResMut<MinimapState>,
) {
    if state.pinned || !state.visible() {
        return;
    }
    let mode = state.mode;
    state.poke(&config, mode);
}

/// Ends a strip countdown when the workspace changes other than by stepping
/// up or down (which shows every workspace instead): the old strip is about
/// to go.
pub(crate) fn minimap_on_workspace_switch(
    _marked: Populated<(), Added<ActiveWorkspaceMarker>>,
    active: Query<&LayoutStrip, With<ActiveWorkspaceMarker>>,
    mut seen: Local<Option<std::collections::HashSet<crate::platform::WorkspaceId>>>,
    mut state: ResMut<MinimapState>,
) {
    if !crate::ecs::workspace_switched(active.iter().map(LayoutStrip::id), &mut seen) {
        return;
    }
    if state.timer.is_some() && state.mode == MinimapMode::Strip {
        state.timer = None;
        state.gone_at_once = true;
    }
}

/// Toggles the minimap on `strip_show`.
pub(crate) fn strip_show_handler(
    mut messages: MessageReader<Event>,
    mut state: ResMut<MinimapState>,
) {
    for event in messages.read() {
        if let Event::Command {
            command: Command::StripShow,
        } = event
        {
            state.pinned = !state.pinned;
            state.timer = None;
            state.mode = MinimapMode::Strip;
        }
    }
}

/// Whether the minimap has anything to draw or take down this frame.
pub(crate) fn minimap_active(state: Res<MinimapState>) -> bool {
    state.pinned || state.timer.is_some() || state.animating || state.is_changed()
}

/// The strips of the display in front, with whether each is on screen.
type MinimapStrips<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static LayoutStrip,
        &'static Position,
        Option<&'static RepositionMarker>,
        &'static ChildOf,
        Has<ActiveWorkspaceMarker>,
        Option<&'static NativeFullscreenMarker>,
    ),
>;

/// Draws the minimap for the active strip, or every workspace's strip while
/// switching, or takes it down once it times out, and steps its motion.
#[allow(clippy::too_many_arguments)]
pub(crate) fn update_minimap(
    strips: MinimapStrips,
    displays: Query<(&Display, Option<&DockPosition>), With<ActiveDisplayMarker>>,
    windows: Query<(&Window, &Bounds)>,
    focused: Query<Entity, With<FocusedMarker>>,
    config: Res<Config>,
    clock: Res<Time>,
    mut state: ResMut<MinimapState>,
    manager: Option<NonSendMut<MinimapManager>>,
) {
    // Only touch the state mutably while counting down: a mutable borrow
    // marks it changed, which would keep `minimap_active` true for good.
    if state.timer.is_some()
        && let Some(timer) = state.timer.as_mut()
        && timer.tick(clock.delta()).is_finished()
    {
        state.timer = None;
    }
    let Some(mut manager) = manager else {
        return;
    };

    let wanted = state
        .visible()
        .then(|| {
            minimap_snapshot(
                &strips,
                &displays,
                &windows,
                focused.iter().next(),
                &config,
                state.shows_every_workspace(),
            )
        })
        .flatten();
    let on_screen = if let Some((snapshot, geometry, bottom_center)) = wanted {
        manager.show(
            &snapshot,
            &geometry,
            bottom_center,
            config.minimap_interactive(),
        );
        Some(geometry.height)
    } else {
        manager.hide(state.gone_at_once);
        None
    };
    if state.gone_at_once {
        state.gone_at_once = false;
    }
    MinimapState::set_on_screen(&mut state, on_screen);

    let animating = manager.tick(clock.delta_secs_f64());
    if state.animating != animating {
        state.animating = animating;
    }
}

/// What the minimap shows for the display in front, laid out, and where its
/// bottom centre goes; `None` when there is nothing to show, as on an empty
/// strip even when toggled on.
fn minimap_snapshot(
    strips: &MinimapStrips,
    displays: &Query<(&Display, Option<&DockPosition>), With<ActiveDisplayMarker>>,
    windows: &Query<(&Window, &Bounds)>,
    focused: Option<Entity>,
    config: &Config,
    workspaces: bool,
) -> Option<(MinimapSnapshot, MinimapGeometry, NSPoint)> {
    let (_, _, _, _, child_of, _, _) = strips.iter().find(|strip| strip.5)?;
    let display_entity = child_of.parent();
    let (display, dock) = displays.get(display_entity).ok()?;
    let viewport = display.actual_display_bounds(dock, config);
    let display_strips = strips
        .iter()
        .filter(|strip| strip.4.parent() == display_entity)
        .map(
            |(entity, strip, Position(position), reposition, _, active, fullscreen)| {
                let strip_x = reposition.map_or(position.x, |target| target.0.x);
                StripView {
                    entity,
                    space: strip.id(),
                    virtual_index: strip.virtual_index,
                    active,
                    home: fullscreen.map(|marker| (marker.layout_strip, marker.order)),
                    columns: row_columns(strip, strip_x, viewport, windows, focused),
                }
            },
        )
        .collect();
    let rows = assemble_rows(display_strips, workspaces);
    if rows.iter().all(|row| row.columns.is_empty()) {
        return None;
    }
    let snapshot = MinimapSnapshot {
        rows,
        viewport: (viewport.min.x, viewport.max.x),
        layouts: config.minimap_layouts(),
    };

    let edge = display.edge_bounds(dock, config);
    let bottom_center = NSPoint::new(
        f64::from(edge.min.x + edge.max.x) / 2.0,
        f64::from(edge.max.y),
    );
    let geometry = minimap_geometry(&snapshot, f64::from(edge.width()) * MAX_WIDTH_RATIO);
    Some((snapshot, geometry, bottom_center))
}

/// One strip of the display in front, as [`assemble_rows`] reads it.
pub(crate) struct StripView {
    pub entity: Entity,
    /// The native Space it is on.
    pub space: WorkspaceId,
    pub virtual_index: u32,
    pub active: bool,
    /// For a native fullscreen window's strip, the strip it came from, and
    /// when it went fullscreen relative to the others.
    pub home: Option<(Entity, u64)>,
    pub columns: Vec<MinimapColumn>,
}

/// The minimap's rows: the workspaces on the Space of the strip in front, or
/// with `workspaces` only that one, numbered as the workspace shortcuts
/// number them. A fullscreen window lives on a Space of its own, so it is
/// shown at the end of the strip it came from, where moving right reaches
/// it; while it is in front, that strip's row is the current one.
pub(crate) fn assemble_rows(mut strips: Vec<StripView>, workspaces: bool) -> Vec<MinimapRow> {
    let Some(front) = strips.iter().find(|strip| strip.active) else {
        return Vec::new();
    };
    let current = front
        .home
        .map(|(home, _)| home)
        .filter(|home| strips.iter().any(|strip| strip.entity == *home))
        .unwrap_or(front.entity);
    let away = current != front.entity;
    let Some(space) = strips
        .iter()
        .find(|strip| strip.entity == current)
        .map(|strip| strip.space)
    else {
        return Vec::new();
    };

    // A fullscreen window whose strip is gone keeps a row of its own.
    let present = strips.iter().map(|strip| strip.entity).collect::<Vec<_>>();
    let mut fullscreen: Vec<(Entity, u64, Vec<MinimapColumn>)> = Vec::new();
    for strip in &mut strips {
        if let Some((home, order)) = strip.home
            && home != strip.entity
            && present.contains(&home)
        {
            fullscreen.push((home, order, std::mem::take(&mut strip.columns)));
        }
    }
    // In the order they went fullscreen, as moving right steps through them.
    fullscreen.sort_by_key(|(_, order, _)| *order);

    let mut numbered = strips
        .into_iter()
        .filter(|strip| {
            strip.space == space
                && (strip.entity == current
                    || strip.home.is_none_or(|(home, _)| !present.contains(&home)))
        })
        .collect::<Vec<_>>();
    numbered.sort_by_key(|strip| strip.virtual_index);

    numbered
        .into_iter()
        .enumerate()
        .filter_map(|(number, mut strip)| {
            let active = strip.entity == current;
            if !active && !workspaces {
                return None;
            }
            // Past the right end of the strip, a screen's width each.
            let mut end = strip
                .columns
                .iter()
                .filter(|column| !column.pinned)
                .map(|column| column.x + column.width)
                .max()
                .unwrap_or(0);
            for column in fullscreen
                .iter()
                .filter(|(home, ..)| *home == strip.entity)
                .flat_map(|(_, _, columns)| columns)
            {
                strip.columns.push(MinimapColumn {
                    x: end,
                    pinned: false,
                    fullscreen: true,
                    ..column.clone()
                });
                end += column.width;
            }
            Some(MinimapRow {
                virtual_index: u32::try_from(number).ok()?,
                active,
                away: active && away,
                columns: strip.columns,
            })
        })
        // Workspaces without windows are left out; the current one stays,
        // so it is clear where the switch landed.
        .filter(|row| row.active || !row.columns.is_empty())
        .collect()
}

/// The columns of `strip`, offset to `strip_x`, with the pinned window at the
/// edge of `viewport` it is pinned to.
fn row_columns(
    strip: &LayoutStrip,
    strip_x: i32,
    viewport: IRect,
    windows: &Query<(&Window, &Bounds)>,
    focused: Option<Entity>,
) -> Vec<MinimapColumn> {
    let frame = |entity| {
        windows
            .get(entity)
            .ok()
            .map(|(_, Bounds(size))| IRect::new(0, 0, size.x, size.y))
    };
    let mut columns = strip
        .column_positions(&frame)
        .filter_map(|(column, x)| {
            let top = column.top()?;
            Some(MinimapColumn {
                pid: windows
                    .get(top)
                    .ok()
                    .and_then(|(window, _)| window.pid().ok()),
                x: strip_x + x,
                width: column.width(&frame)?,
                focused: focused.is_some_and(|entity| column.window_iter().any(|e| e == entity)),
                pinned: false,
                fullscreen: false,
            })
        })
        .collect::<Vec<_>>();
    // The pinned window is no column, but it is on screen: it shows first.
    if let Some(pin) = strip.pinned()
        && let Ok((window, Bounds(size))) = windows.get(pin.entity)
    {
        let pinned = MinimapColumn {
            pid: window.pid().ok(),
            x: viewport.min.x,
            width: size.x,
            focused: focused == Some(pin.entity),
            pinned: true,
            fullscreen: false,
        };
        columns.insert(0, pinned);
    }
    columns
}

// ── AppKit ──────────────────────────────────────────────────────────────

/// What clicking a tile does.
#[derive(Clone, Copy)]
enum TileClick {
    /// Focus the column at this place in the current strip.
    Focus(usize),
    /// Switch to this workspace.
    Workspace(u32),
    /// Nothing: the pinned window, which no column number reaches.
    Nothing,
}

/// A column's slot, in points from the bottom left of the laid-out content.
struct Tile {
    rect: NSRect,
    icon: Option<Retained<NSImage>>,
    focused: bool,
    dimmed: bool,
    kind: TileKind,
    click: TileClick,
}

/// What a tile stands for, which decides how it is drawn.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TileKind {
    /// A column of the strip.
    Column,
    /// The window pinned to an edge, drawn over the marker in orange.
    Pinned,
    /// A window in native fullscreen, badged.
    Fullscreen,
}

/// A workspace's row: its number, at the left.
struct RowLabel {
    rect: NSRect,
    number: Retained<NSAttributedString>,
}

/// One frame of the panel, as the view draws it.
#[derive(Default)]
struct PanelFrame {
    /// The panel itself, in view points; its width is the animated one.
    panel: NSRect,
    /// Where the laid-out content's bottom left sits in the view.
    content_origin: NSPoint,
    /// The marker, in content points, and how strongly it shows.
    marker: Option<NSRect>,
    marker_alpha: f64,
    /// Each column drawn as a tile as wide as it is, the layouts style.
    layouts: bool,
    rows: Vec<RowLabel>,
    tiles: Vec<Tile>,
    /// Where clicks go; `None` when the minimap is not interactive.
    events: Option<EventSender>,
}

struct MinimapViewIvars {
    frame: RefCell<PanelFrame>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "BlinkMinimapView"]
    #[ivars = MinimapViewIvars]
    struct MinimapView;

    impl MinimapView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty_rect: NSRect) {
            let frame = self.ivars().frame.borrow();
            draw_panel(&frame, self.window().map_or(2.0, |window| window.backingScaleFactor()));
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let frame = self.ivars().frame.borrow();
            let Some(events) = &frame.events else {
                return;
            };
            let point = self.convertPoint_fromView(event.locationInWindow(), None);
            let point = NSPoint::new(
                point.x - frame.content_origin.x,
                point.y - frame.content_origin.y,
            );
            let Some(tile) = frame.tiles.iter().find(|tile| contains(tile.rect, point)) else {
                return;
            };
            let operation = match tile.click {
                TileClick::Focus(index) => Operation::Focus(Direction::Nth(index)),
                TileClick::Workspace(virtual_index) => Operation::VirtualNumber(virtual_index),
                TileClick::Nothing => return,
            };
            let command = Command::Window(operation);
            if let Err(err) = events.send(Event::Command { command }) {
                tracing::warn!("minimap click: {err}");
            }
        }
    }
);

fn contains(rect: NSRect, point: NSPoint) -> bool {
    point.x >= rect.origin.x
        && point.x <= rect.origin.x + rect.size.width
        && point.y >= rect.origin.y
        && point.y <= rect.origin.y + rect.size.height
}

fn srgb(red: f64, green: f64, blue: f64, alpha: f64) -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(red, green, blue, alpha)
}

/// An sRGB colour from its `0xRRGGBB` hex.
pub(crate) fn hex(rgb: u32, alpha: f64) -> Retained<NSColor> {
    let channel = |shift: u32| f64::from((rgb >> shift) & 0xFF) / 255.0;
    srgb(channel(16), channel(8), channel(0), alpha)
}

/// The HUD wears point mode's matrix look: a black wash with a green
/// hairline round it and a faint green glow.
pub(crate) const HUD_FILL_ALPHA: f64 = 0.78;
pub(crate) const HUD_EDGE_ALPHA: f64 = 0.4;
/// The panel's glow, cast by its thin edge, so stronger than it looks.
const HUD_GLOW_ALPHA: f64 = 0.6;
/// The HUD's green, bright and dim, as the grid's.
pub(crate) const HUD_GREEN: u32 = MATRIX_GREEN;
pub(crate) const HUD_DIM: u32 = MATRIX_DIM;
/// A card standing for a column, or a workspace on the drop bar: a grey
/// tile on the black wash, so each icon sits on one, and a faint green edge.
pub(crate) const CARD_FILL: u32 = 0x00FF_FFFF;
pub(crate) const CARD_FILL_ALPHA: f64 = 0.15;
pub(crate) const CARD_EDGE_ALPHA: f64 = 0.16;
/// The focused card: a green wash under a bright green border that glows.
pub(crate) const ACCENT_FILL_ALPHA: f64 = 0.08;
pub(crate) const ACCENT_GLOW_ALPHA: f64 = 0.8;
/// Room around a HUD panel for its shadows.
pub(crate) const HUD_SHADOW_MARGIN: f64 = SHADOW_MARGIN;

/// Fills and strokes a rounded rectangle, its `line` wide border kept just
/// inside `rect`.
pub(crate) fn draw_card(rect: NSRect, radius: f64, fill: &NSColor, border: &NSColor, line: f64) {
    let inset = line / 2.0;
    let inner = NSRect::new(
        NSPoint::new(rect.origin.x + inset, rect.origin.y + inset),
        NSSize::new(
            (rect.size.width - line).max(0.0),
            (rect.size.height - line).max(0.0),
        ),
    );
    let radius = (radius - inset)
        .min(inner.size.width / 2.0)
        .min(inner.size.height / 2.0)
        .max(0.0);
    let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(inner, radius, radius);
    fill.setFill();
    path.fill();
    border.setStroke();
    path.setLineWidth(line);
    path.stroke();
}

/// Sets a shadow, `blur` points soft, in `color`: offset `drop` below for a
/// shadow, or centred for a glow. Lasts until the graphics state is restored.
fn set_shadow(color: &NSColor, blur: f64, drop: f64) {
    let shadow = NSShadow::new();
    shadow.setShadowBlurRadius(blur);
    shadow.setShadowOffset(NSSize::new(0.0, -drop));
    shadow.setShadowColor(Some(color));
    shadow.set();
}

/// Draws the HUD's panel: a black wash with a soft shadow and a faint green
/// glow, and a green edge `hairline` wide just inside it.
pub(crate) fn draw_hud_panel(rect: NSRect, radius: f64, hairline: f64) {
    let panel = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect, radius, radius);
    let wash = srgb(0.0, 0.0, 0.0, HUD_FILL_ALPHA);
    NSGraphicsContext::saveGraphicsState_class();
    set_shadow(&srgb(0.0, 0.0, 0.0, 0.35), 18.0, 6.0);
    wash.setFill();
    panel.fill();
    NSGraphicsContext::restoreGraphicsState_class();
    // The edge casts the glow, so the wash is not laid twice.
    NSGraphicsContext::saveGraphicsState_class();
    set_shadow(&hex(HUD_GREEN, HUD_GLOW_ALPHA), 16.0, 0.0);
    draw_card(
        rect,
        radius,
        &srgb(0.0, 0.0, 0.0, 0.0),
        &hex(HUD_GREEN, HUD_EDGE_ALPHA),
        hairline,
    );
    NSGraphicsContext::restoreGraphicsState_class();
}

/// Draws the focused card, or the drop bar's slot under the pointer: a
/// green wash of `fill` under a bright green border that glows.
pub(crate) fn draw_lit_card(rect: NSRect, radius: f64, fill: f64, line: f64, alpha: f64) {
    draw_card(
        rect,
        radius,
        &hex(HUD_GREEN, fill * alpha),
        &srgb(0.0, 0.0, 0.0, 0.0),
        line,
    );
    NSGraphicsContext::saveGraphicsState_class();
    set_shadow(&hex(HUD_GREEN, ACCENT_GLOW_ALPHA * alpha), 10.0, 0.0);
    draw_card(
        rect,
        radius,
        &srgb(0.0, 0.0, 0.0, 0.0),
        &hex(HUD_GREEN, alpha),
        line,
    );
    NSGraphicsContext::restoreGraphicsState_class();
}

/// A HUD label in SF Mono: bright green and glowing when `lit`, otherwise
/// the dim green at `alpha`.
pub(crate) fn hud_label(
    text: &str,
    size: f64,
    lit: bool,
    alpha: f64,
) -> Retained<NSAttributedString> {
    if lit {
        glowing(text, HUD_GREEN, 1.0, size, Some(HUD_GREEN))
    } else {
        glowing(text, HUD_DIM, alpha, size, None)
    }
}

/// Draws the panel, a card per column, the green marker over the focused
/// card, each row's number and the app icons.
fn draw_panel(frame: &PanelFrame, scale: f64) {
    let panel = frame.panel;
    if panel.size.width <= 0.0 {
        return;
    }
    NSGraphicsContext::saveGraphicsState_class();

    let radius = PANEL_RADIUS.min(panel.size.height / 2.0);
    let hairline = 1.0 / scale.max(1.0);
    draw_hud_panel(panel, radius, hairline);

    // Everything inside stays within the panel as its width changes.
    NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(panel, radius, radius).addClip();
    draw_contents(frame, hairline);

    NSGraphicsContext::restoreGraphicsState_class();
}

/// Where a column's card sits in its slot.
fn card_rect(slot: NSRect, layouts: bool) -> NSRect {
    let (inset_x, inset_y) = if layouts {
        (TILE_INSET, MARKER_INSET + 3.0)
    } else {
        (SLOT_INSET, MARKER_INSET)
    };
    NSRect::new(
        NSPoint::new(slot.origin.x + inset_x, slot.origin.y + inset_y),
        NSSize::new(
            (slot.size.width - 2.0 * inset_x).max(1.0),
            (slot.size.height - 2.0 * inset_y).max(1.0),
        ),
    )
}

/// A column's card fill: grey, with the marker cut out of it (see
/// [`draw_contents`]), so the selection reads dark. In the layouts style the
/// focused card is tinted green.
fn card_fill(tile: &Tile, layouts: bool) -> Retained<NSColor> {
    if tile.focused && layouts {
        hex(HUD_GREEN, ACCENT_FILL_ALPHA / 2.0)
    } else {
        hex(CARD_FILL, CARD_FILL_ALPHA)
    }
}

/// Clips drawing to everywhere but `hole`, a card's shape, until the
/// graphics state is restored.
fn clip_out(hole: NSRect, radius: f64) {
    let path = NSBezierPath::bezierPathWithRect(NSRect::new(
        NSPoint::new(-1.0e5, -1.0e5),
        NSSize::new(2.0e5, 2.0e5),
    ));
    path.appendBezierPath(&NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
        hole, radius, radius,
    ));
    path.setWindingRule(NSWindingRule::EvenOdd);
    path.addClip();
}

/// Draws a card for every column but the pinned one, which is drawn over the
/// marker in its own orange. Where the marker is, the cards are cut away and
/// the black wash shows: the dark selection moves with the marker as it
/// glides, rather than jumping ahead of it to the focused column.
fn draw_cards(frame: &PanelFrame, offset: &dyn Fn(NSRect) -> NSRect, radius: f64, hairline: f64) {
    NSGraphicsContext::saveGraphicsState_class();
    if !frame.layouts
        && let Some(marker) = frame.marker
        && frame.marker_alpha > 0.0
    {
        clip_out(offset(marker), CARD_RADIUS);
    }
    for tile in frame
        .tiles
        .iter()
        .filter(|tile| tile.kind != TileKind::Pinned)
    {
        draw_card(
            card_rect(offset(tile.rect), frame.layouts),
            radius,
            &card_fill(tile, frame.layouts),
            &hex(HUD_GREEN, CARD_EDGE_ALPHA),
            hairline,
        );
    }
    NSGraphicsContext::restoreGraphicsState_class();
}

/// Draws what sits inside the panel: the cards, the marker, each row's
/// number and the app icons.
fn draw_contents(frame: &PanelFrame, hairline: f64) {
    let origin = frame.content_origin;
    let offset = |rect: NSRect| {
        NSRect::new(
            NSPoint::new(rect.origin.x + origin.x, rect.origin.y + origin.y),
            rect.size,
        )
    };
    let card_radius = if frame.layouts {
        LAYOUTS_CARD_RADIUS
    } else {
        CARD_RADIUS
    };

    draw_cards(frame, &offset, card_radius, hairline);

    if let Some(marker) = frame.marker
        && frame.marker_alpha > 0.0
    {
        draw_lit_card(
            offset(marker),
            CARD_RADIUS,
            ACCENT_FILL_ALPHA,
            FOCUS_LINE,
            frame.marker_alpha,
        );
    }

    for tile in frame
        .tiles
        .iter()
        .filter(|tile| tile.kind == TileKind::Pinned)
    {
        let rect = card_rect(offset(tile.rect), frame.layouts);
        draw_card(
            rect,
            card_radius,
            &srgb(
                PIN_RED,
                PIN_GREEN,
                PIN_BLUE,
                if tile.focused { 0.18 } else { 0.08 },
            ),
            &srgb(PIN_RED, PIN_GREEN, PIN_BLUE, 1.0),
            if tile.focused { FOCUS_LINE } else { 1.5 },
        );
        draw_pin_lock(rect);
    }

    for tile in frame
        .tiles
        .iter()
        .filter(|tile| tile.kind == TileKind::Fullscreen)
    {
        let rect = card_rect(offset(tile.rect), frame.layouts);
        let alpha = if tile.dimmed { 0.6 } else { 1.0 };
        draw_corner_symbol(rect, FULLSCREEN_SYMBOL, hex(HUD_GREEN, alpha));
    }

    for row in &frame.rows {
        let rect = offset(row.rect);
        let text_size: NSSize = unsafe { msg_send![&row.number, size] };
        let point = NSPoint::new(
            rect.origin.x
                + PANEL_PADDING
                + (LABEL_WIDTH - PANEL_PADDING - text_size.width) / 2.0
                + 2.0,
            rect.origin.y + (rect.size.height - text_size.height) / 2.0,
        );
        let _: () = unsafe { msg_send![&row.number, drawAtPoint: point] };
    }

    for tile in &frame.tiles {
        let Some(icon) = &tile.icon else {
            continue;
        };
        let card = card_rect(offset(tile.rect), frame.layouts);
        let largest = if frame.layouts {
            BOXED_ICON_SIZE
        } else {
            ICON_SIZE
        };
        let size = largest
            .min(card.size.width - 4.0)
            .min(card.size.height - 8.0);
        if size < 8.0 {
            continue;
        }
        let icon_rect = NSRect::new(
            NSPoint::new(
                card.origin.x + (card.size.width - size) / 2.0,
                card.origin.y + (card.size.height - size) / 2.0,
            ),
            NSSize::new(size, size),
        );
        icon.drawInRect_fromRect_operation_fraction(
            icon_rect,
            NSRect::ZERO,
            NSCompositingOperation::SourceOver,
            if tile.dimmed {
                OFF_SCREEN_ICON_ALPHA
            } else {
                1.0
            },
        );
    }
}

/// The largest an icon is drawn on a column's card, the layouts style.
const BOXED_ICON_SIZE: f64 = 26.0;
/// Room left on each side of a card inside its slot, the layouts style,
/// where slots sit edge to edge.
const TILE_INSET: f64 = 1.5;
/// A card's corners in the layouts style, where cards can be narrow.
const LAYOUTS_CARD_RADIUS: f64 = 6.0;

/// A row's workspace number, one-based: glowing green for the current
/// workspace, dim green for the rest.
fn row_label(virtual_index: u32, active: bool) -> Retained<NSAttributedString> {
    hud_label(
        &(virtual_index + 1).to_string(),
        LABEL_FONT_SIZE,
        active,
        0.8,
    )
}

/// The badge on a native fullscreen window's card.
const FULLSCREEN_SYMBOL: &str = "arrow.up.left.and.arrow.down.right";

/// Draws a small orange lock in the top-right corner of `card`, marking the
/// pinned window.
fn draw_pin_lock(card: NSRect) {
    draw_corner_symbol(card, "lock.fill", srgb(PIN_RED, PIN_GREEN, PIN_BLUE, 1.0));
}

/// Draws SF Symbol `name` small, in `color`, in the top-right corner of
/// `card`.
fn draw_corner_symbol(card: NSRect, name: &str, color: Retained<NSColor>) {
    let Some(symbol) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str(name),
        None,
    ) else {
        return;
    };
    let colored = NSImageSymbolConfiguration::configurationWithPaletteColors(
        &NSArray::from_retained_slice(&[color]),
    );
    let Some(lock) = symbol.imageWithSymbolConfiguration(&colored) else {
        return;
    };
    let natural = lock.size();
    if natural.height <= 0.0 {
        return;
    }
    let size = NSSize::new(
        PIN_LOCK_HEIGHT * natural.width / natural.height,
        PIN_LOCK_HEIGHT,
    );
    let inset = 4.0;
    let rect = NSRect::new(
        NSPoint::new(
            card.origin.x + card.size.width - size.width - inset,
            card.origin.y + card.size.height - size.height - inset,
        ),
        size,
    );
    lock.drawInRect_fromRect_operation_fraction(
        rect,
        NSRect::ZERO,
        NSCompositingOperation::SourceOver,
        1.0,
    );
}

impl MinimapView {
    fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(MinimapViewIvars {
            frame: RefCell::new(PanelFrame::default()),
        });
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }
}

/// What the panel is laid out to show.
struct Content {
    /// A new layout, handed to the view on the next frame drawn.
    layout: Option<(Vec<Tile>, Vec<RowLabel>)>,
    width: f64,
    height: f64,
    bottom_center: NSPoint,
    interactive: bool,
    layouts: bool,
}

/// The marker's four edges, each on its own spring.
#[derive(Clone, Copy)]
struct MarkerMotion {
    left: Animated,
    bottom: Animated,
    right: Animated,
    top: Animated,
}

impl MarkerMotion {
    fn at(rect: NSRect) -> Self {
        let edge = |value| Animated::new(value, MARKER_LEAD_SECONDS);
        Self {
            left: edge(rect.origin.x),
            bottom: edge(rect.origin.y),
            right: edge(rect.origin.x + rect.size.width),
            top: edge(rect.origin.y + rect.size.height),
        }
    }

    fn rect(&self) -> NSRect {
        NSRect::new(
            NSPoint::new(self.left.value(), self.bottom.value()),
            NSSize::new(
                (self.right.value() - self.left.value()).max(0.0),
                (self.top.value() - self.bottom.value()).max(0.0),
            ),
        )
    }

    /// Heads for `rect`, the edges facing the way it goes leading and the
    /// others trailing, so it stretches out and catches up.
    fn aim(&mut self, rect: NSRect) {
        let (left, bottom) = (rect.origin.x, rect.origin.y);
        let (right, top) = (left + rect.size.width, bottom + rect.size.height);
        let pair = |low: &mut Animated, high: &mut Animated, to_low: f64, to_high: f64| {
            let forward = to_low + to_high > low.target() + high.target();
            let (lead_low, lead_high) = if forward {
                (MARKER_TRAIL_SECONDS, MARKER_LEAD_SECONDS)
            } else {
                (MARKER_LEAD_SECONDS, MARKER_TRAIL_SECONDS)
            };
            if (to_low - low.target()).abs() > f64::EPSILON
                || (to_high - high.target()).abs() > f64::EPSILON
            {
                low.aim_over(to_low, lead_low);
                high.aim_over(to_high, lead_high);
            }
        };
        pair(&mut self.left, &mut self.right, left, right);
        pair(&mut self.bottom, &mut self.top, bottom, top);
    }

    fn snap(&mut self, rect: NSRect) {
        *self = Self::at(rect);
    }

    fn tick(&mut self, dt: f64) -> bool {
        // Every edge has to step, so no short-circuiting.
        let moved = [
            self.left.tick(dt),
            self.bottom.tick(dt),
            self.right.tick(dt),
            self.top.tick(dt),
        ];
        moved.contains(&true)
    }
}

/// Owns the minimap panel, the app icons it draws, and its motion.
pub struct MinimapManager {
    mtm: MainThreadMarker,
    events: EventSender,
    panel: Option<Retained<NSPanel>>,
    view: Option<Retained<MinimapView>>,
    icons: HashMap<Pid, Option<Retained<NSImage>>>,
    /// What is laid out, so an unchanged frame is not laid out again.
    shown: Option<(MinimapSnapshot, bool)>,
    content: Option<Content>,
    /// How far in the panel is: aimed at 1 to show, 0 to go, over the
    /// glitch that brings it in or takes it out.
    presence: Animated,
    /// The glitch to play once the panel is next drawn.
    pending: Option<Arrival>,
    width: Animated,
    /// Kept across hides, so the next show starts the marker where it was:
    /// on the column, or workspace, you left.
    marker: Option<MarkerMotion>,
    marker_alpha: Animated,
    reduce_motion: bool,
    /// Something changed that has to be drawn even if nothing moves.
    dirty: bool,
}

impl MinimapManager {
    pub fn new(mtm: MainThreadMarker, events: EventSender) -> Self {
        Self {
            mtm,
            events,
            panel: None,
            view: None,
            icons: HashMap::new(),
            shown: None,
            content: None,
            presence: Animated::new(0.0, GLITCH_DURATION),
            pending: None,
            width: Animated::new(0.0, WIDTH_SECONDS),
            marker: None,
            marker_alpha: Animated::new(0.0, ENTER_SECONDS),
            reduce_motion: false,
            dirty: false,
        }
    }

    fn icon(&mut self, pid: Pid) -> Option<Retained<NSImage>> {
        // Kept across shows, since loading an app icon is slow; bounded so
        // apps that come and go cannot grow it without end.
        const MAX_CACHED_ICONS: usize = 64;
        if self.icons.len() >= MAX_CACHED_ICONS && !self.icons.contains_key(&pid) {
            self.icons.clear();
        }
        self.icons
            .entry(pid)
            .or_insert_with(|| {
                NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
                    .and_then(|app| app.icon())
            })
            .clone()
    }

    /// Lays out `snapshot` and aims the panel at it, bringing it in if it is
    /// not up.
    fn show(
        &mut self,
        snapshot: &MinimapSnapshot,
        geometry: &MinimapGeometry,
        bottom_center_abs_cg: NSPoint,
        interactive: bool,
    ) {
        let fresh = self.presence.target() < 1.0 && self.presence.value() <= f64::EPSILON;
        if fresh {
            self.reduce_motion =
                NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion();
        }
        if self.presence.target() < 1.0 {
            if self.reduce_motion {
                self.presence.snap(1.0);
                self.pending = Some(Arrival::Settle);
            } else {
                self.presence.aim_over(1.0, GLITCH_DURATION);
                self.pending = Some(Arrival::In);
            }
            self.dirty = true;
        }

        let key = (snapshot.clone(), interactive);
        if self.shown.as_ref() == Some(&key) {
            return;
        }

        let mut tiles = Vec::new();
        let mut rows = Vec::new();
        for (row, (bottom, slots)) in snapshot.rows.iter().zip(&geometry.rows) {
            let mut next_column = 0;
            for (column, &(x, width)) in row.columns.iter().zip(slots) {
                let click = if column.pinned || column.fullscreen {
                    TileClick::Nothing
                } else if row.active {
                    next_column += 1;
                    TileClick::Focus(next_column - 1)
                } else {
                    TileClick::Workspace(row.virtual_index)
                };
                tiles.push(Tile {
                    rect: NSRect::new(NSPoint::new(x, *bottom), NSSize::new(width, ROW_HEIGHT)),
                    icon: column.pid.and_then(|pid| self.icon(pid)),
                    focused: column.focused && row.active,
                    dimmed: !row.active
                        || (row.away && !column.fullscreen)
                        || !column_on_screen(column, snapshot.viewport),
                    kind: if column.pinned {
                        TileKind::Pinned
                    } else if column.fullscreen {
                        TileKind::Fullscreen
                    } else {
                        TileKind::Column
                    },
                    click,
                });
            }
            rows.push(RowLabel {
                rect: NSRect::new(
                    NSPoint::new(0.0, *bottom),
                    NSSize::new(LABEL_WIDTH, ROW_HEIGHT),
                ),
                number: row_label(row.virtual_index, row.active),
            });
        }

        let marker = marker_rect(snapshot, geometry);
        match (marker, self.marker.as_mut()) {
            (Some(target), Some(motion)) if !self.reduce_motion => motion.aim(target),
            (Some(target), Some(motion)) => motion.snap(target),
            (Some(target), None) => self.marker = Some(MarkerMotion::at(target)),
            (None, _) => (),
        }
        let marker_alpha = if marker.is_some() { 1.0 } else { 0.0 };
        if fresh || self.reduce_motion {
            self.marker_alpha.snap(marker_alpha);
        } else {
            self.marker_alpha.aim_over(marker_alpha, ENTER_SECONDS);
        }
        if fresh || self.reduce_motion {
            self.width.snap(geometry.width);
        } else {
            self.width.aim_over(geometry.width, WIDTH_SECONDS);
        }

        self.content = Some(Content {
            layout: Some((tiles, rows)),
            width: geometry.width,
            height: geometry.height,
            bottom_center: bottom_center_abs_cg,
            interactive,
            layouts: snapshot.layouts,
        });
        self.shown = Some(key);
        self.dirty = true;
    }

    /// Sends the panel out, at once when `now`; otherwise it goes once it
    /// has glitched out (or at once, under Reduce Motion).
    fn hide(&mut self, now: bool) {
        // On its way out it is no target: clicks go to what is underneath.
        if let Some(panel) = &self.panel {
            panel.setIgnoresMouseEvents(true);
        }
        if now && self.presence.value() > 0.0 {
            self.presence.snap(0.0);
            self.dirty = true;
        } else if self.presence.target() > 0.0 {
            if self.reduce_motion {
                self.presence.snap(0.0);
            } else {
                self.presence.aim_over(0.0, GLITCH_DURATION);
                self.pending = Some(Arrival::Out);
            }
            self.dirty = true;
        }
    }

    /// Steps the panel's motion by `dt` seconds and draws it. Returns
    /// whether it is still moving.
    fn tick(&mut self, dt: f64) -> bool {
        // The frame a key press wakes the loop from idle reports the whole
        // sleep as its `dt`, up to half a second: taken whole, it would finish
        // every motion in one step and nothing would be seen to move.
        let dt = dt.min(MAX_STEP_SECONDS);
        let mut moving = self.presence.tick(dt);
        moving |= self.width.tick(dt);
        moving |= self.marker_alpha.tick(dt);
        if let Some(marker) = self.marker.as_mut() {
            moving |= marker.tick(dt);
        }
        // Gone: take the panel down until the next show. Checked before the
        // early return below, since the glitch's last step settles it, and a
        // panel left ordered in, glitched out, still takes clicks.
        if self.presence.target() <= 0.0 && self.presence.value() <= f64::EPSILON {
            self.pending = None;
            if self.content.is_some() || self.dirty {
                if let Some(panel) = &self.panel {
                    panel.orderOut(None::<&AnyObject>);
                }
                self.shown = None;
                self.content = None;
                self.dirty = false;
            }
            return false;
        }
        if !moving && !self.dirty {
            return false;
        }
        self.dirty = false;
        let Some(content) = self.content.as_mut() else {
            return moving;
        };

        let panel_width = self.width.value().max(1.0);
        let size = NSSize::new(
            panel_width.max(content.width) + 2.0 * SHADOW_MARGIN,
            content.height + 2.0 * SHADOW_MARGIN,
        );
        let screen_height = crate::overlay::primary_screen_height(self.mtm);
        let panel_frame = NSRect::new(
            NSPoint::new(
                content.bottom_center.x - size.width / 2.0,
                screen_height - content.bottom_center.y + MINIMAP_BOTTOM_MARGIN - SHADOW_MARGIN,
            ),
            size,
        );
        let panel_rect = NSRect::new(
            NSPoint::new((size.width - panel_width) / 2.0, SHADOW_MARGIN),
            NSSize::new(panel_width, content.height),
        );
        let content_origin = NSPoint::new((size.width - content.width) / 2.0, SHADOW_MARGIN);

        let mtm = self.mtm;
        let view = self
            .view
            .get_or_insert_with(|| MinimapView::new(mtm, NSRect::new(NSPoint::ZERO, size)))
            .clone();
        {
            let mut frame = view.ivars().frame.borrow_mut();
            frame.panel = panel_rect;
            frame.content_origin = content_origin;
            frame.marker = self.marker.as_ref().map(MarkerMotion::rect);
            frame.marker_alpha = self.marker_alpha.value();
            frame.layouts = content.layouts;
            frame.events = content.interactive.then(|| self.events.clone());
            if let Some((tiles, rows)) = content.layout.take() {
                frame.tiles = tiles;
                frame.rows = rows;
            }
        }
        // Clickable only while it is up or coming in, not on its way out.
        let interactive = content.interactive && self.presence.target() > 0.0;

        let panel = self.panel.get_or_insert_with(|| {
            let panel = make_panel(mtm, panel_frame);
            // On native fullscreen Spaces too, where moving right from the
            // strip's last column goes: without it a fullscreen window shows
            // no strip map at all.
            panel.setCollectionBehavior(
                NSWindowCollectionBehavior::Transient
                    | NSWindowCollectionBehavior::IgnoresCycle
                    | NSWindowCollectionBehavior::CanJoinAllSpaces
                    | NSWindowCollectionBehavior::Stationary
                    | NSWindowCollectionBehavior::FullScreenAuxiliary,
            );
            panel
        });
        panel.setIgnoresMouseEvents(!interactive);
        panel.setAlphaValue(1.0);
        if panel.contentView().as_deref() != Some(&**view) {
            panel.setContentView(Some(&view));
        }
        panel.setFrame_display(panel_frame, false);
        view.setFrame(NSRect::new(NSPoint::ZERO, size));
        // A glitch's mask is cut to the size the panel had when it played;
        // grown since (a longer strip, more rows), it would clip the rest.
        crate::glitch::fit_mask(&view);
        view.display();
        panel.orderFront(None::<&AnyObject>);
        match self.pending.take() {
            Some(Arrival::In) => crate::glitch::glitch(&view, false),
            Some(Arrival::Out) => crate::glitch::glitch(&view, true),
            Some(Arrival::Settle) => crate::glitch::settle(&view),
            None => (),
        }
        moving
    }
}

/// How the panel next arrives or leaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arrival {
    /// Glitching in.
    In,
    /// Glitching out.
    Out,
    /// Whole at once, under Reduce Motion.
    Settle,
}

/// A borderless panel that takes clicks without activating blink, so the click
/// that focuses a window does not first pull focus away from the current one.
pub(crate) fn make_panel(mtm: MainThreadMarker, frame: NSRect) -> Retained<NSPanel> {
    let panel: Retained<NSPanel> = unsafe {
        msg_send![
            NSPanel::alloc(mtm),
            initWithContentRect: frame,
            styleMask: NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
            backing: NSBackingStoreType::Buffered,
            defer: false,
        ]
    };
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setHasShadow(false);
    panel.setLevel(NSFloatingWindowLevel + 1);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::Transient
            | NSWindowCollectionBehavior::IgnoresCycle
            | NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::FullScreenNone,
    );
    panel
}

#[cfg(test)]
mod tests {
    use super::{
        LABEL_WIDTH, MARKER_INSET, MinimapColumn, MinimapRow, MinimapSnapshot, ROW_HEIGHT,
        SCREEN_WIDTH, SLOT_INSET, SLOT_WIDTH, StripView, TILE_INSET, TRAILING_PADDING,
        assemble_rows, column_on_screen, marker_rect, minimap_geometry,
    };
    use bevy::ecs::entity::Entity;

    fn column(x: i32, width: i32) -> MinimapColumn {
        MinimapColumn {
            pid: None,
            x,
            width,
            focused: false,
            pinned: false,
            fullscreen: false,
        }
    }

    fn row(virtual_index: u32, active: bool, columns: Vec<MinimapColumn>) -> MinimapRow {
        MinimapRow {
            virtual_index,
            active,
            away: false,
            columns,
        }
    }

    fn snapshot(rows: Vec<MinimapRow>) -> MinimapSnapshot {
        MinimapSnapshot {
            rows,
            viewport: (0, 1000),
            layouts: false,
        }
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn every_column_gets_one_slot_after_the_label() {
        let snapshot = snapshot(vec![row(
            0,
            true,
            vec![column(-1000, 1000), column(0, 500), column(500, 2000)],
        )]);
        let geometry = minimap_geometry(&snapshot, 10_000.0);
        let (bottom, tiles) = &geometry.rows[0];
        assert!(close(*bottom, 0.0));
        for (index, &(x, width)) in tiles.iter().enumerate() {
            assert!(close(width, SLOT_WIDTH));
            assert!(close(
                x,
                LABEL_WIDTH + f64::from(u8::try_from(index).unwrap()) * SLOT_WIDTH
            ));
        }
        assert!(close(
            geometry.width,
            3.0 * SLOT_WIDTH + LABEL_WIDTH + TRAILING_PADDING
        ));
        assert!(
            close(geometry.height, ROW_HEIGHT),
            "one row is the panel's height"
        );
    }

    #[test]
    fn rows_stack_from_the_top_and_the_longest_sets_the_width() {
        let snapshot = snapshot(vec![
            row(0, true, vec![column(0, 500)]),
            row(
                2,
                false,
                vec![column(0, 500), column(500, 500), column(1000, 500)],
            ),
        ]);
        let geometry = minimap_geometry(&snapshot, 10_000.0);
        assert!(close(geometry.height, 2.0 * ROW_HEIGHT));
        // The first row is the top one.
        assert!(close(geometry.rows[0].0, ROW_HEIGHT));
        assert!(close(geometry.rows[1].0, 0.0));
        assert!(close(
            geometry.width,
            3.0 * SLOT_WIDTH + LABEL_WIDTH + TRAILING_PADDING
        ));
    }

    #[test]
    fn long_strips_shrink_to_fit() {
        let snapshot = snapshot(vec![row(
            0,
            true,
            (0..40).map(|i| column(i * 1000, 1000)).collect(),
        )]);
        let geometry = minimap_geometry(&snapshot, 800.0);
        assert!(close(geometry.width, 800.0));
        assert!(geometry.rows[0].1[0].1 < SLOT_WIDTH);
    }

    #[test]
    fn the_marker_sits_concentric_around_the_focused_column() {
        let mut focused = column(500, 500);
        focused.focused = true;
        let snapshot = snapshot(vec![row(0, true, vec![column(0, 500), focused])]);
        let geometry = minimap_geometry(&snapshot, 10_000.0);
        let marker = marker_rect(&snapshot, &geometry).expect("a focused column");
        assert!(close(
            marker.origin.x,
            LABEL_WIDTH + SLOT_WIDTH + SLOT_INSET
        ));
        assert!(close(marker.size.width, SLOT_WIDTH - 2.0 * SLOT_INSET));
        assert!(close(marker.origin.y, MARKER_INSET));
        assert!(close(marker.size.height, ROW_HEIGHT - 2.0 * MARKER_INSET));
        // As far from the panel's end as from its top and bottom.
        let right = marker.origin.x + marker.size.width;
        assert!(close(geometry.width - right, MARKER_INSET));
    }

    #[test]
    fn no_focused_column_means_no_marker() {
        let snapshot = snapshot(vec![row(0, true, vec![column(0, 500)])]);
        let geometry = minimap_geometry(&snapshot, 10_000.0);
        assert!(marker_rect(&snapshot, &geometry).is_none());
    }

    #[test]
    fn a_column_counts_as_on_screen_when_most_of_it_is() {
        let viewport = (0, 1000);
        assert!(column_on_screen(&column(0, 500), viewport));
        assert!(column_on_screen(&column(600, 800), viewport), "half in");
        assert!(
            !column_on_screen(&column(800, 800), viewport),
            "a quarter in"
        );
        assert!(!column_on_screen(&column(-1000, 1000), viewport));
        assert!(!column_on_screen(&column(1000, 500), viewport));
    }

    fn layouts(rows: Vec<MinimapRow>) -> MinimapSnapshot {
        MinimapSnapshot {
            layouts: true,
            ..snapshot(rows)
        }
    }

    #[test]
    fn layouts_draw_each_column_as_wide_as_it_is() {
        let snapshot = layouts(vec![row(0, true, vec![column(0, 500), column(500, 1000)])]);
        let geometry = minimap_geometry(&snapshot, 10_000.0);
        let tiles = &geometry.rows[0].1;
        assert!(close(tiles[0].0, LABEL_WIDTH));
        assert!(close(tiles[0].1, SCREEN_WIDTH / 2.0));
        assert!(close(tiles[1].0, LABEL_WIDTH + SCREEN_WIDTH / 2.0));
        assert!(close(tiles[1].1, SCREEN_WIDTH));
    }

    #[test]
    fn layouts_frame_the_part_of_the_strip_on_screen() {
        // Three half-screen columns, scrolled a quarter screen in.
        let mut snapshot = layouts(vec![row(
            0,
            true,
            vec![column(0, 500), column(500, 500), column(1000, 500)],
        )]);
        snapshot.viewport = (250, 1250);
        let geometry = minimap_geometry(&snapshot, 10_000.0);
        let marker = marker_rect(&snapshot, &geometry).expect("a viewport");
        let half = SCREEN_WIDTH / 2.0;
        assert!(close(marker.origin.x, LABEL_WIDTH + half / 2.0));
        assert!(close(marker.size.width, SCREEN_WIDTH));
    }

    #[test]
    fn layouts_clamp_the_frame_to_the_strip() {
        let snapshot = layouts(vec![row(0, true, vec![column(200, 300)])]);
        let geometry = minimap_geometry(&snapshot, 10_000.0);
        let marker = marker_rect(&snapshot, &geometry).expect("a viewport");
        let (x, width) = geometry.rows[0].1[0];
        assert!(close(marker.origin.x, x));
        assert!(close(marker.size.width, width));
    }

    #[test]
    fn only_a_different_workspace_counts_as_a_switch() {
        use crate::ecs::workspace_switched;
        let mut seen = None;
        // At launch: only noted.
        assert!(!workspace_switched([1].into_iter(), &mut seen));
        // Session restore rebuilding the same workspace.
        assert!(!workspace_switched([1].into_iter(), &mut seen));
        // Down to workspace 2, and back.
        assert!(workspace_switched([2].into_iter(), &mut seen));
        assert!(workspace_switched([1].into_iter(), &mut seen));
        // A second display's workspace marked alongside.
        assert!(workspace_switched([1, 7].into_iter(), &mut seen));
        assert!(!workspace_switched([7, 1].into_iter(), &mut seen));
    }

    #[test]
    fn a_pinned_window_is_always_on_screen() {
        let mut pinned = column(-5000, 500);
        pinned.pinned = true;
        assert!(column_on_screen(&pinned, (0, 1000)));
    }

    const SPACE: u64 = 2;
    const FULLSCREEN_SPACE: u64 = 9;

    fn strip(id: u32, virtual_index: u32, columns: Vec<MinimapColumn>) -> StripView {
        StripView {
            entity: Entity::from_raw_u32(id).expect("an entity"),
            space: SPACE,
            virtual_index,
            active: false,
            home: None,
            columns,
        }
    }

    /// Strip `id`'s window gone native fullscreen, on a Space of its own.
    fn fullscreen_of(home: u32, focused: bool) -> StripView {
        fullscreen_nth(home, 0, focused)
    }

    /// Strip `home`'s `order`th window to go native fullscreen.
    fn fullscreen_nth(home: u32, order: u64, focused: bool) -> StripView {
        let mut window = column(0, 1000);
        window.focused = focused;
        StripView {
            entity: Entity::from_raw_u32(100 + 10 * home + u32::try_from(order).unwrap())
                .expect("an entity"),
            space: FULLSCREEN_SPACE + u64::from(home) * 10 + order,
            virtual_index: 0,
            active: focused,
            home: Entity::from_raw_u32(home).map(|home| (home, order)),
            columns: vec![window],
        }
    }

    /// A row as its number, whether it is current and away, and each
    /// column's x and whether it is fullscreen.
    type Shape = (u32, bool, bool, Vec<(i32, bool)>);

    fn shape(rows: &[MinimapRow]) -> Vec<Shape> {
        rows.iter()
            .map(|row| {
                let columns = row
                    .columns
                    .iter()
                    .map(|column| (column.x, column.fullscreen))
                    .collect();
                (row.virtual_index, row.active, row.away, columns)
            })
            .collect()
    }

    #[test]
    fn a_fullscreen_window_shows_past_the_end_of_its_strip() {
        let mut home = strip(1, 0, vec![column(0, 600), column(600, 400)]);
        home.active = true;
        let other = strip(2, 1, vec![column(0, 500)]);
        let strips = vec![home, other, fullscreen_of(1, false)];

        let rows = assemble_rows(strips, true);

        assert_eq!(
            shape(&rows),
            vec![
                (0, true, false, vec![(0, false), (600, false), (1000, true)]),
                (1, false, false, vec![(0, false)]),
            ],
            "after the last column, and no row of its own"
        );
    }

    #[test]
    fn with_a_fullscreen_window_in_front_its_strip_is_the_current_row() {
        let home = strip(1, 3, vec![column(0, 1000)]);
        let first = strip(2, 0, vec![column(0, 500)]);
        let strips = vec![home, first, fullscreen_of(1, true)];

        let rows = assemble_rows(strips, false);

        assert_eq!(
            shape(&rows),
            vec![(1, true, true, vec![(0, false), (1000, true)])],
            "numbered among its own Space's workspaces"
        );
        assert!(rows[0].columns[1].focused);
    }

    #[test]
    fn a_fullscreen_window_whose_strip_is_gone_keeps_a_row() {
        let rows = assemble_rows(vec![fullscreen_of(1, true)], false);

        assert_eq!(shape(&rows), vec![(0, true, false, vec![(0, false)])]);
    }

    #[test]
    fn a_fullscreen_card_is_on_screen_and_marked_only_in_front() {
        let mut window = column(1000, 1000);
        window.fullscreen = true;
        assert!(!column_on_screen(&window, (0, 1000)));
        assert!(!column_on_screen(&window, (1000, 2000)), "not by position");
        window.focused = true;
        assert!(column_on_screen(&window, (0, 1000)));

        let mut snapshot = snapshot(vec![row(0, true, vec![column(0, 1000), window])]);
        snapshot.layouts = true;
        let geometry = minimap_geometry(&snapshot, 10_000.0);
        let marker = marker_rect(&snapshot, &geometry).expect("a marker");
        let (slot_x, _) = geometry.rows[0].1[1];
        assert!(close(marker.origin.x, slot_x + TILE_INSET));
    }

    #[test]
    fn fullscreen_windows_line_up_in_the_order_they_went_fullscreen() {
        let mut home = strip(1, 0, vec![column(0, 1000)]);
        home.active = true;
        let mut second = fullscreen_nth(1, 1, false);
        second.columns[0].width = 700;
        // Listed out of order, as a query may give them.
        let strips = vec![second, home, fullscreen_nth(1, 0, false)];

        let rows = assemble_rows(strips, false);

        assert_eq!(
            shape(&rows),
            vec![(0, true, false, vec![(0, false), (1000, true), (2000, true)])]
        );
        assert_eq!(rows[0].columns[2].width, 700, "the later one last");
    }
}

use bevy::app::{App, Plugin, Update};
use bevy::ecs::change_detection::{DetectChanges, DetectChangesMut, Ref};
use bevy::ecs::component::Component;
use bevy::ecs::entity::{Entity, EntityHashMap, EntityHashSet};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::query::{Added, Changed, Has, Or, With, Without};
use bevy::ecs::schedule::IntoScheduleConfigs as _;
use bevy::ecs::schedule::common_conditions::{not, resource_exists};
use bevy::ecs::system::{Commands, ParamSet, Populated, Query, Res};
use bevy::math::IRect;
use std::collections::VecDeque;
use stdext::function_name;
use tracing::{Level, instrument, trace};

use crate::config::Config;
use crate::ecs::autofill::WidthIntent;
use crate::ecs::columns::ColumnChoices;
use crate::ecs::params::Windows;
use crate::ecs::workspace::{PreviousStripPosition, SnapStripMarker};
use crate::ecs::{
    ActiveWorkspaceMarker, Bounds, DockPosition, EnsureVisibleMarker, FocusedMarker, Initializing,
    LayoutPosition, ManualStripOffset, PinnedWidth, Position, RepositionMarker,
    ReshuffleAroundMarker, ResizeMarker, Scrolling, SpawnCommandsExt, StripPinBasis,
};
use crate::errors::{Error, Result};
use crate::manager::{Display, Origin, Size, Window};
use crate::platform::WorkspaceId;
use crate::util::round_px;

/// The floor every window in a column is packed against. Heights that would
/// starve a sibling below it make [`binpack_heights`] fall back to averaging.
pub(crate) const MIN_WINDOW_HEIGHT: i32 = 200;

pub struct LayoutEventsPlugin;

/// How much of a hidden virtual workspace stays on its own display. Hiding a
/// workspace parks its strip this many pixels inside the display's bottom-right
/// corner, which keeps a small sliver on screen: macOS reassigns a window whose
/// frame has left the display entirely to whichever display it landed on.
pub(crate) const PARKED_STRIP_SLIVER: i32 = 10;

/// A strip, its entity, origin, display, whether it's the active one, any
/// in-flight target offset, and whether it carries a saved position waiting to
/// be restored by [`crate::ecs::workspace::show_active_workspace`].
/// Shared by [`reshuffle_layout_strip`] and [`ensure_visible_in_strip`].
type StripPlacements<'w, 's> = Query<
    'w,
    's,
    (
        &'static LayoutStrip,
        Entity,
        &'static Position,
        &'static ChildOf,
        Option<Ref<'static, ActiveWorkspaceMarker>>,
        Option<&'static RepositionMarker>,
        Has<PreviousStripPosition>,
    ),
>;

/// Displays paired with the Dock's current edge, which is what turns a display's
/// raw bounds into the usable viewport.
type DisplayViewports<'w, 's> = Query<'w, 's, (&'static Display, Option<&'static DockPosition>)>;

/// A strip, its entity, its own scroll position (and any in-flight target),
/// whether it's mid-swipe, and its parent display. Used by
/// [`position_layout_windows`] to build each window's [`StripWindowContext`].
type StripsForWindowPositioning<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static LayoutStrip,
        &'static Position,
        Option<&'static RepositionMarker>,
        Has<Scrolling>,
        &'static ChildOf,
    ),
    With<LayoutStrip>,
>;

/// Windows whose size or target size changed this tick — the strip holding them
/// has to re-run its layout.
type ResizedWindows<'w, 's> =
    Populated<'w, 's, Entity, (Or<(Changed<Bounds>, Changed<ResizeMarker>)>, With<Window>)>;

/// Window frames as the layout writes them: the current origin, the size and
/// slot the layout pass is free to overwrite, and any in-flight resize target.
type WindowFrames<'w, 's> = Query<
    'w,
    's,
    (
        &'static Position,
        &'static mut Bounds,
        &'static mut LayoutPosition,
        Option<&'static ResizeMarker>,
    ),
    (Without<LayoutStrip>, With<Window>),
>;

/// Windows the layout just assigned a new slot to, with the frame fields that
/// slot has to be translated into.
type RepositionedWindows<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static Window,
        &'static LayoutPosition,
        &'static mut Position,
        &'static mut Bounds,
        Option<&'static ResizeMarker>,
        Has<StripRide>,
    ),
    (Changed<LayoutPosition>, With<Window>, Without<LayoutStrip>),
>;

/// Strips whose position or target offset changed this tick.
type MovedStrips<'w, 's> =
    Populated<'w, 's, &'static LayoutStrip, Or<(Changed<Position>, Changed<RepositionMarker>)>>;

/// Windows marked for strip reshuffling, paired with their layout slot.
type ReshuffleMarkers<'w, 's> =
    Query<'w, 's, (Entity, &'static LayoutPosition), With<ReshuffleAroundMarker>>;

/// Clamp a window origin to the range where it still touches both viewport
/// edges. For an oversized window this range is reversed: from right-aligned
/// to left-aligned, which lets the strip pan across the hidden content.
pub(crate) fn clamp_origin_to_viewport(origin: Origin, size: Size, viewport: IRect) -> Origin {
    let far_edge = viewport.max - size;
    let minimum = viewport.min.min(far_edge);
    let maximum = viewport.min.max(far_edge);
    origin.clamp(minimum, maximum)
}

/// How far a stored width may drift before a [`ManualStripOffset`] counts as
/// stale. `window_resized_update_frame` writes back the OS geometry, which can
/// land a pixel or two off the size the layout asked for.
const SIGNATURE_WIDTH_TOLERANCE: i32 = 2;

/// Fingerprints the shape of a strip for [`ManualStripOffset`]: the ordered
/// column tops with the widths they are heading for.
///
/// Column tops only, so promoting a tab or a stacked window to the front of its
/// column — which happens on every focus event — is not a layout change. Widths
/// from `moving_frame`, so a resize counts once it is requested rather than
/// once per animation frame. Neither depends on the strip's offset, which is
/// the point: scrolling must not invalidate a deliberate placement.
pub(crate) fn strip_signature(strip: &LayoutStrip, windows: &Windows) -> Vec<(Entity, i32)> {
    strip
        .all_columns()
        .into_iter()
        .filter_map(|entity| {
            windows
                .moving_frame(entity)
                .map(|frame| (entity, frame.width()))
        })
        .collect()
}

fn signature_matches(current: &[(Entity, i32)], stored: &[(Entity, i32)]) -> bool {
    current.len() == stored.len()
        && current.iter().zip(stored).all(|(now, before)| {
            now.0 == before.0 && (now.1 - before.1).abs() <= SIGNATURE_WIDTH_TOLERANCE
        })
}

/// The strip offset that shows all of a window sitting at `layout` within the
/// strip, starting from `origin` and moving no further than the window's
/// shortfall past a viewport edge. Returns `origin` unchanged when the window
/// already fits.
pub(crate) fn origin_exposing(
    layout: Origin,
    size: Size,
    origin: Origin,
    viewport: IRect,
) -> Origin {
    clamp_origin_to_viewport(layout + origin, size, viewport) - layout
}

impl Plugin for LayoutEventsPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(
            Update,
            (
                // Wait for finish_setup before tiling: until then every window
                // sits in the active strip regardless of its real display.
                (
                    sync_pinned_viewport.run_if(pinned_viewport_may_change),
                    layout_sizes_changed,
                    layout_strip_changed,
                    reshuffle_layout_strip,
                    ensure_visible_in_strip,
                    flush_strip_edges.run_if(fitting_inputs_changed),
                    clear_pin_edge.run_if(pin_edge_inputs_changed),
                    position_layout_strips,
                    position_layout_windows,
                )
                    .chain()
                    .in_set(super::UpdateSet::Layout)
                    .run_if(not(resource_exists::<Initializing>)),
            ),
        );
    }
}

/// Strips whose pin, or whose turn on screen, may have changed.
type PinChangedStrips<'w, 's> =
    Query<'w, 's, (), Or<(Changed<LayoutStrip>, Added<ActiveWorkspaceMarker>)>>;

/// Every strip, with what [`sync_pinned_viewport`] needs to place it.
type PinSyncStrips<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static LayoutStrip,
        &'static Position,
        Option<&'static RepositionMarker>,
        &'static ChildOf,
        Has<ActiveWorkspaceMarker>,
        Option<&'static StripPinBasis>,
    ),
>;

fn pinned_viewport_may_change(
    strips: PinChangedStrips,
    displays: Query<(), Changed<Display>>,
    choices: Res<ColumnChoices>,
    config: Res<Config>,
) -> bool {
    !strips.is_empty() || !displays.is_empty() || choices.is_changed() || config.is_changed()
}

/// Keeps each display's reserved pin slice in step with its active strip: a
/// pinned window gets one of the workspace's columns at its edge (half the
/// display with 2 columns, a third with 3), and the
/// strip's viewport shrinks by as much. When the slice changes, columns too
/// wide for the new viewport are narrowed (and remembered, so unpinning gives
/// their width back) and the strip is re-clamped into place.
///
/// Strip origins are relative to wherever the viewport started when they were
/// placed, which a left slice moves. [`StripPinBasis`] records that for every
/// strip, so a strip is shifted by exactly the difference once it is active
/// under its own slice — whether its pin changed, or it was laid out while
/// hidden behind another strip's pin.
#[allow(clippy::too_many_arguments)]
#[instrument(level = Level::DEBUG, skip_all)]
fn sync_pinned_viewport(
    strips: PinSyncStrips,
    mut displays: Query<(&mut Display, Option<&DockPosition>)>,
    pinned_widths: Query<(Entity, &PinnedWidth)>,
    windows: Windows,
    choices: Res<ColumnChoices>,
    config: Res<Config>,
    mut commands: Commands,
) {
    // With no pin beside it any more, a window takes its width back.
    for (entity, pinned_width) in &pinned_widths {
        let strip = strips.iter().find(|(_, strip, ..)| strip.contains(entity));
        if strip.is_some_and(|(_, strip, ..)| strip.pinned().is_some()) {
            continue;
        }
        let edge_width = strip
            .and_then(|(.., child_of, _, _)| displays.get(child_of.parent()).ok())
            .map(|(display, dock)| display.edge_bounds(dock, &config).width());
        if let Some(size) = windows.size(entity) {
            let width = edge_width.map_or(pinned_width.wanted, |edge_width| {
                pinned_width.wanted.min(edge_width)
            });
            commands.resize_entity(entity, size.with_x(width));
        }
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<PinnedWidth>();
        }
    }

    // Hidden strips are laid out against the slice the display reserves for
    // its active strip, before that slice is updated below.
    for (strip_entity, _, _, _, child_of, active, basis) in &strips {
        if !active
            && basis.is_none()
            && let Ok((display, _)) = displays.get(child_of.parent())
            && let Ok(mut entity_commands) = commands.get_entity(strip_entity)
        {
            entity_commands.try_insert(StripPinBasis(display.pin_inset().unwrap_or(0)));
        }
    }

    for (strip_entity, strip, position, reposition, child_of, active, basis) in &strips {
        if !active {
            continue;
        }
        let Ok((mut display, dock)) = displays.get_mut(child_of.parent()) else {
            continue;
        };
        let edge = display.edge_bounds(dock, &config);
        let columns = choices.count(strip, &display.screen(), &config);
        let pin_width = round_px(f64::from(edge.width()) / f64::from(columns.max(1)));
        let wanted = strip.pinned().map(|_| pin_width);
        let basis = basis.map_or_else(|| display.pin_inset().unwrap_or(0), |basis| basis.0);

        if let Some(pin) = strip.pinned()
            && let Some(size) = windows.size(pin.entity)
            && size.x != pin_width
        {
            commands.resize_entity(pin.entity, size.with_x(pin_width));
        }

        let shift = wanted.unwrap_or(0) - basis;
        if shift != 0 {
            let target = reposition.map_or(position.0, |target| target.0);
            commands.reposition_entity(strip_entity, target + Origin::new(shift, 0));
            if let Ok(mut entity_commands) = commands.get_entity(strip_entity) {
                entity_commands.try_insert(StripPinBasis(wanted.unwrap_or(0)));
            }
        }

        if display.pin_inset() == wanted {
            continue;
        }
        display.set_pin_inset(wanted);
        let viewport_width = display.actual_display_bounds(dock, &config).width();

        for entity in strip.all_windows() {
            if strip.is_pinned(entity) {
                continue;
            }
            let Some(size) = windows.size(entity) else {
                continue;
            };
            if size.x > viewport_width {
                commands.resize_entity(entity, size.with_x(viewport_width));
                if !pinned_widths.contains(entity)
                    && let Ok(mut entity_commands) = commands.get_entity(entity)
                {
                    entity_commands.try_insert(PinnedWidth {
                        wanted: size.x,
                        giving_way: false,
                    });
                }
            }
        }

        let anchor = windows
            .focused()
            .map(|(_, entity)| entity)
            .filter(|entity| strip.contains(*entity) && !strip.is_pinned(*entity))
            .or_else(|| strip.all_columns().first().copied());
        if let Some(anchor) = anchor {
            commands.reshuffle_around(anchor);
        }
    }
}

/// Represents an item within a stack, which can either be a single window or a group of tabs.
#[derive(Clone, Debug, PartialEq)]
pub enum StackItem {
    /// A single window within the stack.
    Single(Entity),
    /// A group of tabs within the stack.
    Tabs(Vec<Entity>),
}

impl StackItem {
    /// Returns the top window entity in the item.
    pub fn top(&self) -> Option<Entity> {
        match self {
            StackItem::Single(id) => Some(*id),
            StackItem::Tabs(tabs) => tabs.first().copied(),
        }
    }

    /// Returns true if the item contains the specified entity.
    pub fn contains(&self, entity: Entity) -> bool {
        match self {
            StackItem::Single(id) => *id == entity,
            StackItem::Tabs(tabs) => tabs.contains(&entity),
        }
    }

    /// Returns an iterator over all window entities in this stack item.
    pub fn window_iter(&self) -> StackItemIter<'_> {
        match self {
            StackItem::Single(entity) => StackItemIter::Single(std::iter::once(*entity)),
            StackItem::Tabs(tabs) => StackItemIter::Tabs(tabs.iter().copied()),
        }
    }
}

pub enum StackItemIter<'a> {
    Single(std::iter::Once<Entity>),
    Tabs(std::iter::Copied<std::slice::Iter<'a, Entity>>),
}

impl Iterator for StackItemIter<'_> {
    type Item = Entity;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            StackItemIter::Single(iter) => iter.next(),
            StackItemIter::Tabs(iter) => iter.next(),
        }
    }
}

impl DoubleEndedIterator for StackItemIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            StackItemIter::Single(iter) => iter.next_back(),
            StackItemIter::Tabs(iter) => iter.next_back(),
        }
    }
}

/// Represents a single panel within a `LayoutStrip`, which can either hold a single window, a stack of items, or a group of tabs.
#[derive(Clone, Debug)]
pub enum Column {
    /// A panel containing a single window, identified by its `Entity`.
    Single(Entity),
    /// A panel containing a stack of items (windows or tabs), ordered from top to bottom.
    Stack(Vec<StackItem>),
    /// A panel containing a group of native tabs.
    Tabs(Vec<Entity>),
    Fullscren(Entity),
}

impl Column {
    /// Returns the top window entity in the panel.
    /// For a `Single` panel, it's the contained window.
    /// For a `Stack` or `Tabs`, it's the first window in the vector.
    pub fn top(&self) -> Option<Entity> {
        match self {
            Column::Single(id) | Column::Fullscren(id) => Some(*id),
            Column::Stack(stack) => stack.first().and_then(StackItem::top),
            Column::Tabs(tabs) => tabs.first().copied(),
        }
    }

    /// Returns an iterator over all window entities in this column
    pub fn window_iter(&self) -> ColumnWindowIter<'_> {
        match self {
            Column::Single(entity) | Column::Fullscren(entity) => {
                ColumnWindowIter::Single(std::iter::once(*entity))
            }
            Column::Tabs(tabs) => ColumnWindowIter::Tabs(tabs.iter().copied()),
            Column::Stack(items) => {
                ColumnWindowIter::Stack(items.iter().flat_map(StackItem::window_iter))
            }
        }
    }

    pub fn width<W>(&self, get_window_frame: &W) -> Option<i32>
    where
        W: Fn(Entity) -> Option<IRect>,
    {
        self.window_iter()
            .filter_map(get_window_frame)
            .map(|frame| frame.width())
            .max()
    }

    /// Returns the entity at the given index, or the last entity if the index exceeds the size.
    pub fn at_or_last(&self, index: usize) -> Option<Entity> {
        match self {
            Column::Single(id) | Column::Fullscren(id) => Some(*id),
            Column::Stack(stack) => stack
                .get(index)
                .or_else(|| stack.last())
                .and_then(StackItem::top),
            Column::Tabs(tabs) => tabs.first().copied(),
        }
    }

    /// Returns the position of an entity within this column (0 for Single/Tabs, index for Stack).
    pub fn position_of(&self, entity: Entity) -> Option<usize> {
        match self {
            Column::Single(id) | Column::Fullscren(id) => (*id == entity).then_some(0),
            Column::Stack(stack) => stack.iter().position(|item| item.contains(entity)),
            Column::Tabs(tabs) => tabs.contains(&entity).then_some(0),
        }
    }

    /// Moves the specified entity to the front of stack-local ordering.
    /// Native tab ordering is stable; the focused tab is tracked by `FocusedMarker`.
    pub fn move_to_front(&mut self, entity: Entity) {
        match self {
            Column::Single(_) | Column::Fullscren(_) => {}
            Column::Stack(stack) => {
                if let Some(StackItem::Tabs(tabs)) =
                    stack.iter_mut().find(|item| item.contains(entity))
                    && let Some(pos) = tabs.iter().position(|&e| e == entity)
                {
                    tabs.swap(0, pos);
                }
            }
            Column::Tabs(tabs) => {
                if let Some(pos) = tabs.iter().position(|&e| e == entity) {
                    tabs.swap(0, pos);
                }
            }
        }
    }
}

pub enum ColumnWindowIter<'a> {
    Single(std::iter::Once<Entity>),
    Tabs(std::iter::Copied<std::slice::Iter<'a, Entity>>),
    Stack(
        std::iter::FlatMap<
            std::slice::Iter<'a, StackItem>,
            StackItemIter<'a>,
            fn(&'a StackItem) -> StackItemIter<'a>,
        >,
    ),
}

impl Iterator for ColumnWindowIter<'_> {
    type Item = Entity;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Single(iter) => iter.next(),
            Self::Tabs(iter) => iter.next(),
            Self::Stack(iter) => iter.next(),
        }
    }
}

/// `LayoutStrip` manages a horizontal strip of `Panel`s, where each panel can contain a single window or a stack of windows.
/// It provides methods for manipulating the arrangement and access to windows within the pane.
#[derive(Component, Debug, Default)]
pub struct LayoutStrip {
    id: WorkspaceId,
    pub virtual_index: u32,
    columns: VecDeque<Column>,
    /// Entities belonging to a `Column::Stack` currently displayed as tabs (one visible, sharing
    /// the full column rect) instead of split heights. Membership, not a `Column` variant — a Stack
    /// is "tabbed" iff any of its member entities is in this set; the invariant that either all or
    /// none of one Stack's members are present is maintained by `toggle_tabbed_display` and by the
    /// cleanup in `remove_column`/ `unstack`/`stack`. This is deliberately independent of
    /// `Column::Tabs`/`StackItem::Tabs` (native-OS-tab detection, see `tabbed`/`tab_group` below)
    /// and of `LayoutStrip::tabbed()`, which callers like
    /// `apply_window_positions`/`give_away_focus` already key off for that unrelated feature.
    tabbed_stacks: EntityHashSet,
    /// A window held at one edge of the viewport while the columns scroll past
    /// it. It stays a member of the strip (so it hides and shows with its
    /// workspace) but owns no column, so column operations never move it.
    pinned: Option<Pin>,
}

/// The window pinned to the left edge of a [`LayoutStrip`], and where it came
/// from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pin {
    pub entity: Entity,
    /// The column index it left, so unpinning puts it back there.
    pub index: usize,
}

impl LayoutStrip {
    pub fn new(id: WorkspaceId, virtual_index: u32) -> Self {
        Self {
            id,
            virtual_index,
            columns: VecDeque::new(),
            tabbed_stacks: EntityHashSet::default(),
            pinned: None,
        }
    }

    pub fn fullscreen(id: WorkspaceId, entity: Entity) -> Self {
        let mut columns = VecDeque::new();
        columns.push_back(Column::Fullscren(entity));
        Self {
            id,
            virtual_index: 0,
            columns,
            tabbed_stacks: EntityHashSet::default(),
            pinned: None,
        }
    }

    /// Finds the index of a window within the pane.
    /// If the window is part of a stack, it returns the index of the panel containing the stack.
    ///
    /// # Arguments
    ///
    /// * `entity` - Entity of the window to find.
    ///
    /// # Returns
    ///
    /// `Ok(usize)` with the index if found, otherwise `Err(Error)`.
    pub fn index_of(&self, entity: Entity) -> Result<usize> {
        self.columns
            .iter()
            .position(|column| match column {
                Column::Single(id) | Column::Fullscren(id) => *id == entity,
                Column::Stack(stack) => stack.iter().any(|item| item.contains(entity)),
                Column::Tabs(stack) => stack.contains(&entity),
            })
            .ok_or(Error::NotFound(format!(
                "{}: can not find window {entity} in the current pane.",
                function_name!()
            )))
    }

    /// Returns `true` if the strip contains the given entity, pinned or not.
    pub fn contains(&self, entity: Entity) -> bool {
        self.is_pinned(entity)
            || self.columns.iter().any(|column| match column {
                Column::Single(id) | Column::Fullscren(id) => *id == entity,
                Column::Stack(stack) => stack.iter().any(|item| item.contains(entity)),
                Column::Tabs(stack) => stack.contains(&entity),
            })
    }

    /// The window pinned to an edge, if any.
    pub fn pinned(&self) -> Option<Pin> {
        self.pinned
    }

    pub fn is_pinned(&self, entity: Entity) -> bool {
        self.pinned.is_some_and(|pin| pin.entity == entity)
    }

    /// Pins `entity` to the left edge, taking it out of its column. A different
    /// window replaces the current pin, which goes back to its column first. A
    /// window in a stack leaves the stack.
    pub fn pin(&mut self, entity: Entity) -> Result<()> {
        if self.is_pinned(entity) {
            return Ok(());
        }
        let index = self.index_of(entity)?;
        if matches!(self.columns.get(index), Some(Column::Fullscren(_))) {
            return Ok(());
        }
        // Return the old pin first: it can land left of `entity` and shift it.
        self.unpin();
        let index = self.index_of(entity)?;
        self.remove(entity);
        self.pinned = Some(Pin { entity, index });
        Ok(())
    }

    /// Returns the pinned window to the column it came from.
    pub fn unpin(&mut self) -> Option<Entity> {
        let pin = self.pinned.take()?;
        self.insert_at(pin.index, pin.entity);
        Some(pin.entity)
    }

    /// Inserts a window ID into the pane at a specified position.
    /// The new window will be placed as a `Single` panel.
    ///
    /// # Arguments
    ///
    /// * `after` - The index at which to insert the window. If `after` is greater than or equal to the entity length,
    ///   the window is appended to the end.
    /// * `entity` - Entity of the window to insert.
    pub fn insert_at(&mut self, index: usize, entity: Entity) {
        if index >= self.len() {
            self.columns.push_back(Column::Single(entity));
        } else {
            self.columns.insert(index, Column::Single(entity));
        }
    }

    /// Appends a window ID as a `Single` panel to the end of the pane.
    ///
    /// # Arguments
    ///
    /// * `entity` - Entity of the window to append.
    pub fn append(&mut self, entity: Entity) {
        if self.contains(entity) {
            return;
        }
        self.columns.push_back(Column::Single(entity));
    }

    pub(crate) fn append_strip(&mut self, other: &mut Self) {
        self.columns.append(&mut other.columns);
        self.tabbed_stacks.extend(other.tabbed_stacks.drain());
    }

    /// Extracts all windows in `moved` from `self` and appends them to `target`,
    /// preserving column, stack, and tab structure for any column whose members
    /// all move together.
    pub(crate) fn extract_windows_into(&mut self, moved: &EntityHashSet, target: &mut Self) {
        let mut index = 0;
        while index < self.columns.len() {
            let all_moving = self.columns[index]
                .window_iter()
                .all(|entity| moved.contains(&entity));
            if all_moving {
                if let Some(column) = self.columns.remove(index) {
                    for entity in column.window_iter() {
                        if self.tabbed_stacks.remove(&entity) {
                            target.tabbed_stacks.insert(entity);
                        }
                    }
                    target.columns.push_back(column);
                }
                continue;
            }

            let moving_in_col = self.columns[index]
                .window_iter()
                .filter(|entity| moved.contains(entity))
                .collect::<Vec<_>>();
            if moving_in_col.is_empty() {
                index += 1;
                continue;
            }

            for entity in moving_in_col {
                if !self.contains(entity) {
                    continue;
                }
                let group = self
                    .tab_group(entity)
                    .unwrap_or_else(|| vec![entity])
                    .into_iter()
                    .filter(|member| moved.contains(member))
                    .collect::<Vec<_>>();
                for member in &group {
                    self.remove(*member);
                }
                target.append_tab_group(&group);
            }
            index += 1;
        }
    }

    pub fn append_tab_group(&mut self, entities: &[Entity]) {
        let group = dedup_entities(entities);
        if group.is_empty() {
            return;
        }

        // Re-grouping existing members keeps them at their lowest current index;
        // a foreign group lands at the end.
        let index = group
            .iter()
            .filter_map(|entity| self.index_of(*entity).ok())
            .min()
            .unwrap_or(self.len());

        self.insert_tab_group_at(index, &group);
    }

    /// Inserts `entities` as a single column at `index` (clamped to the column
    /// count), after removing any existing occurrences. A one-element group
    /// becomes a `Single` column, more than one a `Tabs` column.
    pub fn insert_tab_group_at(&mut self, index: usize, entities: &[Entity]) {
        let group = dedup_entities(entities);
        if group.is_empty() {
            return;
        }

        for entity in &group {
            self.remove(*entity);
        }

        let index = index.min(self.len());
        if group.len() == 1 {
            self.insert_at(index, group[0]);
        } else if index >= self.len() {
            self.columns.push_back(Column::Tabs(group));
        } else {
            self.columns.insert(index, Column::Tabs(group));
        }
    }

    /// Converts a column containing `leader` to a `Tabs` column and adds `follower`.
    pub fn convert_to_tabs(&mut self, leader: Entity, follower: Entity) -> Result<()> {
        self.remove(follower);
        let index = self.index_of(leader)?;
        let column = self.columns.remove(index).unwrap();
        match column {
            Column::Single(id) | Column::Fullscren(id) => {
                self.columns.insert(index, Column::Tabs(vec![follower, id]));
            }
            Column::Stack(mut items) => {
                if let Some(pos) = items.iter().position(|item| item.contains(leader)) {
                    match &mut items[pos] {
                        StackItem::Single(id) => {
                            let id = *id;
                            items[pos] = StackItem::Tabs(vec![follower, id]);
                        }
                        StackItem::Tabs(tabs) => {
                            if !tabs.contains(&follower) {
                                tabs.insert(0, follower);
                            }
                        }
                    }
                }
                self.columns.insert(index, Column::Stack(items));
            }
            Column::Tabs(mut tabs) => {
                if !tabs.contains(&follower) {
                    tabs.insert(0, follower);
                }
                self.columns.insert(index, Column::Tabs(tabs));
            }
        }
        Ok(())
    }

    /// Removes a window ID from the pane.
    /// If the window is part of a stack or tabs, it is removed from the vector.
    /// If the collection becomes empty or contains only one window, the panel type adjusts accordingly.
    ///
    /// # Arguments
    ///
    /// * `entity` - Entity of the window to remove.
    pub fn remove(&mut self, entity: Entity) {
        if self.is_pinned(entity) {
            self.pinned = None;
            return;
        }
        let removed = self
            .index_of(entity)
            .ok()
            .and_then(|index| self.columns.remove(index).zip(Some(index)));

        if let Some((column, index)) = removed {
            match column {
                Column::Single(_) | Column::Fullscren(_) => {
                    // Already removed from self.columns.
                }
                Column::Stack(mut stack) => {
                    self.tabbed_stacks.remove(&entity);
                    for item in &mut stack {
                        match item {
                            StackItem::Single(_) => {}
                            StackItem::Tabs(tabs) => {
                                tabs.retain(|id| *id != entity);
                            }
                        }
                    }
                    stack.retain(|item| match item {
                        StackItem::Single(id) => *id != entity,
                        StackItem::Tabs(tabs) => !tabs.is_empty(),
                    });
                    if stack.len() > 1 {
                        self.columns.insert(index, Column::Stack(stack));
                    } else if let Some(remaining_item) = stack.first() {
                        // A single surviving item can no longer be a tabbed
                        // display (nothing left to switch between) — drop
                        // its membership so a stale entry can't linger.
                        for e in remaining_item.window_iter() {
                            self.tabbed_stacks.remove(&e);
                        }
                        match remaining_item {
                            StackItem::Single(id) => {
                                self.columns.insert(index, Column::Single(*id));
                            }
                            StackItem::Tabs(tabs) => {
                                self.columns.insert(index, Column::Tabs(tabs.clone()));
                            }
                        }
                    }
                }
                Column::Tabs(mut tabs) => {
                    tabs.retain(|id| *id != entity);
                    if tabs.len() > 1 {
                        self.columns.insert(index, Column::Tabs(tabs));
                    } else if let Some(remaining_id) = tabs.first() {
                        self.columns.insert(index, Column::Single(*remaining_id));
                    }
                }
            }
        }
    }

    /// Retrieves the `Panel` at a specified index in the pane.
    ///
    /// # Arguments
    ///
    /// * `at` - The index from which to retrieve the panel.
    ///
    /// # Returns
    ///
    /// `Ok(Panel)` with the panel if the index is valid, otherwise `Err(Error)`.
    pub fn get(&self, at: usize) -> Result<Column> {
        self.columns
            .get(at)
            .cloned()
            .ok_or(Error::InvalidInput(format!(
                "{}: {at} out of bounds",
                function_name!()
            )))
    }

    /// Swaps the positions of two panels within the pane.
    ///
    /// # Arguments
    ///
    /// * `left` - The index of the first panel.
    /// * `right` - The index of the second panel.
    pub fn swap(&mut self, left: usize, right: usize) {
        self.columns.swap(left, right);
    }

    /// Returns the number of panels in the pane.
    ///
    /// # Returns
    ///
    /// The number of panels as `usize`.
    pub fn len(&self) -> usize {
        self.columns.len()
    }

    /// Returns the first `Panel` in the pane.
    ///
    /// # Returns
    ///
    /// `Ok(Panel)` with the first panel, otherwise `Err(Error)` if the pane is empty.
    pub fn first(&self) -> Result<Column> {
        self.columns.front().cloned().ok_or(Error::NotFound(format!(
            "{}: can not find first element.",
            function_name!()
        )))
    }

    /// Returns the last `Panel` in the pane.
    ///
    /// # Returns
    ///
    /// `Ok(Panel)` with the last panel, otherwise `Err(Error)` if the pane is empty.
    pub fn last(&self) -> Result<Column> {
        self.columns.back().cloned().ok_or(Error::NotFound(format!(
            "{}: can not find last element.",
            function_name!()
        )))
    }

    pub fn right_neighbour(&self, entity: Entity) -> Option<Entity> {
        let index = self.index_of(entity).ok()?;
        let stack_pos = self.columns.get(index)?.position_of(entity)?;
        (index < self.columns.len())
            .then_some(index + 1)
            .and_then(|i| self.columns.get(i))
            .and_then(|col| col.at_or_last(stack_pos))
    }

    pub fn left_neighbour(&self, entity: Entity) -> Option<Entity> {
        let index = self.index_of(entity).ok()?;
        let stack_pos = self.columns.get(index)?.position_of(entity)?;
        (index > 0)
            .then(|| index - 1)
            .and_then(|i| self.columns.get(i))
            .and_then(|col| col.at_or_last(stack_pos))
    }

    /// Stacks the window with the given ID onto the panel to its left.
    /// If the window is already in a stack or is the leftmost window, no action is taken.
    ///
    /// # Arguments
    ///
    /// * `entity` - Entity of the window to stack.
    ///
    /// # Returns
    ///
    /// `Ok(())` if the stacking is successful or not needed, otherwise `Err(Error)` if the window is not found.
    pub fn stack(&mut self, entity: Entity) -> Result<()> {
        let index = self.index_of(entity)?;
        if index == 0 {
            // Can not stack to the left if left most window already.
            return Ok(());
        }

        let column_to_stack = self.columns.remove(index).unwrap();
        let items_to_stack = match column_to_stack {
            Column::Fullscren(_) => return Ok(()),
            Column::Single(id) => vec![StackItem::Single(id)],
            Column::Tabs(tabs) => vec![StackItem::Tabs(tabs)],
            Column::Stack(items) => items,
        };

        let target_column = self.columns.remove(index - 1).unwrap();
        // If the column being merged into is already a tabbed display, the
        // newly-joined items must join `tabbed_stacks` too — otherwise the
        // merged Stack would end up with a mix of tabbed and split members,
        // which `relative_positions`'s tabbed-column geometry branch isn't
        // designed to represent.
        if let Column::Stack(items) = &target_column
            && items
                .iter()
                .flat_map(StackItem::window_iter)
                .any(|e| self.tabbed_stacks.contains(&e))
        {
            for item in &items_to_stack {
                self.tabbed_stacks.extend(item.window_iter());
            }
        }
        let new_column = match target_column {
            Column::Fullscren(_) => return Ok(()),
            Column::Single(id) => {
                Column::Stack([vec![StackItem::Single(id)], items_to_stack].concat())
            }
            Column::Tabs(tabs) => {
                Column::Stack([vec![StackItem::Tabs(tabs)], items_to_stack].concat())
            }
            Column::Stack(items) => Column::Stack([items, items_to_stack].concat()),
        };

        self.columns.insert(index - 1, new_column);
        Ok(())
    }

    /// Unstacks the window with the given ID from its entity stack.
    /// If the window is in a single panel, no action is taken.
    ///
    /// # Arguments
    ///
    /// * `entity` - Entity of the window to unstack.
    ///
    /// # Returns
    ///
    /// `Ok(())` if the unstacking is successful or not needed, otherwise `Err(Error)` if the window is not found.
    pub fn unstack(&mut self, entity: Entity) -> Result<()> {
        let index = self.index_of(entity)?;
        let column = self.columns.remove(index).unwrap();

        if let Column::Stack(mut items) = column {
            let item_index = items
                .iter()
                .position(|item| item.contains(entity))
                .ok_or(Error::NotFound(format!("Entity {entity} not in stack")))?;

            let removed_item = items.remove(item_index);

            // The unstacked item no longer shares a column with its former
            // stack-mates, so it can't remain part of a tabbed display.
            for e in removed_item.window_iter() {
                self.tabbed_stacks.remove(&e);
            }

            // Re-insert the unstacked item as a single/tabs panel
            let unstacked_column = match removed_item {
                StackItem::Single(id) => Column::Single(id),
                StackItem::Tabs(tabs) => Column::Tabs(tabs),
            };
            self.columns.insert(index, unstacked_column);

            // Re-insert the modified stack (if not empty) at the original position
            if !items.is_empty() {
                let new_column = if items.len() == 1 {
                    // A single surviving item can no longer be a tabbed
                    // display — drop its membership (see remove_column).
                    for e in items[0].window_iter() {
                        self.tabbed_stacks.remove(&e);
                    }
                    match items.remove(0) {
                        StackItem::Single(id) => Column::Single(id),
                        StackItem::Tabs(tabs) => Column::Tabs(tabs),
                    }
                } else {
                    Column::Stack(items)
                };
                self.columns.insert(index, new_column);
            }
            Ok(())
        } else {
            // Not in a stack, put it back
            self.columns.insert(index, column);
            Ok(())
        }
    }

    /// Returns a vector of all window IDs present in all panels within the pane, maintaining their order.
    /// For stacked panels, all windows in the stack are included.
    ///
    /// # Returns
    ///
    /// A `Vec<Entity>` containing all window IDs.
    pub fn all_windows(&self) -> Vec<Entity> {
        self.columns
            .iter()
            .flat_map(|column| match column {
                Column::Single(entity) | Column::Fullscren(entity) => vec![*entity],
                Column::Stack(items) => items.iter().flat_map(StackItem::window_iter).collect(),
                Column::Tabs(ids) => ids.clone(),
            })
            .chain(self.pinned.map(|pin| pin.entity))
            .collect()
    }

    pub fn get_column_mut(&mut self, index: usize) -> Option<&mut Column> {
        self.columns.get_mut(index)
    }

    pub fn all_columns(&self) -> Vec<Entity> {
        self.columns.iter().filter_map(Column::top).collect()
    }

    pub fn id(&self) -> WorkspaceId {
        self.id
    }

    pub fn columns(&self) -> impl Iterator<Item = &Column> {
        self.columns.iter()
    }

    /// The columns, with the pinned window (if any) as the first column:
    /// how the strip reads to anything that saves or reports its layout.
    pub fn columns_with_pin(&self) -> Vec<Column> {
        let mut columns: Vec<Column> = self.columns.iter().cloned().collect();
        if let Some(pin) = self.pinned {
            columns.insert(0, Column::Single(pin.entity));
        }
        columns
    }

    #[instrument(level = Level::TRACE, skip_all, fields(layout_strip_height))]
    pub fn relative_positions<W>(
        &self,
        layout_strip_height: i32,
        get_window_frame: &W,
    ) -> impl Iterator<Item = (Entity, IRect)>
    where
        W: Fn(Entity) -> Option<IRect>,
    {
        self.column_positions(get_window_frame)
            .filter_map(move |(column, position)| {
                let items: Vec<StackItem> = match column {
                    Column::Single(entity) | Column::Fullscren(entity) => {
                        vec![StackItem::Single(*entity)]
                    }
                    Column::Stack(stack) => stack.clone(),
                    Column::Tabs(tabs) => vec![StackItem::Tabs(tabs.clone())],
                };

                // A tabbed display shares one frame across every member,
                // sized to the whole column — the same "shared frame" idiom
                // this function already uses for native-tab `StackItem::Tabs`
                // members, just applied to the whole outer Stack. This also
                // sidesteps `binpack_heights`'s `MIN_WINDOW_HEIGHT` capacity
                // limit entirely, since it isn't called for this branch.
                let is_tabbed_column = matches!(column, Column::Stack(_))
                    && items
                        .iter()
                        .flat_map(StackItem::window_iter)
                        .any(|e| self.tabbed_stacks.contains(&e));

                let heights = if is_tabbed_column {
                    vec![layout_strip_height; items.len()]
                } else {
                    let current_heights = items
                        .iter()
                        .filter_map(|item| item.top().and_then(get_window_frame))
                        .map(|frame| frame.height())
                        .collect::<Vec<_>>();
                    binpack_heights(&current_heights, MIN_WINDOW_HEIGHT, layout_strip_height)?
                };

                // Every window in a column shares the master's (top item's)
                // width, so a window stacked onto a master of a different width
                // resizes to match it instead of keeping its own width. This
                // also matches the column slot width from column_positions,
                // which is the widest member.
                let column_width = items
                    .first()
                    .and_then(StackItem::top)
                    .and_then(get_window_frame)
                    .map(|frame| frame.width())?;

                let mut next_y = 0;
                let frames = items
                    .into_iter()
                    .zip(heights)
                    .filter_map(|(item, height)| {
                        let entity = item.top()?;
                        let mut frame = get_window_frame(entity)?;
                        frame.min.x = position;
                        frame.max.x = frame.min.x + column_width;

                        frame.min.y = next_y;
                        frame.max.y = frame.min.y + height;

                        if !is_tabbed_column {
                            next_y = frame.max.y;
                        }

                        // Return ALL windows in the item with the same frame
                        let results = item.window_iter().map(|e| (e, frame)).collect::<Vec<_>>();
                        Some(results)
                    })
                    .flatten()
                    .collect::<Vec<_>>();

                Some(frames)
            })
            .flatten()
            // The pinned window's x is placed against the viewport edge by
            // `position_layout_windows`; here it only gets the full height.
            .chain(self.pinned.and_then(|pin| {
                let frame = get_window_frame(pin.entity)?;
                Some((
                    pin.entity,
                    IRect::new(0, 0, frame.width(), layout_strip_height),
                ))
            }))
    }

    #[instrument(level = Level::TRACE, skip_all)]
    pub fn column_positions<W>(&self, get_window_frame: &W) -> impl Iterator<Item = (&Column, i32)>
    where
        W: Fn(Entity) -> Option<IRect>,
    {
        let mut left_edge = 0;

        self.columns().filter_map(move |column| {
            let width = column.width(get_window_frame);

            width.map(|width| {
                let temp = left_edge;
                left_edge += width;
                (column, temp)
            })
        })
    }

    pub fn above(&self, entity: Entity) -> Option<Entity> {
        let index = self.index_of(entity).ok()?;
        let column = self.get(index).ok()?;
        match column {
            Column::Single(_) | Column::Tabs(_) | Column::Fullscren(_) => None,
            Column::Stack(items) => {
                let pos = items.iter().position(|item| item.contains(entity))?;
                (pos > 0).then(|| items[pos - 1].top()).flatten()
            }
        }
    }

    pub fn tabbed(&self, entity: Entity) -> bool {
        self.index_of(entity)
            .and_then(|idx| self.get(idx))
            .map(|col| match col {
                Column::Tabs(tabs) => tabs.contains(&entity),
                Column::Stack(items) => items.iter().any(|item| {
                    if let StackItem::Tabs(tabs) = item {
                        tabs.contains(&entity)
                    } else {
                        false
                    }
                }),
                Column::Single(_) | Column::Fullscren(_) => false,
            })
            .is_ok_and(|t| t)
    }

    pub fn tab_group(&self, entity: Entity) -> Option<Vec<Entity>> {
        self.columns.iter().find_map(|column| match column {
            Column::Tabs(tabs) if tabs.contains(&entity) && tabs.len() > 1 => Some(tabs.clone()),
            Column::Stack(items) => items.iter().find_map(|item| match item {
                StackItem::Tabs(tabs) if tabs.contains(&entity) && tabs.len() > 1 => {
                    Some(tabs.clone())
                }
                StackItem::Single(_) | StackItem::Tabs(_) => None,
            }),
            Column::Single(_) | Column::Fullscren(_) | Column::Tabs(_) => None,
        })
    }

    pub fn is_fullscreen(&self) -> bool {
        self.columns
            .front()
            .is_some_and(|column| matches!(column, Column::Fullscren(_)))
    }

    /// Toggles tabbed display (one window visible at a time, sharing the
    /// full column rect) for the `Column::Stack` containing `entity`.
    /// Returns `None` — not applicable, nothing changed — unless `entity` is
    /// in a `Stack` with more than one item; matches niri, where the toggle
    /// is only meaningful on a column that actually holds multiple windows.
    /// `None` is distinct from `Some(false)` (successfully toggled *off*) so
    /// callers can tell "did nothing" from "turned tabs off" instead of
    /// reporting both the same way.
    ///
    /// Returns `Some(is_tabbed)` — whether the column is tabbed after the
    /// call — when the toggle actually applied.
    pub fn toggle_tabbed_display(&mut self, entity: Entity) -> Option<bool> {
        let index = self.index_of(entity).ok()?;
        let Column::Stack(items) = self.get(index).ok()? else {
            return None;
        };
        if items.len() < 2 {
            return None;
        }
        let members: Vec<Entity> = items.iter().flat_map(StackItem::window_iter).collect();
        let now_tabbed = !members.iter().any(|e| self.tabbed_stacks.contains(e));
        if now_tabbed {
            self.tabbed_stacks.extend(members);
        } else {
            for member in members {
                self.tabbed_stacks.remove(&member);
            }
        }
        Some(now_tabbed)
    }

    /// Whether `entity` belongs to a `Column::Stack` currently displayed as
    /// tabs. Independent of `tabbed()` (native-OS-tab detection).
    pub fn is_tabbed_display(&self, entity: Entity) -> bool {
        self.tabbed_stacks.contains(&entity)
    }

    /// Given `entity` in a tabbed `Column::Stack`, returns the next tab,
    /// falling back to the previous one when `entity` is last. Used only by
    /// the close-active-tab focus fallback — normal cycling reuses
    /// `Operation::Focus` North/South directly.
    pub fn tab_display_sibling(&self, entity: Entity) -> Option<Entity> {
        let index = self.index_of(entity).ok()?;
        let Column::Stack(items) = self.get(index).ok()? else {
            return None;
        };
        let pos = items.iter().position(|item| item.contains(entity))?;
        items
            .get(pos + 1)
            .or_else(|| pos.checked_sub(1).and_then(|p| items.get(p)))
            .and_then(StackItem::top)
    }
}

impl std::fmt::Display for LayoutStrip {
    /// Formats the `LayoutStrip` for display, showing the arrangement of its panels.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let out = self
            .columns
            .iter()
            .map(|column| format!("{column:?}"))
            .collect::<Vec<_>>();
        write!(f, "[{}]", out.join(", "))?;
        if let Some(pin) = self.pinned {
            write!(f, " pinned: {}", pin.entity)?;
        }
        Ok(())
    }
}

/// Deduplicates `entities`, preserving first-seen order.
fn dedup_entities(entities: &[Entity]) -> Vec<Entity> {
    let mut seen = EntityHashSet::default();
    entities
        .iter()
        .copied()
        .filter(|entity| seen.insert(*entity))
        .collect()
}

fn binpack_heights(heights: &[i32], min_height: i32, total_height: i32) -> Option<Vec<i32>> {
    let mut count = heights.len();
    let mut output = vec![];

    loop {
        let mut idx = 0;

        let mut remaining = total_height;
        while idx < count {
            let remaining_windows = heights.len() - idx;

            if heights[idx] < remaining {
                if idx + 1 == count {
                    output.push(remaining);
                } else {
                    output.push(heights[idx]);
                }
                remaining -= heights[idx];
            } else if remaining >= min_height * i32::try_from(remaining_windows).ok()? {
                output.push(remaining);
                remaining = 0;
            } else {
                break;
            }
            idx += 1;
        }

        if idx == count {
            break;
        }
        count -= 1;
        output.clear();
    }

    let remaining = i32::try_from(heights.len() - count).ok()?;
    if remaining > 0 && count > 0 {
        count -= 1;
        output.truncate(count);
        let sum = output.iter().sum::<i32>();
        // Integer division (floor) on purpose: rounding here could make the
        // heights sum past `total_height`.
        let avg_height = (total_height - sum) / (remaining + 1);
        if avg_height < min_height {
            return None;
        }

        while count < heights.len() {
            output.push(avg_height);
            count += 1;
        }
    }

    Some(output)
}

/// Watches for size changes to windows and if they are changed, signals to the layout strip.
#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn layout_sizes_changed(
    changed_sizes: ResizedWindows,
    workspaces: Query<&mut LayoutStrip>,
) {
    let changed_entities = changed_sizes.iter().collect::<EntityHashSet>();
    workspaces.into_iter().for_each(|mut strip| {
        if strip_has_changed_window(&strip, &changed_entities) {
            strip.set_changed();
        }
    });
}

fn strip_has_changed_window(strip: &LayoutStrip, changed_entities: &EntityHashSet) -> bool {
    strip
        .columns
        .iter()
        .any(|column| column_has_changed_window(column, changed_entities))
}

fn column_has_changed_window(column: &Column, changed_entities: &EntityHashSet) -> bool {
    match column {
        Column::Single(entity) | Column::Fullscren(entity) => changed_entities.contains(entity),
        Column::Stack(stack) => stack
            .iter()
            .any(|item| stack_item_has_changed_window(item, changed_entities)),
        Column::Tabs(entities) => entities
            .iter()
            .any(|entity| changed_entities.contains(entity)),
    }
}

fn stack_item_has_changed_window(item: &StackItem, changed_entities: &EntityHashSet) -> bool {
    match item {
        StackItem::Single(entity) => changed_entities.contains(entity),
        StackItem::Tabs(entities) => entities
            .iter()
            .any(|entity| changed_entities.contains(entity)),
    }
}

/// Watches for changes to `LayoutStrip` (i.e. a window added or window order changed) and
/// re-calculates the logical positions of all the windows in the layout strip.
#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn layout_strip_changed(
    changed_strips: Populated<(&LayoutStrip, &ChildOf), Changed<LayoutStrip>>,
    mut windows: WindowFrames,
    displays: DisplayViewports,
    config: Res<Config>,
) {
    let get_window_frame = |entity| {
        windows
            .get(entity)
            .map(|(position, bounds, _, resize)| {
                let size = resize.map_or(bounds.0, |resize| resize.0);
                IRect::from_corners(position.0, position.0 + size)
            })
            .ok()
    };

    let changed = changed_strips
        .into_iter()
        .filter_map(|(layout_strip, child_of)| {
            displays
                .get(child_of.parent())
                .map(|(display, dock)| {
                    let height = display.actual_display_bounds(dock, &config).height();
                    layout_strip.relative_positions(height, &get_window_frame)
                })
                .ok()
        })
        .flatten()
        .collect::<Vec<_>>();

    for (entity, frame) in changed {
        if let Ok((_, mut bounds, mut layout_position, resize)) = windows.get_mut(entity) {
            if layout_position.0 != frame.min {
                layout_position.0 = frame.min;
            }
            if resize.is_none() && bounds.0 != frame.size() {
                bounds.0 = frame.size();
            }
        }
    }
}

/// Resolved owning strip and display viewport for a window entity participating
/// in [`reshuffle_layout_strip`] or [`ensure_visible_in_strip`].
struct StripScrollContext<'a> {
    strip: &'a LayoutStrip,
    strip_entity: Entity,
    strip_origin: Origin,
    strip_target: Origin,
    display_bounds: IRect,
    raw_display_bounds: IRect,
    is_new_activation: bool,
}

fn resolve_strip_scroll_context<'a>(
    entity: Entity,
    strips: &'a StripPlacements,
    displays: &DisplayViewports,
    config: &Config,
) -> Option<StripScrollContext<'a>> {
    let (
        strip,
        strip_entity,
        strip_position,
        child,
        active_marker,
        strip_reposition,
        has_previous_position,
    ) = strips.into_iter().find(|strip| strip.0.contains(entity))?;
    let (display, dock) = displays.get(child.parent()).ok()?;
    let strip_target = strip_reposition.map_or(strip_position.0, |reposition| reposition.0);
    Some(StripScrollContext {
        strip,
        strip_entity,
        strip_origin: strip_position.0,
        strip_target,
        display_bounds: display.actual_display_bounds(dock, config),
        raw_display_bounds: display.bounds(),
        is_new_activation: has_previous_position && active_marker.is_some_and(|m| m.is_added()),
    })
}

/// Windows whose size, or target size, changed, to know whether there is
/// anything to line up.
type ResizedWindowsAny<'w, 's> =
    Query<'w, 's, (), (With<Window>, Or<(Changed<Bounds>, Changed<ResizeMarker>)>)>;

/// Strips whose columns, position or destination changed.
type ShiftedStrips<'w, 's> = Query<
    'w,
    's,
    (),
    (
        With<LayoutStrip>,
        Or<(
            Changed<LayoutStrip>,
            Changed<Position>,
            Changed<RepositionMarker>,
        )>,
    ),
>;

/// Whether a window's size, or a strip or where it is heading, changed since
/// strips were last lined up by [`flush_strip_edges`].
fn fitting_inputs_changed(sizes: ResizedWindowsAny, strips: ShiftedStrips) -> bool {
    !sizes.is_empty() || !strips.is_empty()
}

/// Where a strip of `total` width heading for `x` should sit so it leaves no
/// part of `viewport` empty that it could cover: flush left when it fits,
/// otherwise moved only as far as it takes to close a gap at either edge.
/// `slack` is the rounding that still counts as flush.
fn flush_strip_x(x: i32, total: i32, viewport: (i32, i32), slack: i32) -> i32 {
    let (min, max) = viewport;
    if total <= max - min + slack || x > min + slack {
        min
    } else if x + total < max - slack {
        max - total
    } else {
        x
    }
}

/// Keeps a strip against the screen edges, when it is meant to be (no
/// auto-centre, no continuous swipe): a strip that fits lines up with the left
/// edge, and one wider than the screen never leaves empty space at either
/// end. Each reshuffle places the strip from the sizes it sees at that moment,
/// and opening or closing a window sets off several while windows are still
/// resizing, so the last of them can leave a gap from widths on their way out
/// — a new window at the right end shown centred, with nothing beside it.
/// This judges by the widths windows are heading to, every time a size, the
/// strip or its destination changes.
///
/// A strip wider than the screen keeps a placement the user chose (centre,
/// snap) for as long as it is current, and a strip being swiped is left to
/// the swipe, which clamps itself. A pinned strip is [`clear_pin_edge`]'s.
#[instrument(level = Level::DEBUG, skip_all)]
fn flush_strip_edges(
    strips: StripPlacements,
    manual_offsets: Query<&ManualStripOffset>,
    scrolling: Query<(), With<Scrolling>>,
    displays: DisplayViewports,
    windows: Windows,
    config: Res<Config>,
    mut commands: Commands,
) {
    // A pixel or two of rounding per column still counts as flush.
    const TOLERANCE: i32 = 2;
    if config.auto_center() || config.continuous_swipe() {
        return;
    }
    for (strip, strip_entity, position, child, active, reposition, _) in &strips {
        if active.is_none() || scrolling.contains(strip_entity) {
            continue;
        }
        let Ok((display, dock)) = displays.get(child.parent()) else {
            continue;
        };
        let Some(total) = strip
            .columns()
            .map(|column| {
                column
                    .top()
                    .and_then(|top| windows.moving_frame(top))
                    .map(|frame| frame.width())
            })
            .sum::<Option<i32>>()
            .filter(|total| *total > 0)
        else {
            continue;
        };
        let viewport = display.actual_display_bounds(dock, &config);
        let slack = TOLERANCE * i32::try_from(strip.len()).unwrap_or(i32::MAX);
        let target = reposition.map_or(position.0, |reposition| reposition.0);
        let fits = total <= viewport.width() + slack;
        let deliberate = manual_offsets.get(strip_entity).is_ok_and(|manual| {
            signature_matches(&strip_signature(strip, &windows), &manual.signature)
        });
        if !fits && (deliberate || strip.pinned().is_some()) {
            continue;
        }
        let x = flush_strip_x(target.x, total, (viewport.min.x, viewport.max.x), slack);
        if x != target.x {
            trace!(
                "flush_strip_edges: strip {strip_entity} from {} to {x}",
                target.x
            );
            commands.reposition_entity(strip_entity, target.with_x(x));
        }
    }
}

#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn reshuffle_layout_strip(
    markers: ReshuffleMarkers,
    strips: StripPlacements,
    manual_offsets: Query<&ManualStripOffset>,
    displays: DisplayViewports,
    windows: Windows,
    config: Res<Config>,
    mut commands: Commands,
) {
    markers.into_iter().for_each(|(entity, layout_position)| {
        if let Ok(mut cmd) = commands.get_entity(entity) {
            cmd.try_remove::<ReshuffleAroundMarker>();
        }
        let Some(ctx) = resolve_strip_scroll_context(entity, &strips, &displays, &config) else {
            return;
        };
        // The pinned window never scrolls, so it has no offset to derive.
        if ctx.strip.is_pinned(entity) {
            return;
        }
        if ctx.is_new_activation {
            trace!(
                "reshuffle_layout_strip: skipping newly active workspace {}",
                ctx.strip_entity
            );
            return;
        }
        let Some(frame) = windows.moving_frame(entity) else {
            return;
        };
        let size = frame.size();
        // When a window is being resized (`ResizeMarker` present), keep its
        // visual center anchored (`frame.center()`) unless `auto_center` or the
        // edge invariant overrides it; for non-resize reshuffles, project from
        // its logical slot in the strip (`layout_position.0 + strip_target`).
        let resizing = windows.is_resizing(entity);

        let display_bounds = ctx.display_bounds;
        let projected_min = layout_position.0 + ctx.strip_target;
        let projected_frame = IRect::from_corners(projected_min, projected_min + size);
        let visible_width = display_bounds.intersect(projected_frame).width();

        // A deliberate offset (center, snap) outranks the derived one, but only
        // while the window this reshuffle is about is still fully on screen: a
        // focus event for a window scrolled past an edge has to bring it back,
        // and at that point the placement is stale. Project against the strip's
        // *target* offset — mid-animation the window's own frame is a tick
        // behind a strip that is still moving.
        if let Ok(manual) = manual_offsets.get(ctx.strip_entity) {
            // The offset only ever meant "the user placed *this* layout here",
            // so a strip that has since gained, lost, reordered or resized a
            // column no longer has a placement to keep.
            let current = strip_signature(ctx.strip, &windows);
            if !resizing
                && signature_matches(&current, &manual.signature)
                && clamp_origin_to_viewport(projected_min, size, display_bounds) == projected_min
            {
                trace!(
                    "reshuffle_layout_strip: keeping manual offset on {}",
                    ctx.strip_entity
                );
                return;
            }
            trace!(
                "reshuffle_layout_strip: manual offset on {} is stale",
                ctx.strip_entity
            );
            if let Ok(mut cmd) = commands.get_entity(ctx.strip_entity) {
                cmd.try_remove::<ManualStripOffset>();
            }
        }

        // Derive the window's target origin: centered horizontally when
        // auto_center is enabled, centered around its current frame when
        // resizing in place, or clamped into the viewport from its logical slot
        // in the strip.
        let mut desired_min = projected_min;
        if config.auto_center() {
            desired_min.x = ctx.raw_display_bounds.center().x - size.x / 2;
        } else if resizing && let Some(current_frame) = windows.frame(entity) {
            desired_min.x = IRect::from_center_size(current_frame.center(), size).min.x;
        }
        let clamped_min = clamp_origin_to_viewport(desired_min, size, display_bounds);

        let mut strip_position = (clamped_min - layout_position.0).with_y(display_bounds.min.y);

        // Enforce the edge invariant when auto-center is off: the leftmost
        // window must touch the left edge and the rightmost the right edge
        // if more than 1 windows in workspace.
        // The strip's width is summed from where each column is heading:
        // mid-resize, the laid-out positions still reflect the old widths.
        if !config.auto_center()
            && !config.continuous_swipe()
            && let Some(total_strip_width) = ctx
                .strip
                .columns()
                .map(|column| {
                    column
                        .top()
                        .and_then(|top| windows.moving_frame(top))
                        .map(|frame| frame.width())
                })
                .sum::<Option<i32>>()
                .filter(|width| *width > 0)
        {
            strip_position.x = if display_bounds.width() < total_strip_width {
                strip_position.x.clamp(
                    display_bounds.max.x - total_strip_width,
                    display_bounds.min.x,
                )
            } else {
                // Strip fits entirely: pin the leftmost window to the left edge.
                display_bounds.min.x
            };
        }

        // Check how much of the window is hidden. If the hidden fraction is
        // within the allowed ratio (and we are not resizing it), skip.
        let hidden_ratio = config.window_hidden_ratio();
        if !resizing && hidden_ratio > 0.0 {
            let visible_fraction = f64::from(visible_width) / f64::from(size.x.max(1));
            let hidden_fraction = 1.0 - visible_fraction;

            // Do not move the window if the hidden fraction is lower than threshold
            // or if the layout strip movement is shorter than the hidden width.
            let strip_movement = (ctx.strip_origin.x - strip_position.x).abs();
            if hidden_fraction <= hidden_ratio && size.x - visible_width >= strip_movement {
                return;
            }
        }

        trace!("reshuffle_layout_strip: triggered for entity {entity}, offset {strip_position}");
        commands.reposition_entity(ctx.strip_entity, strip_position);
    });
}

/// Scrolls the strip the minimum amount needed to keep `EnsureVisibleMarker`
/// entities on-screen at their new layout position. If the entity already fits
/// inside the viewport with the strip where it is, the strip is left alone and
/// the per-window animator slides the entity into its slot. Only when the new
/// slot would fall past an edge does the strip translate, and only by the
/// shortfall — never to anchor the entity to a particular position.
#[allow(clippy::type_complexity)]
#[instrument(level = Level::DEBUG, skip_all)]
fn ensure_visible_in_strip(
    markers: Query<(Entity, &LayoutPosition, &EnsureVisibleMarker)>,
    mut strip_params: ParamSet<(
        StripPlacements,
        Query<&mut Position, (With<LayoutStrip>, Without<Window>)>,
    )>,
    displays: DisplayViewports,
    windows: Windows,
    config: Res<Config>,
    mut commands: Commands,
) {
    for (entity, layout_position, marker) in markers {
        if let Ok(mut cmd) = commands.get_entity(entity) {
            cmd.try_remove::<EnsureVisibleMarker>();
        }
        // Each marker is independent, and its own marker was already consumed
        // above: bailing out of the loop would silently drop the rest.
        // Copied out of the `StripPlacements` borrow so it can be dropped
        // before the `&mut Position` query below is touched — Bevy treats
        // the two queries as conflicting system params even though they're
        // never live at the same time here.
        let Some((strip_entity, strip_target, viewport, is_new_activation, pinned)) =
            resolve_strip_scroll_context(entity, &strip_params.p0(), &displays, &config).map(
                |ctx| {
                    (
                        ctx.strip_entity,
                        ctx.strip_target,
                        ctx.display_bounds,
                        ctx.is_new_activation,
                        ctx.strip.is_pinned(entity),
                    )
                },
            )
        else {
            continue;
        };
        // The pinned window is always on screen; scrolling would not move it.
        if pinned {
            continue;
        }

        if is_new_activation {
            trace!("ensure_visible_in_strip: skipping newly active workspace {strip_entity}");
            continue;
        }
        // The size it is heading to: mid-resize the current one is on its way
        // out, and exposing that would scroll the strip past where the window
        // ends up, leaving a gap once the resize lands.
        let Some(size) = windows.moving_frame(entity).map(|frame| frame.size()) else {
            continue;
        };

        // Where the entity would appear once the strip settles. Mid-animation
        // the strip's current position is on its way somewhere else, so the
        // target offset is what the window's slot will actually be measured
        // against - the same projection `reshuffle_layout_strip` makes.
        let scroll_to = origin_exposing(layout_position.0, size, strip_target, viewport);
        if scroll_to == strip_target {
            continue;
        }
        trace!("ensure_visible_in_strip: entity {entity}, scroll strip to {scroll_to}");
        // Scrolling to expose a window overrides whatever the user placed here.
        if let Ok(mut cmd) = commands.get_entity(strip_entity) {
            cmd.try_remove::<ManualStripOffset>();
        }
        if marker.snap {
            // This correction is standing in for the virtual-workspace
            // restore itself (deferred one tick past its `is_added` guard —
            // see `show_active_workspace`), so it must respect
            // `virtual_workspace_animations` the same way the restore did,
            // not always animate like an ordinary reshuffle correction.
            if let Ok(mut position) = strip_params.p1().get_mut(strip_entity) {
                position.0 = scroll_to;
            }
            if let Ok(mut cmd) = commands.get_entity(strip_entity) {
                cmd.try_remove::<RepositionMarker>();
            }
        } else {
            commands.reposition_entity(strip_entity, scroll_to);
        }
    }
}

/// Reacts to changes in the position or target offset of the `LayoutStrip`, and
/// marks all the windows in the strip as requiring re-positioning.
/// How far to move a strip so no column is cut by the edge of a pin's slice.
/// `columns` are each column's offset in the strip and width, `strip_x` where
/// the strip starts.
///
/// A window reaching into the pinned slice is parked whole, so a column cut by
/// that edge leaves its visible part empty. The column goes behind the edge,
/// unless it holds focus or that would leave the far end of the viewport empty:
/// then it comes fully into view, as long as the focused column stays in view.
fn pin_edge_shift(
    columns: &[(i32, i32)],
    strip_x: i32,
    viewport: (i32, i32),
    focused: Option<usize>,
) -> i32 {
    // Rounding of column widths does not count as being cut.
    const TOLERANCE: i32 = 2;
    let (min, max) = viewport;
    let total = columns.iter().map(|(_, width)| width).sum::<i32>();
    let Some((index, left, right)) =
        columns
            .iter()
            .enumerate()
            .find_map(|(index, (start, width))| {
                let left = strip_x + start;
                let right = left + width;
                (left < min - TOLERANCE && right > min + TOLERANCE).then_some((index, left, right))
            })
    else {
        return 0;
    };
    // Wider than the viewport, it is cut whatever the strip does.
    if right - left > max - min {
        return 0;
    }
    let (hide, reveal) = (min - right, min - left);
    let leaves_space = strip_x + total + hide < max - TOLERANCE;
    // Bringing a column back must not push the focused one out of view.
    let keeps_focus =
        focused
            .and_then(|focused| columns.get(focused))
            .is_none_or(|(start, width)| {
                let left = strip_x + reveal + start;
                left >= min - TOLERANCE && left + width <= max + TOLERANCE
            });
    if focused == Some(index) || (leaves_space && keeps_focus) {
        reveal
    } else {
        hide
    }
}

/// How far to move a strip so the column at `index` of `columns` is fully
/// inside `viewport`.
fn shift_exposing(columns: &[(i32, i32)], index: usize, strip_x: i32, viewport: (i32, i32)) -> i32 {
    let (min, max) = viewport;
    let Some(&(start, width)) = columns.get(index) else {
        return 0;
    };
    let left = strip_x + start;
    if left < min || width > max - min {
        min - left
    } else if left + width > max {
        max - left - width
    } else {
        0
    }
}

/// The column that has to narrow, and the width it narrows to, for the focused
/// column to show beside a pin with no part of the viewport empty.
///
/// With the focused column in view, a column cut by the pin's edge is normally
/// scrolled behind it. When too few columns are left to fill the viewport after
/// that, the cut column keeps just its visible part instead, unless that is
/// narrower than `floor`.
fn column_giving_way(
    columns: &[(i32, i32)],
    strip_x: i32,
    viewport: (i32, i32),
    focused: usize,
    floor: i32,
) -> Option<(usize, i32)> {
    const TOLERANCE: i32 = 2;
    let (min, max) = viewport;
    let strip_x = strip_x + shift_exposing(columns, focused, strip_x, viewport);
    let total = columns.iter().map(|(_, width)| width).sum::<i32>();
    let (index, right) = columns
        .iter()
        .enumerate()
        .map(|(index, (start, width))| (index, strip_x + start, strip_x + start + width))
        .find(|(_, left, right)| *left < min - TOLERANCE && *right > min + TOLERANCE)
        .map(|(index, _, right)| (index, right))?;
    let visible = right - min;
    let leaves_space = strip_x + total + min - right < max - TOLERANCE;
    (index != focused && leaves_space && visible >= floor).then_some((index, visible))
}

/// Whether a column can narrow for a pin: auto-fill would undo it on a column
/// it sizes, and a fullscreen one has no width to give.
fn can_give_way(column: &Column, intents: &Query<&WidthIntent>, config: &Config) -> bool {
    match column {
        Column::Fullscren(_) => false,
        Column::Single(entity) => {
            !config.auto_fill_width() || intents.get(*entity) != Ok(&WidthIntent::Fill)
        }
        _ => true,
    }
}

/// Narrows `column` to `narrowed`, or gives it back its `natural` width. Returns
/// the width it is heading to, and whether that changed.
fn set_column_give_way(
    column: &Column,
    narrowed: Option<i32>,
    natural: i32,
    pinned_widths: &Query<&PinnedWidth>,
    windows: &Windows,
    commands: &mut Commands,
) -> (i32, bool) {
    const TOLERANCE: i32 = 2;
    let top = column.top();
    let giving_way = top
        .and_then(|top| pinned_widths.get(top).ok())
        .is_some_and(|pinned_width| pinned_width.giving_way);
    let current = top
        .and_then(|top| windows.moving_frame(top))
        .map_or(natural, |frame| frame.width());
    let width = match narrowed {
        Some(width) if giving_way && (current - width).abs() <= TOLERANCE => {
            return (current, false);
        }
        Some(width) => width,
        None if giving_way => natural,
        None => return (natural, false),
    };
    for entity in column.window_iter() {
        if let Some(size) = windows.size(entity) {
            commands.resize_entity(entity, size.with_x(width));
        }
        let wanted = pinned_widths
            .get(entity)
            .map_or(natural, |pinned_width| pinned_width.wanted);
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            // One too wide for the viewport still wants more than it gets back.
            if narrowed.is_some() || wanted > natural {
                entity_commands.try_insert(PinnedWidth {
                    wanted,
                    giving_way: narrowed.is_some(),
                });
            } else {
                entity_commands.try_remove::<PinnedWidth>();
            }
        }
    }
    (width, true)
}

/// Each column's offset in the strip, for columns of `widths`.
fn column_slots(widths: &[i32]) -> Vec<(i32, i32)> {
    let mut start = 0;
    widths
        .iter()
        .map(|width| {
            let slot = (start, *width);
            start += width;
            slot
        })
        .collect()
}

/// Whether a strip may have come to rest with a column across a pin's edge, or
/// the focused window changed which column has to give way to it.
fn pin_edge_inputs_changed(
    sizes: ResizedWindowsAny,
    strips: Query<(), Changed<LayoutStrip>>,
    moved: Query<(), (With<LayoutStrip>, Changed<RepositionMarker>)>,
    focus: Query<(), Added<FocusedMarker>>,
) -> bool {
    !sizes.is_empty() || !strips.is_empty() || !moved.is_empty() || !focus.is_empty()
}

/// Keeps part of the screen from going empty beside a pin, after the strip
/// moves or sizes, columns or focus change. A column cut by the edge of the
/// pin's slice is moved off it, as [`pin_edge_shift`] says: a resize keeps a
/// window centred where it was and focus scrolls only as far as it must, either
/// of which can leave a neighbour cut, and a cut window is parked whole. When
/// the columns left could not fill the viewport, the cut column narrows until
/// the focused one no longer needs it to (see [`column_giving_way`]). Swipes
/// are left alone: they settle by snapping.
#[allow(clippy::too_many_arguments)]
#[instrument(level = Level::DEBUG, skip_all)]
fn clear_pin_edge(
    strips: StripPlacements,
    scrolling: Query<(), With<Scrolling>>,
    displays: DisplayViewports,
    windows: Windows,
    pinned_widths: Query<&PinnedWidth>,
    intents: Query<&WidthIntent>,
    config: Res<Config>,
    mut commands: Commands,
) {
    const TOLERANCE: i32 = 2;
    if config.auto_center() {
        return;
    }
    for (strip, strip_entity, position, child, active, reposition, _) in &strips {
        if strip.pinned().is_none() || active.is_none() || scrolling.contains(strip_entity) {
            continue;
        }
        let Ok((display, dock)) = displays.get(child.parent()) else {
            continue;
        };
        let viewport = display.actual_display_bounds(dock, &config);
        let range = (viewport.min.x, viewport.max.x);
        let target = reposition.map_or(position.0, |reposition| reposition.0);
        // By the widths windows are heading to, as mid-resize the slots still
        // reflect the old ones.
        let Some(heading) = strip
            .columns()
            .map(|column| Some(windows.moving_frame(column.top()?)?.width()))
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let focused = windows
            .focused()
            .and_then(|(_, entity)| strip.index_of(entity).ok());

        let mut widths = heading;
        let mut changed = false;
        let mut giving = None;
        // With the pin or a floating window focused, nothing needs to change.
        if let Some(focused) = focused {
            let natural = strip
                .columns()
                .zip(&widths)
                .map(|(column, width)| {
                    column
                        .top()
                        .and_then(|top| pinned_widths.get(top).ok())
                        .filter(|pinned_width| pinned_width.giving_way)
                        .map_or(*width, |pinned_width| {
                            pinned_width.wanted.min(viewport.width())
                        })
                })
                .collect::<Vec<_>>();
            let floor = display.pin_inset().unwrap_or(i32::MAX) - TOLERANCE;
            giving = column_giving_way(&column_slots(&natural), target.x, range, focused, floor)
                .filter(|(index, _)| {
                    strip
                        .get(*index)
                        .is_ok_and(|column| can_give_way(&column, &intents, &config))
                });
            for (index, column) in strip.columns().enumerate() {
                let wanted = giving
                    .filter(|(at, _)| *at == index)
                    .map(|(_, width)| width);
                let (width, column_changed) = set_column_give_way(
                    column,
                    wanted,
                    natural[index],
                    &pinned_widths,
                    &windows,
                    &mut commands,
                );
                widths[index] = width;
                changed |= column_changed;
            }
        }

        let columns = column_slots(&widths);
        let x = if let Some(&(start, _)) = giving.and_then(|(index, _)| columns.get(index)) {
            // The column that gave way ends up flush with the pin.
            range.0 - start
        } else {
            // Column widths moving shifts what follows them, so bring the
            // focused one back into view before judging the edge.
            let strip_x = target.x
                + focused
                    .filter(|_| changed)
                    .map_or(0, |index| shift_exposing(&columns, index, target.x, range));
            strip_x + pin_edge_shift(&columns, strip_x, range, focused)
        };
        if x != target.x {
            commands.reposition_entity(strip_entity, target.with_x(x));
        }
    }
}

#[instrument(level = Level::DEBUG, skip_all)]
fn position_layout_strips(
    moved_strips: MovedStrips,
    mut windows: Query<&mut LayoutPosition, (With<Window>, Without<LayoutStrip>)>,
) {
    for strip in moved_strips {
        for entity in strip.all_windows() {
            if let Ok(mut position) = windows.get_mut(entity) {
                position.set_changed();
            }
        }
    }
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy)]
struct StripWindowContext {
    strip_position: Origin,
    swiping: bool,
    display_entity: Entity,
    stacked: bool,
    /// See [`crate::ecs::workspace::SnapStripMarker`]: forces this window to
    /// snap directly to its target in `position_layout_windows`, bypassing
    /// the offscreen/parking magnitude heuristic.
    snap_settling: bool,
    /// Set for the strip's pinned window.
    pinned: bool,
}

impl StripWindowContext {
    /// Whether a window of this strip may ride along with it (see
    /// [`StripRide`]): not while the finger drives the strip, nor while it is
    /// restored in one go, nor while it is parked below the display.
    fn free_to_ride(&self, park_row: i32) -> bool {
        !self.swiping && !self.snap_settling && self.strip_position.y < park_row
    }
}

#[allow(clippy::too_many_arguments)]
fn insert_strip_window_contexts(
    contexts: &mut EntityHashMap<StripWindowContext>,
    strip: &LayoutStrip,
    strip_position: Origin,
    swiping: bool,
    display_entity: Entity,
    snap_settling: bool,
) {
    for column in &strip.columns {
        insert_column_window_contexts(
            contexts,
            column,
            strip_position,
            swiping,
            display_entity,
            matches!(column, Column::Stack(_)),
            snap_settling,
        );
    }
    if let Some(pin) = strip.pinned {
        contexts.insert(
            pin.entity,
            StripWindowContext {
                strip_position,
                swiping,
                display_entity,
                stacked: false,
                snap_settling,
                pinned: true,
            },
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn insert_column_window_contexts(
    contexts: &mut EntityHashMap<StripWindowContext>,
    column: &Column,
    strip_position: Origin,
    swiping: bool,
    display_entity: Entity,
    stacked: bool,
    snap_settling: bool,
) {
    match column {
        Column::Single(entity) | Column::Fullscren(entity) => {
            contexts.insert(
                *entity,
                StripWindowContext {
                    strip_position,
                    swiping,
                    display_entity,
                    stacked,
                    snap_settling,
                    pinned: false,
                },
            );
        }
        Column::Stack(items) => {
            for item in items {
                insert_stack_item_window_contexts(
                    contexts,
                    item,
                    strip_position,
                    swiping,
                    display_entity,
                    stacked,
                    snap_settling,
                );
            }
        }
        Column::Tabs(entities) => {
            for entity in entities {
                contexts.insert(
                    *entity,
                    StripWindowContext {
                        strip_position,
                        swiping,
                        display_entity,
                        stacked,
                        snap_settling,
                        pinned: false,
                    },
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn insert_stack_item_window_contexts(
    contexts: &mut EntityHashMap<StripWindowContext>,
    item: &StackItem,
    strip_position: Origin,
    swiping: bool,
    display_entity: Entity,
    stacked: bool,
    snap_settling: bool,
) {
    match item {
        StackItem::Single(entity) => {
            contexts.insert(
                *entity,
                StripWindowContext {
                    strip_position,
                    swiping,
                    display_entity,
                    stacked,
                    snap_settling,
                    pinned: false,
                },
            );
        }
        StackItem::Tabs(entities) => {
            for entity in entities {
                contexts.insert(
                    *entity,
                    StripWindowContext {
                        strip_position,
                        swiping,
                        display_entity,
                        stacked,
                        snap_settling,
                        pinned: false,
                    },
                );
            }
        }
    }
}

/// A window riding along with its sliding strip: kept at its slot in the
/// strip, at wherever the strip is this frame, but never further off screen
/// than its parked sliver on either side. Windows coming into view out of
/// parking (or going into it) ride, so that they move in step with the
/// windows beside them; springing on their own from the sliver at the edge,
/// they would lag behind and leave the desktop showing between.
#[derive(Clone, Copy, Component, Debug, PartialEq, Eq)]
pub struct StripRide {
    strip: Entity,
    /// The window's x in the strip, and its y on screen.
    slot: Origin,
    /// Its parked spots off the left and right edges.
    min_x: i32,
    max_x: i32,
}

impl StripRide {
    /// Where the window is with its strip at `strip`.
    pub(crate) fn at(&self, strip: Origin) -> Origin {
        Origin::new(
            (self.slot.x + strip.x).clamp(self.min_x, self.max_x.max(self.min_x)),
            self.slot.y,
        )
    }
}

/// Parks a window at `frame` that is out of `viewport` (allowing for its
/// `h_pad`) at its `parked` spot off that side, left or right. Whether it is.
fn park_aside(frame: &mut IRect, parked: (i32, i32), viewport: IRect, h_pad: i32) -> bool {
    let width = frame.width();
    let x = if frame.max.x <= viewport.min.x + h_pad {
        parked.0
    } else if frame.min.x >= viewport.max.x - h_pad {
        parked.1
    } else {
        return false;
    };
    frame.min.x = x;
    frame.max.x = x + width;
    true
}

/// The vertical half of placing a window at `frame`: lowered by
/// `sliver_inset` if it is parked off to the side, and kept from sinking
/// below `park_row`.
fn settle_vertically(frame: &mut IRect, sliver_inset: Option<i32>, park_row: i32) {
    // During a swipe a parked window keeps its full height (no inset): the
    // inset only applies to horizontally off-screen windows, so they expose
    // just a `sliver_height` fraction of their height at the viewport's
    // vertical center. Stacked windows are never compressed so: the height
    // reduction corrupts their proportions, and when the column scrolls back
    // on-screen, binpack_heights makes the last window absorb all remaining
    // space.
    if let Some(inset) = sliver_inset {
        frame.min.y += inset;
        frame.max.y += inset;
    }

    // Keep the window anchored to its own display. The parked strip origin
    // only accounts for the first window: everything sitting below it in a
    // stack picks up that offset on top of the corner and lands past the
    // bottom edge, fully inside the display underneath. macOS then adopts
    // the window onto that display, and showing the workspace again brings
    // it back there instead of here. Park those at the corner as well.
    if frame.min.y > park_row {
        let height = frame.height();
        frame.min.y = park_row;
        frame.max.y = park_row + height;
    }
}

/// Whether a window rides along with its strip (see [`StripRide`]), and the
/// strip's position now if so. `motion` is the window's strip, where it is
/// now and whether it is sliding. A window rides while its strip slides if
/// it is parked (sitting at one of its `parked` spots, left and right) or
/// `leaving` view (or already riding): those are the windows that would
/// otherwise travel a different distance than their neighbours.
fn strip_ride(
    motion: Option<(Entity, Origin, bool)>,
    leaving: bool,
    position: Origin,
    slot: Origin,
    parked: (i32, i32),
) -> Option<(StripRide, Origin)> {
    let (strip, strip_now, sliding) = motion?;
    let is_parked = position.x == parked.0 || position.x == parked.1;
    (sliding && (leaving || is_parked)).then_some((
        StripRide {
            strip,
            slot,
            min_x: parked.0,
            max_x: parked.1,
        },
        strip_now,
    ))
}

/// Starts or keeps `entity` (at `position`) riding along with its strip if
/// `ride` says so, in place of its own spring; ends a ride (`riding`) that
/// no longer applies. Whether it rides.
fn follow_strip(
    commands: &mut Commands,
    entity: Entity,
    position: &mut Origin,
    riding: bool,
    ride: Option<(StripRide, Origin)>,
) -> bool {
    let Ok(mut entity_commands) = commands.get_entity(entity) else {
        return false;
    };
    let Some((ride, strip_now)) = ride else {
        if riding {
            entity_commands.try_remove::<StripRide>();
        }
        return false;
    };
    let at = ride.at(strip_now);
    if *position != at {
        *position = at;
    }
    entity_commands
        .try_remove::<(RepositionMarker, super::MoveMotion)>()
        .try_insert(ride);
    true
}

/// Moves riding windows along with their strips, right after the strips
/// take this frame's step, so a riding window and its neighbours are sent
/// to macOS at the same point of the slide.
pub(crate) fn ride_strips(
    riders: Populated<(Entity, &mut Position, &StripRide), Without<LayoutStrip>>,
    strips: Query<(&Position, Has<RepositionMarker>), With<LayoutStrip>>,
    mut commands: Commands,
) {
    for (entity, mut position, ride) in riders {
        let Ok((strip, moving)) = strips.get(ride.strip) else {
            commands.entity(entity).try_remove::<StripRide>();
            continue;
        };
        let at = ride.at(strip.0);
        if position.0 != at {
            position.0 = at;
        }
        if !moving {
            // The strip has arrived, and the window with it.
            commands.entity(entity).try_remove::<StripRide>();
        }
    }
}

/// Where a window of an on-screen strip goes because of a pin, if anywhere.
///
/// The pinned window itself (`pinned`) ignores the strip's scroll offset and
/// sits in the slice reserved for it at the left `edge` of the display. Any
/// other window that would reach into that slice is parked in the bottom-right
/// corner instead: never over the pinned window, and not behind it either,
/// where a translucent window would show through. It is back in the viewport as
/// soon as it scrolls fully inside it. `None` leaves `frame` (layout slot
/// already offset by the strip) to the usual placement.
fn pinned_placement(
    frame: IRect,
    pinned: bool,
    pin_inset: Option<i32>,
    viewport: IRect,
    edge: IRect,
    bounds: IRect,
    h_pad: i32,
) -> Option<Origin> {
    if pinned {
        return Some(Origin::new(edge.min.x, frame.min.y));
    }
    pin_inset?;
    (frame.min.x < viewport.min.x - h_pad).then(|| {
        Origin::new(
            bounds.max.x - PARKED_STRIP_SLIVER,
            bounds.max.y - PARKED_STRIP_SLIVER,
        )
    })
}

/// Reacts to changes of logical window layout in the strip and any have been changed, reposition
/// the layout strip against the current display viewport.
#[instrument(level = Level::DEBUG, skip_all)]
#[allow(clippy::too_many_lines)]
fn position_layout_windows(
    positioned_windows: RepositionedWindows,
    workspaces: StripsForWindowPositioning,
    snap_guards: Query<&SnapStripMarker>,
    displays: DisplayViewports,
    config: Res<Config>,
    mut commands: Commands,
) {
    let offscreen_sliver_width = config.sliver_width();
    let (_, pad_right, _, pad_left) = config.edge_padding();
    let mut strip_contexts = EntityHashMap::default();
    // Each window's strip, where the strip is right now, and whether it is
    // on its way somewhere else.
    let mut strip_motion: EntityHashMap<(Entity, Origin, bool)> = EntityHashMap::default();
    for (strip_entity, layout_strip, Position(strip_position), reposition, swiping, child_of) in
        &workspaces
    {
        let snap_settling = snap_guards.iter().any(|guard| guard.strip == strip_entity);
        let strip_target = reposition.map_or(*strip_position, |target| target.0);
        let moving = strip_target != *strip_position;
        for window in layout_strip.all_windows() {
            strip_motion.insert(window, (strip_entity, *strip_position, moving));
        }
        insert_strip_window_contexts(
            &mut strip_contexts,
            layout_strip,
            strip_target,
            swiping,
            child_of.parent(),
            snap_settling,
        );
    }

    for (entity, window, layout_position, mut position, mut bounds, resize, riding) in
        positioned_windows
    {
        let Some(context) = strip_contexts.get(&entity) else {
            continue;
        };
        let Ok((display, dock)) = displays.get(context.display_entity) else {
            continue;
        };
        let viewport = display.actual_display_bounds(dock, &config);
        // Gets 80% of the display height as threshold.
        let Ok(vertical_move_threshold) = u32::try_from(viewport.height() * 8 / 10) else {
            continue;
        };

        // Account for per-window horizontal_padding: reposition() adds
        // h_pad to the virtual x, so subtract it here so the OS window
        // lands exactly sliver_width pixels from the screen edge.
        let h_pad = window.horizontal_padding();
        let target_size = resize.map_or(bounds.0, |resize| resize.0);
        let mut frame = IRect::from_corners(layout_position.0, layout_position.0 + target_size);
        let width = frame.width();
        frame.min += context.strip_position;
        frame.max += context.strip_position;

        let park_row = viewport.max.y - PARKED_STRIP_SLIVER;
        // The display's usable edge, ignoring any pinned slice. Windows on a
        // pin's side are parked by `pinned_placement`, so the slivers below
        // only ever land on the free side, where this is the viewport edge.
        let edge = display.edge_bounds(dock, &config);
        // Where the window parks off the left and right edges: so exactly
        // sliver_width CG pixels are visible from the real display edge. The
        // h_pad accounts for the gap that reposition() adds, which can leave
        // a window just inside the viewport edge while its CG frame is fully
        // past it.
        let parked_spots = (
            edge.min.x - width + offscreen_sliver_width - pad_left + h_pad,
            edge.max.x - offscreen_sliver_width + pad_right - h_pad,
        );
        // Once its strip is parked, a pinned window simply goes along.
        let pin = (context.strip_position.y < park_row)
            .then(|| {
                pinned_placement(
                    frame,
                    context.pinned,
                    display.pin_inset(),
                    viewport,
                    edge,
                    display.bounds(),
                    h_pad,
                )
            })
            .flatten();
        let pin_placed = pin.is_some();
        let offscreen = match pin {
            Some(origin) => {
                frame = IRect::from_corners(origin, origin + frame.size());
                false
            }
            None => park_aside(&mut frame, parked_spots, viewport, h_pad),
        };
        // Its height on screen, before any parking inset below.
        let full_y = frame.min.y;

        let sliver_inset = (!context.swiping && offscreen && !context.stacked)
            .then(|| round_px(f64::from(viewport.height()) * (1.0 - config.sliver_height()) / 2.0));
        settle_vertically(&mut frame, sliver_inset, park_row);

        if resize.is_none() && bounds.0 != frame.size() {
            bounds.0 = frame.size();
        }

        // A window coming out of parking, or going into it, while the strip
        // slides rides along with the strip (see `StripRide`), instead of
        // springing on its own from its parked sliver and falling out of
        // step with its neighbours.
        let free = context.free_to_ride(park_row) && !pin_placed && frame.min.y < park_row;
        let ride = strip_ride(
            strip_motion.get(&entity).copied().filter(|_| free),
            riding || offscreen,
            position.0,
            Origin::new(layout_position.0.x, full_y),
            parked_spots,
        );
        if follow_strip(&mut commands, entity, &mut position.0, riding, ride) {
            continue;
        }

        if position.0 != frame.min {
            let snap = snaps_into_place(
                context,
                position.0,
                frame.min,
                park_row,
                vertical_move_threshold,
                display.pin_inset().is_some(),
                config.virtual_workspace_animations(),
            );
            if snap {
                position.0 = frame.min;
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_remove::<RepositionMarker>();
                }
            } else {
                commands.reposition_entity(entity, frame.min);
            }
        }
    }
}

/// Whether a window at `from` goes straight to `to` rather than being
/// animated there.
///
/// Direct-assign (snap) when:
///   - The user is actively swiping: windows must track the finger in lockstep.
///   - A workspace switch just moved the strip vertically: jumping the full
///     off-screen distance should be instantaneous.
///
/// Otherwise (programmatic strip animation, or pure layout change), animate
/// toward the new position so layout changes (swap/add/remove) slide instead
/// of teleport. Parking and un-parking have to snap as one move: the clamp in
/// `settle_vertically` leaves the lower stack members a short hop from their
/// visible slot, which the distance threshold alone reads as an ordinary
/// layout change - they would slide across the screen while the window above
/// them teleports.
///
/// `snap_settling`: a strip restore only fixes the strip's own offset
/// instantly - a member window (a lower stack member especially) can still
/// need a correction that neither `parking` nor the distance threshold
/// recognizes as restore-driven, since its last position can land close
/// enough to its target. See `SnapStripMarker`. And beside a pin
/// (`pinned_display`), a window parked out of the pinned slice (or coming
/// back from there) must not be animated across the display.
fn snaps_into_place(
    context: &StripWindowContext,
    from: Origin,
    to: Origin,
    park_row: i32,
    vertical_move_threshold: u32,
    pinned_display: bool,
    virtual_workspace_animations: bool,
) -> bool {
    let parking = to.y >= park_row || from.y >= park_row;
    let offscreen_move = parking || from.y.abs_diff(to.y) > vertical_move_threshold;
    let pin_parking = parking && pinned_display && context.strip_position.y < park_row;
    context.swiping
        || context.snap_settling
        || pin_parking
        || offscreen_move && !virtual_workspace_animations
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::prelude::*;

    #[test]
    fn a_column_cut_by_a_left_pin_goes_behind_it() {
        // Viewport 300..900: the second column spans 200..500.
        let columns = [(0, 300), (300, 300), (600, 300), (900, 300)];
        assert_eq!(pin_edge_shift(&columns, -100, (300, 900), Some(2)), -200);
    }

    #[test]
    fn a_focused_column_cut_by_a_pin_comes_into_view() {
        let columns = [(0, 300), (300, 300), (600, 300), (900, 300)];
        assert_eq!(pin_edge_shift(&columns, -100, (300, 900), Some(1)), 100);
    }

    #[test]
    fn a_cut_column_comes_back_rather_than_empty_the_far_end() {
        // Hiding the second column (250..550) would end the strip at 600.
        let columns = [(0, 300), (300, 300), (600, 300)];
        assert_eq!(pin_edge_shift(&columns, -50, (300, 900), Some(2)), 50);
    }

    #[test]
    fn a_cut_column_stays_hidden_rather_than_push_focus_out() {
        // Bringing the first column (0..600 at -200) back would push the
        // focused second one past the viewport's right edge.
        let columns = [(0, 600), (600, 400)];
        assert_eq!(pin_edge_shift(&columns, -200, (300, 900), Some(1)), -100);
    }

    #[test]
    fn a_column_gives_way_only_when_hiding_it_would_leave_space() {
        let viewport = (300, 900);
        // A 600 wide column and one of 300: showing the second cuts the first.
        let two = [(0, 600), (600, 300)];
        assert_eq!(
            column_giving_way(&two, 300, viewport, 1, 298),
            Some((0, 300))
        );
        // A further column fills the viewport once the first is hidden.
        let three = [(0, 600), (600, 300), (900, 300)];
        assert_eq!(column_giving_way(&three, 300, viewport, 1, 298), None);
        // The focused column itself never gives way.
        assert_eq!(column_giving_way(&two, 300, viewport, 0, 298), None);
        // Nor does one that would end up narrower than a column.
        let wide = [(0, 600), (600, 400)];
        assert_eq!(column_giving_way(&wide, 300, viewport, 1, 298), None);
    }

    #[test]
    fn columns_flush_with_the_pin_stay() {
        let columns = [(0, 300), (300, 300), (600, 300)];
        assert_eq!(pin_edge_shift(&columns, 0, (300, 900), None), 0);
        assert_eq!(pin_edge_shift(&columns, 1, (300, 900), None), 0);
    }

    fn harness_with_orphaned_display() -> crate::tests::TestHarness {
        use std::time::Duration;

        use crate::events::Event;
        use crate::tests::{
            EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID,
            TEST_DISPLAY_HEIGHT, TEST_DISPLAY_ID, TEST_DISPLAY_WIDTH, TEST_WORKSPACE_ID,
            TestHarness,
        };

        let mut harness = TestHarness::new()
            .with_display(
                EXT_DISPLAY_ID,
                IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
                vec![EXT_WORKSPACE_ID],
            )
            .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {})
            .with_window(0, |_| {});
        // Make the external display active, matching a disconnection while
        // one of its windows is focused.
        harness.mock_state.remove_display(TEST_DISPLAY_ID);
        harness.mock_state.remove_display(EXT_DISPLAY_ID);
        harness.mock_state.add_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        );
        harness.mock_state.add_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            vec![TEST_WORKSPACE_ID],
        );
        harness.advance(Duration::from_millis(500));

        harness.mock_state.remove_display(EXT_DISPLAY_ID);
        harness
            .world()
            .write_message::<Event>(Event::DisplayRemoved {
                display_id: EXT_DISPLAY_ID,
            });
        harness.advance(Duration::from_millis(650));
        harness
    }

    #[test]
    fn orphaned_window_does_not_block_other_display_positions() {
        use bevy::ecs::change_detection::DetectChangesMut;

        use crate::tests::{EXT_WORKSPACE_ID, TEST_WORKSPACE_ID, find_window_entity};

        let mut harness = harness_with_orphaned_display();

        // Keep one system instance so its Changed<LayoutPosition> filter sees
        // only the changes below, as it would in the normal schedule.
        let layout_system = harness.world().register_system(position_layout_windows);
        harness.world().run_system(layout_system).unwrap();

        let orphan = find_window_entity(100, harness.world());
        let survivor = find_window_entity(0, harness.world());
        let survivor_strip = harness
            .world()
            .query::<(&LayoutStrip, Entity)>()
            .iter(harness.world())
            .find(|(strip, _)| strip.id() == TEST_WORKSPACE_ID)
            .unwrap()
            .1;
        harness
            .world()
            .get_mut::<Position>(survivor_strip)
            .unwrap()
            .0
            .x += 80;
        harness
            .world()
            .entity_mut(survivor)
            .remove::<RepositionMarker>();
        harness
            .world()
            .get_mut::<LayoutPosition>(orphan)
            .unwrap()
            .set_changed();
        harness
            .world()
            .get_mut::<LayoutPosition>(survivor)
            .unwrap()
            .set_changed();
        harness.world().run_system(layout_system).unwrap();

        assert_eq!(
            harness
                .world()
                .get::<RepositionMarker>(survivor)
                .map(|marker| marker.0),
            Some(Origin::new(80, 20)),
            "an orphaned window must not stop another display's layout update"
        );

        // A strip may also retain a parent whose display entity is no longer
        // available while reconciliation is in flight.
        let orphan_strip = harness
            .world()
            .query::<(&LayoutStrip, Entity)>()
            .iter(harness.world())
            .find(|(strip, _)| strip.id() == EXT_WORKSPACE_ID)
            .unwrap()
            .1;
        let stale_parent = harness.world().spawn_empty().id();
        harness
            .world()
            .entity_mut(orphan_strip)
            .insert(ChildOf(stale_parent));
        harness
            .world()
            .get_mut::<Position>(survivor_strip)
            .unwrap()
            .0
            .x += 40;
        harness
            .world()
            .entity_mut(survivor)
            .remove::<RepositionMarker>();
        harness
            .world()
            .get_mut::<LayoutPosition>(orphan)
            .unwrap()
            .set_changed();
        harness
            .world()
            .get_mut::<LayoutPosition>(survivor)
            .unwrap()
            .set_changed();
        harness.world().run_system(layout_system).unwrap();

        assert_eq!(
            harness
                .world()
                .get::<RepositionMarker>(survivor)
                .map(|marker| marker.0),
            Some(Origin::new(120, 20)),
            "a stale display parent must not stop another display's layout update"
        );
    }

    #[test]
    fn signature_tolerates_pixel_drift_but_not_a_reshape() {
        let mut world = World::new();
        let first = world.spawn_empty().id();
        let second = world.spawn_empty().id();
        let stored = vec![(first, 400), (second, 400)];

        assert!(signature_matches(&[(first, 401), (second, 399)], &stored));
        assert!(!signature_matches(&[(first, 420), (second, 400)], &stored));
        assert!(!signature_matches(&[(second, 400), (first, 400)], &stored));
        assert!(!signature_matches(&[(first, 400)], &stored));
    }

    #[test]
    fn flush_strip_x_closes_gaps_and_leaves_flush_strips_alone() {
        let viewport = (0, 1000);
        // Fits: always flush left.
        assert_eq!(flush_strip_x(200, 800, viewport, 4), 0);
        // Overflowing with space past its right end: slides right until flush.
        assert_eq!(flush_strip_x(-500, 1200, viewport, 4), -200);
        // Overflowing with space before its left end: slides left until flush.
        assert_eq!(flush_strip_x(100, 1200, viewport, 4), 0);
        // Overflowing and covering the screen: wherever it is, it stays.
        assert_eq!(flush_strip_x(-100, 1200, viewport, 4), -100);
        assert_eq!(flush_strip_x(-200, 1200, viewport, 4), -200);
        // Rounding within the slack still counts as flush.
        assert_eq!(flush_strip_x(-203, 1200, viewport, 4), -203);
    }

    #[test]
    fn origin_exposing_moves_only_by_the_shortfall() {
        let viewport = IRect::new(0, 0, 1000, 800);
        let size = Size::new(400, 700);

        // Window at layout x 0 with the strip scrolled 600px to the left sits
        // entirely off-screen; the strip has to come back to 0.
        assert_eq!(
            origin_exposing(Origin::new(0, 0), size, Origin::new(-600, 0), viewport),
            Origin::new(0, 0)
        );

        // A window past the right edge only moves by what hangs over it.
        assert_eq!(
            origin_exposing(Origin::new(800, 0), size, Origin::ZERO, viewport),
            Origin::new(-200, 0)
        );

        // Already fully visible: the offset is left alone.
        assert_eq!(
            origin_exposing(Origin::new(100, 0), size, Origin::new(50, 0), viewport),
            Origin::new(50, 0)
        );
    }

    #[test]
    fn clamp_origin_supports_oversized_windows() {
        let viewport = IRect::new(0, 20, 1024, 768);
        let size = Size::new(2048, 748);

        assert_eq!(
            clamp_origin_to_viewport(Origin::new(300, 20), size, viewport),
            Origin::new(0, 20)
        );
        assert_eq!(
            clamp_origin_to_viewport(Origin::new(-1600, 20), size, viewport),
            Origin::new(-1024, 20)
        );
        assert_eq!(
            clamp_origin_to_viewport(Origin::new(-600, 20), size, viewport),
            Origin::new(-600, 20)
        );
    }

    #[test]
    fn clamp_origin_keeps_regular_windows_inside_viewport() {
        let viewport = IRect::new(0, 20, 1024, 768);
        let size = Size::new(400, 300);

        assert_eq!(
            clamp_origin_to_viewport(Origin::new(-100, 900), size, viewport),
            Origin::new(0, 468)
        );
    }

    fn setup_world_and_strip() -> (World, LayoutStrip, Vec<Entity>) {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        strip.append(entities[0]);
        strip.append(entities[1]);
        strip.append(entities[2]);

        (world, strip, entities)
    }

    #[test]
    fn strip_has_changed_window_matches_nested_entities() {
        let (mut world, mut strip, entities) = setup_world_and_strip();
        strip.stack(entities[1]).unwrap();
        strip.convert_to_tabs(entities[0], entities[1]).unwrap();

        let mut changed = EntityHashSet::default();
        changed.insert(entities[1]);

        assert!(strip_has_changed_window(&strip, &changed));

        changed.clear();
        changed.insert(world.spawn_empty().id());

        assert!(!strip_has_changed_window(&strip, &changed));
    }

    #[test]
    fn strip_window_contexts_capture_stack_membership_once() {
        let (mut world, mut strip, entities) = setup_world_and_strip();
        strip.stack(entities[1]).unwrap();
        let display_entity = world.spawn_empty().id();
        let strip_position = Origin::new(10, 20);
        let mut contexts = EntityHashMap::default();

        insert_strip_window_contexts(
            &mut contexts,
            &strip,
            strip_position,
            true,
            display_entity,
            false,
        );

        let stacked_leader = contexts.get(&entities[0]).unwrap();
        let stacked_follower = contexts.get(&entities[1]).unwrap();
        let single_window = contexts.get(&entities[2]).unwrap();

        assert_eq!(stacked_leader.strip_position, strip_position);
        assert_eq!(stacked_leader.display_entity, display_entity);
        assert!(stacked_leader.swiping);
        assert!(stacked_leader.stacked);
        assert!(stacked_follower.stacked);
        assert!(!single_window.stacked);
    }

    #[test]
    fn test_window_pane_index_of() {
        let (_world, strip, entities) = setup_world_and_strip();
        assert_eq!(strip.index_of(entities[0]).unwrap(), 0);
        assert_eq!(strip.index_of(entities[1]).unwrap(), 1);
        assert_eq!(strip.index_of(entities[2]).unwrap(), 2);
    }

    #[test]
    fn test_window_pane_swap() {
        let (_world, mut strip, entities) = setup_world_and_strip();
        strip.swap(0, 2);
        assert_eq!(strip.index_of(entities[2]).unwrap(), 0);
        assert_eq!(strip.index_of(entities[0]).unwrap(), 2);
    }

    #[test]
    fn test_window_pane_stack_and_unstack() {
        let (_world, mut strip, entities) = setup_world_and_strip();

        // Stack [1] onto [0]
        strip.stack(entities[1]).unwrap();
        assert_eq!(strip.len(), 2);
        assert_eq!(strip.index_of(entities[0]).unwrap(), 0);
        assert_eq!(strip.index_of(entities[1]).unwrap(), 0); // Both in the same panel

        // Check internal structure
        match strip.get(0).unwrap() {
            Column::Stack(stack) => {
                assert_eq!(stack.len(), 2);
                assert_eq!(stack[0], StackItem::Single(entities[0]));
                assert_eq!(stack[1], StackItem::Single(entities[1]));
            }
            Column::Single(_) | Column::Fullscren(_) | Column::Tabs(_) => {
                panic!("Expected a stack")
            }
        }

        // Unstack [0]
        strip.unstack(entities[0]).unwrap();
        assert_eq!(strip.len(), 3);
        assert_eq!(strip.index_of(entities[1]).unwrap(), 0);
        assert_eq!(strip.index_of(entities[0]).unwrap(), 1);
        assert_eq!(strip.index_of(entities[2]).unwrap(), 2);
    }

    #[test]
    fn test_pinned_placement() {
        // A 1000px display with a left pin over its first half.
        let bounds = IRect::new(0, 0, 1000, 800);
        let edge = IRect::new(0, 20, 1000, 800);
        let viewport = IRect::new(500, 20, 1000, 800);
        let left_pin = Some(500);
        let slot = |x: i32| IRect::new(x, 20, x + 500, 800);

        // The pinned window sits at its edge whatever the strip's offset.
        assert_eq!(
            pinned_placement(slot(-1234), true, left_pin, viewport, edge, bounds, 0),
            Some(Origin::new(0, 20))
        );
        // A window fully in the free pane is left to the usual placement.
        assert_eq!(
            pinned_placement(slot(500), false, left_pin, viewport, edge, bounds, 4),
            None
        );
        // One reaching into the pinned slice, even a little, is parked in the
        // bottom-right corner rather than shown over or behind the pin.
        let parked = Some(Origin::new(
            1000 - PARKED_STRIP_SLIVER,
            800 - PARKED_STRIP_SLIVER,
        ));
        assert_eq!(
            pinned_placement(slot(480), false, left_pin, viewport, edge, bounds, 4),
            parked
        );
        assert_eq!(
            pinned_placement(slot(-900), false, left_pin, viewport, edge, bounds, 4),
            parked
        );
        // Without a pin nothing changes.
        assert_eq!(
            pinned_placement(slot(480), false, None, viewport, edge, bounds, 4),
            None
        );
    }

    #[test]
    fn test_pin_takes_a_window_out_of_its_column_and_back() {
        let (_world, mut strip, e) = setup_world_and_strip();

        strip.pin(e[1]).unwrap();
        assert_eq!(
            strip.pinned(),
            Some(Pin {
                entity: e[1],
                index: 1
            })
        );
        assert_eq!(strip.len(), 2, "the pinned window owns no column");
        assert!(strip.index_of(e[1]).is_err());
        assert!(strip.contains(e[1]), "but still belongs to the strip");
        assert_eq!(strip.all_windows(), vec![e[0], e[2], e[1]]);
        let tops: Vec<_> = strip
            .columns_with_pin()
            .iter()
            .filter_map(Column::top)
            .collect();
        assert_eq!(
            tops,
            vec![e[1], e[0], e[2]],
            "a pin reads as the first column"
        );

        assert_eq!(strip.unpin(), Some(e[1]));
        assert_eq!(strip.pinned(), None);
        assert_eq!(strip.index_of(e[1]).unwrap(), 1, "back where it came from");
    }

    #[test]
    fn test_pinning_another_window_returns_the_first() {
        let (_world, mut strip, e) = setup_world_and_strip();

        strip.pin(e[0]).unwrap();
        // e[2] is at index 1 now; e[0] goes back in front of it.
        strip.pin(e[2]).unwrap();
        assert_eq!(
            strip.pinned().map(|pin| (pin.entity, pin.index)),
            Some((e[2], 2))
        );
        assert_eq!(strip.index_of(e[0]).unwrap(), 0);
        assert_eq!(strip.index_of(e[1]).unwrap(), 1);
        assert_eq!(strip.unpin(), Some(e[2]));
        assert_eq!(strip.index_of(e[2]).unwrap(), 2);
    }

    #[test]
    fn test_removing_the_pinned_window_clears_the_pin() {
        let (_world, mut strip, e) = setup_world_and_strip();

        strip.pin(e[2]).unwrap();
        strip.remove(e[2]);
        assert_eq!(strip.pinned(), None);
        assert!(!strip.contains(e[2]));
        assert_eq!(strip.len(), 2);
    }

    #[test]
    fn test_binpack() {
        const MIN_HEIGHT: i32 = 100;
        let heights = [300, 300, 300, 300];

        let out = binpack_heights(&heights, MIN_HEIGHT, 1500).unwrap();
        assert_eq!(out, vec![300, 300, 300, 600]);

        let out = binpack_heights(&heights, MIN_HEIGHT, 1024).unwrap();
        assert_eq!(out, vec![300, 300, 300, 124]);

        let out = binpack_heights(&heights, MIN_HEIGHT, 800).unwrap();
        assert_eq!(out, vec![300, 300, 100, 100]);

        let out = binpack_heights(&heights, MIN_HEIGHT, 440).unwrap();
        assert_eq!(out, vec![110, 110, 110, 110]);

        let out = binpack_heights(&heights, MIN_HEIGHT, 390);
        assert_eq!(out, None);
    }

    #[test]
    fn test_layout_positioning() {
        let mut world = World::new();
        let entities = world
            .spawn_batch(vec![(), (), (), ()])
            .collect::<Vec<Entity>>();
        let sizes = [
            IRect::new(0, 0, 300, 300),
            IRect::new(0, 0, 300, 300),
            IRect::new(0, 0, 300, 300),
            IRect::new(0, 0, 300, 300),
        ];

        let mut strip = LayoutStrip::default();
        strip.append(entities[0]);
        strip.append(entities[1]);
        strip.append(entities[2]);
        strip.append(entities[3]);

        _ = strip.stack(entities[2]);
        let get_window_frame = |_| Some(sizes[0]);
        let out = strip
            .relative_positions(500, &get_window_frame)
            .collect::<Vec<_>>();

        let xpos = out.iter().map(|(_, frame)| frame.min.x).collect::<Vec<_>>();
        assert_eq!(xpos, vec![0, 300, 300, 600]);

        let height = out
            .iter()
            .map(|(_, frame)| frame.height())
            .collect::<Vec<_>>();
        assert_eq!(height, vec![500, 300, 200, 500]);
    }

    /// Every single-column window must fill the full viewport height.
    #[test]
    fn test_layout_singles_get_full_viewport_height() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }

        let get_window_frame = |_| Some(IRect::new(0, 0, 300, 400));
        let out: Vec<_> = strip.relative_positions(800, &get_window_frame).collect();

        assert_eq!(out.len(), 3);
        for (_, f) in &out {
            assert_eq!(f.height(), 800, "single window should fill viewport height");
            assert_eq!(f.min.y, 0);
        }
        // x positions: 0, 300, 600
        let xs: Vec<_> = out.iter().map(|(_, f)| f.min.x).collect();
        assert_eq!(xs, vec![0, 300, 600]);
    }

    /// Stacked windows share the viewport height; all use the top window's width.
    #[test]
    fn test_layout_stack_shares_height_and_width() {
        let mut world = World::new();
        let entities = world
            .spawn_batch(vec![(), (), (), ()])
            .collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        // Stack e1, e2 onto e0: [Stack(e0, e1, e2), Single(e3)]
        strip.stack(entities[1]).unwrap();
        strip.stack(entities[2]).unwrap();

        // Give the master (e0) a distinct width so we can verify children
        // adopt it. Here e0 is 500px while its stacked children are 300px;
        // children must widen to the master's 500, not keep their own width.
        let get_window_frame = |e: Entity| {
            if e == entities[0] {
                Some(IRect::new(0, 0, 500, 200))
            } else if e == entities[1] || e == entities[2] {
                Some(IRect::new(0, 0, 300, 200))
            } else {
                Some(IRect::new(0, 0, 400, 500))
            }
        };

        let out: Vec<_> = strip.relative_positions(600, &get_window_frame).collect();
        assert_eq!(out.len(), 4);

        // Every window in the stacked column must adopt the master's width.
        for e in [entities[0], entities[1], entities[2]] {
            let frame = out.iter().find(|(entity, _)| *entity == e).unwrap().1;
            assert_eq!(
                frame.width(),
                500,
                "stacked window must share the master's (top) width"
            );
        }

        // Stacked heights should sum to viewport height.
        let stack_heights: i32 = out
            .iter()
            .filter(|(e, _)| *e != entities[3])
            .map(|(_, f)| f.height())
            .sum();
        assert_eq!(stack_heights, 600, "stack heights must sum to viewport");

        // Stacked y positions should be contiguous from 0.
        let stack_frames: Vec<_> = out
            .iter()
            .filter(|(e, _)| *e != entities[3])
            .map(|(_, f)| *f)
            .collect();
        assert_eq!(stack_frames[0].min.y, 0);
        assert_eq!(stack_frames[0].max.y, stack_frames[1].min.y);
        assert_eq!(stack_frames[1].max.y, stack_frames[2].min.y);
        assert_eq!(stack_frames[2].max.y, 600);

        // e3 (single) gets full viewport height.
        let e3_frame = out.iter().find(|(e, _)| *e == entities[3]).unwrap().1;
        assert_eq!(e3_frame.height(), 600);
    }

    #[test]
    fn test_toggle_tabbed_display_marks_and_unmarks_all_stack_members() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1]).unwrap();
        strip.stack(entities[2]).unwrap();

        assert!(entities.iter().all(|&e| !strip.is_tabbed_display(e)));

        let now_tabbed = strip.toggle_tabbed_display(entities[1]);
        assert_eq!(now_tabbed, Some(true));
        assert!(entities.iter().all(|&e| strip.is_tabbed_display(e)));

        let now_tabbed = strip.toggle_tabbed_display(entities[0]);
        assert_eq!(now_tabbed, Some(false));
        assert!(entities.iter().all(|&e| !strip.is_tabbed_display(e)));
    }

    #[test]
    fn test_toggle_tabbed_display_noop_on_single_column() {
        let mut world = World::new();
        let entity = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(entity);

        assert_eq!(
            strip.toggle_tabbed_display(entity),
            None,
            "toggling a lone Single column must be a no-op, not report 'off'"
        );
        assert!(!strip.is_tabbed_display(entity));
    }

    #[test]
    fn test_tabbed_stack_shares_full_column_frame() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1]).unwrap();
        strip.stack(entities[2]).unwrap();
        strip.toggle_tabbed_display(entities[1]);

        let get_window_frame = |_| Some(IRect::new(0, 0, 400, 300));
        let out: Vec<_> = strip.relative_positions(700, &get_window_frame).collect();

        assert_eq!(out.len(), 3);
        for (_, frame) in &out {
            assert_eq!(frame.min.y, 0, "every tab must start at the column's top");
            assert_eq!(
                frame.height(),
                700,
                "every tab must fill the full column height"
            );
            assert_eq!(frame.width(), 400);
        }
        // All three must be at the identical x too (same column slot).
        let xs: std::collections::HashSet<_> = out.iter().map(|(_, f)| f.min.x).collect();
        assert_eq!(xs.len(), 1, "every tab must share the same column x");
    }

    #[test]
    fn test_tabbed_stack_untoggle_restores_split_heights() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1]).unwrap();
        strip.stack(entities[2]).unwrap();

        let get_window_frame = |_| Some(IRect::new(0, 0, 400, 200));

        strip.toggle_tabbed_display(entities[1]);
        strip.toggle_tabbed_display(entities[1]);

        let out: Vec<_> = strip.relative_positions(600, &get_window_frame).collect();
        let heights: Vec<_> = out.iter().map(|(_, f)| f.height()).collect();
        assert_eq!(
            heights.iter().sum::<i32>(),
            600,
            "heights must fill the viewport"
        );
        assert!(
            heights.iter().any(|&h| h != 600),
            "split display must not leave every window at full column height"
        );
    }

    /// Regression: an earlier version of tabbed-display support reordered
    /// the outer `Vec<StackItem>` on every focus change (mirroring how
    /// native-tab `Column::move_to_front` reorders `StackItem::Tabs`), so
    /// `Column::top()` would track the active tab. That broke cycling:
    /// `get_window_in_direction`'s North/South arms walk the stack purely by
    /// stable index, so reordering it out from under them made focus jump
    /// unpredictably instead of advancing. Tabbed-display columns must never
    /// reorder — `Column::top()` intentionally stays whatever the first item
    /// was, and the true "active tab" is tracked only by `FocusedMarker`.
    #[test]
    fn test_toggle_tabbed_display_never_reorders_the_stack() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1]).unwrap();
        strip.stack(entities[2]).unwrap();
        strip.toggle_tabbed_display(entities[1]);

        let index = strip.index_of(entities[2]).unwrap();
        let Column::Stack(items) = strip.get(index).unwrap() else {
            panic!("expected a Stack column");
        };
        let order: Vec<_> = items.iter().filter_map(StackItem::top).collect();
        assert_eq!(
            order, entities,
            "toggling tabbed display must not reorder the stack"
        );
    }

    #[test]
    fn test_tab_display_sibling_falls_back_at_ends() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1]).unwrap();
        strip.stack(entities[2]).unwrap();
        strip.toggle_tabbed_display(entities[1]);

        assert_eq!(strip.tab_display_sibling(entities[0]), Some(entities[1]));
        assert_eq!(strip.tab_display_sibling(entities[1]), Some(entities[2]));
        // Last item falls back to the previous one instead of wrapping.
        assert_eq!(strip.tab_display_sibling(entities[2]), Some(entities[1]));
    }

    #[test]
    fn test_removing_from_tabbed_stack_collapsing_to_single_clears_membership() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1]).unwrap();
        strip.toggle_tabbed_display(entities[1]);
        assert!(strip.is_tabbed_display(entities[0]));

        strip.remove(entities[1]);

        assert!(
            !strip.is_tabbed_display(entities[0]),
            "a lone surviving window can't remain a tabbed display"
        );
        let index = strip.index_of(entities[0]).unwrap();
        assert!(matches!(strip.get(index).unwrap(), Column::Single(_)));
    }

    #[test]
    fn test_tabs_in_stack() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();
        let e3 = world.spawn_empty().id();
        let e4 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e1);
        strip.append(e2);
        strip.append(e3);

        // [Single(e1), Single(e2), Single(e3)]
        strip.stack(e2).unwrap();
        // [Stack([Single(e1), Single(e2)]), Single(e3)]

        // Convert e1 (in stack) to tabs with e4
        strip.convert_to_tabs(e1, e4).unwrap();
        // [Stack([Tabs([e1, e4]), Single(e2)]), Single(e3)]

        assert_eq!(strip.len(), 2);
        match strip.get(0).unwrap() {
            Column::Stack(items) => {
                assert_eq!(items.len(), 2);
                match &items[0] {
                    StackItem::Tabs(tabs) => assert_eq!(tabs, &vec![e4, e1]),
                    StackItem::Single(_) => panic!("Expected Tabs in stack"),
                }
            }
            _ => panic!("Expected Stack"),
        }

        // relative_positions should yield e1, e4 (same frame) and e2
        let get_window_frame = |_| Some(IRect::new(0, 0, 100, 100));
        let out: Vec<_> = strip.relative_positions(400, &get_window_frame).collect();

        // We expect e1, e4, e2 from the first column, and e3 from the second.
        assert_eq!(out.len(), 4);

        let e1_frame = out.iter().find(|(e, _)| *e == e1).unwrap().1;
        let e4_frame = out.iter().find(|(e, _)| *e == e4).unwrap().1;
        let e2_frame = out.iter().find(|(e, _)| *e == e2).unwrap().1;

        assert_eq!(e1_frame, e4_frame);
        assert_eq!(e1_frame.max.y, e2_frame.min.y);
    }

    /// Unstacking a window from a stack gives it its own column with full height.
    #[test]
    fn test_layout_unstack_gives_full_height() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        // [Stack(e0, e1), Single(e2)]
        strip.stack(entities[1]).unwrap();

        let get_window_frame = |_| Some(IRect::new(0, 0, 300, 250));

        // Before unstack: e0 and e1 share 500px height.
        let out: Vec<_> = strip.relative_positions(500, &get_window_frame).collect();
        let e1_height = out
            .iter()
            .find(|(e, _)| *e == entities[1])
            .unwrap()
            .1
            .height();
        assert!(e1_height < 500, "stacked e1 should not have full height");

        // Unstack e1: [Single(e0), Single(e1), Single(e2)]
        strip.unstack(entities[1]).unwrap();
        assert_eq!(strip.len(), 3);

        let out: Vec<_> = strip.relative_positions(500, &get_window_frame).collect();
        for (_, f) in &out {
            assert_eq!(
                f.height(),
                500,
                "after unstack every single column gets full viewport height"
            );
        }
    }

    /// Re-stacking after unstack restores shared height distribution.
    #[test]
    fn test_layout_restack_restores_shared_heights() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        strip.append(entities[0]);
        strip.append(entities[1]);

        let get_window_frame = |_| Some(IRect::new(0, 0, 300, 250));

        // Stack: [Stack(e0, e1)]
        strip.stack(entities[1]).unwrap();
        let out: Vec<_> = strip.relative_positions(500, &get_window_frame).collect();
        let heights: Vec<_> = out.iter().map(|(_, f)| f.height()).collect();
        assert_eq!(heights.iter().sum::<i32>(), 500);
        assert_eq!(heights.len(), 2);

        // Unstack: [Single(e0), Single(e1)]
        strip.unstack(entities[1]).unwrap();
        let out: Vec<_> = strip.relative_positions(500, &get_window_frame).collect();
        for (_, f) in &out {
            assert_eq!(f.height(), 500);
        }

        // Re-stack: [Stack(e0, e1)] — e1 stacks onto left neighbor e0
        strip.stack(entities[1]).unwrap();
        let out: Vec<_> = strip.relative_positions(500, &get_window_frame).collect();
        let heights: Vec<_> = out.iter().map(|(_, f)| f.height()).collect();
        assert_eq!(heights.iter().sum::<i32>(), 500);
        assert_eq!(heights.len(), 2);
    }

    /// When window frames include padding (logical frame is wider than the visual
    /// window), columns must be placed edge-to-edge using the full logical width.
    /// This ensures the visual gap between windows equals the sum of their padding.
    #[test]
    fn test_column_positions_with_padded_frames() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }

        // Simulate windows with padding=8: logical width = OS_width + 2*8.
        // Window 0: OS width 284, logical width 300
        // Window 1: OS width 384, logical width 400
        // Window 2: OS width 484, logical width 500
        let padded_frames = [
            IRect::new(0, 0, 300, 600), // logical frame with padding included
            IRect::new(0, 0, 400, 600),
            IRect::new(0, 0, 500, 600),
        ];

        let get_window_frame = |e: Entity| {
            if e == entities[0] {
                Some(padded_frames[0])
            } else if e == entities[1] {
                Some(padded_frames[1])
            } else {
                Some(padded_frames[2])
            }
        };

        let out: Vec<_> = strip.relative_positions(600, &get_window_frame).collect();
        assert_eq!(out.len(), 3);

        // Columns must be edge-to-edge: each column starts where the previous ends.
        let xs: Vec<_> = out.iter().map(|(_, f)| f.min.x).collect();
        assert_eq!(
            xs,
            vec![0, 300, 700],
            "columns must be edge-to-edge using logical widths"
        );

        // Right edge of each window must equal left edge of the next.
        for i in 0..out.len() - 1 {
            assert_eq!(
                out[i].1.max.x,
                out[i + 1].1.min.x,
                "window {} right edge must equal window {} left edge",
                i,
                i + 1
            );
        }
    }

    /// Frames with no padding (padding=0) should still produce edge-to-edge layout.
    #[test]
    fn test_column_positions_no_padding() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }

        let get_window_frame = |_| Some(IRect::new(0, 0, 300, 600));

        let out: Vec<_> = strip.relative_positions(600, &get_window_frame).collect();
        let xs: Vec<_> = out.iter().map(|(_, f)| f.min.x).collect();
        assert_eq!(xs, vec![0, 300, 600]);

        // No gaps or overlaps.
        for i in 0..out.len() - 1 {
            assert_eq!(out[i].1.max.x, out[i + 1].1.min.x);
        }
    }

    #[test]
    fn test_convert_to_tabs() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();
        let e3 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e1);
        strip.append(e3);

        // Convert e1 to a tab group with follower e2
        strip.convert_to_tabs(e1, e2).unwrap();

        assert_eq!(strip.len(), 2);
        match strip.get(0).unwrap() {
            Column::Tabs(tabs) => {
                assert_eq!(tabs, vec![e2, e1]);
            }
            _ => panic!("Expected Tabs column"),
        }

        // Add another tab e4
        let e4 = world.spawn_empty().id();
        strip.convert_to_tabs(e1, e4).unwrap();
        assert_eq!(strip.len(), 2);
        match strip.get(0).unwrap() {
            Column::Tabs(tabs) => {
                assert_eq!(tabs, vec![e4, e2, e1]);
            }
            _ => panic!("Expected Tabs column"),
        }
    }

    #[test]
    fn test_remove_from_tabs() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();
        let e3 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e1);
        strip.convert_to_tabs(e1, e2).unwrap();
        strip.convert_to_tabs(e1, e3).unwrap();

        assert_eq!(strip.len(), 1);

        // Remove e2 (follower)
        strip.remove(e2);
        assert_eq!(strip.len(), 1);
        match strip.get(0).unwrap() {
            Column::Tabs(tabs) => assert_eq!(tabs, vec![e3, e1]),
            _ => panic!(),
        }

        // Remove e1 (leader)
        strip.remove(e1);
        assert_eq!(strip.len(), 1);
        // Should convert back to Single since only e3 remains
        match strip.get(0).unwrap() {
            Column::Single(id) => assert_eq!(id, e3),
            _ => panic!("Expected Single column after removing all but one tab"),
        }
    }

    #[test]
    fn test_tab_group_returns_all_siblings() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();
        let e3 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e1);
        strip.convert_to_tabs(e1, e2).unwrap();
        strip.append(e3);

        assert_eq!(strip.tab_group(e1), Some(vec![e2, e1]));
        assert_eq!(strip.tab_group(e2), Some(vec![e2, e1]));
        assert_eq!(strip.tab_group(e3), None);
    }

    #[test]
    fn test_append_tab_group_merges_existing_members_without_duplicate_columns() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();
        let e3 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e2);
        strip.append(e3);

        strip.append_tab_group(&[e1, e2]);

        assert_eq!(strip.len(), 2);
        match strip.get(0).unwrap() {
            Column::Tabs(tabs) => assert_eq!(tabs, vec![e1, e2]),
            _ => panic!("Expected merged Tabs column"),
        }
        assert_eq!(strip.index_of(e1).unwrap(), 0);
        assert_eq!(strip.index_of(e2).unwrap(), 0);
        assert_eq!(strip.index_of(e3).unwrap(), 1);
        assert_eq!(strip.all_windows(), vec![e1, e2, e3]);
    }

    #[test]
    fn test_tab_relative_positions_use_stable_slot_representative() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e1);
        strip.convert_to_tabs(e1, e2).unwrap();
        strip
            .get_column_mut(0)
            .expect("tab column")
            .move_to_front(e2);

        let get_window_frame = |entity| {
            if entity == e1 {
                Some(IRect::new(0, 0, 300, 600))
            } else {
                Some(IRect::new(900, 0, 1200, 400))
            }
        };

        let out = strip
            .relative_positions(600, &get_window_frame)
            .collect::<Vec<_>>();

        assert_eq!(out.len(), 2);
        assert!(
            out.iter()
                .all(|(_, frame)| *frame == IRect::new(0, 0, 300, 600))
        );
    }

    #[test]
    fn test_overlapping_frame_strategy_simulation() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e1);

        // Simulate detection logic from spawn_window_trigger
        let leader_match = Some(e1); // Mocked match from frame comparison

        if let Some(leader) = leader_match {
            strip.convert_to_tabs(leader, e2).unwrap();
        } else {
            strip.append(e2);
        }

        assert_eq!(strip.len(), 1);
        match strip.get(0).unwrap() {
            Column::Tabs(tabs) => assert_eq!(tabs, vec![e2, e1]),
            _ => panic!(),
        }
    }

    // Mirrors the real `detect_tabbed_windows` flow: spawn_window_trigger
    // appends the new window to the strip first, and only then does the
    // tab detector merge it into the leader's column. Before the fix, the
    // follower was left in both columns, and right_neighbour from the
    // duplicated entity would self-loop because index_of returned the Tabs
    // column index, while the column at the next index was the orphaned
    // Single(follower).
    #[test]
    fn test_convert_to_tabs_removes_pre_existing_follower_column() {
        let mut world = World::new();
        let leader = world.spawn_empty().id();
        let follower = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(leader);
        strip.append(follower);

        strip.convert_to_tabs(leader, follower).unwrap();

        assert_eq!(
            strip.len(),
            1,
            "follower must not remain in its own column after being tabbed onto leader",
        );
        match strip.get(0).unwrap() {
            Column::Tabs(tabs) => assert_eq!(tabs, vec![follower, leader]),
            other => panic!("expected Tabs column, got {other:?}"),
        }
    }

    #[test]
    fn test_convert_to_tabs_no_self_loop_on_neighbour() {
        let mut world = World::new();
        let a = world.spawn_empty().id();
        let leader = world.spawn_empty().id();
        let follower = world.spawn_empty().id();
        let b = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(a);
        strip.append(leader);
        strip.append(follower);
        strip.append(b);

        strip.convert_to_tabs(leader, follower).unwrap();

        // Both leader-as-focus and follower-as-focus must navigate to `b`
        // east, not back onto themselves.
        assert_eq!(strip.right_neighbour(leader), Some(b));
        assert_eq!(strip.right_neighbour(follower), Some(b));
        assert_eq!(strip.left_neighbour(leader), Some(a));
        assert_eq!(strip.left_neighbour(follower), Some(a));
    }

    #[test]
    fn test_convert_to_tabs_handles_follower_left_of_leader() {
        let mut world = World::new();
        let follower = world.spawn_empty().id();
        let leader = world.spawn_empty().id();
        let b = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(follower);
        strip.append(leader);
        strip.append(b);

        strip.convert_to_tabs(leader, follower).unwrap();

        assert_eq!(strip.len(), 2);
        match strip.get(0).unwrap() {
            Column::Tabs(tabs) => assert_eq!(tabs, vec![follower, leader]),
            other => panic!("expected Tabs column, got {other:?}"),
        }
        assert_eq!(strip.right_neighbour(leader), Some(b));
        assert_eq!(strip.right_neighbour(follower), Some(b));
    }
}

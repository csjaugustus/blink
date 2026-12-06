use std::collections::HashMap;
use std::time::Duration;

use bevy::app::{App, Plugin, PostUpdate, Update};
use bevy::ecs::component::Component;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::{Add, Remove};
use bevy::ecs::message::{Message, MessageReader, MessageWriter};
use bevy::ecs::observer::On;
use bevy::ecs::query::{Added, Has, With, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::schedule::{IntoScheduleConfigs as _, SystemCondition as _};
use bevy::ecs::system::{Commands, NonSend, Populated, Query, Res, ResMut, Single, SystemParam};
use bevy::math::{IRect, IVec2};
use bevy::prelude::Event as BevyEvent;
use bevy::time::Time;
use bevy::time::common_conditions::on_timer;
use std::pin::Pin;
use tracing::{Level, debug, error, info, instrument, trace, warn};

use super::{FocusedMarker, MouseHeldMarker, SystemTheme, Timeout, Unmanaged, VerifyFocus};
use crate::commands::{Command, Direction, Operation};
use crate::config::Config;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::params::{ActiveDisplay, GlobalState, WindowCtx, Windows};
use crate::ecs::scroll::{PageGestureState, PageInFlight};
use crate::ecs::workspace::RestoreFocusMarker;
use crate::ecs::{
    ActiveWorkspaceMarker, Bounds, Position, RaiseWindow, RepositionMarker, ReshuffleAroundMarker,
    ResizeMarker, Scrolling, SendMessageTrigger, SpawnCommandsExt, StrayFocusEvent,
    VerifyWindowSize,
};
use crate::events::{Event, InputEvent};
use crate::manager::{Application, Display, Origin, Window, WindowManager, origin_from};
use crate::platform::WorkspaceId;
use crate::util::round_px;

const REFRESH_WINDOW_CHECK_FREQ_MS: u64 = 1000;
pub(crate) const VERIFY_FOCUS_TIMEOUT: Duration = Duration::from_millis(300);

type MouseFocusStrips<'w, 's> = Query<
    'w,
    's,
    (
        &'static LayoutStrip,
        &'static ChildOf,
        Option<&'static Scrolling>,
        Has<ActiveWorkspaceMarker>,
        &'static Position,
        Option<&'static RepositionMarker>,
    ),
>;

#[derive(Default)]
pub struct TierMemory {
    pub last_managed: Option<Entity>,
    pub last_floating: Option<Entity>,
}

/// Keyed by `WorkspaceId` so toggling on one Space can't reach a window last
/// focused on another. Cleared on entity despawn (`forget`) so recycled
/// Entity IDs can't resolve to the wrong window, and on workspace despawn
/// (`forget_workspace`) to bound the map.
#[derive(Default, Resource)]
pub struct FocusHistory {
    by_workspace: HashMap<WorkspaceId, TierMemory>,
}

impl FocusHistory {
    pub fn record(
        &mut self,
        workspace: WorkspaceId,
        entity: Entity,
        unmanaged: Option<&Unmanaged>,
    ) {
        let slot = self.by_workspace.entry(workspace).or_default();
        match unmanaged {
            None => slot.last_managed = Some(entity),
            Some(Unmanaged::Floating) => slot.last_floating = Some(entity),
            Some(_) => {}
        }
    }

    pub fn last_managed(&self, workspace: WorkspaceId) -> Option<Entity> {
        self.by_workspace
            .get(&workspace)
            .and_then(|t| t.last_managed)
    }

    pub fn last_floating(&self, workspace: WorkspaceId) -> Option<Entity> {
        self.by_workspace
            .get(&workspace)
            .and_then(|t| t.last_floating)
    }

    pub fn forget(&mut self, entity: Entity) {
        for slot in self.by_workspace.values_mut() {
            if slot.last_managed == Some(entity) {
                slot.last_managed = None;
            }
            if slot.last_floating == Some(entity) {
                slot.last_floating = None;
            }
        }
    }

    pub fn forget_workspace(&mut self, workspace: WorkspaceId) {
        self.by_workspace.remove(&workspace);
    }
}

pub struct FocusEventsPlugin;

#[derive(Message)]
pub(crate) struct PageHapticRequest;

/// Which way the last move left or right along the strip went. When the
/// focused window closes, focus carries on that way if there is a column
/// there, else turns back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Resource)]
pub enum StripHeading {
    #[default]
    West,
    East,
}

impl StripHeading {
    /// The heading `operation` sets, if it moves focus or a window along the
    /// strip. A jump to the first or last column heads that way.
    pub(crate) fn of(operation: &Operation) -> Option<Self> {
        match operation {
            Operation::Focus(direction) | Operation::Swap(direction) => match direction {
                Direction::West | Direction::First => Some(Self::West),
                Direction::East | Direction::Last => Some(Self::East),
                _ => None,
            },
            _ => None,
        }
    }
}

/// Records the heading of each move along the strip.
fn track_strip_heading(mut messages: MessageReader<Event>, mut heading: ResMut<StripHeading>) {
    let latest = messages
        .read()
        .filter_map(|event| match event {
            Event::Command {
                command: Command::Window(operation),
            } => StripHeading::of(operation),
            _ => None,
        })
        .last();
    if let Some(latest) = latest
        && *heading != latest
    {
        *heading = latest;
    }
}

impl Plugin for FocusEventsPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<FocusHistory>();
        app.init_resource::<KeyboardIntent>();
        app.init_resource::<LastPointer>();
        app.init_resource::<PendingSpot>();
        app.init_resource::<PointerRide>();
        app.init_resource::<StripHeading>();
        app.add_message::<PageHapticRequest>();
        app.add_systems(
            Update,
            track_strip_heading
                .run_if(bevy::ecs::schedule::common_conditions::on_message::<Event>)
                .in_set(super::UpdateSet::Events),
        );
        app.add_systems(
            Update,
            (
                detect_focus_rejection.in_set(super::UpdateSet::Events),
                fix_window_size_on_focus.in_set(super::UpdateSet::Focus),
                autocenter_window_on_focus
                    .in_set(super::UpdateSet::Layout)
                    .after(super::layout::layout_strip_changed)
                    .before(super::layout::reshuffle_layout_strip),
            ),
        );
        // Before the command a key binding sends moves focus, so the focus
        // it moves (and the window it leaves) is known to be the keyboard's.
        app.add_systems(
            bevy::app::PreUpdate,
            (
                note_keybinds
                    .in_set(super::PreUpdateSet::Demux)
                    .run_if(bevy::ecs::schedule::common_conditions::on_message::<Event>),
                // Also before commands move focus: a move of the mouse made
                // before a key is pressed counts for the window focused then.
                remember_pointer
                    .in_set(super::PreUpdateSet::Demux)
                    .after(super::systems::demux_input_events)
                    .after(note_keybinds)
                    .run_if(
                        bevy::ecs::schedule::common_conditions::on_message::<InputEvent>
                            .or_eager(|last: Res<LastPointer>| last.1.is_some())
                            .or_eager(|pending: Res<PendingSpot>| pending.0.is_some()),
                    ),
            ),
        );
        app.add_systems(
            PostUpdate,
            (
                complete_page_focus
                    .in_set(super::PostUpdateSet::Ui)
                    .run_if(|paging: Res<PageGestureState>| paging.in_flight.is_some()),
                play_page_haptic
                    .in_set(super::PostUpdateSet::Ui)
                    .after(complete_page_focus)
                    .run_if(
                        bevy::ecs::schedule::common_conditions::on_message::<PageHapticRequest>,
                    ),
                clear_pending_focus_layout.in_set(super::PostUpdateSet::Bookkeeping),
                mouse_follows_focus.in_set(super::PostUpdateSet::Ui),
                ride_pointer
                    .in_set(super::PostUpdateSet::Ui)
                    .after(mouse_follows_focus)
                    .run_if(|ride: Res<PointerRide>| ride.0.is_some()),
                recover_lost_focus
                    .in_set(super::PostUpdateSet::Bookkeeping)
                    .run_if(on_timer(Duration::from_millis(
                        REFRESH_WINDOW_CHECK_FREQ_MS,
                    ))),
            ),
        );
        app.add_observer(dim_remove_window_trigger)
            .add_observer(dim_window_trigger)
            .add_observer(maintain_focus_singleton)
            .add_observer(maintain_verify_focus_singleton)
            .add_observer(virtual_strip_activated)
            .add_observer(stray_focus_observer)
            .add_observer(focus_window_trigger)
            .add_observer(raise_window_trigger);
    }
}

fn complete_page_focus(
    focused: Query<Entity, Added<FocusedMarker>>,
    mut paging: ResMut<PageGestureState>,
    time: Res<Time>,
    config: Res<Config>,
    mut haptics: MessageWriter<PageHapticRequest>,
) {
    let Some(PageInFlight::AwaitingFocus { target, deadline }) = paging.in_flight else {
        return;
    };
    if focused.iter().any(|entity| entity == target) {
        paging.in_flight = None;
        if config.swipe_gesture_haptics() {
            haptics.write(PageHapticRequest);
        }
    } else if let Some(deadline) = deadline {
        if time.elapsed() >= deadline {
            paging.reset();
        }
    } else {
        paging.in_flight = Some(PageInFlight::AwaitingFocus {
            target,
            deadline: Some(time.elapsed() + VERIFY_FOCUS_TIMEOUT),
        });
    }
}

fn play_page_haptic(
    mut requests: MessageReader<PageHapticRequest>,
    platform: Option<NonSend<Pin<Box<crate::platform::PlatformCallbacks>>>>,
) {
    for _ in requests.read() {
        if let Some(platform) = &platform {
            crate::platform::haptics::page_changed(platform.main_thread_marker);
        }
    }
}

#[cfg(test)]
mod paging_tests {
    use super::*;
    use bevy::MinimalPlugins;
    use bevy::ecs::message::{MessageCursor, Messages};

    #[test]
    fn delayed_page_confirmation_requests_one_haptic() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.init_resource::<PageGestureState>();
        app.insert_resource(Config::default());
        app.add_message::<PageHapticRequest>();
        app.add_systems(PostUpdate, complete_page_focus);

        let target = app.world_mut().spawn_empty().id();
        app.world_mut().resource_mut::<PageGestureState>().in_flight =
            Some(PageInFlight::AwaitingFocus {
                target,
                deadline: Some(Duration::from_secs(1)),
            });
        app.update();
        assert!(
            app.world()
                .resource::<PageGestureState>()
                .in_flight
                .is_some()
        );

        app.world_mut().entity_mut(target).insert(FocusedMarker);
        app.update();
        assert!(
            app.world()
                .resource::<PageGestureState>()
                .in_flight
                .is_none()
        );
        let mut cursor = MessageCursor::<PageHapticRequest>::default();
        assert_eq!(
            cursor
                .read(app.world().resource::<Messages<PageHapticRequest>>())
                .count(),
            1
        );
        app.update();
        assert_eq!(
            cursor
                .read(app.world().resource::<Messages<PageHapticRequest>>())
                .count(),
            0
        );
    }

    #[test]
    fn timed_out_page_confirmation_requests_no_haptic() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.init_resource::<PageGestureState>();
        app.insert_resource(Config::default());
        app.add_message::<PageHapticRequest>();
        app.add_systems(PostUpdate, complete_page_focus);

        let target = app.world_mut().spawn_empty().id();
        app.world_mut().resource_mut::<PageGestureState>().in_flight =
            Some(PageInFlight::AwaitingFocus {
                target,
                deadline: Some(Duration::ZERO),
            });
        app.update();
        assert!(
            app.world()
                .resource::<PageGestureState>()
                .in_flight
                .is_none()
        );
        let mut cursor = MessageCursor::<PageHapticRequest>::default();
        assert_eq!(
            cursor
                .read(app.world().resource::<Messages<PageHapticRequest>>())
                .count(),
            0
        );
    }
}

#[derive(BevyEvent)]
pub(super) struct FocusWindow {
    pub entity: Entity,
    pub raise: bool,
}

/// Protects command focus until its pending layout has queued movement targets.
#[derive(Component)]
pub(crate) struct PendingFocusLayout;

fn clear_pending_focus_layout(
    pending: Populated<Entity, (With<PendingFocusLayout>, Without<ReshuffleAroundMarker>)>,
    mut commands: Commands,
) {
    for entity in pending {
        commands.entity(entity).try_remove::<PendingFocusLayout>();
    }
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
fn maintain_focus_singleton(
    trigger: On<Add, FocusedMarker>,
    windows: Query<(Entity, Has<FocusedMarker>), With<Window>>,
    mut config: GlobalState,
    mut commands: Commands,
) {
    let focused_entity = trigger.event().entity;

    for (entity, focused) in windows {
        if focused
            && entity != focused_entity
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            debug!("window {entity} lost focus.");
            entity_commands.try_remove::<FocusedMarker>();
        }
    }

    // Check if the reshuffle was caused by a keyboard switch or mouse move.
    // Skip reshuffle if caused by mouse - because then it won't center.
    if config.ffm_flag().is_none() {
        config.set_skip_reshuffle(false);
        commands
            .entity(focused_entity)
            .try_insert(PendingFocusLayout);
    }
    config.set_ffm_flag(None);
}

/// Whether two windows are members of one native tab group: the app shows one
/// of them at a time, and focusing any of them can leave the focus on the one
/// the app decided to show.
///
/// The strip knows the ones it has already grouped. The rest are recognised the
/// same way [`super::systems::detect_tabbed_windows`] recognises them in the
/// first place: same app, same frame.
fn shares_a_tab_group(
    workspaces: &Query<(Entity, &mut LayoutStrip)>,
    windows: &Windows,
    target: Entity,
    actual: Entity,
) -> bool {
    if workspaces.iter().any(|(_, strip)| {
        strip
            .tab_group(target)
            .is_some_and(|group| group.contains(&actual))
    }) {
        return true;
    }

    let parent_of = |entity: Entity| {
        windows
            .get(entity)
            .and_then(|window| windows.find_parent(window.id()))
            .map(|(_, _, parent)| parent)
    };
    let (Some(target_app), Some(actual_app)) = (parent_of(target), parent_of(actual)) else {
        return false;
    };
    if target_app != actual_app {
        return false;
    }

    windows
        .frame(target)
        .zip(windows.frame(actual))
        .is_some_and(|(target_frame, actual_frame)| {
            target_frame.min.chebyshev_distance(actual_frame.min) <= 1
                && target_frame.size().chebyshev_distance(actual_frame.size()) <= 1
        })
}

#[instrument(level = Level::DEBUG, skip_all, fields(focused))]
pub(super) fn fix_window_size_on_focus(
    focused: Single<(Entity, Has<VerifyWindowSize>), Added<FocusedMarker>>,
    mut windows: Query<(&mut Window, &mut Bounds, Has<ResizeMarker>)>,
    mut commands: Commands,
) {
    let (entity, verify_size) = *focused;
    if !verify_size {
        return;
    }
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        entity_commands.try_remove::<VerifyWindowSize>();
    }
    if let Ok((mut window, mut bounds, resizing)) = windows.get_mut(entity)
        && !resizing
        && let Ok(frame) = window.update_frame()
        && frame.size() != bounds.0
    {
        debug!("fixing window {} size!", window.id());
        bounds.0 = frame.size();
    }
}

/// Ensures at most one window entity carries [`VerifyFocus`] at any time, so
/// rapid focus switching cancels verification on intermediate windows.
#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
fn maintain_verify_focus_singleton(
    trigger: On<Add, VerifyFocus>,
    verifying: Query<Entity, With<VerifyFocus>>,
    mut commands: Commands,
) {
    let target = trigger.event().entity;
    for entity in verifying {
        if entity != target
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_remove::<(Timeout, VerifyFocus)>();
        }
    }
}

#[instrument(level = Level::DEBUG, skip_all)]
fn detect_focus_rejection(
    pending: Populated<(Entity, &Window, &ChildOf, &Timeout), With<VerifyFocus>>,
    apps: Query<&Application>,
    mut workspaces: Query<(Entity, &mut LayoutStrip)>,
    windows: Windows,
    mut commands: Commands,
) {
    for (target_entity, target_window, child_of, timeout) in &pending {
        if !timeout.timer.is_finished() {
            continue;
        }
        let Ok(app) = apps.get(child_of.parent()) else {
            continue;
        };
        // Only treat as a rejection if the target window's application is
        // currently frontmost and reports a different window of the same app
        // as focused.
        if !app.is_frontmost() {
            continue;
        }
        let Ok(actual_window_id) = app.focused_window_id() else {
            continue;
        };
        if actual_window_id == target_window.id() {
            continue;
        }
        let Some((actual_window, actual_entity, actual_parent)) =
            windows.find_parent(actual_window_id)
        else {
            continue;
        };
        if actual_parent != child_of.parent() {
            continue;
        }
        // If focus in the ECS world has already moved to a third window (neither
        // `target_entity` nor `actual_entity`), do not treat it as a rejection.
        if windows
            .focused()
            .is_some_and(|(_, focused)| focused != target_entity && focused != actual_entity)
        {
            continue;
        }

        // Native tabs share one slot: asking for a background tab makes the app
        // select it, and the focus notification names whichever tab of the group
        // the app ended up showing. That is the app doing what was asked, not
        // refusing it — floating the window here is how a tabbed terminal ends up
        // scattered across the layout as windows nothing tiles.
        if shares_a_tab_group(&workspaces, &windows, target_entity, actual_entity) {
            debug!(
                "focus landed on tab sibling {actual_entity} of {target_entity}; not a rejection.",
            );
            continue;
        }

        info!(
            "focus rejection detected: requested window {} ({target_entity}), app focused window {} ({actual_entity}) instead; floating {target_entity}.",
            target_window.id(),
            actual_window.id(),
        );
        if let Ok(mut entity_commands) = commands.get_entity(target_entity) {
            entity_commands
                .try_remove::<(Timeout, VerifyFocus)>()
                .try_insert(Unmanaged::Floating);
        }
        for (_, mut strip) in &mut workspaces {
            if strip.contains(target_entity) {
                strip.remove(target_entity);
            }
        }
        commands.focus_entity(actual_entity, false);
    }
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
fn autocenter_window_on_focus(
    focused: Single<Entity, Added<FocusedMarker>>,
    mouse_held: Query<&MouseHeldMarker>,
    restored: Query<&RestoreFocusMarker>,
    scrolling: Query<(), With<Scrolling>>,
    global_state: GlobalState,
    active_display: ActiveDisplay,
    mut ctx: WindowCtx,
) {
    let entity = *focused;

    // Skip auto-centering when this focus came from a workspace restore, since
    // the strip is already at its saved origin. window_focused_trigger and
    // timeout_ticker are responsible for clearing the marker.
    if restored.iter().any(|marker| marker.entity == entity) {
        return;
    }

    if global_state.skip_reshuffle()
        || global_state.initializing()
        || !mouse_held.is_empty()
        || !scrolling.is_empty()
    {
        return;
    }
    if active_display.active_strip().tabbed(entity) {
        return;
    }
    ctx.commands.reshuffle_around(entity);
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
#[allow(clippy::too_many_arguments)]
fn mouse_follows_focus(
    focused: Single<Entity, Added<FocusedMarker>>,
    windows: Windows,
    global_state: GlobalState,
    config: Res<Config>,
    window_manager: Res<WindowManager>,
    displays: Query<&Display>,
    workspaces: MouseFocusStrips,
    memories: Query<&PointerMemory>,
    keyboard: KeyboardNavigation,
    mut last: ResMut<LastPointer>,
    mut ride: ResMut<PointerRide>,
    mut commands: Commands,
) {
    let entity = *focused;
    // Only focus moved from the keyboard brings the pointer along: closing a
    // window, clicking, switching apps or using the menu leaves it alone.
    if !keyboard.recent() {
        return;
    }
    let Some(window) = windows.get(entity) else {
        return;
    };
    if workspaces
        .iter()
        .find_map(|(_, _, scrolling, active, _, _)| if active { scrolling } else { None })
        .is_some_and(|scrolling| scrolling.is_user_swiping)
    {
        debug!("Suppressing center mouse due to a swipe");
        return;
    }

    trace!(
        "window {}, skip_reshuffle {}, ffm flag {:?}.",
        window.id(),
        global_state.skip_reshuffle(),
        global_state.ffm_flag()
    );
    if config.mouse_follows_focus()
        && !global_state.skip_reshuffle()
        && global_state.ffm_flag().is_none_or(|id| id != window.id())
        && let Some(frame) = windows.frame(entity)
        && let Some((_, child, _, _, _, _)) = workspaces
            .into_iter()
            .find(|(strip, _, _, _, _, _)| strip.contains(entity))
        && let Ok(display) = displays.get(child.parent())
    {
        // Back to where the pointer last was on the window; a window it
        // has never been on gets it in its middle, and that is its spot
        // until the pointer moves on it.
        let memory = memories.get(entity).copied().unwrap_or_else(|_| {
            let memory = PointerMemory::centred(frame);
            commands.entity(entity).try_insert(memory);
            memory
        });
        // To that spot where the window is now; from there the pointer
        // rides along with it as it slides into place (see `ride_pointer`).
        let display = display.bounds();
        let origin = ride_target(&memory, frame, display);
        debug!(
            "focus to {} at {frame:?}: {memory:?}, pointer to {origin}",
            window.id()
        );
        window_manager.warp_mouse(origin);
        last.0 = Some(origin);
        ride.0 = Some(Ride {
            entity,
            memory,
            display,
            warped_to: origin,
            frame: None,
            since: keyboard.clock.elapsed(),
        });
    }
}

/// Where the pointer goes on a window now at `frame` on `display`: its spot
/// (see [`PointerMemory`]), on the part of the window on screen. While the
/// window is (all but) off screen, the pointer waits at the display's edge,
/// level with the spot, to be picked up as the window slides in.
pub(crate) fn ride_target(memory: &PointerMemory, frame: IRect, display: IRect) -> Origin {
    /// Less of the window than this on screen, either way, and it is not
    /// there yet.
    const ROOM: i32 = 40;
    let visible = display.intersect(frame);
    let on_screen = visible.width() > ROOM && visible.height() > ROOM;
    land_on(
        memory.recall(frame),
        if on_screen { visible } else { display },
    )
}

/// Where the pointer last was on a window: its offset from the window's
/// top-left corner, and the window's size then. Kept up to date as the
/// pointer moves on the focused window, and recalled when keyboard focus
/// comes back, fitted to whatever size the window has by then (see
/// [`remap`]), so resizing never makes it drift.
#[derive(Clone, Copy, Component, Debug, PartialEq, Eq)]
pub struct PointerMemory {
    offset: IVec2,
    size: IVec2,
}

impl PointerMemory {
    /// A memory of `offset` into a window `size` large.
    #[cfg(test)]
    pub(crate) fn new(offset: IVec2, size: IVec2) -> Self {
        Self { offset, size }
    }

    /// The middle of a window at `frame`: the spot of a window the pointer
    /// has never been on.
    pub(crate) fn centred(frame: IRect) -> Self {
        Self {
            offset: frame.size() / 2,
            size: frame.size(),
        }
    }

    /// The memory of `pointer` on `frame`, if it is on it.
    pub(crate) fn of(pointer: Origin, frame: IRect) -> Option<Self> {
        (frame.contains(pointer) && frame.width() > 0 && frame.height() > 0).then(|| Self {
            offset: pointer - frame.min,
            size: frame.size(),
        })
    }

    /// Where the pointer goes back to on the window, now at `frame`.
    pub(crate) fn recall(&self, frame: IRect) -> Origin {
        frame.min
            + IVec2::new(
                remap(self.offset.x, self.size.x, frame.width()),
                remap(self.offset.y, self.size.y, frame.height()),
            )
    }
}

/// How far in from a window's edge its edge furniture (toolbars, sidebars,
/// scroll bars, status bars) reaches, at most: what stays put against that
/// edge when the window is resized.
const EDGE_BAND: f64 = 240.0;

/// `offset` along a window `from` long, carried over to the window now `to`
/// long. Near either edge (within [`EDGE_BAND`], or a third of the smaller
/// of the two lengths if that is less) it keeps its exact distance from that
/// edge, as the things there do when a window is resized; across the middle
/// it scales. The three pieces meet, so nearby places stay nearby.
pub(crate) fn remap(offset: i32, from: i32, to: i32) -> i32 {
    let last = (to - 1).max(0);
    if from == to || from <= 0 || to <= 0 {
        return offset.clamp(0, last);
    }
    let (offset, from, to) = (f64::from(offset), f64::from(from), f64::from(to));
    let band = (from.min(to) / 3.0).min(EDGE_BAND);
    let mapped = if offset <= band {
        offset
    } else if offset >= from - band {
        to - (from - offset)
    } else {
        band + (offset - band) * (to - 2.0 * band) / (from - 2.0 * band)
    };
    round_px(mapped).clamp(0, last)
}

/// When a blink key binding was last pressed, so the focus changes it leads to
/// can bring the pointer along.
#[derive(Debug, Default, Resource)]
pub struct KeyboardIntent(Option<Duration>);

/// How long after a key binding a focus change still counts as its doing.
const KEYBOARD_INTENT_WINDOW: Duration = Duration::from_millis(500);

/// Whether a blink key binding was pressed just now.
#[derive(SystemParam)]
struct KeyboardNavigation<'w> {
    intent: Res<'w, KeyboardIntent>,
    clock: Res<'w, Time>,
}

impl KeyboardNavigation<'_> {
    /// Every focus change shortly after the key counts: one key can settle
    /// focus over a few steps (across displays, onto a restored window).
    fn recent(&self) -> bool {
        self.intent.0.is_some_and(|pressed| {
            self.clock.elapsed().saturating_sub(pressed) <= KEYBOARD_INTENT_WINDOW
        })
    }
}

/// Notes key binding presses for [`mouse_follows_focus`].
fn note_keybinds(
    mut messages: MessageReader<Event>,
    clock: Res<Time>,
    mut intent: ResMut<KeyboardIntent>,
) {
    if messages
        .read()
        .any(|event| matches!(event, Event::KeybindPressed))
    {
        intent.0 = Some(clock.elapsed());
    }
}

/// The pointer's position as of the last real mouse event, or of blink's
/// own last warp. An event at the same position is not the user moving the
/// mouse (scrolling sends one when the fingers lift, for focus follows
/// mouse), so it is not remembered. And where point mode moved the pointer
/// to, still to be remembered.
#[derive(Debug, Default, Resource)]
pub struct LastPointer(Option<Origin>, Option<Origin>);

impl LastPointer {
    /// Notes that the user moved the pointer to `at` with the keyboard
    /// (point mode): remembered as if with the mouse.
    pub(crate) fn warped(&mut self, at: Origin) {
        self.0 = Some(at);
        self.1 = Some(at);
    }
}

/// Whether windows are moving or resizing, and whether strips are.
pub(crate) type WindowMotion<'w, 's> = Query<
    'w,
    's,
    (
        Has<RepositionMarker>,
        Has<ResizeMarker>,
        Has<PendingFocusLayout>,
    ),
>;
pub(crate) type StripMotion<'w, 's> =
    Query<'w, 's, (&'static LayoutStrip, Has<RepositionMarker>, Has<Scrolling>)>;

/// Whether `entity` sits still where its frame says: neither it nor its strip
/// is moving, scrolling, resizing or waiting to be laid out. While it is
/// not, a pointer over it says nothing about where on it the user put it.
pub(crate) fn at_rest(entity: Entity, windows: &WindowMotion, strips: &StripMotion) -> bool {
    windows
        .get(entity)
        .is_ok_and(|(moving, resizing, pending)| !moving && !resizing && !pending)
        && strips
            .iter()
            .filter(|(strip, _, _)| strip.contains(entity))
            .all(|(_, moving, scrolling)| !moving && !scrolling)
}

/// How long the pointer has to rest on a spot for it to be remembered: less,
/// and it was only passing through, likely on its way to another window.
const POINTER_REST: Duration = Duration::from_millis(400);

/// A spot the mouse moved the pointer to on the focused window, not yet
/// remembered: when it was last moved, the window, the spot on it, and
/// where on screen the pointer was.
#[derive(Clone, Copy, Debug)]
struct Pending {
    entity: Entity,
    memory: PointerMemory,
    at: Origin,
    since: Duration,
}

/// The spot the pointer is on, waiting to be remembered (see
/// [`remember_pointer`]).
#[derive(Debug, Default, Resource)]
pub struct PendingSpot(Option<Pending>);

/// Remembers where the user puts the pointer on the focused window. A spot
/// the pointer only passed over is not one: the last moves on a window are
/// most often its way out, to click another one, and keyboard focus coming
/// back would put the pointer at the window's edge. So the mouse's spot is
/// remembered once the pointer rests on it ([`POINTER_REST`]), is clicked
/// there, a key binding comes while it is there, or focus moves on (a swipe,
/// say) with the pointer still on it. If the pointer moves off the window
/// first, the window keeps the spot it had (its middle, if none). Where
/// point mode puts the pointer is remembered at once.
#[allow(clippy::too_many_arguments)]
fn remember_pointer(
    mut input: MessageReader<InputEvent>,
    focused: Query<Entity, With<FocusedMarker>>,
    windows: Windows,
    memories: Query<&PointerMemory>,
    config: Res<Config>,
    keyboard: KeyboardNavigation,
    mut last: ResMut<LastPointer>,
    mut pending: ResMut<PendingSpot>,
    mut commands: Commands,
) {
    let now = keyboard.clock.elapsed();
    let mut keep = |entity: Entity, memory: PointerMemory| {
        if memories.get(entity).ok() != Some(&memory) {
            commands.entity(entity).try_insert(memory);
        }
    };
    let focus = focused.single().ok();
    // The spot waiting from before: kept if the pointer rested on it, a key
    // binding came since, or focus moved on with the pointer still there.
    if let Some(spot) = pending.0 {
        let rested = now.saturating_sub(spot.since) >= POINTER_REST;
        let keyed = keyboard
            .intent
            .0
            .is_some_and(|pressed| pressed >= spot.since);
        let left = focus != Some(spot.entity);
        if rested || keyed || (left && last.0 == Some(spot.at)) {
            keep(spot.entity, spot.memory);
            pending.0 = None;
        } else if left {
            debug!("pointer passed over {}: its spot is kept", spot.entity);
            pending.0 = None;
        }
    }
    let mut clicked = false;
    let moved = input
        .read()
        .filter_map(|InputEvent(event)| match event {
            Event::MouseDown { point, .. } => {
                clicked = true;
                Some(origin_from(*point))
            }
            Event::MouseMoved { point, .. } | Event::MouseDragged { point, .. } => {
                Some(origin_from(*point))
            }
            _ => None,
        })
        .last()
        .filter(|point| last.0 != Some(*point));
    let pointed = last.1.take();
    let Some(point) = pointed.or(moved) else {
        return;
    };
    last.0 = Some(point);
    if !config.mouse_follows_focus() {
        return;
    }
    let Some(entity) = focus else {
        return;
    };
    let Some(memory) = windows
        .frame(entity)
        .and_then(|frame| PointerMemory::of(point, frame))
    else {
        // Off the window: whatever was waiting was on the way out.
        if pending.0.is_some_and(|spot| spot.entity == entity) {
            debug!("pointer left {entity}: its spot is kept");
            pending.0 = None;
        }
        return;
    };
    if pointed.is_some() || clicked {
        keep(entity, memory);
        pending.0 = None;
    } else {
        pending.0 = Some(Pending {
            entity,
            memory,
            at: point,
            since: now,
        });
    }
}

/// A pointer riding along with the window keyboard focus sent it to, as
/// the window slides into place.
#[derive(Clone, Copy, Debug)]
pub struct Ride {
    entity: Entity,
    /// The spot it is headed for.
    memory: PointerMemory,
    /// The display the window is on.
    display: IRect,
    /// Where blink last put the pointer.
    warped_to: Origin,
    /// The window's frame as last seen at rest: once it holds still for two
    /// frames running, the ride is over.
    frame: Option<IRect>,
    since: Duration,
}

#[derive(Debug, Default, Resource)]
pub struct PointerRide(Option<Ride>);

/// How long a pointer rides along at most.
const RIDE_TIMEOUT: Duration = Duration::from_secs(2);

/// Keeps the pointer on its spot of the window keyboard focus sent it to,
/// frame by frame, as the window slides (or the strip scrolls) into place,
/// so it travels with the window instead of jumping ahead of it. Lets go
/// once the window is still, the user moves the mouse, or focus moves on.
#[allow(clippy::too_many_arguments)]
fn ride_pointer(
    mut ride: ResMut<PointerRide>,
    focused: Query<Entity, With<FocusedMarker>>,
    windows: Windows,
    motion: WindowMotion,
    strips: StripMotion,
    window_manager: Res<WindowManager>,
    clock: Res<Time>,
    mut last: ResMut<LastPointer>,
) {
    let Some(mut current) = ride.0 else {
        return;
    };
    let cursor = window_manager.cursor_position().map(origin_from);
    let Some(frame) = windows.frame(current.entity) else {
        ride.0 = None;
        return;
    };
    if clock.elapsed().saturating_sub(current.since) > RIDE_TIMEOUT
        || cursor != Some(current.warped_to)
        || focused.single().ok() != Some(current.entity)
    {
        ride.0 = None;
        return;
    }
    let target = ride_target(&current.memory, frame, current.display);
    if target != current.warped_to {
        trace!("riding the pointer on {} to {target}", current.entity);
        window_manager.warp_mouse(target);
        last.0 = Some(target);
        current.warped_to = target;
    }
    // Still, and on screen: a parked window sits still at the edge for a
    // frame or two before the strip takes it in, and the ride must not end
    // there, with the pointer waiting at the edge.
    let shown = current.display.intersect(frame);
    let in_view = shown.width() * 2 >= frame.width().min(current.display.width())
        && shown.height() * 2 >= frame.height().min(current.display.height());
    let still = at_rest(current.entity, &motion, &strips) && in_view;
    if still && current.frame == Some(frame) {
        debug!("pointer settled on {} at {target}", current.entity);
        ride.0 = None;
    } else {
        current.frame = still.then_some(frame);
        ride.0 = Some(current);
    }
}

/// `target`, kept on `visible` (the part of the window on screen) and a
/// pixel in from its edge, so the pointer is on the window, not its border.
pub(crate) fn land_on(target: Origin, visible: IRect) -> Origin {
    const INSET: i32 = 1;
    let max = (visible.max - Origin::splat(INSET)).max(visible.min);
    target.clamp((visible.min + Origin::splat(INSET)).min(max), max)
}

fn dim_window_trigger(
    trigger: On<Add, FocusedMarker>,
    windows: Windows,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    theme: Option<Res<SystemTheme>>,
) {
    let Some(window) = windows.get(trigger.event().entity) else {
        return;
    };

    let dark = theme.is_some_and(|theme| theme.is_dark);
    if config.window_dim_ratio(dark).is_some() {
        window_manager.dim_windows(&[window.id()], 0.0);
    }
}

fn dim_remove_window_trigger(
    trigger: On<Remove, FocusedMarker>,
    windows: Windows,
    active_display: ActiveDisplay,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    theme: Option<Res<SystemTheme>>,
) {
    let Some((window, _, None)) = windows.get_managed(trigger.event().entity) else {
        return;
    };

    let same_display = active_display
        .active_strip()
        .contains(trigger.event().entity);
    if !same_display {
        // Do not dim the window loosing focus on another display.
        return;
    }

    let dark = theme.is_some_and(|theme| theme.is_dark);
    if let Some(dim_ratio) = config.window_dim_ratio(dark) {
        window_manager.dim_windows(&[window.id()], dim_ratio);
    }
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
fn virtual_strip_activated(
    trigger: On<Add, FocusedMarker>,
    workspaces: Query<(Entity, &LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    mut commands: Commands,
) {
    let owner_strip = workspaces.into_iter().find_map(|(entity, strip, active)| {
        (strip.contains(trigger.entity) && !active).then_some(entity)
    });
    if let Some(entity) = owner_strip
        && let Ok(mut entity_commands) = commands.get_entity(entity)
    {
        entity_commands.try_insert(ActiveWorkspaceMarker);
    }
}

fn focus_window_trigger(
    trigger: On<FocusWindow>,
    windows: Windows,
    apps: Query<&Application>,
    verifying: Query<Entity, With<VerifyFocus>>,
    mut commands: Commands,
) {
    let FocusWindow { entity, raise } = *trigger.event();
    for other in verifying {
        if other != entity
            && let Ok(mut entity_commands) = commands.get_entity(other)
        {
            entity_commands.try_remove::<(Timeout, VerifyFocus)>();
        }
    }
    let Some(window) = windows.get(entity) else {
        return;
    };
    let Some(psn) = windows.psn(window.id(), &apps) else {
        return;
    };
    if !raise
        && let Some((focused_window, _)) = windows.focused()
        && let Some(focused_psn) = windows.psn(focused_window.id(), &apps)
    {
        window.focus_without_raise(psn, focused_window, focused_psn);
    } else {
        window.focus_with_raise(psn);
    }
}

fn raise_window_trigger(
    trigger: On<RaiseWindow>,
    windows: Query<(Entity, &Window, &Position, &Bounds)>,
    active_display: ActiveDisplay,
    config: Res<Config>,
) {
    let RaiseWindow { entity, with_strip } = *trigger.event();

    let Ok((focus, window, _, _)) = windows.get(entity) else {
        return;
    };

    if with_strip {
        let viewport = active_display.actual_bounds(&config);
        let strip = active_display.active_strip();
        strip
            .all_windows()
            .into_iter()
            .filter_map(|entity| {
                if entity == focus {
                    None
                } else {
                    windows.get(entity).ok()
                }
            })
            .filter(|(_, _, origin, size)| {
                let frame = IRect::from_corners(origin.0, origin.0 + size.0);
                viewport.intersect(frame).width() > 50
            })
            .for_each(|(_, window, _, _)| {
                window.raise_without_focus();
            });
    }

    // Raise the focused window last, because raised windows get OS focus events.
    window.raise_without_focus();
}

#[instrument(level = Level::DEBUG, skip_all)]
fn recover_lost_focus(
    windows: Windows,
    active_workspace: Query<&LayoutStrip, With<ActiveWorkspaceMarker>>,
    mut commands: Commands,
) {
    if windows.focused().is_some() {
        return;
    }
    if let Ok(strip) = active_workspace
        .single()
        .inspect_err(|err| error!("Unable to get current workspace: {err}"))
        && let Some(entity) = strip.first().ok().and_then(|col| col.top())
    {
        error!("Lost focus marker, recovering!");
        commands.focus_entity(entity, false);
    }
}

pub(super) fn stray_focus_observer(
    trigger: On<Add, Window>,
    focus_events: Populated<(Entity, &StrayFocusEvent)>,
    windows: Windows,
    mut commands: Commands,
) {
    let entity = trigger.event().entity;
    let Some(window_id) = windows.get(entity).map(|window| window.id()) else {
        return;
    };

    focus_events
        .iter()
        .filter(|(_, stray_focus)| stray_focus.0 == window_id)
        .for_each(|(timeout_entity, _)| {
            debug!("Re-queueing lost focus event for window id {window_id}.");
            commands.trigger(SendMessageTrigger(Event::WindowFocused { window_id }));
            if let Ok(mut entity_commands) = commands.get_entity(timeout_entity) {
                entity_commands.try_despawn();
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::MockWindowApi;
    use crate::manager::app::MockApplicationApi;
    use crate::platform::WinID;
    use bevy::ecs::world::World;

    fn spawn_app(world: &mut World, frontmost: bool, focused_id: WinID) -> Entity {
        let mut api = MockApplicationApi::new();
        api.expect_is_frontmost().returning(move || frontmost);
        api.expect_focused_window_id()
            .returning(move || Ok(focused_id));
        world.spawn(Application::new(Box::new(api))).id()
    }

    fn spawn_window(world: &mut World, app: Entity, id: WinID) -> Entity {
        let mut api = MockWindowApi::new();
        api.expect_id().returning(move || id);
        world
            .spawn((
                Window::new(Box::new(api)),
                Position(bevy::math::IVec2::ZERO),
                Bounds(bevy::math::IVec2::new(800, 600)),
                ChildOf(app),
            ))
            .id()
    }

    fn expired_verify_timeout() -> Timeout {
        let mut timeout = Timeout::for_component::<VerifyFocus>(VERIFY_FOCUS_TIMEOUT);
        timeout.timer.tick(VERIFY_FOCUS_TIMEOUT);
        timeout
    }

    #[test]
    fn record_and_read_per_tier() {
        let mut world = World::new();
        let managed = world.spawn(()).id();
        let floating = world.spawn(()).id();
        let mut history = FocusHistory::default();

        history.record(1, managed, None);
        history.record(1, floating, Some(&Unmanaged::Floating));

        assert_eq!(history.last_managed(1), Some(managed));
        assert_eq!(history.last_floating(1), Some(floating));
    }

    #[test]
    fn record_ignores_minimized_and_hidden() {
        let mut world = World::new();
        let entity = world.spawn(()).id();
        let mut history = FocusHistory::default();

        history.record(1, entity, Some(&Unmanaged::Minimized));
        history.record(1, entity, Some(&Unmanaged::Hidden));

        assert_eq!(history.last_managed(1), None);
        assert_eq!(history.last_floating(1), None);
    }

    #[test]
    fn per_workspace_isolation() {
        let mut world = World::new();
        let a = world.spawn(()).id();
        let b = world.spawn(()).id();
        let mut history = FocusHistory::default();

        history.record(1, a, None);
        history.record(2, b, None);

        assert_eq!(history.last_managed(1), Some(a));
        assert_eq!(history.last_managed(2), Some(b));
    }

    #[test]
    fn forget_clears_entity_across_workspaces() {
        let mut world = World::new();
        let target = world.spawn(()).id();
        let other = world.spawn(()).id();
        let mut history = FocusHistory::default();

        history.record(1, target, None);
        history.record(2, target, Some(&Unmanaged::Floating));
        history.record(2, other, None);

        history.forget(target);

        assert_eq!(history.last_managed(1), None);
        assert_eq!(history.last_floating(2), None);
        assert_eq!(history.last_managed(2), Some(other));
    }

    #[test]
    fn forget_workspace_drops_entry() {
        let mut world = World::new();
        let entity = world.spawn(()).id();
        let mut history = FocusHistory::default();

        history.record(1, entity, None);
        history.forget_workspace(1);

        assert_eq!(history.last_managed(1), None);
    }

    /// Native tabs share a slot: the app answering with a sibling of the tab
    /// group is it doing what was asked, so the requested window must keep its
    /// place in the layout.
    #[test]
    fn focus_landing_on_a_tab_sibling_is_not_a_rejection() {
        let mut world = World::new();
        let app = spawn_app(&mut world, true, 2);
        let target = spawn_window(&mut world, app, 1);
        let sibling = spawn_window(&mut world, app, 2);

        let mut strip = LayoutStrip::default();
        strip.append(target);
        strip
            .convert_to_tabs(target, sibling)
            .expect("target is in the strip");
        world.spawn(strip);

        world
            .entity_mut(target)
            .insert((FocusedMarker, VerifyFocus, expired_verify_timeout()));

        let system_id = world.register_system(detect_focus_rejection);
        _ = world.run_system(system_id);

        assert!(
            world.get::<Unmanaged>(target).is_none(),
            "a tab sibling taking the focus must not float the requested tab"
        );
        let mut strips = world.query::<&LayoutStrip>();
        assert!(
            strips.single(&world).expect("one strip").contains(target),
            "and must not take it out of the layout"
        );
    }

    #[test]
    fn focus_rejection_floats_target_and_clears_verify_focus() {
        let mut world = World::new();
        let app = spawn_app(&mut world, true, 2);
        let target = spawn_window(&mut world, app, 1);
        let actual = spawn_window(&mut world, app, 2);
        // Move actual so it does not share a frame with target (not a tab group).
        world
            .entity_mut(actual)
            .insert(Position(bevy::math::IVec2::new(800, 0)));

        let mut strip = LayoutStrip::default();
        strip.append(target);
        strip.append(actual);
        world.spawn(strip);

        world
            .entity_mut(target)
            .insert((FocusedMarker, VerifyFocus, expired_verify_timeout()));

        let system_id = world.register_system(detect_focus_rejection);
        _ = world.run_system(system_id);

        assert!(
            world
                .get::<Unmanaged>(target)
                .is_some_and(|u| matches!(u, Unmanaged::Floating))
        );
        assert!(world.get::<VerifyFocus>(target).is_none());
        assert!(world.get::<Timeout>(target).is_none());
    }

    #[test]
    fn rapid_switching_cancels_verify_focus_on_previous_window() {
        let mut world = World::new();
        world.add_observer(maintain_verify_focus_singleton);

        let app = spawn_app(&mut world, true, 2);
        let first = spawn_window(&mut world, app, 1);
        let second = spawn_window(&mut world, app, 2);

        world
            .entity_mut(first)
            .insert((VerifyFocus, expired_verify_timeout()));
        world
            .entity_mut(second)
            .insert((VerifyFocus, expired_verify_timeout()));
        world.flush();

        assert!(
            world.get::<VerifyFocus>(first).is_none(),
            "arming VerifyFocus on a new window must cancel it on the previous window"
        );
        assert!(world.get::<Timeout>(first).is_none());
        assert!(world.get::<VerifyFocus>(second).is_some());
    }
}

#[cfg(test)]
mod pointer_memory_tests {
    use bevy::math::IRect;

    use super::{PointerMemory, land_on, remap};
    use crate::manager::Origin;

    #[test]
    fn the_same_size_gives_the_same_place() {
        let frame = IRect::new(100, 50, 1100, 850);
        let memory = PointerMemory::of(Origin::new(400, 600), frame).unwrap();
        assert_eq!(memory.recall(frame), Origin::new(400, 600));
        // Moved, not resized: the same place on it.
        let moved = IRect::new(-500, 0, 500, 800);
        assert_eq!(memory.recall(moved), Origin::new(-200, 550));
        assert_eq!(PointerMemory::of(Origin::new(50, 50), frame), None);
    }

    #[test]
    fn near_an_edge_it_keeps_its_distance_from_that_edge() {
        // A toolbar button 30 in from the left, a scroll bar 10 in from the
        // right: they stay so after the window halves or doubles.
        for to in [1000, 4000] {
            assert_eq!(remap(30, 2000, to), 30);
            assert_eq!(remap(1990, 2000, to), to - 10);
        }
    }

    #[test]
    fn across_the_middle_it_scales() {
        assert_eq!(remap(1000, 2000, 1000), 500);
        assert_eq!(remap(1000, 2000, 4000), 2000);
        // A third of the way through the middle stays a third of the way.
        let (from, to) = (2000, 1000);
        let middle = |len: i32| (240, len - 240);
        let (a, b) = middle(from);
        let (c, d) = middle(to);
        let offset = a + (b - a) / 3;
        assert_eq!(remap(offset, from, to), c + (d - c) / 3);
    }

    #[test]
    fn it_never_jumps_back_and_stays_on_the_window() {
        for (from, to) in [(2000, 700), (300, 2500), (90, 40), (1500, 1499)] {
            let mut last = 0;
            for offset in 0..from {
                let mapped = remap(offset, from, to);
                assert!(mapped >= last, "{from}->{to}: {offset} went back");
                assert!((0..to).contains(&mapped), "{from}->{to}: {offset} off it");
                last = mapped;
            }
        }
    }

    #[test]
    fn a_small_window_keeps_its_edges_and_scales_its_middle() {
        // 300 long: bands of 100, kept as they are; the middle 100 of it
        // stretches over the middle 400 of the 600.
        assert_eq!(remap(150, 300, 600), 300);
        assert_eq!(remap(100, 300, 600), 100);
        assert_eq!(remap(200, 300, 600), 500);
        assert_eq!(remap(290, 300, 600), 590);
    }

    #[test]
    fn the_pointer_rides_with_a_window_sliding_in() {
        use super::ride_target;
        let display = IRect::new(0, 0, 2000, 1000);
        let memory = PointerMemory::of(Origin::new(100, 300), IRect::new(0, 0, 800, 1000));
        let memory = &memory.unwrap();
        // Off screen to the right: waiting at the right edge, level with the
        // spot.
        let off = IRect::new(2400, 0, 3200, 1000);
        assert_eq!(ride_target(memory, off, display), Origin::new(1999, 300));
        // Half way in: on the part showing, as near the spot as it can be.
        let half = IRect::new(1800, 0, 2600, 1000);
        assert_eq!(ride_target(memory, half, display), Origin::new(1900, 300));
        // In place: on the spot.
        let home = IRect::new(1200, 0, 2000, 1000);
        assert_eq!(ride_target(memory, home, display), Origin::new(1300, 300));
        // Never been on it: its middle, or the nearest to it that shows.
        let centred = PointerMemory::centred(half);
        assert_eq!(ride_target(&centred, half, display), Origin::new(1999, 500));
        assert_eq!(ride_target(&centred, home, display), home.center());
    }

    #[test]
    fn landing_stays_on_the_visible_part() {
        let visible = IRect::new(1800, 0, 2000, 1000);
        assert_eq!(
            land_on(Origin::new(2300, 500), visible),
            Origin::new(1999, 500)
        );
        assert_eq!(
            land_on(Origin::new(1900, 500), visible),
            Origin::new(1900, 500)
        );
        assert_eq!(land_on(Origin::new(0, -20), visible), Origin::new(1801, 1));
    }
}

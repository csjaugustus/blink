use crate::ecs::Bounds;
use bevy::app::{App, Plugin, PostUpdate, PreUpdate, Update};
use bevy::ecs::change_detection::{DetectChanges as _, DetectChangesMut, Ref};
use bevy::ecs::component::Component;
use bevy::ecs::entity::{Entity, EntityHashMap};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::Add;
use bevy::ecs::lifecycle::RemovedComponents;
use bevy::ecs::message::MessageReader;
use bevy::ecs::observer::On;
use bevy::ecs::query::{Added, Changed, Has, Or, With, Without};
use bevy::ecs::schedule::IntoScheduleConfigs as _;
use bevy::ecs::schedule::common_conditions::{not, on_message, resource_exists};
use bevy::ecs::system::{Commands, Local, ParamSet, Populated, Query, Res, ResMut, Single};
use bevy::ecs::world::World;
use bevy::math::IRect;
use bevy::prelude::Event as BevyEvent;
use bevy::time::common_conditions::on_timer;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tracing::{Level, debug, error, instrument, warn};

use super::{ActiveDisplayMarker, SpawnWindowTrigger};
use crate::commands::{
    Direction, MoveFocus, Operation, filter_window_operations, get_window_in_direction,
};
use crate::config::Config;
use crate::ecs::focus::FocusHistory;
use crate::ecs::layout::{LayoutStrip, PARKED_STRIP_SLIVER, origin_exposing};
use crate::ecs::params::{ActiveDisplay, WindowCtx, Windows};
use crate::ecs::{
    ActiveWorkspaceMarker, DockPosition, FocusedMarker, Initializing, ManualStripOffset,
    NativeFullscreenMarker, Position, RaiseWindow, RepositionMarker, Scrolling,
    SelectedVirtualMarker, SendMessageTrigger, SpawnCommandsExt, Timeout, Unmanaged,
};
use crate::errors::Result;
use crate::events::{DestroySource, Event};
use crate::manager::{Application, Display, Origin, Window, WindowManager};
use crate::platform::{WinID, WorkspaceId};

pub struct WorkspaceEventsPlugin;

/// Floating ownership follows the selected virtual workspace on its display.
/// Hidden applications retain their workspace; minimized windows have none.
#[derive(Component)]
pub(crate) struct WorkspaceAnchor(pub Entity);

/// Suppresses the popup for a strip activated by startup session restore.
/// Removed after that activation so later user switches still flash.
#[derive(Component)]
pub(crate) struct RestoredActivation;

/// The strip, its origin, whether it's visible, and its saved position, as
/// [`handle_virtual_window_moves`] needs them to slide a strip to/from its
/// parked position.
type MovableStrips<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut LayoutStrip,
        &'static mut Position,
        Has<ActiveWorkspaceMarker>,
        Option<&'static mut PreviousStripPosition>,
    ),
    Without<Window>,
>;

/// The saved origin and any in-flight `RepositionMarker`, as
/// [`show_active_workspace`] needs them to restore a strip.
type RestorableStrips<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut Position,
        &'static LayoutStrip,
        &'static ChildOf,
        Option<&'static PreviousStripPosition>,
        Option<&'static RepositionMarker>,
        Option<&'static LastFocused>,
    ),
    Without<Window>,
>;

/// `p0`: strips added this tick. `p1`: rewrites indexes of strips sharing
/// their workspace. Must be a `ParamSet` since `p1` aliases `p0` mutably.
type RenumberStrips<'w, 's> = ParamSet<
    'w,
    's,
    (
        Query<'static, 'static, &'static LayoutStrip, Added<LayoutStrip>>,
        Query<'static, 'static, (Entity, &'static mut LayoutStrip)>,
    ),
>;

/// Workspace identity, display ownership, and popup-specific activation state.
type PopupStrips<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static LayoutStrip,
        &'static ChildOf,
        Has<ActiveWorkspaceMarker>,
        Has<SelectedVirtualMarker>,
        Has<RestoredActivation>,
    ),
>;

impl Plugin for WorkspaceEventsPlugin {
    fn build(&self, app: &mut App) {
        const DISPLAY_CHANGE_CHECK_FREQ: Duration = Duration::from_secs(1);

        let reap_workspaces = |config: Option<Res<Config>>| {
            config.is_some_and(|config| {
                config.reap_empty_workspaces() && !config.compact_workspaces()
            })
        };
        let workspace_or_display_activated =
            |workspace_activated: Query<(), Added<ActiveWorkspaceMarker>>,
             display_activated: Query<(), Added<ActiveDisplayMarker>>| {
                !workspace_activated.is_empty() || !display_activated.is_empty()
            };

        app.add_systems(
            PreUpdate,
            (
                switch_virtual_workspace_bind,
                crate::ecs::numbering::switch_numbered_workspace,
                move_virtual_workspace_bind,
            )
                .in_set(super::PreUpdateSet::Dispatch)
                .run_if(on_message::<Event>),
        );
        app.add_systems(
            PreUpdate,
            find_orphaned_workspaces
                .in_set(super::PreUpdateSet::Dispatch)
                .after(crate::ecs::display::reconcile_displays)
                .run_if(on_timer(DISPLAY_CHANGE_CHECK_FREQ)),
        );
        app.add_systems(
            Update,
            (
                renumber_virtual_indexes,
                reap_empty_virtual_workspaces.run_if(reap_workspaces),
                workspace_change_handler,
                workspace_created_handler,
                handle_virtual_window_moves,
                detect_moved_windows.run_if(not(resource_exists::<Initializing>)),
            )
                .in_set(super::UpdateSet::Events),
        );
        app.add_systems(
            Update,
            show_active_workspace.in_set(super::UpdateSet::Workspace),
        );
        app.add_systems(
            PostUpdate,
            (
                workspace_destroyed_handler.in_set(super::PostUpdateSet::Bookkeeping),
                compact_virtual_workspaces
                    .in_set(super::PostUpdateSet::Animate)
                    .run_if(compaction_dirty),
                flash_workspace_on_activation
                    .in_set(super::PostUpdateSet::Ui)
                    .run_if(workspace_or_display_activated)
                    .before(crate::ecs::systems::update_flash_messages),
            ),
        );
        app.add_observer(cleanup_active_workspace_marker)
            .add_observer(cleanup_selected_space_marker)
            .add_observer(remember_strip_focus)
            .add_observer(drop_on_workspace);
    }
}

/// Marker component to move a window to a specific virtual index on its current workspace.
#[derive(Component)]
pub(crate) struct VirtualMoveMarker {
    pub target_virtual_index: u32,
    pub move_focus: MoveFocus,
    /// The column to land in on an existing workspace; `None` appends.
    pub column: Option<usize>,
}

/// The window of a strip that last held focus, kept on the strip for as long
/// as it exists. A strip is parked remembering whatever its own window had
/// focus last, even when focus has since moved to a float, and coming back to
/// it lands there again rather than on whichever column happens to sit
/// mid-screen.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LastFocused(pub Entity);

/// Records each focus change on the strip holding the newly focused window.
fn remember_strip_focus(
    trigger: On<Add, FocusedMarker>,
    strips: Query<(Entity, &LayoutStrip, Option<&LastFocused>)>,
    mut commands: Commands,
) {
    let focused = trigger.entity;
    let Some(strip) = strips.iter().find_map(|(entity, strip, last)| {
        (strip.contains(focused) && last != Some(&LastFocused(focused))).then_some(entity)
    }) else {
        return;
    };
    if let Ok(mut entity_commands) = commands.get_entity(strip) {
        entity_commands.try_insert(LastFocused(focused));
    }
}

#[derive(Component, Debug)]
pub(crate) struct PreviousStripPosition {
    pub origin: Origin,
    pub focus: Option<Entity>,
}

/// Guard spawned alongside the re-focus of a restored strip's remembered
/// window. The OS's focus acknowledgment arrives several ticks after the
/// strip was already placed at its saved origin, so without this guard
/// `autocenter_window_on_focus` and `window_focused_trigger`'s reshuffle would
/// slide the strip away again (a visible wiggle on every switch); both skip
/// the named entity while this marker exists. It is despawned once focus
/// moves elsewhere, or expires via `timeout_ticker`.
#[derive(Component, Debug)]
pub(crate) struct RestoreFocusMarker {
    pub entity: Entity,
}

/// Long enough for the OS focus acknowledgments to arrive, short enough that
/// a user re-clicking the restored window soon after the switch gets the
/// normal expose-reshuffle back.
const RESTORE_FOCUS_GUARD_TIMEOUT: Duration = Duration::from_secs(2);

fn spawn_restore_focus_guard(entity: Entity, commands: &mut Commands) {
    let timeout = Timeout::new(RESTORE_FOCUS_GUARD_TIMEOUT, None, commands);
    commands.spawn((timeout, RestoreFocusMarker { entity }));
}

/// Guard spawned when `show_active_workspace` writes a restored strip's
/// `Position` directly (`virtual_workspace_animations = false`). That write
/// only fixes the strip's own aggregate offset instantly; individual member
/// windows still get re-evaluated by `position_layout_windows` on a
/// following tick (via `position_layout_strips` reacting to the strip's now
/// -`Changed<Position>`), using whatever `Position` they were last left at —
/// which, for a lower stack member parked while its strip was hidden, can
/// land close enough to its restored target that neither the "offscreen
/// distance" nor the "parked at the corner" heuristic recognizes it as a
/// restore-driven move. Left to the ordinary heuristic, that move animates,
/// riding along even though the strip itself just snapped. While a live
/// guard names a strip, `position_layout_windows` snaps every member
/// window directly, bypassing that heuristic entirely. Expires via
/// `timeout_ticker` like `RestoreFocusMarker`.
#[derive(Component, Debug)]
pub(crate) struct SnapStripMarker {
    pub strip: Entity,
}

/// Long enough for the settle described above to actually finish (it can
/// take more than one tick), short enough that an ordinary layout change
/// shortly after a switch still animates normally.
const SNAP_STRIP_GUARD_TIMEOUT: Duration = Duration::from_millis(500);

fn spawn_snap_strip_guard(strip: Entity, commands: &mut Commands) {
    let timeout = Timeout::new(SNAP_STRIP_GUARD_TIMEOUT, None, commands);
    commands.spawn((timeout, SnapStripMarker { strip }));
}

fn fullscreen_window_in_strip(
    workspace_id: WorkspaceId,
    strip: &LayoutStrip,
    windows: &Windows,
    window_manager: &WindowManager,
) -> Option<Entity> {
    window_manager
        .windows_in_workspace(workspace_id)
        .ok()
        .and_then(|window_ids| {
            window_ids.into_iter().find_map(|window_id| {
                windows
                    .find_managed(window_id)
                    .map(|(_, entity)| entity)
                    .filter(|entity| strip.contains(*entity))
            })
        })
        .or_else(|| {
            windows.managed_iter().find_map(|(window, entity, _)| {
                (strip.contains(entity) && window.is_full_screen()).then_some(entity)
            })
        })
        .or_else(|| {
            windows
                .focused()
                .map(|(_, entity)| entity)
                .filter(|entity| strip.contains(*entity))
        })
}

#[allow(clippy::too_many_arguments)]
#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
fn workspace_change_handler(
    mut messages: MessageReader<Event>,
    windows: Windows,
    mut workspaces: Query<(
        &mut LayoutStrip,
        Entity,
        Has<ActiveWorkspaceMarker>,
        Has<SelectedVirtualMarker>,
    )>,
    active_display: Single<(&Display, Entity), With<ActiveDisplayMarker>>,
    window_manager: Res<WindowManager>,
    sizes: Query<&Bounds>,
    mut fullscreen_order: Local<u64>,
    mut commands: Commands,
) {
    if !messages
        .read()
        .any(|event| matches!(event, Event::SpaceChanged))
    {
        return;
    }
    let (active_display, display_entity) = *active_display;

    let Ok(workspace_id) = window_manager.active_display_space(active_display.id()) else {
        error!("Unable to get active workspace id!");
        return;
    };

    let mut remove_from = None;
    let mut insert_into = None;
    for (strip, entity, active, selected) in &workspaces {
        if active && strip.id() == workspace_id {
            debug!("Workspace id {} already active", strip.id());
            return;
        }
        if active && strip.id() != workspace_id {
            debug!("Workspace id {} no longer active", strip.id());
            remove_from = Some(entity);
        }
        if !active && strip.id() == workspace_id && selected {
            debug!("Workspace id {} is active", strip.id());
            insert_into = Some(entity);
        }
    }

    if insert_into.is_none() {
        // Fallback: find any strip for this workspace, preferably the one with virtual_index 0.
        insert_into = workspaces
            .iter()
            .filter(|(strip, _, _, _)| strip.id() == workspace_id)
            .min_by_key(|(strip, _, _, _)| strip.virtual_index)
            .map(|(_, entity, _, _)| entity);
    }

    if insert_into.is_none()
        && let Some(old_space) = remove_from
        && window_manager.is_fullscreen_space(active_display.id())
        && let Ok((mut old_strip, old_strip_entity, _, _)) = workspaces.get_mut(old_space)
        && let Some(fullscreen_window) =
            fullscreen_window_in_strip(workspace_id, &old_strip, &windows, &window_manager)
        && let Ok(original_index) = old_strip.index_of(fullscreen_window)
    {
        debug!("workspace_change: space={workspace_id} fullscreen");

        let fullscreen_marker = NativeFullscreenMarker {
            layout_strip: old_strip_entity,
            workspace_id: old_strip.id(),
            index: original_index,
            order: *fullscreen_order,
            size: sizes.get(fullscreen_window).ok().map(|Bounds(size)| *size),
        };
        *fullscreen_order += 1;
        old_strip.remove(fullscreen_window);

        let fullscreen_strip = LayoutStrip::fullscreen(workspace_id, fullscreen_window);
        let entity = commands
            .spawn((
                Position(active_display.bounds().min),
                fullscreen_marker,
                fullscreen_strip,
                ChildOf(display_entity),
            ))
            .id();
        insert_into = Some(entity);
    }

    if let Some(into) = insert_into
        && let Ok(mut entity_commands) = commands.get_entity(into)
    {
        entity_commands.try_insert(ActiveWorkspaceMarker);
    }
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
fn detect_moved_windows(
    activated_workspace: Single<Entity, Added<ActiveWorkspaceMarker>>,
    mut workspaces: Query<(
        &mut LayoutStrip,
        Entity,
        Has<NativeFullscreenMarker>,
        Option<&ChildOf>,
    )>,
    apps: Query<&mut Application>,
    window_manager: Res<WindowManager>,
    reconcile_state: Option<Res<crate::ecs::display::DisplayReconcileState>>,
    mut ignored_windows: Local<HashSet<WinID>>,
    mut ctx: WindowCtx,
) {
    let Ok((workspace_id, target_display)) = workspaces
        .get(*activated_workspace)
        .map(|(strip, _, _, child)| (strip.id(), child.map(ChildOf::parent)))
    else {
        return;
    };
    debug!("workspace {workspace_id}");

    let strips = workspaces
        .iter()
        .filter_map(|strip| (strip.0.id() == workspace_id).then_some(strip.0))
        .collect::<Vec<_>>();
    let find_window = |window_id| {
        ctx.windows
            .find_managed(window_id)
            .map(|(_, entity)| entity)
    };
    let Ok((moved_windows, mut unresolved)) =
        windows_not_in_strips(workspace_id, find_window, &strips, &window_manager).inspect_err(
            |err| {
                warn!("unable to get windows in the current workspace: {err}");
            },
        )
    else {
        return;
    };
    // Skip known, but unmanaged windows.
    unresolved.retain(|window_id| {
        !ignored_windows.contains(window_id) && ctx.windows.find(*window_id).is_none()
    });

    if !unresolved.is_empty() {
        let unresolved_ids = unresolved.iter().copied().collect::<HashSet<_>>();
        // Retry unresolved window IDs: during startup bruteforce, windows on
        // inactive workspaces may have stale AX attributes (e.g. AXGroup instead
        // of AXWindow).  Now that this workspace is active, re-query each app's
        // window list — the AX data should be correct.
        let retry_windows = apps
            .into_iter()
            .flat_map(|app| {
                app.window_list(&ctx.config)
                    .into_iter()
                    .filter(|window| unresolved_ids.contains(&window.id()))
            })
            .collect::<Vec<_>>();
        if retry_windows.is_empty() {
            for id in unresolved_ids {
                ignored_windows.insert(id);
            }
        } else {
            debug!(
                "retrying unresolved windows: {}",
                retry_windows
                    .iter()
                    .map(|window| format!("{}", window.id()))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            ctx.commands.trigger(SpawnWindowTrigger(retry_windows));
        }
    }

    if reconcile_state.is_some_and(|state| state.is_settling()) {
        return;
    }

    let moved_set: bevy::ecs::entity::EntityHashSet = moved_windows
        .iter()
        .copied()
        .filter(|&entity| {
            !workspaces
                .iter()
                .any(|(strip, _, fullscreen, _)| fullscreen && strip.contains(entity))
        })
        .collect();
    if moved_set.is_empty() {
        return;
    }

    if is_batch_workspace_move(workspace_id, &moved_set, &workspaces)
        && let Some(display_entity) = target_display
    {
        ctx.commands.queue(move |world: &mut World| {
            crate::ecs::display::migrate_moved_windows_for_space(
                world,
                display_entity,
                workspace_id,
            );
        });
        return;
    }

    for entity in moved_windows {
        if !moved_set.contains(&entity) {
            continue;
        }

        debug!("Window {entity} moved to workspace {workspace_id}.");
        let moving_entities = workspaces
            .iter()
            .find_map(|(strip, _, _, _)| strip.tab_group(entity))
            .unwrap_or_else(|| vec![entity]);
        for (mut strip, strip_entity, _, _) in &mut workspaces {
            if strip_entity == *activated_workspace {
                strip.append_tab_group(&moving_entities);
            } else {
                for moving_entity in &moving_entities {
                    strip.remove(*moving_entity);
                }
            }
        }
    }
}

fn is_batch_workspace_move(
    workspace_id: WorkspaceId,
    moved_set: &bevy::ecs::entity::EntityHashSet,
    workspaces: &Query<(
        &mut LayoutStrip,
        Entity,
        Has<NativeFullscreenMarker>,
        Option<&ChildOf>,
    )>,
) -> bool {
    workspaces.iter().any(|(strip, _, fullscreen, child)| {
        if fullscreen || strip.id() == workspace_id {
            return false;
        }
        let matching: Vec<Entity> = strip
            .all_windows()
            .into_iter()
            .filter(|entity| moved_set.contains(entity))
            .collect();
        if matching.is_empty() {
            return false;
        }
        if child.is_none() {
            return true;
        }
        let first_group = strip
            .tab_group(matching[0])
            .unwrap_or_else(|| vec![matching[0]]);
        matching.iter().any(|entity| !first_group.contains(entity))
    })
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
fn workspace_destroyed_handler(
    mut messages: MessageReader<Event>,
    mut workspaces: Populated<(&mut LayoutStrip, Entity, Option<&NativeFullscreenMarker>)>,
    mut sizes: Query<&mut Bounds, Without<LayoutStrip>>,
    mut focus_history: ResMut<FocusHistory>,
    mut commands: Commands,
) {
    for event in messages.read() {
        let Event::SpaceDestroyed { space_id } = event else {
            continue;
        };
        focus_history.forget_workspace(*space_id);

        let Some((entity, fullscreen)) =
            workspaces.iter().find_map(|(strip, entity, fullscreen)| {
                let window = strip.first().ok().and_then(|col| col.top());
                (strip.id() == *space_id).then_some((entity, window.zip(fullscreen.cloned())))
            })
        else {
            continue;
        };

        if let Some((
            window,
            NativeFullscreenMarker {
                layout_strip,
                workspace_id,
                index,
                size,
                ..
            },
        )) = fullscreen
        {
            let mut strip = workspaces
                .iter_mut()
                .find_map(|(strip, entity, _)| (entity == layout_strip).then_some(strip));
            if strip.is_none() {
                strip = workspaces
                    .iter_mut()
                    .find_map(|(strip, _, _)| (strip.id() == workspace_id).then_some(strip));
            }

            debug!(
                "previously fullscreened window {entity} inserted at {}",
                index
            );
            if let Some(mut strip) = strip {
                strip.insert_at(index, window);
                // Back at the size it had in the strip, not wherever the
                // app's animation out of fullscreen has got to.
                if let Some(size) = size
                    && let Ok(mut bounds) = sizes.get_mut(window)
                {
                    bounds.0 = size;
                }
                commands.reshuffle_around(window);
            }
        }

        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            debug!("Workspace destroyed {space_id} {entity}");
            entity_commands.try_despawn();
        }
    }
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
fn workspace_created_handler(
    mut messages: MessageReader<Event>,
    active_display: Single<(&Display, Entity), With<ActiveDisplayMarker>>,
    workspaces: Query<&LayoutStrip>,
    mut commands: Commands,
) {
    for event in messages.read() {
        let Event::SpaceCreated { space_id } = event else {
            continue;
        };

        if workspaces.into_iter().any(|strip| strip.id() == *space_id) {
            warn!("Workspace {space_id} already exists!");
            continue;
        }
        debug!("Workspace create {space_id}");
        let (active_display, display_entity) = *active_display;
        let strip = LayoutStrip::new(*space_id, 0);
        let origin = active_display.bounds().min;
        commands.spawn_layout_strip(strip, origin, display_entity, false);
    }
}

fn windows_not_in_strips<F: Fn(WinID) -> Option<Entity>>(
    workspace_id: WorkspaceId,
    find_window: F,
    strips: &[&LayoutStrip],
    window_manager: &WindowManager,
) -> Result<(Vec<Entity>, Vec<WinID>)> {
    window_manager
        .windows_in_workspace(workspace_id)
        .map(|ids| {
            let mut moved = Vec::new();
            let mut unresolved = Vec::new();
            for id in ids {
                if let Some(entity) = find_window(id) {
                    // If window exists in any of the active workspace rows.
                    if strips.iter().any(|strip| strip.contains(entity)) {
                        continue;
                    }
                    moved.push(entity);
                } else {
                    unresolved.push(id);
                }
            }
            (moved, unresolved)
        })
}

#[instrument(level = Level::DEBUG, skip_all)]
fn find_orphaned_workspaces(
    orphans: Populated<(&LayoutStrip, Entity, &Timeout, Option<&ChildOf>), With<Timeout>>,
    displays: Populated<(&Display, Entity)>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    let present = window_manager.present_displays();
    let mut rehomed = false;

    for (orphan, orphan_entity, timeout, child) in orphans {
        // Row 0 is the row every space is created with, so it is re-parented
        // like a populated strip: despawning it leaves the space numbered from
        // "2" with no row that any switch or reap path recreates.
        if orphan.len() == 0 && orphan.virtual_index > 0 {
            if let Ok(mut cmd) = commands.get_entity(orphan_entity) {
                cmd.try_despawn();
            }
            debug!("despawning empty orphan workspace {}", orphan.id());
            continue;
        }
        if child.is_some() {
            // Was reparented, remove timer.
            if let Ok(mut cmd) = commands.get_entity(orphan_entity) {
                cmd.try_remove::<Timeout>();
            }
            debug!(
                "layout strip {} was re-parented, removing timeout.",
                orphan.id()
            );
            continue;
        }

        if timeout.timer.is_finished() {
            // Rescue windows from orphaned strips before despawning by floating them.
            debug!("Rescue windows from timed out orphan {}.", orphan.id());
            for lost_window in orphan.all_windows() {
                if let Ok(mut cmd) = commands.get_entity(lost_window) {
                    cmd.try_insert(Unmanaged::Floating);
                }
            }
            continue;
        }

        // Find which display now owns this space ID.
        let target = present.iter().find_map(|(present_display, spaces)| {
            if spaces.iter().any(|&id| id == orphan.id()) {
                displays
                    .iter()
                    .find(|(d, _)| d.id() == present_display.id())
            } else {
                None
            }
        });
        let Some((target_display, target_entity)) = target else {
            continue; // No display owns this space yet; wait for next tick.
        };

        debug!(
            "Re-parenting orphaned strip {} to display {}",
            orphan.id(),
            target_display.id(),
        );

        if let Ok(mut cmd) = commands.get_entity(orphan_entity) {
            cmd.try_remove::<Timeout>().insert(ChildOf(target_entity));
            commands.queue(move |world: &mut World| {
                crate::ecs::display::refresh_reparented_strip(world, orphan_entity);
            });
            rehomed = true;
        }
    }
    if rehomed {
        commands.trigger(SendMessageTrigger(Event::DisplayChanged));
    }
}

#[allow(clippy::needless_pass_by_value)]
pub(crate) fn cleanup_unordered_windows(
    windows: Query<&Window>,
    workspaces: Query<&LayoutStrip>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    let windows = workspaces
        .iter()
        .flat_map(|strip| {
            strip
                .all_windows()
                .into_iter()
                .filter(|entity| !strip.tabbed(*entity))
        })
        .filter_map(|entity| windows.get(entity).ok());

    for window in windows {
        let window_id = window.id();
        if window_manager.window_is_unordered(window_id) && !window.is_alive() {
            debug!("Window {window_id} is unordered; removing it.");
            commands.trigger(SendMessageTrigger(Event::WindowDestroyed {
                window_id,
                source: DestroySource::Accessibility,
            }));
        }
    }
}

/// Removes previuos `ActiveWorkspaceMarker`'s when a new one is inserted.
#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
fn cleanup_active_workspace_marker(
    trigger: On<Add, ActiveWorkspaceMarker>,
    workspaces: Query<(Entity, Has<ActiveWorkspaceMarker>), With<LayoutStrip>>,
    mut commands: Commands,
) {
    workspaces.iter().for_each(|(entity, marker)| {
        if entity == trigger.entity
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            // Mark the currently selected VW with selected marker. This also removes the previously
            // selected markers from other VW's on the same workspace.
            entity_commands.try_insert(SelectedVirtualMarker);
        } else if marker && let Ok(mut entity_commands) = commands.get_entity(entity) {
            // Remove the active marker from any other workspace.
            entity_commands.try_remove::<ActiveWorkspaceMarker>();
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn flash_workspace_on_activation(
    active_display: Single<Entity, With<ActiveDisplayMarker>>,
    catalog: crate::ecs::numbering::WorkspaceCatalog,
    displays: Query<(Entity, &Display)>,
    strips: PopupStrips,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    mut previous_by_display: Local<EntityHashMap<Entity>>,
    mut commands: Commands,
) {
    previous_by_display.retain(|display, _| displays.contains(*display));
    for (display_entity, display) in &displays {
        if previous_by_display.contains_key(&display_entity) {
            continue;
        }
        let Ok(space_id) = window_manager.active_display_space(display.id()) else {
            continue;
        };
        let selected = strips
            .iter()
            .filter(|(_, strip, parent, _, _, _)| {
                parent.parent() == display_entity && strip.id() == space_id
            })
            .min_by_key(|(_, strip, _, _, selected, _)| (!*selected, strip.virtual_index));
        if let Some((strip_entity, _, _, _, _, _)) = selected {
            previous_by_display.insert(display_entity, strip_entity);
        }
    }

    let Some((entity, strip, display, _, _, restored)) =
        strips.iter().find(|(_, _, _, active, _, _)| *active)
    else {
        return;
    };
    if display.parent() != *active_display {
        // Focus can activate the destination strip before the OS notifies us
        // which display is active. Re-run when ActiveDisplayMarker moves so the
        // message is never rendered at the old display's coordinates.
        return;
    }

    // Compare only with the strip last active on this display. A focus move
    // between displays is not a workspace switch on either display.
    let switched = previous_by_display
        .insert(display.parent(), entity)
        .is_some_and(|old| old != entity);
    if restored {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<RestoredActivation>();
        }
        return;
    }
    // With the minimap on, its rows carry the workspace number instead.
    if switched && config.workspace_popup_status() && !config.minimap_enabled() {
        // The number on this display, matching its shortcuts and menu.
        let number = catalog
            .on_display(display.parent())
            .iter()
            .position(|workspace| workspace.strip == entity)
            .unwrap_or(usize::try_from(strip.virtual_index).unwrap_or(0));
        commands.flash_message(format!("{}", number + 1), 1.0);
    }
}

/// Removes previuos `SelectedVirtualMarker`'s when a new one is inserted.
#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
fn cleanup_selected_space_marker(
    trigger: On<Add, SelectedVirtualMarker>,
    workspaces: Query<(Entity, &LayoutStrip, Has<SelectedVirtualMarker>)>,
    mut commands: Commands,
) {
    let Ok(workspace_id) = workspaces
        .get(trigger.entity)
        .map(|(_, strip, _)| strip.id())
    else {
        return;
    };

    // Remove the marker from other strips on the same workspace.
    workspaces.iter().for_each(|(entity, strip, marker)| {
        if marker
            && entity != trigger.entity
            && strip.id() == workspace_id
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_remove::<SelectedVirtualMarker>();
        }
    });
}

#[allow(clippy::too_many_lines)]
fn handle_virtual_window_moves(
    moved_windows: Populated<(Entity, &VirtualMoveMarker), With<Window>>,
    mut workspaces: MovableStrips,
    windows: Windows,
    mut scrollings: Query<&mut Scrolling>,
    active_display: Single<(Entity, &Display, Option<&DockPosition>), With<ActiveDisplayMarker>>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let Some((workspace_id, source_entity)) = workspaces
        .iter()
        .find_map(|(entity, strip, _, active, _)| active.then_some((strip.id(), entity)))
    else {
        return;
    };

    let (display_entity, active_display, dock) = *active_display;
    let viewport = active_display.actual_display_bounds(dock, &config);
    for (window_entity, move_marker) in &moved_windows {
        let moving_entities = workspaces
            .get(source_entity)
            .ok()
            .and_then(|(_, strip, _, _, _)| strip.tab_group(window_entity))
            .unwrap_or_else(|| vec![window_entity]);
        for moving_entity in &moving_entities {
            if let Ok(mut entity_commands) = commands.get_entity(*moving_entity) {
                entity_commands.try_remove::<VirtualMoveMarker>();
            }
        }
        let follow = matches!(move_marker.move_focus, MoveFocus::Follow);

        let target_idx = move_marker.target_virtual_index;
        let target = workspaces.iter().find_map(|(entity, strip, _, _, _)| {
            (strip.id() == workspace_id && strip.virtual_index == target_idx).then_some(entity)
        });

        // Must be captured before strip.remove below.
        let source_neighbour =
            workspaces
                .get(source_entity)
                .ok()
                .and_then(|(_, strip, _, _, _)| {
                    strip
                        .left_neighbour(window_entity)
                        .or_else(|| strip.right_neighbour(window_entity))
                });
        // If source will be empty after the move, Stay becomes Follow
        // since there's nothing left to look at.
        let stay = !follow && source_neighbour.is_some();

        // With `insert_windows_mid_strip`, the window keeps its current on-screen
        // x. For an existing destination, work out the column slot nearest that x
        // and the scroll offset that lands it there; for a new strip the lone
        // window just sits at that x.
        let moved_left = config
            .insert_windows_mid_strip()
            .then(|| windows.moving_frame(window_entity).map(|frame| frame.min.x))
            .flatten();
        let mid_placement = moved_left.and_then(|moved_left| {
            let (_, strip, position, _, previous) = workspaces.get(target?).ok()?;
            let scroll_x = previous.map_or(position.0.x, |previous| previous.origin.x);
            Some(mid_strip_slot(strip, scroll_x, moved_left, &windows))
        });

        let target_entity = if let Some(entity) = target {
            entity
        } else {
            // Stay: spawn offscreen with PreviousStripPosition for later restoration.
            // Follow (or empty source): spawn visible, user is switching to it.
            let visible_origin = viewport.min;
            // mid-strip: keep the lone window at its current x.
            let shown = Origin::new(moved_left.unwrap_or(visible_origin.x), visible_origin.y);
            let parked = viewport.max - PARKED_STRIP_SLIVER;
            let origin = if stay { parked } else { shown };
            debug!(
                "Creating new virtual row {target_idx} on workspace {}",
                workspace_id
            );
            let mut new_strip = LayoutStrip::new(workspace_id, target_idx);
            new_strip.append_tab_group(&moving_entities);

            let mut spawned = commands.spawn_layout_strip(new_strip, origin, display_entity, false);
            if stay {
                // show_active_workspace needs this to restore the strip
                // onscreen when the user later switches to this workspace.
                spawned.insert(PreviousStripPosition {
                    origin: shown,
                    focus: Some(window_entity),
                });
            }
            spawned.id()
        };

        // Preserve the source strip's scroll position for when the user returns.
        if !stay
            && let Ok(mut entity_commands) = commands.get_entity(source_entity)
            && let Ok((_, source_strip, position, _, _)) = workspaces.get(source_entity)
        {
            let focus = source_strip
                .left_neighbour(window_entity)
                .or_else(|| source_strip.right_neighbour(window_entity));
            entity_commands.try_insert(PreviousStripPosition {
                origin: position.0,
                focus,
            });
        }

        // Move the window before moving markers to avoid being detected as a moved window.
        for (entity, mut strip, _, _, _) in &mut workspaces {
            if entity == target_entity {
                match (mid_placement, move_marker.column) {
                    (Some((slot, _)), _) => strip.insert_tab_group_at(slot, &moving_entities),
                    (None, Some(column)) if column < strip.len() => {
                        strip.insert_tab_group_at(column, &moving_entities);
                    }
                    (None, _) => strip.append_tab_group(&moving_entities),
                }
            } else {
                for moving_entity in &moving_entities {
                    strip.remove(*moving_entity);
                }
            }
        }

        // Scroll the destination so the inserted window keeps its exact x. Done
        // before the strip is shown so show_active_workspace snaps every window
        // to its final spot in one go (no horizontal slide). Resetting Scrolling
        // stops stale momentum from overriding the offset on reactivation.
        if let Some((_, desired_scroll)) = mid_placement {
            if let Ok((_, _, _, _, Some(mut previous))) = workspaces.get_mut(target_entity) {
                previous.origin.x = desired_scroll;
            }
            if let Ok(mut scroll) = scrollings.get_mut(target_entity) {
                scroll.position = f64::from(desired_scroll);
                scroll.velocity = 0.0;
            }
        }

        // Insert new markers. ActiveWorkspaceMarker switches the view.
        if let Ok(mut entity_commands) = commands.get_entity(target_entity)
            && !stay
        {
            entity_commands.try_insert(ActiveWorkspaceMarker);
        }

        if stay && let Some(neighbour) = source_neighbour {
            // Layout chain repositions the window offscreen with its hidden strip.
            commands.focus_entity(neighbour, false);

            // Force position change on the hidden strip, so it hides the moved window.
            if let Ok(mut position) = workspaces
                .get_mut(target_entity)
                .map(|(_, _, pos, _, _)| pos)
            {
                position.set_changed();
            }
        } else {
            let previous_position = workspaces
                .get_mut(target_entity)
                .ok()
                .and_then(|(_, _, _, _, previos_pos)| previos_pos);
            if let Some(mut previous) = previous_position {
                previous.focus = Some(window_entity);
            }
            commands.reshuffle_around(window_entity);

            if mid_placement.is_none()
                && let Ok(mut entity_commands) = commands.get_entity(window_entity)
            {
                entity_commands.try_remove::<FocusedMarker>();
                commands.focus_entity(window_entity, false);
            }
        }
        debug!(
            "Moved window {} to virtual workspace {}",
            window_entity, target_idx
        );
    }
}

/// Picks where in `strip` a window currently at on-screen x `moved_left` should
/// be inserted so it keeps that position. Inserting at column `i` lands the
/// window at that column's left edge, so we choose the column boundary nearest
/// `moved_left`, then return the scroll offset that makes that slot sit exactly
/// at `moved_left`. `scroll_x` is the strip's (intended) scroll offset.
///
/// Returns `(insert_index, desired_scroll)`.
fn mid_strip_slot(
    strip: &LayoutStrip,
    scroll_x: i32,
    moved_left: i32,
    windows: &Windows,
) -> (usize, i32) {
    let columns: Vec<(i32, i32)> = strip
        .all_columns()
        .into_iter()
        .filter_map(|column| {
            let layout_x = windows.layout_position(column)?.0.x;
            let width = windows
                .moving_frame(column)
                .map_or(0, |frame| frame.width());
            Some((layout_x, width))
        })
        .collect();

    let mut index = columns.len();
    let mut chosen_layout_x = columns
        .last()
        .map_or(0, |(layout_x, width)| layout_x + width);
    let mut best = (chosen_layout_x + scroll_x - moved_left).abs();
    for (i, (layout_x, _)) in columns.iter().enumerate() {
        let dist = (layout_x + scroll_x - moved_left).abs();
        if dist < best {
            best = dist;
            index = i;
            chosen_layout_x = *layout_x;
        }
    }
    (index, moved_left - chosen_layout_x)
}

/// Handles the keybinding for switching between virtual workspaces. Moving South
/// creates a new workspace if the current one is populated and auto-create is on.
#[allow(clippy::too_many_lines)]
#[instrument(level = Level::DEBUG, skip_all)]
fn switch_virtual_workspace_bind(
    mut messages: MessageReader<Event>,
    windows: Windows,
    active_display: ActiveDisplay,
    workspaces: Query<(Entity, &LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let Some(operation) = filter_window_operations(&mut messages, |op| {
        matches!(
            op,
            Operation::Virtual(_) | Operation::VirtualAdd | Operation::FocusOrVirtual(_)
        )
    })
    .next() else {
        return;
    };

    // `FocusOrVirtual` is a distinct command from `Operation::Virtual` on
    // purpose: `window_virtual_north/south` must keep meaning exactly
    // "switch the virtual workspace", unconditionally, for anyone who binds
    // it that way — this new command is for callers who explicitly want
    // "focus a stack neighbor above/below first, and only switch workspace
    // once there's nothing left to focus", the same within-column traversal
    // `window_focus_north/south` uses. Only North/South are meaningful here
    // (there's no "focus" reading of East/West/First/Last/Nth to pair with
    // a workspace switch); anything else is a no-op. Once the focus check
    // doesn't apply, this reduces to a plain `Operation::Virtual(direction)`
    // and falls through to the exact same switching logic below.
    let synthesized_virtual;
    let operation = match operation {
        Operation::FocusOrVirtual(direction @ (Direction::North | Direction::South)) => {
            if let Some((_, focused_entity)) = windows.focused()
                && let Some(target) = get_window_in_direction(
                    direction,
                    focused_entity,
                    active_display.active_strip(),
                )
            {
                commands.focus_entity(target, true);
                commands.reshuffle_around(target);
                return;
            }
            synthesized_virtual = Operation::Virtual(direction.clone());
            &synthesized_virtual
        }
        Operation::FocusOrVirtual(_) => return,
        operation => operation,
    };

    let workspace_id = active_display.active_strip().id();
    let mut rows = workspaces
        .iter()
        .filter(|(_, strip, _)| strip.id() == workspace_id)
        .collect::<Vec<_>>();

    if rows.is_empty() {
        return;
    }
    rows.sort_by_key(|(_, strip, _)| strip.virtual_index);

    let current_index = rows.iter().position(|(_, _, active)| *active).unwrap_or(0);
    let next_index = match operation {
        Operation::Virtual(Direction::South | Direction::East) => {
            if current_index + 1 < rows.len() {
                current_index + 1
            } else if active_display.active_strip().len() != 0
                && config.create_workspace_automatically()
            {
                let target_index = rows[current_index].1.virtual_index + 1;
                commands.spawn_layout_strip(
                    LayoutStrip::new(workspace_id, target_index),
                    active_display.bounds().min,
                    active_display.entity(),
                    true,
                );
                return;
            } else {
                current_index
            }
        }
        Operation::Virtual(Direction::North | Direction::West) => current_index.saturating_sub(1),
        Operation::Virtual(Direction::First) => 0,
        Operation::Virtual(Direction::Last) => rows.len().saturating_sub(1),
        Operation::VirtualAdd => {
            let next_virtual_index = rows
                .iter()
                .map(|(_, strip, _)| strip.virtual_index)
                .max()
                .unwrap_or(0)
                + 1;

            commands.spawn_layout_strip(
                LayoutStrip::new(workspace_id, next_virtual_index),
                active_display.bounds().min,
                active_display.entity(),
                true,
            );

            return;
        }
        _ => return,
    };

    if next_index == current_index {
        return;
    }

    let new_entity = rows[next_index].0;
    if let Ok(mut entity_commands) = commands.get_entity(new_entity) {
        entity_commands.try_insert(ActiveWorkspaceMarker);
    }
    debug!(
        "Switched virtual workspace on display {} from {} to {}",
        active_display.id(),
        rows[current_index].1.virtual_index,
        rows[next_index].1.virtual_index
    );
}

/// Moves `window` from the active strip into the strip of `target`, a
/// workspace on another display, following it there or staying put.
fn move_window_to_display(
    window: Entity,
    target: crate::ecs::numbering::NumberedWorkspace,
    move_focus: MoveFocus,
    catalog: &crate::ecs::numbering::WorkspaceCatalog,
    active_display: &ActiveDisplay,
    commands: &mut Commands,
) {
    let source = active_display.active_strip();
    let neighbour = source
        .left_neighbour(window)
        .or_else(|| source.right_neighbour(window));
    let target_strip = target.strip;
    commands.queue(move |world: &mut World| {
        let mut strips = world.query::<&mut LayoutStrip>();
        for mut strip in strips.iter_mut(world) {
            if strip.contains(window) {
                strip.remove(window);
            }
        }
        if let Ok(mut strip) = strips.get_mut(world, target_strip) {
            strip.append(window);
        }
    });
    // Onto the other display; its strip lays it out from there.
    if let Some(display) = catalog.display(target.display) {
        commands.reposition_entity(window, display.bounds().min);
    }
    if let Some(neighbour) = neighbour {
        commands.reshuffle_around(neighbour);
    }
    match move_focus {
        MoveFocus::Follow => {
            if let Ok(mut entity_commands) = commands.get_entity(target_strip) {
                entity_commands.try_insert(ActiveWorkspaceMarker);
            }
            commands.focus_entity(window, true);
            commands.reshuffle_around(window);
        }
        MoveFocus::Stay => {
            if let Some(neighbour) = neighbour {
                commands.focus_entity(neighbour, false);
            }
        }
    }
}

/// Handles the keybinding to move windows between virtual workspaces.
/// Missing destinations are created by `handle_virtual_window_moves`. South at
/// the last row only proceeds when `create_workspace_automatically` is on;
/// numbered targets always may create, row 0 included.
#[instrument(level = Level::DEBUG, skip_all)]
fn move_virtual_workspace_bind(
    mut messages: MessageReader<Event>,
    windows: Windows,
    active_display: ActiveDisplay,
    workspaces: Query<(Entity, &LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    catalog: crate::ecs::numbering::WorkspaceCatalog,
    config: Res<Config>,
    mut commands: Commands,
) {
    let Some(operation) = filter_window_operations(&mut messages, |op| {
        matches!(
            op,
            Operation::VirtualMove(_, _) | Operation::VirtualMoveNumber(_, _)
        )
    })
    .next() else {
        return;
    };

    let Some((_, focused_entity)) = windows.focused() else {
        return;
    };

    let mut rows = workspaces
        .iter()
        .filter(|(_, strip, _)| strip.id() == active_display.active_strip().id())
        .collect::<Vec<_>>();
    rows.sort_by_key(|(_, strip, _)| strip.virtual_index);

    let current_virtual_index = active_display.active_strip().virtual_index;
    let current_index = rows.iter().position(|(_, _, active)| *active).unwrap_or(0);

    let (target_virtual_index, move_focus) = match operation {
        Operation::VirtualMove(Direction::South | Direction::East, move_focus)
            if active_display.active_strip().len() > 1 =>
        {
            if config.create_workspace_automatically() && current_index + 1 < rows.len() {
                (rows[current_index + 1].1.virtual_index, *move_focus)
            } else {
                (current_virtual_index + 1, *move_focus)
            }
        }
        Operation::VirtualMove(Direction::North | Direction::West, move_focus) => {
            if current_virtual_index == 0 {
                return;
            }
            (current_virtual_index - 1, *move_focus)
        }
        Operation::VirtualMove(Direction::First, move_focus) => {
            if current_virtual_index == 0 {
                return;
            }
            (0, *move_focus)
        }
        Operation::VirtualMove(Direction::Last, move_focus) => {
            let last_virtual_index = rows.last().map_or(0, |(_, strip, _)| strip.virtual_index);
            if current_virtual_index == last_virtual_index {
                return;
            }
            (last_virtual_index, *move_focus)
        }
        // Numbered moves stay on the focused display, like numbered switches.
        Operation::VirtualMoveNumber(number, move_focus) => {
            let highest = rows.last().map_or(0, |(_, strip, _)| strip.virtual_index);
            let Some(target) = numbered_move_target(*number, highest, &catalog, &active_display)
            else {
                return;
            };
            (target, *move_focus)
        }
        _ => return,
    };

    if let Ok(mut entity_commands) = commands.get_entity(focused_entity) {
        entity_commands.try_insert(VirtualMoveMarker {
            target_virtual_index,
            move_focus,
            column: None,
        });
    }

    debug!("Moving {focused_entity} to new virtual space {target_virtual_index}");
}

/// Resolves a display-local number to its virtual index. A number past the
/// last opens the next workspace on this display; the current one is a no-op.
fn numbered_move_target(
    number: u32,
    highest: u32,
    catalog: &crate::ecs::numbering::WorkspaceCatalog,
    active_display: &ActiveDisplay,
) -> Option<u32> {
    let workspaces = catalog.on_display(active_display.entity());
    let Some(target) = usize::try_from(number)
        .ok()
        .and_then(|number| workspaces.get(number).copied())
    else {
        return Some(highest + 1);
    };
    let target_strip = catalog.strip(target.strip)?;
    (target_strip.virtual_index != active_display.active_strip().virtual_index)
        .then_some(target_strip.virtual_index)
}

/// A place on the workspace drop bar a window can be dropped on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DropTarget {
    /// A concrete workspace, including its display, independent of its label.
    Workspace(Entity),
    /// A new workspace, after the last one on this display.
    NewOn(Entity),
}

/// Asks for `window` to go to `target`, as dropping it on the workspace drop
/// bar does. Focus stays on the workspace in front.
#[derive(BevyEvent, Clone, Copy)]
pub(crate) struct DropOnWorkspaceTrigger {
    pub window: Entity,
    pub target: DropTarget,
}

#[allow(clippy::too_many_arguments)]
fn drop_on_workspace(
    trigger: On<DropOnWorkspaceTrigger>,
    active_display: ActiveDisplay,
    workspaces: Query<&LayoutStrip>,
    displays: Query<(&Display, Option<&DockPosition>)>,
    catalog: crate::ecs::numbering::WorkspaceCatalog,
    config: Res<Config>,
    mut commands: Commands,
) {
    let DropOnWorkspaceTrigger { window, target } = *trigger.event();
    if !active_display.active_strip().contains(window) {
        return;
    }
    let highest_on = |space: WorkspaceId| {
        workspaces
            .iter()
            .filter(|strip| strip.id() == space)
            .map(|strip| strip.virtual_index)
            .max()
    };
    let space = active_display.active_strip().id();
    let target_virtual_index = match target {
        DropTarget::Workspace(entity) => {
            let Some(target) = catalog
                .list()
                .into_iter()
                .find(|workspace| workspace.strip == entity)
            else {
                return;
            };
            if target.display != active_display.entity() {
                move_window_to_display(
                    window,
                    target,
                    MoveFocus::Stay,
                    &catalog,
                    &active_display,
                    &mut commands,
                );
                return;
            }
            let Some(strip) = catalog.strip(entity) else {
                return;
            };
            if entity == active_display.active_strip_entity() {
                return;
            }
            strip.virtual_index
        }
        // On this display, a number past the last opens a new workspace here.
        DropTarget::NewOn(display) if display == active_display.entity() => {
            highest_on(space).map_or(0, |highest| highest + 1)
        }
        DropTarget::NewOn(display) => {
            // The Space the display shows, by the strips numbered on it.
            let Some(space) = catalog
                .list()
                .iter()
                .find(|workspace| workspace.display == display)
                .and_then(|workspace| catalog.strip(workspace.strip))
                .map(LayoutStrip::id)
            else {
                return;
            };
            let Ok((other, dock)) = displays.get(display) else {
                return;
            };
            let virtual_index = highest_on(space).map_or(0, |highest| highest + 1);
            move_window_to_new_workspace(
                window,
                LayoutStrip::new(space, virtual_index),
                display,
                other.actual_display_bounds(dock, &config),
                &active_display,
                &mut commands,
            );
            return;
        }
    };
    if let Ok(mut entity_commands) = commands.get_entity(window) {
        entity_commands.try_insert(VirtualMoveMarker {
            target_virtual_index,
            move_focus: MoveFocus::Stay,
            column: None,
        });
    }
    debug!("Dropped {window} on virtual space {target_virtual_index}");
}

/// Moves `window` from the active strip into `strip`, a new workspace on
/// another display, parked out of sight the way a workspace not on screen
/// is. Focus stays where it is.
fn move_window_to_new_workspace(
    window: Entity,
    mut strip: LayoutStrip,
    display: Entity,
    viewport: IRect,
    active_display: &ActiveDisplay,
    commands: &mut Commands,
) {
    let source = active_display.active_strip();
    let neighbour = source
        .left_neighbour(window)
        .or_else(|| source.right_neighbour(window));
    // Out of the strip it is in before it goes into the new one.
    commands.queue(move |world: &mut World| {
        let mut strips = world.query::<&mut LayoutStrip>();
        for mut strip in strips.iter_mut(world) {
            if strip.contains(window) {
                strip.remove(window);
            }
        }
    });
    debug!(
        "Dropped {window} on new virtual row {} of workspace {}",
        strip.virtual_index,
        strip.id()
    );
    strip.append(window);
    let parked = viewport.max - PARKED_STRIP_SLIVER;
    // No `spawn_layout_strip`: its selected marker would take the display's
    // shown workspace away from it.
    commands.spawn((
        strip,
        Position(parked),
        ChildOf(display),
        PreviousStripPosition {
            origin: viewport.min,
            focus: Some(window),
        },
    ));
    commands.reposition_entity(window, parked);
    if let Some(neighbour) = neighbour {
        commands.reshuffle_around(neighbour);
        commands.focus_entity(neighbour, false);
    }
}

/// The column of `strip` whose window sits nearest the display's horizontal
/// centre. Stands in for the focus a strip never had when it is parked, so
/// that returning to it lands on whatever the user was looking at.
fn column_closest_to_center(
    strip: &LayoutStrip,
    display: &Display,
    windows: &Windows,
) -> Option<Entity> {
    let display_center = display.bounds().center().x;
    strip
        .all_columns()
        .into_iter()
        .filter_map(|candidate| {
            let center = windows.moving_frame(candidate)?.center().x;
            Some((candidate, (center - display_center).abs()))
        })
        .min_by_key(|(_, distance)| *distance)
        .map(|(candidate, _)| candidate)
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
#[instrument(level = Level::DEBUG, skip_all)]
pub(crate) fn show_active_workspace(
    activated: Single<Entity, Added<ActiveWorkspaceMarker>>,
    windows: Windows,
    mut workspaces: RestorableStrips,
    displays: Query<(&Display, Option<&DockPosition>)>,
    focus_markers: Query<Ref<FocusedMarker>>,
    focus_history: Res<FocusHistory>,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let Some(workspace_id) = workspaces
        .iter()
        .find_map(|(entity, _, strip, _, _, _, _)| (entity == *activated).then_some(strip.id()))
    else {
        return;
    };

    // Hide other strips on the current workspace
    let current_focus = windows.focused();
    // Focus held by a window of a strip being parked here is focus on a
    // window the user can no longer see: it has to go somewhere else.
    let mut focus_left_behind = false;
    let current_workspace = workspaces
        .iter_mut()
        .filter(|(entity, _, strip, _, _, _, _)| {
            strip.id() == workspace_id && *entity != *activated
        });

    for (entity, mut position, strip, child, previous, moving, last_focused) in current_workspace {
        let Ok((active_display, _)) = displays.get(child.parent()) else {
            continue;
        };
        focus_left_behind |= current_focus.is_some_and(|(_, focused)| strip.contains(focused));
        if previous.is_none() {
            let in_strip = |entity: &Entity| strip.contains(*entity);
            let focus = current_focus
                .map(|(_, entity)| entity)
                .filter(in_strip)
                .or(last_focused.map(|last| last.0).filter(in_strip))
                .or_else(|| {
                    debug!("No previous focus, taking centered one.");
                    column_closest_to_center(strip, active_display, &windows)
                });

            let origin = match &moving {
                Some(RepositionMarker(destination)) => *destination,
                None => position.0,
            };
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_insert(PreviousStripPosition { origin, focus });
            }
        }

        let bounds = active_display.bounds();

        if let Ok(mut cmd) = commands.get_entity(entity) {
            cmd.try_remove::<Scrolling>()
                .try_remove::<RepositionMarker>()
                .try_remove::<ManualStripOffset>();
        }

        if config.virtual_workspace_animations() {
            commands.reposition_entity(entity, bounds.max - PARKED_STRIP_SLIVER);
        } else {
            position.0 = bounds.max - PARKED_STRIP_SLIVER;
        }
    }

    let Ok((_, mut position, strip, child, previous_position, _, last_focused)) =
        workspaces.get_mut(*activated)
    else {
        return;
    };
    debug!("showing virtual workspace {} ({})", strip.id(), *activated);

    // A window of this strip already holding focus is what activated it in
    // the first place - a Cmd-Tab straight into one of its windows. The
    // remembered focus is a fallback for a plain workspace switch, so it
    // must not pull focus away from that window.
    let focused = windows
        .focused()
        .map(|(_, entity)| entity)
        .filter(|entity| strip.contains(*entity));
    let keeps_focus = focused.is_some();

    // If no previous strip position exists, then the workspace was not hidden.
    let (remembered, origin) = if let Some(PreviousStripPosition { origin, focus }) =
        previous_position
    {
        if let Ok(mut entity_commands) = commands.get_entity(*activated) {
            entity_commands.try_remove::<PreviousStripPosition>();
        }

        // Only a focus that arrived with this activation gets the strip moved
        // for it. A window that held focus all along - switching back from an
        // empty workspace, say - keeps the offset the user left behind, even
        // if they had scrolled it out of sight.
        let arriving_focus = focused.filter(|entity| {
            focus_markers
                .get(*entity)
                .is_ok_and(|marker| marker.is_added())
        });

        // The saved origin describes where the strip sat when it was parked,
        // which says nothing about the window that just took focus: it can
        // easily land mostly off-screen. Scroll the strip the minimum amount
        // needed to expose it, the same correction `ensure_visible_in_strip`
        // makes - it cannot do it here, because it skips a strip on the frame
        // its `ActiveWorkspaceMarker` is added.
        let origin = arriving_focus
            .and_then(|focus_entity| {
                let layout = windows.layout_position(focus_entity)?.0;
                let size = windows.size(focus_entity)?;
                let (display, dock) = displays.get(child.parent()).ok()?;
                let viewport = display.actual_display_bounds(dock, &config);
                Some(origin_exposing(layout, size, *origin, viewport))
            })
            .unwrap_or(*origin);

        if config.virtual_workspace_animations() {
            commands.reposition_entity(*activated, origin);
        } else {
            position.0 = origin;
            // The strip's own offset is fixed instantly, but member windows
            // (a lower stack member especially) can still need a correction
            // on a following tick that the ordinary offscreen/parking
            // heuristic in `position_layout_windows` won't recognize as
            // restore-driven — see `SnapStripMarker`.
            spawn_snap_strip_guard(*activated, &mut commands);
        }

        if keeps_focus {
            // The layout of a strip that has just been unparked can still
            // settle over the next frames (widths recomputed, windows the
            // workspace picked up while it was hidden). Re-check the arriving
            // window then: `ensure_visible_in_strip` only scrolls if the slot
            // it ends up in really falls off an edge. That correction fires a
            // tick after this one (its own `is_added` guard skips the
            // activation tick), so it must snap rather than animate when
            // `virtual_workspace_animations` is off — otherwise the strip
            // (and everything in it) visibly slides on top of the restore
            // this function just did instantly.
            if let Some(focus_entity) = arriving_focus {
                commands.ensure_visible_snap(focus_entity, !config.virtual_workspace_animations());
            }
            return;
        }
        (*focus, origin)
    } else if keeps_focus || !focus_left_behind {
        // A strip that was never parked is one already on screen - a display
        // gaining focus, say - and focus anywhere but a strip this switch
        // just hid is still on a window the user can see.
        return;
    } else {
        (None, position.0)
    };

    // Land on the window this strip remembers; failing that, on whatever the
    // restored scroll offset leaves nearest the middle of the screen.
    let display_center = displays
        .get(child.parent())
        .map(|(display, _)| display.bounds().center().x)
        .ok();
    let in_strip = |entity: &Entity| strip.contains(*entity);
    let target = remembered
        .filter(in_strip)
        .or(last_focused.map(|last| last.0).filter(in_strip))
        .or_else(|| {
            display_center
                .and_then(|center| column_nearest_center_at(strip, origin, center, &windows))
        });
    if let Some(focus) = target {
        spawn_restore_focus_guard(focus, &mut commands);

        commands.focus_entity(focus, false);
        commands.trigger(RaiseWindow {
            entity: focus,
            with_strip: true,
        });
        return;
    }

    // Nothing tiled to land on. A float stays on screen across every
    // workspace of its display, so one already holding focus keeps it, and
    // focus left behind on a parked window goes to one if there is any.
    if !focus_left_behind {
        return;
    }
    let float = displays.get(child.parent()).ok().and_then(|(display, _)| {
        let floats = crate::commands::visible_floating_entities(
            &windows,
            &window_manager,
            workspace_id,
            display.bounds(),
        );
        focus_history
            .last_floating(workspace_id)
            .filter(|entity| floats.contains(entity))
            .or_else(|| floats.first().copied())
    });
    if let Some(float) = float {
        commands.focus_entity(float, true);
        return;
    }

    // An empty workspace: nothing here can hold focus, not even the window
    // left behind, which macOS would otherwise keep sending keys to.
    // Returning to the one just left restores its remembered window.
    if let Some((_, entity)) = current_focus
        && let Ok(mut entity_commands) = commands.get_entity(entity)
    {
        debug!("empty workspace, releasing focus from {entity}");
        entity_commands.try_remove::<FocusedMarker>();
        window_manager.release_focus();
    }
}

/// The column of `strip` whose window sits nearest `center_x` once the strip
/// is placed at `origin`. Unlike [`column_closest_to_center`] this goes by
/// layout positions, so it works for a strip that is still parked off-screen.
fn column_nearest_center_at(
    strip: &LayoutStrip,
    origin: Origin,
    center_x: i32,
    windows: &Windows,
) -> Option<Entity> {
    strip
        .all_columns()
        .into_iter()
        .filter_map(|candidate| {
            let left = windows.layout_position(candidate)?.0.x + origin.x;
            let width = windows.size(candidate)?.x;
            Some((candidate, (left + width / 2 - center_x).abs()))
        })
        .min_by_key(|(_, distance)| *distance)
        .map(|(candidate, _)| candidate)
}

/// Resolves duplicate `virtual_index` values by reassigning each
/// duplicate to the lowest unused index on its workspace. Triggered by
/// `Added<LayoutStrip>` — the only event that can introduce a duplicate
/// (despawning a strip can leave a gap but never collides). Runs
/// independently of `reap_empty_workspaces` because without it, duplicate
/// indices silently break navigation: `switch_virtual_workspace_bind`
/// sorts rows by `virtual_index`, so two rows both at 0 mean South moves
/// between them while the OSD stays at "1" and North no-ops at the bottom
/// of the saturating sub.
///
/// Sources of duplicate creation we have to defend against:
/// - `LayoutStrip::fullscreen` pins `virtual_index` to 0 unconditionally.
/// - Restoration trusts whatever the saved state contained.
/// - Races in `handle_virtual_window_moves` between checking the target
///   and spawning a new strip for it.
///
/// Gaps in the index sequence are preserved — only duplicates get
/// renumbered. Single-strip configurations at non-zero indices stay
/// where they are.
fn renumber_virtual_indexes(mut set: RenumberStrips) {
    let affected: HashSet<WorkspaceId> = set.p0().iter().map(LayoutStrip::id).collect();
    if affected.is_empty() {
        return;
    }

    let mut strips = set.p1();
    for workspace_id in affected {
        let mut rows = strips
            .iter_mut()
            .filter(|(_, strip)| strip.id() == workspace_id)
            .collect::<Vec<_>>();
        rows.sort_by_key(|(_, strip)| strip.virtual_index);

        let mut taken: HashSet<u32> = HashSet::new();
        let mut dups: Vec<usize> = Vec::new();
        for (i, (_, strip)) in rows.iter().enumerate() {
            if !taken.insert(strip.virtual_index) {
                dups.push(i);
            }
        }
        if dups.is_empty() {
            continue;
        }

        // Reassign each dup to the lowest free index, growing `taken` as
        // we go so the next dup doesn't pick the same slot.
        for i in dups {
            let mut probe = 0u32;
            while !taken.insert(probe) {
                probe += 1;
            }
            rows[i].1.virtual_index = probe;
        }
    }
}

fn reap_empty_virtual_workspaces(
    changed: Single<Entity, Added<ActiveWorkspaceMarker>>,
    strips: Populated<(Entity, &LayoutStrip)>,
    mut commands: Commands,
) {
    let changed_entity = *changed;
    let Some(workspace_id) = strips.get(changed_entity).ok().map(|(_, strip)| strip.id()) else {
        return;
    };
    debug!("cleaning up virtual workspaces on space {workspace_id}");
    let mut rows = strips
        .iter()
        .filter(|(_, strip)| strip.id() == workspace_id)
        .collect::<Vec<_>>();
    rows.sort_by_key(|(_, strip)| strip.virtual_index);

    if rows.is_empty() {
        return;
    }

    // Do not reap the strip that just became active. Switching/creating onto an
    // empty virtual workspace is intentional (e.g. South auto-create); only
    // empty rows left behind should be removed.
    for (entity, strip) in rows {
        if entity != changed_entity
            && strip.virtual_index > 0
            && strip.len() == 0
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_despawn();
        }
    }
}

/// Runs after Update has settled moves and closes, before UI snapshots use
/// workspace numbers. Static worlds stay idle.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn compaction_dirty(
    config: Option<Res<Config>>,
    changed: Query<
        (),
        Or<(
            Changed<LayoutStrip>,
            Added<ActiveWorkspaceMarker>,
            Added<SelectedVirtualMarker>,
        )>,
    >,
    detached: Query<(), Or<(Changed<WorkspaceAnchor>, Changed<Unmanaged>)>>,
    mut removed_strips: RemovedComponents<LayoutStrip>,
    mut removed_windows: RemovedComponents<Window>,
    restore: Option<Res<crate::ecs::restore::SessionRestore>>,
    initializing: Option<Res<Initializing>>,
    mut was_restoring: Local<bool>,
) -> bool {
    let restoring = restore.is_some() || initializing.is_some();
    let finished_restore = *was_restoring && !restoring;
    *was_restoring = restoring;
    let removed = removed_strips.read().count() + removed_windows.read().count() > 0;
    config
        .as_ref()
        .is_some_and(|config| config.compact_workspaces())
        && !restoring
        && (config.is_some_and(|config| config.is_changed())
            || finished_restore
            || removed
            || !changed.is_empty()
            || !detached.is_empty())
}

#[allow(clippy::type_complexity)]
fn compact_virtual_workspaces(
    mut strips: Query<(
        Entity,
        &mut LayoutStrip,
        &ChildOf,
        Has<ActiveWorkspaceMarker>,
        Has<SelectedVirtualMarker>,
    )>,
    mut detached: Query<
        (
            Option<&mut WorkspaceAnchor>,
            Option<&mut super::PreviousManagedStrip>,
            &Unmanaged,
        ),
        With<Unmanaged>,
    >,
    mut commands: Commands,
) {
    // Floating windows stay visible when virtual workspaces switch. Their
    // ownership follows the selected row on the same display/native Space,
    // rather than keeping an otherwise empty row alive behind it.
    let selected: HashMap<_, _> = strips
        .iter()
        .filter(|(_, _, _, active, selected)| *active || *selected)
        .map(|(entity, strip, parent, _, _)| ((parent.parent(), strip.id()), entity))
        .collect();
    for (anchor, _, unmanaged) in &mut detached {
        if !matches!(unmanaged, Unmanaged::Floating) {
            continue;
        }
        let Some(mut anchor) = anchor else {
            continue;
        };
        let Ok((_, strip, parent, _, _)) = strips.get(anchor.0) else {
            continue;
        };
        if let Some(target) = selected.get(&(parent.parent(), strip.id()))
            && anchor.0 != *target
        {
            anchor.0 = *target;
        }
    }

    let anchored: HashSet<Entity> = detached
        .iter()
        .filter(|(_, _, unmanaged)| !matches!(unmanaged, Unmanaged::Minimized))
        .filter_map(|(anchor, _, _)| anchor.map(|anchor| anchor.0))
        .collect();
    let mut groups: HashMap<(Entity, WorkspaceId), Vec<(Entity, u32, bool)>> = HashMap::new();
    for (entity, strip, child, active, selected) in &strips {
        let keep =
            active || selected || !strip.all_windows().is_empty() || anchored.contains(&entity);
        groups
            .entry((child.parent(), strip.id()))
            .or_default()
            .push((entity, strip.virtual_index, keep));
    }
    let mut new_indexes = HashMap::new();
    for rows in groups.values_mut() {
        rows.sort_by_key(|(entity, index, _)| (*index, *entity));
        // Every native Space retains at least one row, even when entirely empty.
        if !rows.iter().any(|(_, _, keep)| *keep)
            && let Some(row) = rows.first_mut()
        {
            row.2 = true;
        }
        let mut next = 0;
        for &(entity, _, keep) in rows.iter() {
            if keep {
                if let Ok((_, mut strip, _, _, _)) = strips.get_mut(entity) {
                    if strip.virtual_index != next {
                        strip.virtual_index = next;
                    }
                    new_indexes.insert(entity, next);
                    next += 1;
                }
            } else {
                commands.entity(entity).try_despawn();
            }
        }
    }
    // Hidden applications return to their workspace after it is renumbered.
    for (anchor, previous, unmanaged) in &mut detached {
        if matches!(unmanaged, Unmanaged::Minimized) {
            continue;
        }
        if let Some(index) = anchor.and_then(|anchor| new_indexes.get(&anchor.0))
            && let Some(mut previous) = previous
            && previous.virtual_index != *index
        {
            previous.virtual_index = *index;
        }
    }
}

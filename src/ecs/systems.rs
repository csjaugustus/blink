use bevy::app::AppExit;
use bevy::ecs::change_detection::{DetectChanges, DetectChangesMut};
use bevy::ecs::entity::{Entity, EntityHashMap};
use bevy::ecs::hierarchy::{ChildOf, Children};
use bevy::ecs::lifecycle::RemovedComponents;
use bevy::ecs::message::{MessageReader, MessageWriter};
use bevy::ecs::query::{Added, Changed, Has, Or, With, Without};
use bevy::ecs::system::{
    Commands, Local, NonSend, NonSendMut, Populated, Query, Res, ResMut, Single,
};
use bevy::math::IRect;
use bevy::tasks::AsyncComputeTaskPool;
use bevy::tasks::futures_lite::future;
use bevy::time::Time;
use objc2_foundation::NSPoint;
use std::collections::HashSet;
use std::pin::Pin;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};
use tracing::{Level, debug, error, info, instrument, trace, warn};

use super::{
    APP_WINDOWS_TIMEOUT, ActiveDisplayMarker, BProcess, ExistingMarker,
    FULLSCREEN_TRANSITION_TIMEOUT, FreshMarker, FullscreenTransition, NativeFullscreenMarker,
    PROCESS_READY_TIMEOUT, Rechecking, RepositionMarker, ResizeMarker, RetryFrontSwitch,
    SpawnWindowTrigger, Timeout, VerifyWindowPosition,
};

use crate::config::{Config, decorations::BorderRadiusOption};
use crate::ecs::display::FloatingLayer;
use crate::ecs::layout::{Column, LayoutStrip};
use crate::ecs::params::{ActiveDisplay, FrameActivity, Windows};
use crate::ecs::{
    ActiveWorkspaceMarker, Bounds, BruteforceWindows, DockPosition, FlashMessage, FocusedMarker,
    Initializing, LowPowerMode, MissionControlActive, Position, ReadDisplayProperties,
    RestoreWindowState, SendMessageTrigger, SpawnCommandsExt, SystemTheme, Unmanaged, WidthRatio,
    WindowProperties,
};
use crate::events::{Event, InputEvent};
use crate::manager::{
    Application, Display, Process, Window, WindowManager, WindowOS, bruteforce_windows,
};
use crate::minimap::{MINIMAP_BOTTOM_MARGIN, MinimapState};
use crate::overlay::{FlashMessageManager, OverlayManager};
use crate::platform::input::TapHealth;
use crate::platform::{PlatformCallbacks, WinID};

/// Processes and applications still inside their spawn grace period, with the
/// `FreshMarker` that says whether the spawn actually completed in time.
type TimedOutSpawns<'w, 's> = Populated<
    'w,
    's,
    (Entity, Has<FreshMarker>, &'static Timeout),
    Or<(With<BProcess>, With<Application>)>,
>;

/// Processes being polled for readiness: whether each already has its
/// application, and whether it is a [`Rechecking`] of one blink may have lost.
type FreshProcesses<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static mut BProcess,
        Has<Children>,
        Has<Rechecking>,
    ),
    With<FreshMarker>,
>;

/// Applications being polled for windows: whether each has any yet, and
/// whether it is a [`Rechecking`] of one blink may have lost windows of.
type FreshApplications<'w, 's> = Populated<
    'w,
    's,
    (
        &'static mut Application,
        Entity,
        Has<Children>,
        Has<Rechecking>,
    ),
    With<FreshMarker>,
>;

/// Windows as [`window_moved_update_frame`] sees them: the element to re-read,
/// the origin to update, and the marker saying we are the ones moving it.
type MovableWindows<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut Window,
        &'static mut Position,
        &'static Bounds,
        Option<&'static Unmanaged>,
        Has<RepositionMarker>,
        Has<FullscreenTransition>,
    ),
    Without<LayoutStrip>,
>;

/// Windows as the resize handler rewrites them: the OS handle to re-read the
/// frame from, the size to overwrite, and whether the window is ours to lay
/// out at all.
type ResizableWindows<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut Window,
        Entity,
        &'static Position,
        &'static mut Bounds,
        Option<&'static Unmanaged>,
        Has<ResizeMarker>,
        Has<FullscreenTransition>,
    ),
    Without<LayoutStrip>,
>;

const LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS: u32 = 16;
const LOOP_MAX_TIMEOUT_LOWPOWER_MS: u32 = 2000;
// Real events (input, IPC, workspace changes, ...) wake the pump immediately
// via `EventLoopWaker`, so this only bounds how late the free-running 1s
// `on_timer` systems (`recover_lost_focus`, workspace refresh) can land, and
// how long a dead event tap can go unnoticed between the 30s health sweeps.
// Kept well under both: with no genuine work to do, this used to run the
// whole schedule 20 times a second.
const LOOP_MAX_TIMEOUT_MS: u32 = 500;
const TAP_HEALTH_CHECK_INTERVAL: Duration = Duration::from_secs(30);
const LOOP_TIMEOUT_STEP: u32 = 1;

/// How long [`pump_events`] may spend draining the incoming channel before it
/// has to hand the frame back, and how many events it may take in one go.
///
/// The drain previously ran until a full millisecond passed with nothing
/// arriving, a condition a sustained burst (drag, resize animation, a churning
/// app) never satisfies — the loop never exited and the window manager stopped
/// responding until the burst let up. Nothing is dropped when a cap is hit:
/// leftover events stay in the channel for the next frame to pick up.
const PUMP_BUDGET: Duration = Duration::from_millis(4);
const PUMP_MAX_EVENTS: usize = 256;

/// Gathers all present displays and spawns them as entities in the Bevy world.
/// The currently active display (identified by `window_manager.active_display_id()`) is marked with `ActiveDisplayMarker`.
///
/// # Arguments
///
/// * `window_manager` - The `WindowManager` resource for querying display information.
/// * `commands` - Bevy commands to spawn entities.
pub fn gather_displays(window_manager: Res<WindowManager>, mut commands: Commands) {
    let Ok(active_display_id) = window_manager.active_display_id() else {
        error!("Unable to get active display id!");
        return;
    };
    for (display, workspaces) in window_manager.present_displays() {
        let origin = Position(display.bounds().min);
        let entity = if display.id() == active_display_id {
            commands.spawn((display, ActiveDisplayMarker))
        } else {
            commands.spawn(display)
        }
        .id();

        commands.trigger(ReadDisplayProperties(entity));

        let Ok(active_space) = window_manager.active_display_space(active_display_id) else {
            return;
        };

        for id in workspaces {
            let active = id == active_space;
            commands.spawn_layout_strip(LayoutStrip::new(id, 0), origin.0, entity, active);
            commands.spawn((FloatingLayer::new(id), ChildOf(entity)));
        }
    }
}

/// Pre-creates additional (empty) virtual workspaces on every physical space,
/// so that `config.default_workspaces()` virtual workspaces exist right after
/// startup instead of only being created on first use.
///
/// Must run after [`gather_displays`], which spawns the `virtual_index: 0`
/// strip for every physical space.
pub fn initialise_workspaces(
    strips: Query<(&LayoutStrip, &ChildOf, &Position)>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let wanted = config.default_workspaces();
    if wanted <= 1 {
        return;
    }

    let mut seen = HashSet::new();
    for (strip, child_of, origin) in &strips {
        if strip.virtual_index != 0 || !seen.insert((strip.id(), child_of.parent())) {
            continue;
        }
        for virtual_index in 1..wanted {
            commands.spawn_layout_strip(
                LayoutStrip::new(strip.id(), virtual_index),
                origin.0,
                child_of.parent(),
                false,
            );
        }
    }
}

/// Adds an existing process to the window manager. This is used during initial setup for already running applications.
/// It attempts to create a new `Application` instance from the `BProcess` and attaches it as a child entity.
/// The `ExistingMarker` is then removed from the process entity.
///
/// # Arguments
///
/// * `window_manager` - The `WindowManager` resource for creating new application instances.
/// * `process_query` - A query for existing `BProcess` entities marked with `ExistingMarker`.
/// * `commands` - Bevy commands to spawn entities and manage components.
#[instrument(level = Level::DEBUG, skip_all)]
pub(crate) fn add_existing_process(
    window_manager: Res<WindowManager>,
    processes: Populated<(Entity, &BProcess), With<ExistingMarker>>,
    mut commands: Commands,
) {
    for (entity, process) in processes {
        let Ok(app) = window_manager.new_application(&*process.0) else {
            error!("creating aplication from process '{}'", process.name());
            return;
        };
        commands.spawn((app, ExistingMarker, ChildOf(entity)));
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<ExistingMarker>();
        }
    }
}

/// Adds an existing application to the window manager. This is used during initial setup.
/// It observes the application, adds its windows to the manager, and then triggers `SpawnWindowTrigger` events for newly found windows.
/// The `ExistingMarker` is removed from the application entity after processing.
///
/// # Arguments
///
/// * `window_manager` - The `WindowManager` resource for interacting with window management logic.
/// * `displays` - A query for all `Display` entities, used to gather all existing space IDs.
/// * `app_query` - A query for existing `Application` entities marked with `ExistingMarker`.
/// * `commands` - Bevy commands to spawn entities and manage components.
#[instrument(level = Level::DEBUG, skip_all)]
pub(crate) fn add_existing_application(
    window_manager: Res<WindowManager>,
    workspaces: Query<&LayoutStrip>,
    fresh_apps: Populated<(&mut Application, Entity), With<ExistingMarker>>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let spaces = workspaces
        .into_iter()
        .map(LayoutStrip::id)
        .collect::<Vec<_>>();
    let thread_pool = AsyncComputeTaskPool::get();

    for (mut app, entity) in fresh_apps {
        let mut offscreen_windows = vec![];

        if app.observe().is_ok_and(|result| result)
            && let Ok((found_windows, offscreen)) = window_manager
                .find_existing_application_windows(&mut app, &spaces, &config)
                .inspect_err(|err| warn!("{err}"))
        {
            offscreen_windows.extend(offscreen);
            commands.trigger(SpawnWindowTrigger(found_windows));
        }
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<ExistingMarker>();
        }

        if !offscreen_windows.is_empty() {
            let pid = app.pid();
            let bundle_id = app.bundle_id();
            let config = config.clone();
            let bruteforce_task = thread_pool.spawn(async move {
                bruteforce_windows(pid, bundle_id.as_deref(), offscreen_windows, &config)
            });
            commands.spawn(BruteforceWindows(bruteforce_task));
        }
    }
}

/// Finishes the initialization process once all initial windows are loaded.
/// This system refreshes displays, assigns the `FocusedMarker` to the first window of the active space,
/// and logs the total number of managed windows.
///
/// # Arguments
///
/// * `windows` - A mutable query for all `Window` components, their `Entity`, and `Has<Unmanaged>` status.
/// * `displays` - A query for all `Display` entities, including whether they have the `ActiveDisplayMarker`.
/// * `window_manager` - The `WindowManager` resource for refreshing displays and getting active space information.
/// * `commands` - Bevy commands to insert components like `FocusedMarker`.
#[instrument(level = Level::DEBUG, skip_all)]
pub(crate) fn finish_setup(
    process_query: Query<Entity, With<ExistingMarker>>,
    windows: Windows,
    applications: Query<&Application>,
    mut bruteforce_tasks: Query<(Entity, &mut BruteforceWindows)>,
    mut workspaces: Query<(&mut LayoutStrip, Has<ActiveWorkspaceMarker>, &ChildOf)>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    if !process_query.is_empty() {
        // The other two add_* functions are still running..
        return;
    }

    // Reap the bruteforced windows.
    if !bruteforce_tasks.is_empty() {
        for (entity, mut job) in &mut bruteforce_tasks {
            if let Some(found_windows) = future::block_on(future::poll_once(&mut job.0)) {
                commands.trigger(SpawnWindowTrigger(found_windows));
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_despawn();
                }
            }
        }
        // Wait for the next tick to finish initialization.
        return;
    }

    info!(
        "Initialization: found {:?} windows.",
        windows.iter().size_hint()
    );

    let mut focused_managed_window = false;
    for (mut strip, active_strip, _) in &mut workspaces {
        debug!("space {}: before refresh {strip:?}", strip.id());
        let workspace_windows = window_manager
            .windows_in_workspace(strip.id())
            .inspect_err(|err| {
                warn!("failed to get windows on workspace {}: {err}", strip.id());
            })
            .ok()
            .map(|workspace_windows| {
                workspace_windows
                    .into_iter()
                    .filter_map(|window_id| windows.find_managed(window_id))
                    .filter(|(window, entity)| {
                        if window.is_minimized() {
                            if let Ok(mut entity_commands) = commands.get_entity(*entity) {
                                entity_commands.try_insert(Unmanaged::Minimized);
                            }
                            false
                        } else {
                            true
                        }
                    })
                    .collect::<Vec<_>>()
            });
        let Some(workspace_windows) = workspace_windows else {
            continue;
        };

        // Preserve the order - do not flush existing windows.
        for entity in strip.all_windows() {
            if !workspace_windows.iter().any(|(_, e)| *e == entity) {
                strip.remove(entity);
            }
        }
        for (_, entity) in workspace_windows {
            if !strip.contains(entity) {
                strip.append(entity);
            }
        }
        debug!("space {}: after refresh {strip:?}", strip.id());

        if active_strip && let Some(entity) = strip.first().ok().and_then(|column| column.top()) {
            commands.focus_entity(entity, true);
            focused_managed_window = true;
        }
    }

    // An all-floating workspace has no strip member to receive the initial
    // focus marker. Mirror the frontmost app's AX focus so menu actions such as
    // Toggle Managed work immediately after launch.
    if !focused_managed_window
        && let Some(focused_window_id) = applications
            .iter()
            .find(|app| app.is_frontmost())
            .and_then(|app| app.focused_window_id().ok())
        && let Some((_, entity)) = windows.find(focused_window_id)
        && let Ok(mut entity_commands) = commands.get_entity(entity)
    {
        entity_commands.try_insert(FocusedMarker);
    }

    commands.remove_resource::<Initializing>();
    commands.trigger(RestoreWindowState);
}

/// Handles the event when a new application is launched. It creates a `Process` and `Application` object,
/// observes the application for events, and adds its windows to the manager.
/// What a process gets while blink polls it for readiness: see
/// [`add_launched_process`].
pub(super) fn poll_process(name: &str, commands: &mut Commands) -> (FreshMarker, Timeout) {
    let message = format!(
        "Process '{name}' did not become ready in {}s.",
        PROCESS_READY_TIMEOUT.as_secs()
    );
    (
        FreshMarker,
        Timeout::for_fresh(PROCESS_READY_TIMEOUT, message, commands),
    )
}

/// What an application gets while blink polls it for windows: see
/// [`add_launched_application`].
fn poll_application(name: &str, commands: &mut Commands) -> (FreshMarker, Timeout) {
    let message = format!(
        "'{name}' showed no new windows in {}s.",
        APP_WINDOWS_TIMEOUT.as_secs()
    );
    (
        FreshMarker,
        Timeout::for_fresh(APP_WINDOWS_TIMEOUT, message, commands),
    )
}

/// This system processes `BProcess` entities marked with `FreshMarker`.
/// If the process is not yet ready, it continues observing it. If ready, it creates and observes
/// an `Application`, which is then polled for its windows by [`add_launched_application`].
///
/// A process that is not ready in [`PROCESS_READY_TIMEOUT`] is kept, not dropped: its
/// `finishedLaunching` / `activationPolicy` observers announce it again when it gets there.
pub(super) fn add_launched_process(
    window_manager: Res<WindowManager>,
    fresh_processes: FreshProcesses,
    config: Res<Config>,
    mut commands: Commands,
) {
    let mut already_seen = HashSet::new();

    for (entity, mut process, children, rechecking) in fresh_processes {
        let process = &mut *process.0;

        if !already_seen.insert(process.psn()) {
            continue;
        }

        if config.should_force_manage_process(process) {
            debug!(
                "Forcing management of launched process '{}' despite unobservable policy.",
                process.name()
            );
            process.force_manage(true);
        }

        if !process.ready() {
            continue;
        }

        if children {
            // Process already has an attached Application, so finish.
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<(FreshMarker, Rechecking)>();
            }
            continue;
        }

        let Ok(mut app) = window_manager.new_application(process) else {
            error!("creating aplication from process '{}'", process.name());
            return;
        };

        if app.observe().is_ok_and(|good| good) {
            let polling = poll_application(process.name(), &mut commands);
            let mut app_commands = commands.spawn((app, polling, ChildOf(entity)));
            if rechecking {
                warn!(
                    "'{}' was running without blink managing it: picking it up now.",
                    process.name()
                );
                app_commands.insert(Rechecking);
            }
        } else {
            debug!("failed to register some observers {}", process.name());
        }
    }
}

/// Adds windows for a newly launched application.
/// This system processes `Application` entities marked with `FreshMarker`.
/// It queries the application's window list, filters out already existing windows, and triggers
/// `SpawnWindowTrigger` events for new windows. The `FreshMarker` is removed once it found some,
/// or when its [`Timeout`] runs out; the application stays either way.
///
/// An application being [`Rechecking`]ed is one blink may have lost windows of: only windows on
/// screen are taken (a closed one can linger in an app's list for a moment), and it is reported.
pub(super) fn add_launched_application(
    app_query: FreshApplications,
    windows: Windows,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    mut commands: Commands,
) {
    // TODO: maybe refactor this with add_existing_application_windows()
    let find_window = |window_id| windows.find(window_id);

    for (app, entity, has_children, rechecking) in app_query {
        if rechecking
            && app
                .ax_window_ids()
                .into_iter()
                .all(|window_id| find_window(window_id).is_some())
        {
            // The cheap list says there is nothing new: skip building windows.
            continue;
        }

        let mut create_windows = app.window_list(&config);
        // Retain the non-existing windows, so they can be created.
        create_windows.retain(|window| {
            find_window(window.id()).is_none()
                && !(rechecking && window_manager.window_is_unordered(window.id()))
        });

        if !create_windows.is_empty() {
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<(FreshMarker, Rechecking)>();
            }
            if rechecking {
                let ids = create_windows
                    .iter()
                    .map(|window| window.id())
                    .collect::<Vec<_>>();
                warn!(
                    "{} has windows blink was not managing, picking them up: {ids:?}",
                    *app
                );
            } else {
                debug!(
                    "spawn! (polling path found {} new windows for {entity})",
                    create_windows.len(),
                );
            }
            commands.trigger(SpawnWindowTrigger(create_windows));
        } else if has_children && !rechecking {
            // Windows were already created via AXCreated notification path.
            // Remove FreshMarker so the Timeout gets cleaned up.
            debug!("removing FreshMarker from {entity}: windows already created via AXCreated");
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<FreshMarker>();
            }
        }
    }
}

/// Looks again at every app after the system wakes: an app that relaunched
/// itself while the machine went to sleep (a browser installing an update) can
/// miss its polling window and never be managed. Apps and processes already
/// being polled are left alone.
pub(super) fn recheck_after_wake(
    mut messages: MessageReader<Event>,
    processes: Query<(Entity, &BProcess, Has<Children>), Without<FreshMarker>>,
    applications: Query<(Entity, &Application), Without<FreshMarker>>,
    mut commands: Commands,
) {
    if !messages
        .read()
        .any(|event| matches!(event, Event::SystemWoke { .. }))
    {
        return;
    }
    debug!("system woke: rechecking apps for windows blink is not managing");
    for (entity, BProcess(process), has_app) in processes {
        if !has_app {
            recheck_process(entity, process.name(), &mut commands);
        }
    }
    for (entity, app) in applications {
        recheck_application(entity, app.name(), &mut commands);
    }
}

/// Polls a process again as if it had just launched, reporting it if it turns
/// out to be an app blink should have been managing.
pub(super) fn recheck_process(entity: Entity, name: &str, commands: &mut Commands) {
    let polling = poll_process(name, commands);
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        entity_commands.try_insert((polling, Rechecking));
    }
}

/// Polls an application for windows again, reporting any blink was not managing.
pub(super) fn recheck_application(entity: Entity, name: &str, commands: &mut Commands) {
    let polling = poll_application(name, commands);
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        entity_commands.try_insert((polling, Rechecking));
    }
}

/// Cleans up entities which have been initializing for too long, specifically `BProcess` or `Application` entities.
/// This system removes the `Timeout` component from entities that are no longer `Fresh`.
///
/// This can be processes which are not yet observable or applications which keep failing to
/// register some of the observers.
///
/// # Arguments
///
/// * `cleanup` - A `Populated` query for `(Entity, Has<FreshMarker>, &Timeout)` components, targeting `BProcess` or `Application` entities.
/// * `commands` - Bevy commands to remove components.
pub(super) fn fresh_marker_cleanup(cleanup: TimedOutSpawns, mut commands: Commands) {
    for (entity, fresh, _) in cleanup {
        if !fresh && let Ok(mut entity_commands) = commands.get_entity(entity) {
            // Process was ready before the timer finished.
            entity_commands.try_remove::<Timeout>();
        }
    }
}

/// A Bevy system that ticks `Timeout` timers and despawns entities when their timers finish.
/// This system is responsible for cleaning up entities that have exceeded their allotted time for an operation.
///
/// # Arguments
///
/// * `timers` - A `Populated` query for `(Entity, &mut Timeout)` components.
/// * `clock` - The Bevy `Time` resource for getting the delta time.
/// * `commands` - Bevy commands to despawn entities.
pub(super) fn timeout_ticker(
    timers: Populated<(Entity, &mut Timeout)>,
    clock: Res<Time>,
    mut commands: Commands,
) {
    for (entity, mut timeout) in timers {
        if timeout.timer.is_finished() {
            if let Some(system_id) = timeout.system_id.take() {
                commands.run_system(system_id);
                commands.unregister_system(system_id);
            }
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                if let Some(on_expire) = timeout.on_expire {
                    trace!("Expiring component timer on {entity}.");
                    on_expire(&mut entity_commands);
                } else {
                    trace!("Despawning entity {entity} due to timeout.");
                    entity_commands.try_despawn();
                }
            }
        } else {
            timeout.timer.tick(clock.delta());
        }
    }
}

/// Retries querying the focused window for applications that had a transient AX error
/// during `ApplicationFrontSwitched`. Runs each frame until success or timeout.
pub(super) fn retry_front_switch(
    retries: Populated<(Entity, &RetryFrontSwitch)>,
    applications: Query<&Application>,
    mut commands: Commands,
) {
    for (entity, retry) in retries.iter() {
        let Ok(app) = applications.get(retry.0) else {
            // Application entity no longer exists, clean up.
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_despawn();
            }
            continue;
        };
        if !app.is_frontmost() {
            // App is no longer frontmost — this retry is stale.
            debug!("Discarding stale front switch retry (app no longer frontmost).");
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_despawn();
            }
            continue;
        }
        if let Ok(focused_id) = app.focused_window_id() {
            debug!("Front switch retry succeeded for window {focused_id}.");
            commands.trigger(SendMessageTrigger(Event::WindowFocused {
                window_id: focused_id,
            }));
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_despawn();
            }
        }
        // Otherwise, let timeout_ticker handle expiry.
    }
}

/// Upper bound on the timestep fed into the window springs.
///
/// When the event loop wakes from an idle sleep (up to 500ms, or 2s in low
/// power mode), `Time::delta_secs_f64()` reports the entire sleep duration on
/// the wakeup frame. Feeding that straight into the spring would consume almost
/// the entire distance on Frame 0 and turn the animation into a single-frame
/// jump. Cap each frame's step to a 30fps tick (matching the scroll
/// integrator's `MAX_STEP_SECS`) so the wakeup frame steps smoothly.
const MAX_ANIMATION_STEP_SECS: f64 = 1.0 / 30.0;

/// How close, in points, a window spring has to be to its target (and how
/// little it may still travel) to count as arrived.
const SPRING_SETTLE_POINTS: f32 = 0.5;

/// Steps a window spring towards `target`, seeding it from `current` when it
/// is new or something else moved the window since the last frame. Returns
/// the spring and the whole-point value to write, or `None` once it arrived.
fn step_window_spring(
    motion: Option<crate::motion::Spring2>,
    current: bevy::math::IVec2,
    target: bevy::math::IVec2,
    omega: f64,
    delta: f64,
) -> Option<(crate::motion::Spring2, bevy::math::IVec2)> {
    use crate::motion::Spring2;
    let spring = motion
        .filter(|spring| spring.position.round().as_ivec2() == current)
        .unwrap_or_else(|| Spring2::at_rest(current.as_vec2()));
    let target_f = target.as_vec2();
    let spring = spring.step(target_f, omega, delta.min(MAX_ANIMATION_STEP_SECS));
    if spring.settled(target_f, omega, SPRING_SETTLE_POINTS) {
        return None;
    }
    Some((spring, spring.position.round().as_ivec2()))
}

/// This is a Bevy system that runs on `Update`. It moves windows to their
/// target positions, as indicated by the `RepositionMarker` component, on a
/// critically damped spring whose speed comes from `animation_speed`. The
/// spring keeps its velocity when the target changes mid-flight, so repeated
/// presses bend one motion rather than restarting it. When a window reaches
/// its target the `RepositionMarker` is removed.
#[instrument(level = Level::TRACE, skip_all)]
pub(super) fn animate_entities(
    mut animate: Populated<(
        &mut Position,
        Entity,
        &RepositionMarker,
        Option<&mut super::MoveMotion>,
    )>,
    time: Res<Time>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let omega = config.animation_frequency();
    let delta = time.delta_secs_f64();

    for (mut position, entity, RepositionMarker(origin), motion) in &mut animate {
        let stepped = step_window_spring(
            motion.as_deref().map(|m| m.0),
            position.0,
            *origin,
            omega,
            delta,
        );
        trace!(
            "entity {entity} source {} dest {origin} moving to {:?}",
            position.0,
            stepped.map(|(_, at)| at),
        );
        let Some((spring, at)) = stepped else {
            position.0 = *origin;
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<(RepositionMarker, super::MoveMotion)>();
            }
            continue;
        };
        if position.0 != at {
            position.0 = at;
        }
        match motion {
            Some(mut motion) => motion.0 = spring,
            None => {
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_insert(super::MoveMotion(spring));
                }
            }
        }
    }
}

/// Animates window resizing on the same spring as [`animate_entities`].
/// This is a Bevy system that runs on `Update`. It resizes windows to their target
/// dimensions, as indicated by the `ResizeMarker` component.
/// When a window reaches its target size, the `ResizeMarker` is removed.
#[instrument(level = Level::TRACE, skip_all)]
pub(super) fn animate_resize_entities(
    mut animate: Populated<(
        &mut Bounds,
        Entity,
        &ResizeMarker,
        Option<&mut super::ResizeMotion>,
    )>,
    time: Res<Time>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let omega = config.animation_frequency();
    let delta = time.delta_secs_f64();

    for (mut bounds, entity, ResizeMarker(size), motion) in &mut animate {
        let stepped = step_window_spring(
            motion.as_deref().map(|m| m.0),
            bounds.0,
            *size,
            omega,
            delta,
        );
        trace!(
            "entity {entity} source {} dest {size} resizing to {:?}",
            bounds.0,
            stepped.map(|(_, at)| at),
        );
        let Some((spring, at)) = stepped else {
            bounds.0 = *size;
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<(ResizeMarker, super::ResizeMotion)>();
            }
            continue;
        };
        if bounds.0 != at {
            bounds.0 = at;
        }
        match motion {
            Some(mut motion) => motion.0 = spring,
            None => {
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_insert(super::ResizeMotion(spring));
                }
            }
        }
    }
}

/// Republishes the pointer and gesture events onto [`InputEvent`], so the input
/// systems do not have to sift the whole stream for them every frame.
///
/// Runs right after [`pump_events`], which is what puts this frame's events on
/// the stream in the first place.
pub(crate) fn demux_input_events(
    mut messages: MessageReader<Event>,
    mut input: MessageWriter<InputEvent>,
) {
    for event in messages.read() {
        if event.is_input() {
            input.write(InputEvent(event.clone()));
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn pump_events(
    mut exit: MessageWriter<AppExit>,
    mut messages: MessageWriter<Event>,
    low_power_mode: Option<Res<LowPowerMode>>,
    incoming_events: Option<NonSend<Receiver<Event>>>,
    platform: Option<NonSendMut<Pin<Box<PlatformCallbacks>>>>,
    activity: FrameActivity,
    mut timeout: Local<u32>,
    mut last_tap_check: Local<Option<Instant>>,
) {
    let Some((ref mut platform, incoming_events)) = platform.zip(incoming_events) else {
        // No platform interface or incoming event pipe - probably executing in a unit test.
        return;
    };

    // Deliberately not paced to a frame period: waiting a full period put a
    // floor under how soon a pump could start, so an event landing right after
    // one returned had to wait out the rest of it. That latency is worse than
    // the redundant work skipping the wait costs.
    platform.pump_cocoa_event_loop(f64::from(*timeout) / 1000.0);

    let deadline = Instant::now() + PUMP_BUDGET;
    let mut received_events = Vec::new();
    let mut pending_mouse = None;
    let mut woke = false;

    // `true` when the channel went quiet, `false` when a cap sent us home with
    // events still queued. Only the quiet case may back the poll timeout off.
    let drained = loop {
        // Checked before the receive so a burst cannot keep extending the stay:
        // whatever is left stays in the channel for the next frame.
        if received_events.len() >= PUMP_MAX_EVENTS || Instant::now() >= deadline {
            trace!(
                "pump_events: yielding the frame with {} events taken",
                received_events.len()
            );
            break false;
        }

        // Non-blocking drain: the Cocoa pump above already did this frame's
        // sleeping, so an empty channel means we can proceed immediately
        // without paying an extra millisecond of wait latency.
        match incoming_events.try_recv() {
            Ok(Event::Exit) | Err(TryRecvError::Disconnected) => {
                exit.write(AppExit::Success);
                return;
            }
            Ok(event) => {
                woke |= matches!(event, Event::SystemWoke { .. });
                if matches!(event, Event::MouseMoved { .. }) {
                    pending_mouse = Some(event);
                } else {
                    received_events.extend(pending_mouse.take());
                    received_events.push(event);
                }
                *timeout = LOOP_TIMEOUT_STEP;
            }
            Err(TryRecvError::Empty) => break true,
        }
    };

    received_events.extend(pending_mouse.take());
    messages.write_batch(received_events);

    if drained {
        let frame_active = activity.mid_frame();
        let low_power = low_power_mode.is_some_and(|low_power| low_power.0);
        let timeout_limit = if frame_active {
            LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS
        } else if low_power {
            LOOP_MAX_TIMEOUT_LOWPOWER_MS
        } else {
            LOOP_MAX_TIMEOUT_MS
        };
        *timeout = timeout.min(timeout_limit) + LOOP_TIMEOUT_STEP;
    } else {
        // Still backed up: come straight back rather than sleeping on it.
        *timeout = LOOP_TIMEOUT_STEP;
    }

    // macOS can invalidate the event tap while the machine sleeps without ever
    // notifying the callback, which kills every keybinding, click and swipe
    // while the socket and the layout engine carry on as normal. Waking is the
    // usual trigger, so sweep on a slow timer too for the deaths without one.
    if woke || last_tap_check.is_none_or(|last| last.elapsed() >= TAP_HEALTH_CHECK_INTERVAL) {
        *last_tap_check = Some(Instant::now());
        match platform.ensure_input_tap_alive() {
            TapHealth::Healthy => {}
            health => warn!("input tap not healthy (woke={woke}), recovery: {health:?}"),
        }
    }
}

#[instrument(level = Level::TRACE, skip_all)]
pub(super) fn window_resized_update_frame(
    mut messages: MessageReader<Event>,
    mut windows: ResizableWindows,
    mut workspaces: Query<(&LayoutStrip, &mut Position)>,
    mut commands: Commands,
) {
    for event in messages.read() {
        let Event::WindowResized { window_id } = event else {
            continue;
        };

        let Some((mut window, entity, position, mut bounds, unmanaged, resizing, switching)) =
            windows
                .iter_mut()
                .find(|window| window.0.id() == *window_id)
        else {
            continue;
        };
        // The app animating into fullscreen: see `FullscreenTransition`.
        if switching {
            continue;
        }
        if matches!(unmanaged, Some(Unmanaged::Minimized | Unmanaged::Hidden)) {
            continue;
        }
        // Our own resize, echoed back: `commit_window_size` requested this size
        // and `animate_resize_entities` is still stepping toward it, so reading
        // the echo in here would fight the animation producing that difference.
        // Only a resize we did not initiate is new information.
        if resizing {
            continue;
        }
        let Ok(new_frame) = window.update_frame() else {
            continue;
        };
        let active_strip = workspaces
            .iter_mut()
            .find(|(strip, _)| strip.contains(entity));
        let tabbed = active_strip
            .as_ref()
            .is_some_and(|strip| strip.0.tabbed(entity));

        let old_frame = IRect::from_corners(position.0, position.0 + bounds.0);
        if old_frame.size() != new_frame.size() {
            if tabbed {
                bounds.bypass_change_detection().0 = new_frame.size();
            } else {
                bounds.0 = new_frame.size();
            }
        }

        // If the window was resized, shift LayoutStrip slightly to avoid moving right corner.
        let Some((strip, mut strip_position)) = active_strip else {
            // Floating window, don't nudge the strip.
            continue;
        };
        if tabbed {
            // Native tabs share a single layout slot. Keep the strip anchored
            // and let the tab sync/layout systems propagate the new size.
            continue;
        }

        // A tiled window resized from outside - its edge dragged - is sized
        // by hand: auto-fill would snap it back to its share otherwise.
        if old_frame.width() != new_frame.width()
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_insert(crate::ecs::autofill::WidthIntent::Manual);
        }

        if old_frame.min.x != new_frame.min.x {
            let shift = (old_frame.size() - new_frame.size()).with_y(0);
            // Search marke: reposition_entity - Updating position directly to reduce jitter.
            strip_position.0.x += shift.x;
        }

        // When the user drags the top edge of a stacked window, we adjust the window above to
        // accomodate.
        let diff = old_frame.min.y - new_frame.min.y;
        if diff.abs() > 0
            && let Some(above_entity) = strip.above(entity)
            && let Ok((_, _, _, mut above_bounds, ..)) = windows.get_mut(above_entity)
            && above_bounds.0.y - diff > 200
        {
            above_bounds.0.y -= diff;
        }
    }
}

#[instrument(level = Level::TRACE, skip_all)]
pub(crate) fn window_moved_update_frame(
    mut messages: MessageReader<Event>,
    mut windows: MovableWindows,
) {
    for event in messages.read() {
        let Event::WindowMoved { window_id } = event else {
            continue;
        };

        let Some((mut window, mut position, bounds, unmanaged, repositioning, switching)) = windows
            .iter_mut()
            .find(|window| window.0.id() == *window_id)
        else {
            continue;
        };
        // The app animating into fullscreen: see `FullscreenTransition`.
        if switching {
            continue;
        }
        if matches!(unmanaged, Some(Unmanaged::Minimized | Unmanaged::Hidden)) {
            continue;
        }
        // Our own move, echoed back: `animate_entities` lerps from the current
        // `Position`, so overwriting it with the echoed frame mid-animation
        // restarts each step from behind, and the two chase each other.
        if repositioning {
            continue;
        }
        let Ok(new_frame) = window.update_frame() else {
            continue;
        };

        let old_frame = IRect::from_corners(position.0, position.0 + bounds.0);
        if old_frame.min != new_frame.min {
            position.0 = new_frame.min;
        }
    }
}

/// Windows on their way into or out of fullscreen, with their frame in blink
/// and whether blink is still moving or resizing them.
type SwitchingWindows<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static mut Window,
        &'static FullscreenTransition,
        &'static Position,
        &'static Bounds,
        Has<RepositionMarker>,
        Has<ResizeMarker>,
    ),
>;

/// Ends each [`FullscreenTransition`] once its window has arrived, or once
/// it has gone on too long. Going in, the window's frame is read as it now
/// is. Coming out, the window is back in its strip at its old size; once
/// blink has finished moving it there, it is put there once more, in case
/// the app's animation ended elsewhere.
pub(super) fn end_fullscreen_transitions(
    mut switching: SwitchingWindows,
    strips: Query<&LayoutStrip, With<NativeFullscreenMarker>>,
    time: Res<Time>,
    mut messages: MessageWriter<Event>,
    mut commands: Commands,
) {
    for (entity, mut window, transition, position, bounds, moving, resizing) in &mut switching {
        let in_fullscreen = strips.iter().any(|strip| strip.contains(entity));
        let arrived =
            transition.entering == in_fullscreen && (transition.entering || !(moving || resizing));
        let overdue =
            time.elapsed().saturating_sub(transition.since) > FULLSCREEN_TRANSITION_TIMEOUT;
        if !arrived && !overdue {
            continue;
        }
        if !arrived {
            debug!(
                "window {} did not finish its fullscreen switch",
                window.id()
            );
        }
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<FullscreenTransition>();
        }
        if transition.entering || !arrived {
            let window_id = window.id();
            messages.write(Event::WindowResized { window_id });
            messages.write(Event::WindowMoved { window_id });
        } else {
            window.resize(bounds.0);
            window.reposition(position.0);
        }
    }
}

pub(crate) fn gather_initial_processes(
    receiver: Option<NonSendMut<Receiver<Event>>>,
    existing_config: Option<Res<Config>>,
    mut displays: Query<&mut Display>,
    mut commands: Commands,
) {
    let Some(receiver) = receiver else {
        // Probably running in a mock environment, ignore.
        return;
    };
    let mut initial_processes: Vec<BProcess> = Vec::new();
    let mut toml_config = None;
    loop {
        match receiver.recv().expect("error reading initial processes") {
            Event::ProcessesLoaded | Event::Exit => break,
            Event::ApplicationLaunched { psn, observer } => {
                let process: BProcess = Process::new(&psn, observer.clone()).into();
                if process.pid() != 0 {
                    initial_processes.push(process);
                } else {
                    debug!("Skipping process with PID 0 (likely kernel_task).");
                }
            }
            Event::InitialConfig(config) => {
                toml_config = Some(config);
            }
            event => warn!("Stray event during initial process gathering: {event:?}"),
        }
    }

    // A Lua `blink.setup{...}` config is inserted at build time and wins; the
    // TOML config drained from the channel is only the fallback. Use whichever
    // is authoritative for the force-manage and menubar decisions below.
    let effective = existing_config
        .as_deref()
        .cloned()
        .or_else(|| toml_config.clone());

    if let Some(config) = &effective {
        let height = config.menubar_height();
        for mut display in &mut displays {
            display.set_menubar_height_override(height);
        }
    }

    while let Some(mut process) = initial_processes.pop() {
        let forced = effective
            .as_ref()
            .is_some_and(|c| c.should_force_manage_process(&**process));

        if process.is_observable() || forced {
            if forced {
                debug!(
                    "Forcing management of existing process '{}' despite unobservable policy.",
                    process.name()
                );
                process.force_manage(true);
            } else {
                debug!("Adding existing process {}", process.name());
            }
            commands.spawn((ExistingMarker, process));
        } else {
            debug!(
                "Existing application '{}' is not observable, ignoring it.",
                process.name(),
            );
        }
    }

    // The input event tap holds its own clone of the `Config` handle from
    // `InitialConfig` and reads swipe/scroll settings off it per event. A Lua
    // `blink.setup{...}` builds a fresh handle, so its settings must be
    // published into the tap's existing handle rather than replacing it, or
    // gestures would keep reading stale settings.
    match (existing_config.as_deref(), toml_config) {
        #[cfg(feature = "lua")]
        (Some(lua_config), Some(shared)) => {
            shared.replace_inner_from(lua_config);
            commands.insert_resource(shared);
        }
        (None, Some(config)) => commands.insert_resource(config),
        _ => {}
    }
}

/// Whether a window `width` wide fills a screen `edge` wide, so has no
/// border: all of it, or near enough when it was asked to be full width and
/// its app stopped it short (a video player keeping to the video's shape).
pub(crate) fn fills_width(width: i32, edge: i32, asked_full: bool) -> bool {
    /// How much of the screen a window asked to be full width has to cover.
    const NEARLY_FULL: f64 = 0.9;
    width >= edge - 2 || (asked_full && f64::from(width) >= NEARLY_FULL * f64::from(edge))
}

#[derive(Default)]
pub(super) struct OverlayWindowConfigCache {
    window_id: Option<WinID>,
    focused_border_radius: Option<f64>,
    detected_border_radius: Option<f64>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn update_overlays(
    active_workspace: Populated<&LayoutStrip, With<ActiveWorkspaceMarker>>,
    windows: Windows,
    applications: Query<&Application>,
    overlay_mgr: Option<NonSendMut<OverlayManager>>,
    mission_control_active: Res<MissionControlActive>,
    config: Res<Config>,
    theme: Option<Res<SystemTheme>>,
    mut window_config_cache: Local<OverlayWindowConfigCache>,
    window_manager: Res<WindowManager>,
    display: Query<(&Display, Option<&DockPosition>), With<ActiveDisplayMarker>>,
    drag: Option<Res<crate::dropbar::PaneDrag>>,
    intents: Query<&crate::ecs::autofill::WidthIntent>,
) {
    use crate::overlay::BorderParams;

    let Some(mut overlay_mgr) = overlay_mgr else {
        return;
    };

    let dim_opacity = config.dim_inactive_opacity();
    let border_enabled = config.border_active_window();

    // Hide overlays during mission control, native fullscreen spaces,
    // or briefly after a space change (macOS space-switch animation).
    let Some(active_strip) = active_workspace.iter().next() else {
        return;
    };

    if mission_control_active.0 || active_strip.is_fullscreen() {
        overlay_mgr.hide_all();
        return;
    }

    if dim_opacity == 0.0 && !border_enabled {
        overlay_mgr.remove_all();
        return;
    }

    let Some((window, entity)) = windows.focused() else {
        // Nothing focused, as on an empty workspace: no border, and nothing
        // to dim around.
        overlay_mgr.hide_all();
        return;
    };
    let focused_window_id = window.id();
    let show_overlay = !window.is_full_screen()
        && (active_strip.contains(entity)
            // if the window is floating, check whether it's present in the workspace.
            || window_manager
                .windows_in_workspace(active_strip.id())
                .is_ok_and(|ids| ids.contains(&focused_window_id)));

    if !show_overlay {
        // No managed window on the active workspace has focus — hide the overlay rather than
        // dimming everything or drawing a ghost border around an off-screen window.
        overlay_mgr.hide_all();
        return;
    }

    // Find the focused managed window's absolute CG frame.
    let focused_abs_cg = Some(padded_frame(window));
    let pinned = active_strip.is_pinned(entity);

    // Only a tiled window has a border: not a floating one, nor one still
    // marked minimized or hidden, as a restored floating window is when its
    // focus is reported before its restore. Nor does a window filling the
    // screen - fill screen, toggled to full width, or alone on its
    // workspace: it would frame the whole screen. Asked to be full width
    // counts too, when it is nearly there: an app that keeps its window to
    // a shape, as IINA keeps a video's, can stop short of the screen's width.
    let untiled = matches!(windows.get_managed(entity), Some((_, _, Some(_))));
    let asked_full = intents
        .get(entity)
        .is_ok_and(|intent| matches!(intent, crate::ecs::autofill::WidthIntent::Full));
    let fills_screen = untiled
        || windows.full_width(entity).is_some()
        || display.single().is_ok_and(|(display, dock)| {
            // The whole usable width, not the strip's viewport: a pinned
            // window narrows that, and a column beside it is no full width.
            let edge = display.edge_bounds(dock, &config).width();
            fills_width(window.frame().width(), edge, asked_full)
        });
    // A dragged window outruns its border, so it goes until the drop.
    let dragging = drag.is_some_and(|drag| drag.dragging());
    let border_params = if border_enabled && !fills_screen && !dragging {
        if window_config_cache.window_id != Some(focused_window_id) || config.is_changed() {
            let Some((window, _, parent)) = windows.find_parent(focused_window_id) else {
                return;
            };
            let Ok(app) = applications.get(parent) else {
                return;
            };
            let properties = WindowProperties::new(app, window, &config);
            window_config_cache.window_id = Some(focused_window_id);
            window_config_cache.focused_border_radius = properties.border_radius();
            window_config_cache.detected_border_radius = window.border_radius();
        }

        let calculated_radius = match config.border_radius() {
            BorderRadiusOption::Auto => window_config_cache.detected_border_radius.unwrap_or(10.0),
            BorderRadiusOption::Value(value) => value.max(0.0),
        };

        Some(BorderParams {
            // The pinned window, focused, is framed in orange instead.
            color: if pinned {
                PINNED_BORDER_COLOR
            } else {
                config.border_color(theme.is_some_and(|theme| theme.is_dark))
            },
            opacity: config.border_opacity(),
            width: config.border_width(),
            radius: window_config_cache
                .focused_border_radius
                .unwrap_or(calculated_radius),
        })
    } else {
        window_config_cache.window_id = None;
        None
    };

    let dim_color = config.dim_inactive_color();
    overlay_mgr.update(
        dim_opacity,
        dim_color,
        focused_abs_cg,
        Some(focused_window_id),
        border_params.as_ref(),
    );
}

/// The focus border's colour on the pinned window: the orange of the
/// minimap's pinned tile.
const PINNED_BORDER_COLOR: (f64, f64, f64) = (1.0, 0.62, 0.04);

/// A window's frame less its padding, in absolute CG coordinates: what its
/// border is drawn around.
fn padded_frame(window: &Window) -> objc2_foundation::NSRect {
    use objc2_foundation::{NSPoint, NSRect, NSSize};
    let frame = window.frame();
    let h_pad = window.horizontal_padding();
    let v_pad = window.vertical_padding();
    NSRect::new(
        NSPoint::new(
            f64::from(frame.min.x + h_pad),
            f64::from(frame.min.y + v_pad),
        ),
        NSSize::new(
            f64::from(frame.width() - 2 * h_pad),
            f64::from(frame.height() - 2 * v_pad),
        ),
    )
}

#[instrument(level = Level::TRACE, skip_all)]
pub(super) fn commit_window_position(
    mut moved_windows: Populated<(Entity, &mut Window, &Position), Changed<Position>>,
    active_display: ActiveDisplay,
    window_manager: Res<WindowManager>,
) {
    // Moves go out in three waves, each once the one before has landed:
    // windows coming into view, then windows moving about on screen, then
    // windows leaving it. Sent all at once, a window making room clears out
    // ahead of the one replacing it whenever that one's app is slower to
    // move (a browser easily takes 15 ms more), and the desktop shows
    // through the hole. In waves, nothing leaves a spot before what covers
    // it is there: at worst two windows overlap for an instant. "Landed"
    // means the window server shows it there: some apps (Chromium) answer
    // the move before they have made it.
    let bounds = active_display.bounds();
    let waves: bevy::ecs::entity::EntityHashMap<MoveWave> = moved_windows
        .iter()
        .map(|(entity, window, position)| (entity, move_wave(window.frame(), position.0, bounds)))
        .collect();
    let order = [MoveWave::Entering, MoveWave::Staying, MoveWave::Leaving];
    for (index, wave) in order.into_iter().enumerate() {
        if !waves.values().any(|w| *w == wave) {
            continue;
        }
        // `par_iter_mut` runs on `ComputeTaskPool` worker threads, which have
        // no `CFRunLoop` of their own to drain thread-local autorelease pools.
        moved_windows
            .par_iter_mut()
            .for_each(|(entity, mut window, position)| {
                if waves.get(&entity) == Some(&wave) {
                    objc2::rc::autoreleasepool(|_| window.reposition(position.0));
                }
            });
        let more = order[index + 1..]
            .iter()
            .any(|later| waves.values().any(|w| w == later));
        if more {
            let landing: Vec<(WinID, i32)> = moved_windows
                .iter()
                .filter(|(entity, _, _)| waves.get(entity) == Some(&wave))
                .map(|(_, window, position)| {
                    (window.id(), position.0.x + window.horizontal_padding())
                })
                .collect();
            await_landing(&window_manager, &landing);
        }
    }
}

/// How long one wave of window moves may hold up the next.
const WAVE_TIMEOUT: Duration = Duration::from_millis(50);

/// Waits until the window server shows every window of `landing` at its new
/// x, or [`WAVE_TIMEOUT`] passes: an app that does not move its window, or
/// moves it somewhere else, holds the next wave up no longer than that.
fn await_landing(window_manager: &WindowManager, landing: &[(WinID, i32)]) {
    let deadline = Instant::now() + WAVE_TIMEOUT;
    while !landing.iter().all(|(id, x)| {
        window_manager
            .window_bounds(*id)
            .is_ok_and(|bounds| bounds.min.x == *x)
    }) {
        if Instant::now() >= deadline {
            trace!("windows still on their way after {WAVE_TIMEOUT:?}: {landing:?}");
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Which wave of [`commit_window_position`] a window's move goes out in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MoveWave {
    /// Coming into view: at most a sliver of it shows now, and more will.
    Entering,
    /// Showing before and after, or neither.
    Staying,
    /// Going out of view: more than a sliver shows now, and at most that will.
    Leaving,
}

/// The wave of a window moving from `from` to `to`, on a display at
/// `bounds`.
pub(crate) fn move_wave(from: IRect, to: crate::manager::Origin, bounds: IRect) -> MoveWave {
    /// At most this much of a window showing is a parked sliver.
    const SLIVER: i32 = 20;
    let shown = |frame: IRect| bounds.intersect(frame).width().max(0) > SLIVER;
    let landing = IRect::from_corners(to, to + from.size());
    match (shown(from), shown(landing)) {
        (false, true) => MoveWave::Entering,
        (true, false) => MoveWave::Leaving,
        _ => MoveWave::Staying,
    }
}

#[instrument(level = Level::TRACE, skip_all)]
pub(super) fn verify_window_position(
    mut windows: Populated<(Entity, &mut Window, &Position, &mut VerifyWindowPosition)>,
    mut commands: Commands,
) {
    for (entity, mut window, position, mut verification) in &mut windows {
        if window
            .update_frame()
            .is_ok_and(|frame| frame.min == position.0)
        {
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<VerifyWindowPosition>();
            }
            continue;
        }

        window.reposition(position.0);
        if verification.tick()
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_remove::<VerifyWindowPosition>();
        }
    }
}

#[instrument(level = Level::TRACE, skip_all)]
pub(super) fn commit_window_size(
    active_display: ActiveDisplay,
    mut resized_windows: Populated<(&mut Window, &Bounds, &mut WidthRatio), Changed<Bounds>>,
) {
    let display_bounds = active_display.bounds();
    resized_windows
        .par_iter_mut()
        .for_each(|(mut window, size, mut width_ratio)| {
            width_ratio.0 = f64::from(size.0.x) / f64::from(display_bounds.width());
            objc2::rc::autoreleasepool(|_| window.resize(size.0));
        });
}

/// Restores user-visible window state before blink shuts down: clears any
/// brightness dim, removes the dim/border overlay window, and centers every
/// managed window on the display its frame center falls in.
pub(super) fn cleanup_on_exit(
    mut exit_events: MessageReader<AppExit>,
    mut all_windows: Query<&mut Window>,
    displays: Query<&Display>,
    window_manager: Res<WindowManager>,
    mut overlay_mgr: Option<NonSendMut<OverlayManager>>,
) {
    for _ in exit_events.read() {
        let ids = all_windows.iter().map(|w| w.id()).collect::<Vec<_>>();
        info!("exit cleanup: restoring {} window(s)", ids.len());
        window_manager.dim_windows(&ids, 0.0);

        if let Some(ref mut overlay_mgr) = overlay_mgr {
            overlay_mgr.remove_all();
        }

        let display_bounds = displays.iter().map(Display::bounds).collect::<Vec<_>>();
        if display_bounds.is_empty() {
            return;
        }

        for mut window in &mut all_windows {
            let frame = window.frame();
            let center = frame.center();
            let bounds = display_bounds
                .iter()
                .find(|b| {
                    center.x >= b.min.x
                        && center.x <= b.max.x
                        && center.y >= b.min.y
                        && center.y <= b.max.y
                })
                .copied()
                .unwrap_or(display_bounds[0]);

            let mut size = frame.size();
            if size.x > bounds.width() || size.y > bounds.height() {
                let new_size = bevy::math::IVec2::new(
                    size.x.min(bounds.width() * 9 / 10),
                    size.y.min(bounds.height() * 9 / 10),
                );
                window.resize(new_size);
                size = new_size;
            }

            let origin = bevy::math::IVec2::new(
                bounds.min.x + (bounds.width() - size.x) / 2,
                bounds.min.y + (bounds.height() - size.y) / 2,
            );
            info!(
                "exit cleanup: window {} -> origin {:?}, size {:?}",
                window.id(),
                origin,
                size
            );
            window.reposition(origin);
        }
    }
}

/// Animate live notices and wake once after the final one expires to remove
/// the native panel. The empty cleanup pass must not be skipped by Populated.
pub(crate) fn flash_messages_active(
    messages: Query<(), With<FlashMessage>>,
    mut removed: RemovedComponents<FlashMessage>,
) -> bool {
    let removed = removed.read().count() > 0;
    !messages.is_empty() || removed
}

pub(crate) fn update_flash_messages(
    messages: Query<(
        Entity,
        &FlashMessage,
        &Timeout,
        Has<crate::ecs::TopCenterMessage>,
    )>,
    active_display: Single<(&Display, Option<&DockPosition>), With<ActiveDisplayMarker>>,
    flash_mgr: Option<NonSendMut<FlashMessageManager>>,
    config: Res<Config>,
    minimap: Res<MinimapState>,
    mut commands: Commands,
) {
    let Some(mut flash_manager) = flash_mgr else {
        return;
    };

    if messages.is_empty() {
        flash_manager.remove();
        return;
    }

    // Centred along the bottom edge, clear of the Dock.
    let (display, dock) = *active_display;
    let bounds = display.edge_bounds(dock, &config);
    // Sit above the minimap rather than on top of it.
    let lift = minimap
        .on_screen()
        .map_or(0.0, |height| height + MINIMAP_BOTTOM_MARGIN / 2.0);
    let bottom_center = NSPoint::new(
        f64::from(bounds.min.x + bounds.max.x) / 2.0,
        f64::from(bounds.max.y) - lift,
    );

    // When several FlashMessages coexist (rapid keypresses spawn a fresh
    // one per workspace switch before the previous timer expires), the
    // naïve loop would call `show()` for every one of them in arbitrary
    // order — the OSD ends up flickering between strings, and the moment
    // any one of them expires its `is_finished()` branch calls
    // `flash_manager.remove()` even though the newer ones are still
    // alive. Keep the newest (most time remaining), despawn the rest,
    // and render exactly once.
    let mut alive: Option<(Entity, &str, &Timeout, bool)> = None;
    let mut stale: Vec<Entity> = Vec::new();
    for (entity, FlashMessage(flash), timeout, top) in messages {
        if timeout.timer.is_finished() {
            stale.push(entity);
            continue;
        }
        match alive {
            None => alive = Some((entity, flash, timeout, top)),
            Some((prev_entity, _, prev_timeout, _)) => {
                if timeout.timer.remaining() > prev_timeout.timer.remaining() {
                    stale.push(prev_entity);
                    alive = Some((entity, flash, timeout, top));
                } else {
                    stale.push(entity);
                }
            }
        }
    }

    for entity in stale {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_despawn();
        }
    }

    if let Some((_, flash, timeout, top)) = alive {
        let anchor = if top {
            NSPoint::new(bottom_center.x, f64::from(bounds.min.y))
        } else {
            bottom_center
        };
        // Up whole, then glitching out over its last moments.
        if f64::from(timeout.timer.remaining_secs()) <= crate::point_mode::GLITCH_DURATION {
            flash_manager.leave();
        } else {
            flash_manager.show(flash, anchor, top);
        }
    } else {
        flash_manager.remove();
    }
}

pub(crate) fn update_low_power_state(low_power_mode: Option<ResMut<LowPowerMode>>) {
    let Some(mut state) = low_power_mode else {
        return;
    };
    let process_info = objc2_foundation::NSProcessInfo::processInfo();
    state.0 = process_info.isLowPowerModeEnabled();
}

#[instrument(level = Level::DEBUG, skip_all)]
pub(crate) fn window_creation_event(mut messages: MessageReader<Event>, mut commands: Commands) {
    for event in messages.read() {
        let Event::WindowCreated { element } = event else {
            continue;
        };

        if let Ok(window) = WindowOS::new(element)
            .inspect_err(|err| {
                trace!("not adding window {element:?}: {err}");
            })
            .map(|window| Window::new(Box::new(window)))
        {
            commands.trigger(SpawnWindowTrigger(vec![window]));
        }
    }
}

/// Managed windows whose geometry has settled: nothing in flight, so two of them
/// sharing a frame really do share it.
type SettledWindows<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Window,
        &'static Position,
        &'static Bounds,
        &'static ChildOf,
    ),
    (
        Without<Unmanaged>,
        Without<RepositionMarker>,
        Without<ResizeMarker>,
    ),
>;

/// Whether the app is showing `window_id` right now.
///
/// Two signals, because neither alone covers a native tab: the window server
/// stops listing a window it has ordered out, and an app drops a background tab
/// from its accessibility list while the window server still calls that tab on
/// screen. Ghostty does the latter. An empty accessibility list is an app that
/// did not answer, not an app showing nothing.
fn app_shows_window(ax_window_ids: &[WinID], on_screen: &[WinID], window_id: WinID) -> bool {
    on_screen.contains(&window_id)
        && (ax_window_ids.is_empty() || ax_window_ids.contains(&window_id))
}

/// Folds a background native tab that ended up in a column of its own back into
/// the column of the tab that is actually showing.
///
/// [`detect_tabbed_windows`] catches this when the tab window is created, but
/// only when the app has already stopped showing the sibling by then. Ghostty
/// does not always oblige, and the leftover column is a slot in the strip that
/// can never show anything: focus lands in it, the strip scrolls to it, and
/// there is nothing there.
///
/// Deliberately narrow. Two managed windows of one app share a frame exactly
/// only when they share a column, which is what this is repairing, and
/// [`app_shows_window`] is what tells a background tab from a window the user
/// can see.
#[allow(clippy::needless_pass_by_value)]
pub(crate) fn regroup_stray_native_tabs(
    windows: SettledWindows,
    apps: Query<&Application>,
    mut workspaces: Query<(&mut LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    window_manager: Res<WindowManager>,
    mission_control: Res<MissionControlActive>,
    mut commands: Commands,
) {
    if mission_control.0 {
        return;
    }
    let Some(mut strip) = workspaces
        .iter_mut()
        .find_map(|(strip, active)| active.then_some(strip))
    else {
        return;
    };
    let Some(on_screen) = window_manager.windows_on_screen() else {
        return;
    };

    // Column tops only: a window sharing a column is already grouped, and
    // stacked siblings never share a frame.
    let tops = strip.all_columns();
    // Only a column of its own can be a stray: pulling a window out of a stack
    // or an existing tab group would break a grouping the user set up.
    let strays = strip
        .columns()
        .filter_map(|column| match column {
            Column::Single(entity) => Some(*entity),
            Column::Stack(_) | Column::Tabs(_) | Column::Fullscren(_) => None,
        })
        .collect::<Vec<_>>();
    // One accessibility round trip per app, not per window: this runs on a timer
    // and the call crosses into the app.
    let mut ax_windows: EntityHashMap<Vec<WinID>> = EntityHashMap::default();
    let columns = tops
        .into_iter()
        .filter_map(|entity| windows.get(entity).ok())
        .map(
            |(entity, window, Position(position), Bounds(bounds), child)| {
                let app = child.parent();
                let ax_window_ids = ax_windows.entry(app).or_insert_with(|| {
                    apps.get(app)
                        .map(|app| app.ax_window_ids())
                        .unwrap_or_default()
                });
                (
                    entity,
                    app_shows_window(ax_window_ids, &on_screen, window.id()),
                    *position,
                    *bounds,
                    app,
                )
            },
        )
        .collect::<Vec<_>>();

    let mut regrouped = Vec::new();
    for (hidden, showing, position, bounds, app) in &columns {
        if *showing || regrouped.contains(hidden) || !strays.contains(hidden) {
            continue;
        }
        let Some((leader, ..)) = columns.iter().find(
            |(
                candidate,
                candidate_showing,
                candidate_position,
                candidate_bounds,
                candidate_app,
            )| {
                *candidate_showing
                    && candidate != hidden
                    && candidate_app == app
                    && candidate_position.chebyshev_distance(*position) <= 1
                    && candidate_bounds.chebyshev_distance(*bounds) <= 1
            },
        ) else {
            continue;
        };

        debug!("stray native tab {hidden} folded into the column of {leader}");
        if strip
            .convert_to_tabs(*leader, *hidden)
            .inspect_err(|err| error!("Failed to convert to tabs: {err}"))
            .is_ok()
        {
            regrouped.push(*hidden);
        }
    }

    if let Some(leader) = regrouped.first() {
        commands.reshuffle_around(*leader);
    }
}

pub(crate) fn detect_tabbed_windows(
    created: Populated<(Entity, &Position, &Bounds, &ChildOf), Added<Window>>,
    windows: Query<(Entity, &Window, &Position, &Bounds, &ChildOf), With<Window>>,
    apps: Query<(Entity, &Application)>,
    mut workspaces: Query<(&mut LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    window_manager: Res<WindowManager>,
    active_display: Single<&Display, With<ActiveDisplayMarker>>,
    mut commands: Commands,
) {
    let display_bounds = active_display.bounds();
    let Some(workspace_entities) = workspaces
        .iter()
        .find_map(|(strip, active)| active.then_some(strip.all_windows()))
    else {
        return;
    };

    for (entity, Position(position), Bounds(bounds), child) in created {
        let Ok((app_entity, app)) = apps.get(child.parent()) else {
            continue;
        };

        // First find all the windows which have the same size and the same parent app.
        // .. and in the same workspace.
        let mut same_size = workspace_entities
            .iter()
            .filter_map(|e| windows.get(*e).ok())
            .filter(|(leader, _, _, Bounds(leader_bounds), child)| {
                *leader != entity
                    && child.parent() == app_entity
                    && leader_bounds.chebyshev_distance(*bounds) <= 1
            })
            .collect::<Vec<_>>();
        if same_size.is_empty() {
            continue;
        }

        let on_screen = window_manager.windows_on_screen().unwrap_or_default();
        let ax_window_ids = app.ax_window_ids();
        // A leader the app has stopped showing is the tab this one replaced.
        let hidden_leader = |leader_id| !app_shows_window(&ax_window_ids, &on_screen, leader_id);

        // Now check whether any of these found windows have the same position?
        let tabbed = same_size
            .iter()
            .find_map(|(leader, window, Position(leader_position), _, _)| {
                // If the window has a positional match, it's tabbed! The hidden
                // test belongs here rather than after the search: a group the
                // app is already showing one member of would otherwise be
                // picked and then rejected, hiding the sibling that matches.
                (leader_position.chebyshev_distance(*position) <= 1 && hidden_leader(window.id()))
                    .then_some((*leader, window.id()))
            })
            .or_else(|| {
                // Otherwise if no windows were found by position, sort all the windows by distance
                // and then pick the one which is currently offscreen.
                // This heuristic relaxes the position matching, because the window is bumped into view.
                same_size.sort_by_key(|(_, _, Position(candidate_position), _, _)| {
                    position.x.abs_diff(candidate_position.x)
                });
                same_size.into_iter().find_map(
                    |(leader, window, Position(leader_position), Bounds(leader_bounds), _)| {
                        let offscreen = !display_bounds.contains(*leader_position)
                            || !display_bounds.contains(*leader_position + leader_bounds);
                        offscreen.then_some((leader, window.id()))
                    },
                )
            });

        if let Some((leader, leader_id)) = tabbed
            && hidden_leader(leader_id)
            && let Some((mut strip, _)) =
                workspaces.iter_mut().find(|strip| strip.0.contains(leader))
            && strip.contains(leader)
        {
            debug!("Tabbed window detected: adding {entity} to leader {leader}");
            if strip
                .convert_to_tabs(leader, entity)
                .inspect_err(|err| error!("Failed to convert to tabs: {err}"))
                .is_ok()
            {
                commands.focus_entity(entity, false);
            }
        }
    }
}

/// Listens for focus events for unknown window IDs and attempts to auto-discover
/// and manage them on the fly (e.g., when a user clicks an unmanaged tab or window).
#[allow(clippy::needless_pass_by_value)]
pub(crate) fn auto_discover_unmanaged_focused_windows(
    mut messages: MessageReader<Event>,
    windows: Query<&Window>,
    apps: Query<&Application>,
    config: Res<Config>,
    mut cache: Local<HashSet<WinID>>,
    mut commands: Commands,
) {
    const CACHE_CLEANUP_SIZE: usize = 1000;
    if cache.len() > CACHE_CLEANUP_SIZE {
        cache.clear();
    }

    for event in messages.read() {
        let Event::WindowFocused { window_id } = *event else {
            continue;
        };

        if windows.iter().any(|w| w.id() == window_id) || cache.contains(&window_id) {
            continue;
        }

        trace!("Focus event for unknown window id {window_id}; attempting on-the-fly discovery.");

        let mut discovered = None;
        let (frontmost, non_frontmost): (Vec<_>, Vec<_>) =
            apps.iter().partition(|app| app.is_frontmost());

        for app in frontmost.into_iter().chain(non_frontmost) {
            if let Some(window) = app.focused_window(&config)
                && window.id() == window_id
            {
                debug!("Discovered unknown focused window {window_id} via focused_window.");
                discovered = Some(window);
                break;
            }

            let window_list = app.window_list(&config);
            if let Some(window) = window_list.into_iter().find(|w| w.id() == window_id) {
                debug!("Discovered unknown focused window {window_id} via window_list scan.");
                discovered = Some(window);
                break;
            }
        }

        if let Some(window) = discovered {
            commands.trigger(SpawnWindowTrigger(vec![window]));
        } else {
            trace!(
                "Failed to discover manageable window for focused ID {window_id}; caching as unmanageable."
            );
            cache.insert(window_id);
        }
    }
}

#[cfg(all(test, feature = "lua"))]
mod tests {
    #[test]
    fn flash_panel_gets_a_cleanup_pass_when_the_last_message_expires() {
        use bevy::prelude::*;
        #[derive(Resource, Default)]
        struct RenderPasses(usize);
        fn render(mut passes: ResMut<RenderPasses>) {
            passes.0 += 1;
        }
        let mut app = App::new();
        app.init_resource::<RenderPasses>()
            .add_systems(Update, render.run_if(super::flash_messages_active));
        app.update();
        assert_eq!(app.world().resource::<RenderPasses>().0, 0);
        let notice = app
            .world_mut()
            .spawn(super::FlashMessage("Notice".into()))
            .id();
        app.update();
        assert_eq!(app.world().resource::<RenderPasses>().0, 1);
        app.world_mut().despawn(notice);
        app.update();
        assert_eq!(app.world().resource::<RenderPasses>().0, 2);
        app.update();
        assert_eq!(app.world().resource::<RenderPasses>().0, 2);
    }

    use std::sync::mpsc::channel;

    use bevy::prelude::*;

    use super::gather_initial_processes;
    use crate::config::Config;
    use crate::events::Event;

    /// The input event tap keeps the handle it received on `InitialConfig` and
    /// reads swipe settings off it per event, so the Lua config must land in
    /// *that* handle rather than in a fresh one only the ECS can see.
    #[test]
    fn lua_config_reaches_the_handle_the_event_tap_holds() {
        let lua_config: Config = "[options]\n[swipe.gesture]\nfingers_count = 3\n"
            .try_into()
            .expect("config should parse");
        let tap_config = Config::defaults().expect("defaults should parse");
        assert_eq!(tap_config.swipe_gesture_fingers(), None);

        let (sender, receiver) = channel();
        sender
            .send(Event::InitialConfig(tap_config.clone()))
            .expect("send initial config");
        sender.send(Event::ProcessesLoaded).expect("send loaded");

        let mut app = App::new();
        app.insert_resource(lua_config);
        app.insert_non_send(receiver);
        app.add_systems(Update, gather_initial_processes);
        app.update();

        assert_eq!(tap_config.swipe_gesture_fingers(), Some(3));
    }
}

#[cfg(test)]
mod spring_tests {
    use super::step_window_spring;
    use crate::motion::Spring2;
    use bevy::math::{IVec2, Vec2};

    #[test]
    fn an_unset_speed_lands_in_one_frame() {
        let target = IVec2::new(800, 40);
        assert!(step_window_spring(None, IVec2::ZERO, target, 2e6, 1.0 / 60.0).is_none());
    }

    #[test]
    fn a_window_moved_elsewhere_restarts_from_rest_where_it_is() {
        let stale = Spring2 {
            position: Vec2::new(10.0, 0.0),
            velocity: Vec2::new(5000.0, 0.0),
        };
        // The window is at 400, not where the spring left it.
        let (spring, at) = step_window_spring(
            Some(stale),
            IVec2::new(400, 0),
            IVec2::new(800, 0),
            28.0,
            0.0,
        )
        .expect("still moving");
        assert_eq!(at, IVec2::new(400, 0));
        assert!(spring.velocity.x.abs() < f32::EPSILON);
    }

    #[test]
    fn walks_to_the_target_and_stops() {
        let target = IVec2::new(-600, 0);
        let (mut motion, mut at) = (None, IVec2::ZERO);
        for _ in 0..240 {
            match step_window_spring(motion, at, target, 28.0, 1.0 / 120.0) {
                Some((spring, next)) => {
                    assert!(next.x >= target.x, "overshot to {next}");
                    motion = Some(spring);
                    at = next;
                }
                None => return,
            }
        }
        panic!("never arrived; at {at}");
    }
}

#[cfg(test)]
mod move_wave_tests {
    use bevy::math::IRect;

    use super::{MoveWave, move_wave};
    use crate::manager::Origin;

    const SCREEN: IRect = IRect {
        min: Origin::new(0, 0),
        max: Origin::new(1800, 1160),
    };

    #[test]
    fn the_three_windows_of_one_step_west() {
        // As measured: T3 comes in from the left, Edge crosses from the left
        // half to the right, Ghostty parks off the right edge.
        let t3 = IRect::new(-882, 48, 5, 1160);
        let edge = IRect::new(9, 48, 896, 1160);
        let ghostty = IRect::new(904, 48, 1791, 1160);
        assert_eq!(
            move_wave(t3, Origin::new(9, 48), SCREEN),
            MoveWave::Entering
        );
        assert_eq!(
            move_wave(edge, Origin::new(904, 48), SCREEN),
            MoveWave::Staying
        );
        assert_eq!(
            move_wave(ghostty, Origin::new(1795, 48), SCREEN),
            MoveWave::Leaving
        );
    }

    #[test]
    fn a_parked_window_nudged_along_its_edge_stays() {
        let parked = IRect::new(1795, 48, 2682, 1160);
        assert_eq!(
            move_wave(parked, Origin::new(1790, 48), SCREEN),
            MoveWave::Staying
        );
    }
}

#[cfg(test)]
mod border_tests {
    use super::fills_width;

    #[test]
    fn a_window_asked_full_width_but_kept_short_has_no_border() {
        // IINA keeping a 16:9 video's shape on a 2550 wide screen.
        assert!(fills_width(2482, 2550, true));
        assert!(!fills_width(2482, 2550, false), "not asked: a wide column");
        assert!(
            fills_width(2549, 2550, false),
            "the whole width, asked or not"
        );
        assert!(
            !fills_width(1275, 2550, true),
            "asked once, since made a column: the border is back"
        );
    }
}

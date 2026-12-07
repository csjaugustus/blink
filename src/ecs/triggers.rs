use bevy::ecs::change_detection::DetectChangesMut;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::{ChildOf, Children};
use bevy::ecs::lifecycle::{Add, Remove, RemovedComponents};
use bevy::ecs::message::{MessageReader, MessageWriter};
use bevy::ecs::observer::On;
use bevy::ecs::query::{Added, Has, With, Without};
use bevy::ecs::system::{
    Commands, EntityCommands, NonSendMut, ParamSet, Populated, Query, Res, ResMut, Single,
};
use bevy::math::IRect;
use bevy::time::Time;
use notify::event::{DataChange, MetadataKind, ModifyKind};
use notify::{EventKind, Watcher};
use std::cmp::Ordering;
use std::time::Duration;
use tracing::{Level, debug, error, info, instrument, trace, warn};

use super::{
    ActiveDisplayMarker, BProcess, FloatRuleRecheck, FocusedMarker, FreshMarker,
    MissionControlActive, PreviousManagedStrip, RetryFrontSwitch, SpawnWindowTrigger,
    StrayFocusEvent, SystemTheme, TiledByHand, Timeout, Unmanaged,
};
use crate::config::Config;
use crate::ecs::autofill::WidthIntent;
use crate::ecs::focus::FocusHistory;
use crate::ecs::layout::{Column, LayoutStrip, StackItem};
use crate::ecs::params::{ActiveDisplay, GlobalState, WindowCtx, Windows};
use crate::ecs::state::BlinkState;
use crate::ecs::systems::{poll_process, recheck_application, recheck_process};
use crate::ecs::workspace::RestoreFocusMarker;
use crate::ecs::{
    ActiveWorkspaceMarker, Bounds, DockPosition, Initializing, LayoutPosition,
    MinimizedFromFloating, Position, ResizeMarker, RestoreWindowState, Scrolling,
    SendMessageTrigger, SpawnCommandsExt, VerifyWindowPosition, WidthRatio, WindowProperties,
};
use crate::events::{DestroySource, Event, InputEvent};
use crate::manager::{
    Application, Display, Origin, Process, Size, Window, WindowManager, WindowPadding,
    forget_enhanced_ui_state,
};
use crate::platform::WinID;
use crate::util::{round_px, symlink_target};

/// The display currently in front, paired with the Dock's edge — together they
/// give the usable viewport a window has to be fitted into.
type ActiveDisplayViewport<'w, 's> =
    Single<'w, 's, (&'static Display, Option<&'static DockPosition>), With<ActiveDisplayMarker>>;

type AddedWindowDefaults<'w, 's> = Populated<
    'w,
    's,
    (
        &'static mut Window,
        &'static mut Position,
        &'static mut Bounds,
        &'static mut WidthRatio,
        &'static ChildOf,
    ),
    Added<Window>,
>;

type WindowDefaultsQueries<'w, 's> = ParamSet<
    'w,
    's,
    (
        AddedWindowDefaults<'static, 'static>,
        Query<'static, 'static, &'static WidthRatio, With<FocusedMarker>>,
    ),
>;

/// Computes the passthrough keybinding set for the given window/app and
/// publishes it to the input thread. Called on focus change and config reload.
fn update_passthrough(window: &Window, app: &Application, config: &Config) {
    let properties = WindowProperties::new(app, window, config);
    crate::platform::input::set_focused_passthrough(properties.passthrough_keys());
}

/// Re-applies the configuration side effects that must follow any config change:
/// the per-display menubar-height override and the focused window's passthrough
/// keys. Shared by the TOML reload trigger ([`refresh_configuration_trigger`])
/// and the Lua reload system so both config sources behave identically on reload.
pub(crate) fn apply_config_side_effects(
    config: &Config,
    displays: &mut Query<&mut Display>,
    windows: &Windows,
    applications: &Query<&Application>,
) {
    let height = config.menubar_height();
    for mut display in &mut *displays {
        display.set_menubar_height_override(height);
    }

    // Recompute passthrough keys for the currently focused window.
    if let Some((window, _, parent)) = windows
        .focused()
        .and_then(|(w, e)| windows.find_parent(w.id()).map(|(w, _, p)| (w, e, p)))
        && let Ok(app) = applications.get(parent)
    {
        update_passthrough(window, app, config);
    }
}

/// Handles the event when an application switches to the front. It updates the focused window and PSN.
///
/// # Arguments
///
/// * `trigger` - The Bevy event trigger containing the application front switched event.
/// * `processes` - A query for all processes with their children.
/// * `applications` - A query for all applications.
/// * `focused_window` - A query for the focused window.
/// * `focus_follows_mouse_id` - The resource to track focus follows mouse window ID.
/// * `commands` - Bevy commands to trigger events and manage components.
pub(super) fn front_switched_trigger(
    mut messages: MessageReader<Event>,
    processes: Query<(&BProcess, Entity, Option<&Children>, Has<FreshMarker>)>,
    applications: Query<(&Application, Has<FreshMarker>)>,
    windows: Windows,
    window_manager: Res<WindowManager>,
    mut config: GlobalState,
    mut commands: Commands,
) {
    const FRONT_SWITCH_RETRY_SEC: u64 = 2;
    for event in messages.read() {
        let Event::ApplicationFrontSwitched { psn } = event else {
            continue;
        };

        let Some((BProcess(process), process_entity, children, process_fresh)) =
            processes.iter().find(|process| &process.0.psn() == psn)
        else {
            debug!("Unable to find process with PSN {psn:?}");
            continue;
        };

        let Some(children) = children else {
            // An app in front with no application behind it: blink stopped
            // polling it before it was ready. Look at it again.
            if !process_fresh {
                debug!("'{}' came to the front unmanaged.", process.name());
                recheck_process(process_entity, process.name(), &mut commands);
            }
            continue;
        };
        if children.len() > 1 {
            warn!("Multiple apps registered to process '{}'.", process.name());
        }
        let Some(&app_entity) = children.first() else {
            error!("No application for process '{}'.", process.name());
            continue;
        };
        let Ok((app, app_fresh)) = applications.get(app_entity) else {
            error!("No application for process '{}'.", process.name());
            continue;
        };

        debug!("front switching process: {}", process.name());

        if let Ok(focused_id) = app.focused_window_id().inspect_err(|err| {
            warn!("can not get current focus: {err}");
        }) {
            if windows.find(focused_id).is_none() && !app_fresh {
                // Focus went to a window blink does not know: it may have
                // missed it, so look at the app's windows again.
                debug!("{app} focused unknown window {focused_id}, rechecking its windows.");
                recheck_application(app_entity, app.name(), &mut commands);
            }
            if let Some(point) = window_manager.cursor_position()
                && window_manager
                    .find_window_at_point(&point)
                    .is_ok_and(|window_id| window_id != focused_id)
            {
                // Window got focus without mouse movement - probably with a Cmd-Tab.
                // If so, bring it into view.
                config.set_skip_reshuffle(false);
                config.set_ffm_flag(None);
            }
            commands.trigger(SendMessageTrigger(Event::WindowFocused {
                window_id: focused_id,
            }));
        } else {
            // Transient AX error (e.g. kAXErrorCannotComplete during app transitions).
            // Schedule a retry to query the focused window once the app is ready.
            let timeout = Timeout::new(
                Duration::from_secs(FRONT_SWITCH_RETRY_SEC),
                Some(format!(
                    "Front switch retry for '{}' timed out.",
                    process.name()
                )),
                &mut commands,
            );
            commands.spawn((timeout, RetryFrontSwitch(app_entity)));
        }
    }
}

pub(super) fn theme_change_trigger(
    mut messages: MessageReader<Event>,
    windows: Windows,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    mut theme: Option<ResMut<SystemTheme>>,
) {
    for event in messages.read() {
        let Event::ThemeChanged = event else {
            continue;
        };

        let Some(ref mut theme) = theme else {
            continue;
        };

        let is_dark = crate::util::is_dark_mode();
        if theme.is_dark == is_dark {
            continue;
        }
        theme.is_dark = is_dark;
        info!("System theme changed: dark_mode={is_dark}");

        let Some(dim_ratio) = config.window_dim_ratio(is_dark) else {
            continue;
        };

        // Re-apply dimming to all windows that are NOT focused.
        let focused_id = windows.focused().map(|(window, _)| window.id());
        let windows_to_dim: Vec<WinID> = windows
            .iter()
            .filter(|(window, _)| Some(window.id()) != focused_id)
            .map(|(window, _)| window.id())
            .collect();

        if !windows_to_dim.is_empty() {
            window_manager.dim_windows(&windows_to_dim, dim_ratio);
        }
    }
}

/// Handles the event when a window gains focus. It updates the focused window, PSN, and reshuffles windows.
/// It also centers the mouse on the focused window if focus-follows-mouse is enabled.
///
/// # Arguments
///
/// * `messages` - The event stream carrying the window focused event.
/// * `applications` - A query for all applications.
/// * `workspaces` - A query for the layout strips, to reorder the focused column.
/// * `restore_guards` - Guards absorbing the OS acknowledgment of a restored focus.
/// * `focus_history` - Per-workspace record of what was focused last.
/// * `global_state` - Focus-follows-mouse and reshuffle flags.
/// * `ctx` - Window queries, configuration and the command buffer.
#[instrument(level = Level::DEBUG, skip_all)]
#[allow(clippy::too_many_lines)]
pub(super) fn window_focused_trigger(
    mut messages: MessageReader<Event>,
    applications: Query<&Application>,
    mut workspaces: Query<(Entity, &mut LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    restore_guards: Query<(Entity, &RestoreFocusMarker)>,
    mut focus_history: ResMut<FocusHistory>,
    global_state: GlobalState,
    mut ctx: WindowCtx,
) {
    const STRAY_FOCUS_RETRY_SEC: u64 = 2;

    let initial_focused = ctx
        .windows
        .focused()
        .map(|(window, entity)| (entity, window.id()));
    let mut current_focused = initial_focused;

    for event in messages.read() {
        let Event::WindowFocused { window_id } = *event else {
            continue;
        };

        let Some((window, entity, parent)) = ctx.windows.find_parent(window_id) else {
            let timeout = Timeout::new(
                Duration::from_secs(STRAY_FOCUS_RETRY_SEC),
                None,
                &mut ctx.commands,
            );
            ctx.commands.spawn((timeout, StrayFocusEvent(window_id)));
            continue;
        };

        let Ok(app) = applications.get(parent) else {
            warn!("Unable to get parent for window {}.", window.id());
            continue;
        };

        // Guard against stale focus events: a delayed one (from
        // RetryFrontSwitch or a dont_focus re-assertion) must not pull
        // FocusedMarker back after focus has moved to another app.
        if !app.is_frontmost() {
            continue;
        }

        // Within the app, the window it says is focused wins over the id the
        // event carries, which may be a moment out of date. An app with native
        // tabs in particular answers with whichever member of the tab group it
        // decided to show. Follow it to that window rather than dropping the
        // event: dropping it leaves the strip parked where it was, so Cmd-Tab
        // into a tabbed terminal looks like nothing happened.
        let (window, entity, window_id) = match app.focused_window_id() {
            Ok(current) if current != window_id => {
                match ctx.windows.find_parent(current) {
                    Some((current_window, current_entity, current_parent))
                        if current_parent == parent =>
                    {
                        debug!(
                            "app {} reports window {current} focused, not {window_id}; following it",
                            app.name()
                        );
                        (current_window, current_entity, current)
                    }
                    // Nothing we track answers to that id, so the event really
                    // is stale.
                    _ => continue,
                }
            }
            _ => (window, entity, window_id),
        };

        // Always keep passthrough in sync. An internal focus_entity call races
        // with the OS WindowFocused event; without this the passthrough keys
        // remain stale from a previously focused window.
        update_passthrough(window, app, &ctx.config);

        let already_focused = current_focused.is_some_and(|(_, id)| id == window_id);

        let managed = ctx
            .windows
            .get_managed(entity)
            .and_then(|(_, _, managed)| managed);
        if matches!(managed, Some(Unmanaged::Hidden)) {
            if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
                entity_commands.try_remove::<Unmanaged>();
            }
            ctx.commands
                .trigger(SendMessageTrigger(Event::WindowFocused { window_id }));
            continue;
        }

        // Handle tab switching: if the focused window is a tab, make it the leader.
        // Also reactivate the owning virtual strip before treating duplicate
        // focus as a no-op; the focus marker can be stale on a hidden strip.
        // Track the active workspace as a fallback so focus_history can record
        // a workspace id even when the entity hasn't been routed into a strip.
        let mut owner = None;
        let mut owning_workspace_id = None;
        let mut active_workspace_id = None;
        for (strip_entity, mut strip, active) in &mut workspaces {
            if active {
                active_workspace_id = Some(strip.id());
            }
            if owner.is_none() && strip.contains(entity) {
                if strip.tabbed(entity)
                    && let Ok(index) = strip.index_of(entity)
                    && let Some(column) = strip.get_column_mut(index)
                {
                    column.move_to_front(entity);
                }
                owning_workspace_id = Some(strip.id());
                owner = Some((strip_entity, active));
            }
        }

        if owner.is_none() && managed.is_none() {
            // The window just spawned and has not yet been inserted into the strip.
            continue;
        }

        if let Some((strip_entity, active)) = owner
            && !active
            && let Ok(mut entity_commands) = ctx.commands.get_entity(strip_entity)
        {
            entity_commands.try_insert(ActiveWorkspaceMarker);
        }

        // Record before the already-focused short-circuit below: focus_entity
        // sets FocusedMarker synchronously, so OS-confirmed events for the
        // same entity would otherwise skip the write.
        if let Some(workspace_id) = owning_workspace_id.or(active_workspace_id) {
            let unmanaged = ctx.windows.get_managed(entity).and_then(|(_, _, u)| u);
            focus_history.record(workspace_id, entity, unmanaged);
        }

        // The restore guard absorbs the OS focus acknowledgment from a restore;
        // reshuffling on it would slide the strip away from where the restore
        // placed it. It may fire twice (front_switched_trigger synthesizes a
        // duplicate), so a match keeps the guard; focus moving elsewhere despawns it.
        let mut restored_focus = false;
        for (guard_entity, guard) in &restore_guards {
            if guard.entity == entity {
                restored_focus = true;
            } else if let Ok(mut entity_commands) = ctx.commands.get_entity(guard_entity) {
                entity_commands.try_despawn();
            }
        }

        if already_focused {
            if restored_focus {
                continue;
            }
            // A repeat focus event for the window that already holds focus (a
            // new browser tab, an app re-activating) is not new layout
            // information, so it must not re-derive the strip offset — that
            // threw away a manual centering. Expose the window if it has been
            // scrolled off an edge, and otherwise leave the strip alone.
            if !global_state.skip_reshuffle() && !global_state.initializing() {
                ctx.commands.ensure_visible(entity);
            }
            continue;
        }

        current_focused = Some((entity, window_id));
    }

    // Apply `FocusedMarker` at most once for the final target in this frame's
    // batch: queueing `try_insert(FocusedMarker)` for multiple entities in one
    // deferred command buffer causes `maintain_focus_singleton` to queue
    // `try_remove::<FocusedMarker>()` on both of them, stripping focus entirely.
    if let Some((entity, window_id)) = current_focused
        && current_focused != initial_focused
        && let Ok(mut entity_commands) = ctx.commands.get_entity(entity)
    {
        entity_commands.try_insert(FocusedMarker);
        debug!("window {window_id} ({entity}) focused.");
    }
}

/// Handles Mission Control events, updating the `MissionControlActive` resource.
///
/// # Arguments
///
/// * `trigger` - The Bevy event trigger containing the Mission Control event.
/// * `mission_control_active` - The `MissionControlActive` resource.
#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
pub(super) fn mission_control_trigger(
    mut messages: MessageReader<Event>,
    windows: Windows,
    mut workspaces: Query<(
        Entity,
        &mut LayoutStrip,
        Has<ActiveWorkspaceMarker>,
        Option<&Scrolling>,
    )>,
    mut mission_control_active: ResMut<MissionControlActive>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    for event in messages.read() {
        match event {
            Event::MissionControlShowAllWindows
            | Event::MissionControlShowFrontWindows
            | Event::MissionControlShowDesktop => {
                mission_control_active.as_mut().0 = true;
                for (entity, _, _, scroll) in &workspaces {
                    if scroll.is_some()
                        && let Ok(mut entity_commands) = commands.get_entity(entity)
                    {
                        entity_commands.try_remove::<Scrolling>();
                    }
                }
            }
            Event::MissionControlExit => {
                mission_control_active.as_mut().0 = false;

                // Check if some windows disappeared from the current workspace
                // - e.g. they were moved away during mission control.
                if let Some(mut active_strip) = workspaces
                    .iter_mut()
                    .find_map(|(_, strip, active, _)| active.then_some(strip))
                    && let Ok(present_windows) =
                        window_manager.windows_in_workspace(active_strip.id())
                {
                    let moved_windows = active_strip
                        .all_windows()
                        .into_iter()
                        .filter_map(|entity| windows.get(entity).zip(Some(entity)))
                        .filter(|(window, _)| !present_windows.contains(&window.id()));
                    for (window, entity) in moved_windows {
                        debug!(
                            "window {} {entity} moved, removing from workspace {}",
                            window.id(),
                            active_strip.id(),
                        );
                        // Simply removing them from the current strip is enough,
                        // they will be re-detected during the workspace change.
                        active_strip.remove(entity);
                    }
                }
            }
            _ => (),
        }
    }
}

/// Dispatches process-related messages, such as application launch and termination.
///
/// # Arguments
///
/// * `trigger` - The Bevy event trigger containing the application event.
/// * `processes` - A query for all processes.
/// * `commands` - Bevy commands to spawn or despawn entities.
pub(super) fn application_event_trigger(
    mut messages: MessageReader<Event>,
    processes: Query<(&BProcess, Entity, Has<Children>, Has<FreshMarker>)>,
    mut commands: Commands,
) {
    let find_process = |psn| {
        processes
            .iter()
            .find(|(BProcess(process), ..)| process.psn() == psn)
    };

    for event in messages.read() {
        match event {
            Event::ApplicationLaunched { psn, observer } => match find_process(*psn) {
                None => {
                    let process: BProcess = Process::new(psn, observer.clone()).into();
                    if process.pid() == 0 {
                        debug!("Skipping process with PID 0 (likely kernel_task).");
                        continue;
                    }
                    let polling = poll_process(process.name(), &mut commands);
                    commands.spawn((polling, process));
                }
                // A process that outlasted its first look and has now finished
                // launching, or turned into a regular app: look again.
                Some((BProcess(process), entity, false, false)) => {
                    debug!("'{}' is launched again, polling it.", process.name());
                    let polling = poll_process(process.name(), &mut commands);
                    if let Ok(mut entity_commands) = commands.get_entity(entity) {
                        entity_commands.try_insert(polling);
                    }
                }
                Some(_) => (),
            },

            Event::ApplicationTerminated { psn } => {
                if let Some((BProcess(process), entity, ..)) = find_process(*psn) {
                    forget_enhanced_ui_state(process.pid());
                    if let Ok(mut entity_commands) = commands.get_entity(entity) {
                        entity_commands.try_despawn();
                    }
                }
            }
            _ => (),
        }
    }
}

/// Dispatches application-related messages, such as window creation, destruction, and resizing.
///
/// # Arguments
///
/// * `trigger` - The Bevy event trigger containing the window event.
/// * `windows` - A query for all windows.
/// * `displays` - A query for the active display.
/// * `main_cid` - The main connection ID resource.
/// * `commands` - Bevy commands to spawn or despawn entities.
pub(super) fn dispatch_application_messages(
    mut messages: MessageReader<Event>,
    windows: Windows,
    applications: Query<(&Application, &Children)>,
    unmanaged_query: Query<&Unmanaged>,
    floated_before_minimize: Query<(), With<MinimizedFromFloating>>,
    active_workspace: Option<Single<Entity, With<ActiveWorkspaceMarker>>>,
    mut commands: Commands,
) {
    let find_window = |window_id| windows.find(window_id);

    for event in messages.read() {
        match event {
            Event::WindowMinimized { window_id } => {
                if let Some((_, entity)) = find_window(*window_id)
                    && let Ok(mut entity_commands) = commands.get_entity(entity)
                {
                    if matches!(unmanaged_query.get(entity), Ok(Unmanaged::Floating)) {
                        entity_commands.try_insert(MinimizedFromFloating);
                    }
                    entity_commands
                        .try_remove::<(PreviousManagedStrip, super::workspace::WorkspaceAnchor)>()
                        .try_insert(Unmanaged::Minimized);
                }
            }

            Event::WindowDeminimized { window_id } => {
                if let Some((_, entity)) = find_window(*window_id)
                    && matches!(unmanaged_query.get(entity), Ok(Unmanaged::Minimized))
                    && let Ok(mut entity_commands) = commands.get_entity(entity)
                {
                    // A floating window comes back floating, not into the strip.
                    if floated_before_minimize.contains(entity) {
                        if let Some(workspace) = &active_workspace {
                            entity_commands
                                .try_insert(super::workspace::WorkspaceAnchor(**workspace));
                        }
                        entity_commands
                            .try_remove::<MinimizedFromFloating>()
                            .try_insert(Unmanaged::Floating);
                    } else {
                        entity_commands.try_remove::<Unmanaged>();
                    }
                }
            }

            Event::ApplicationHidden { pid } => {
                let Some((_, children)) = applications.iter().find(|(app, _)| app.pid() == *pid)
                else {
                    warn!("Unable to find with pid {pid}");
                    continue;
                };
                for entity in children {
                    // Only hide windows that are currently managed (no Unmanaged component).
                    // Preserve existing Floating, Minimized, and Hidden states.
                    if unmanaged_query.get(*entity).is_err()
                        && let Ok(mut entity_commands) = commands.get_entity(*entity)
                    {
                        entity_commands.try_insert(Unmanaged::Hidden);
                    }
                }
            }

            Event::ApplicationVisible { pid } => {
                let Some((_, children)) = applications.iter().find(|(app, _)| app.pid() == *pid)
                else {
                    warn!("Unable to find application with pid {pid}");
                    continue;
                };
                for entity in children {
                    // Only restore windows that were hidden by the app hide/show cycle.
                    // Preserve Floating and Minimized states.
                    if matches!(unmanaged_query.get(*entity), Ok(Unmanaged::Hidden))
                        && let Ok(mut entity_commands) = commands.get_entity(*entity)
                    {
                        entity_commands.try_remove::<Unmanaged>();
                    }
                }
            }
            _ => (),
        }
    }
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
pub(super) fn window_unmanaged_trigger(
    trigger: On<Add, Unmanaged>,
    apps: Query<(Entity, &Application)>,
    mut workspaces: Query<(Entity, &mut LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    // `Option<Single>` rather than `Single`: an unresolvable display would skip the
    // whole observer, but the strip removal below must still run without one.
    active_display: Option<ActiveDisplayViewport>,
    existing_owner: Query<&super::workspace::WorkspaceAnchor>,
    window_manager: Res<WindowManager>,
    initializing: Option<Res<Initializing>>,
    mut ctx: WindowCtx,
) {
    const UNMANAGED_MAX_SCREEN_RATIO_NUM: i32 = 4;
    const UNMANAGED_MAX_SCREEN_RATIO_DEN: i32 = 5;
    const UNMANAGED_POP_OFFSET: i32 = 32;

    fn clamp_origin_to_bounds(origin: IRect, size: Size, bounds: IRect) -> IRect {
        let max = (bounds.max - size).max(bounds.min);
        let min = origin.min.clamp(bounds.min, max);
        IRect::from_corners(min, min + size)
    }

    fn offset_frame_within_bounds(frame: IRect, bounds: IRect, offset: i32) -> IRect {
        let candidates = [
            (offset, offset),
            (offset, -offset),
            (-offset, offset),
            (-offset, -offset),
            (offset, 0),
            (-offset, 0),
            (0, offset),
            (0, -offset),
        ];

        for (dx, dy) in candidates {
            let moved = IRect::from_corners(
                Origin::new(frame.min.x + dx, frame.min.y + dy),
                Origin::new(frame.max.x + dx, frame.max.y + dy),
            );
            if moved.min.x >= bounds.min.x
                && moved.max.x <= bounds.max.x
                && moved.min.y >= bounds.min.y
                && moved.max.y <= bounds.max.y
            {
                return moved;
            }
        }

        frame
    }

    let entity = trigger.event().entity;
    let Some((_, _, Some(Unmanaged::Floating))) = ctx.windows.get_managed(entity) else {
        return;
    };

    debug!("Entity {entity} is floating.");

    // A window on a virtual row that isn't on screen is off-screen by design;
    // popping it onto the active display would paint it over the row the user
    // is actually looking at.
    let parked_out_of_view = workspaces
        .iter()
        .any(|(_, strip, active)| !active && strip.contains(entity));

    // Drop the strip membership first, before anything below can bail early —
    // a floating window still reserves column space in the strip otherwise,
    // leaving a gap that never closes on its own.
    let mut owner = false;
    for (strip_entity, mut strip, _) in &mut workspaces {
        if strip.contains(entity) {
            ctx.commands
                .entity(entity)
                .insert(super::workspace::WorkspaceAnchor(strip_entity));
            owner = true;
            strip.remove(entity);
        }
    }

    if !owner
        && !existing_owner.contains(entity)
        && let Some(window) = ctx.windows.get(entity)
        && let Some((strip_entity, _, _)) = workspaces
            .iter()
            .filter(|(_, strip, _)| {
                window_manager
                    .windows_in_workspace(strip.id())
                    .is_ok_and(|windows| windows.contains(&window.id()))
            })
            .min_by_key(|(_, strip, active)| (!*active, strip.virtual_index))
    {
        ctx.commands
            .entity(entity)
            .insert(super::workspace::WorkspaceAnchor(strip_entity));
    }

    let Some((display, dock)) = active_display.map(|display| *display) else {
        return;
    };
    let display_bounds = display.actual_display_bounds(dock, &ctx.config);

    let Some((window, frame)) = ctx.windows.get(entity).zip(ctx.windows.frame(entity)) else {
        return;
    };
    let Some((_, app)) = ctx
        .windows
        .find_parent(window.id())
        .and_then(|(_, _, parent)| apps.get(parent).ok())
    else {
        return;
    };

    let properties = WindowProperties::new(app, window, &ctx.config);

    // Skip the active-display reposition/resize during init; the strip
    // removal below still has to run.
    if parked_out_of_view {
        debug!("Entity {entity} is floating on a hidden virtual row, keeping its frame.");
    } else if let Some((rx, ry, rw, rh)) = properties.grid_ratios() {
        let x = display_bounds.min.x + round_px(f64::from(display_bounds.width()) * rx);
        let y = display_bounds.min.y + round_px(f64::from(display_bounds.height()) * ry);
        let w = round_px(f64::from(display_bounds.width()) * rw);
        let h = round_px(f64::from(display_bounds.height()) * rh);
        ctx.commands.reposition_entity(entity, Origin::new(x, y));
        ctx.commands.resize_entity(entity, Size::new(w, h));
    } else if initializing.is_none() && !properties.floating() {
        let max_width = display_bounds.width() * UNMANAGED_MAX_SCREEN_RATIO_NUM
            / UNMANAGED_MAX_SCREEN_RATIO_DEN;
        let max_height = display_bounds.height() * UNMANAGED_MAX_SCREEN_RATIO_NUM
            / UNMANAGED_MAX_SCREEN_RATIO_DEN;
        let new_width = frame.width().min(max_width);
        let new_height = frame.height().min(max_height);

        let mut target_frame =
            IRect::from_corners(frame.min, frame.min + Origin::new(new_width, new_height));
        target_frame = clamp_origin_to_bounds(target_frame, target_frame.size(), display_bounds);
        target_frame =
            offset_frame_within_bounds(target_frame, display_bounds, UNMANAGED_POP_OFFSET);

        if target_frame.size() != frame.size() {
            ctx.commands.resize_entity(
                entity,
                Size::new(target_frame.width(), target_frame.height()),
            );
        }
        if target_frame.min != frame.min {
            ctx.commands.reposition_entity(entity, target_frame.min);
        }
    }
}

fn remember_managed_strip(
    entity: Entity,
    strip_entity: Entity,
    strip: &LayoutStrip,
    commands: &mut Commands,
) {
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        entity_commands.try_insert((
            super::workspace::WorkspaceAnchor(strip_entity),
            PreviousManagedStrip {
                workspace_id: strip.id(),
                virtual_index: strip.virtual_index,
                index: strip.index_of(entity).unwrap_or(strip.len()),
            },
        ));
    }
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
pub(super) fn window_minimized_trigger(
    trigger: On<Add, Unmanaged>,
    windows: Windows,
    workspaces: Query<(Entity, &mut LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    active_display: Single<&Display, With<ActiveDisplayMarker>>,
    mut config: GlobalState,
    mut commands: Commands,
) {
    let entity = trigger.event().entity;
    if let Some((_, _, Some(Unmanaged::Minimized | Unmanaged::Hidden))) =
        windows.get_managed(entity)
    {
        let minimized = matches!(
            windows.get_managed(entity),
            Some((_, _, Some(Unmanaged::Minimized)))
        );
        if minimized {
            commands
                .entity(entity)
                .try_remove::<(PreviousManagedStrip, super::workspace::WorkspaceAnchor)>();
        }
        debug!("Entity {entity} is minimized or hidden.");
        let display_bounds = active_display.bounds();

        for (strip_entity, mut strip, active) in workspaces {
            if active {
                give_away_focus(
                    entity,
                    &windows,
                    &strip,
                    &display_bounds,
                    &mut config,
                    &mut commands,
                );
            }
            if strip.contains(entity) {
                // App hiding preserves ownership; minimizing releases it so
                // unminimizing joins whichever workspace is current then.
                if !minimized {
                    remember_managed_strip(entity, strip_entity, &strip, &mut commands);
                }
                strip.remove(entity);
            }
        }
    }
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
pub(super) fn window_managed_trigger(
    trigger: On<Remove, Unmanaged>,
    active_display: Single<(&Display, Option<&DockPosition>), With<ActiveDisplayMarker>>,
    apps: Query<(Entity, &Application)>,
    mut workspaces: Query<
        (
            Entity,
            &mut LayoutStrip,
            &mut Position,
            Has<ActiveWorkspaceMarker>,
        ),
        Without<Window>,
    >,
    previous_strips: Query<&PreviousManagedStrip>,
    initializing: Option<Res<Initializing>>,
    mut ctx: WindowCtx,
) {
    // finish_setup handles the initial strip assignment during init.
    if initializing.is_some() {
        return;
    }
    let entity = trigger.event().entity;

    if ctx
        .windows
        .get(entity)
        .is_some_and(|window| !window.is_alive())
    {
        // The marker was removed because the windows was destroyed.
        return;
    }

    debug!("Entity {entity} is managed again.");
    let (display, dock) = *active_display;
    let display_bounds = display.actual_display_bounds(dock, &ctx.config);
    let mut insert_at = previous_strips
        .get(entity)
        .ok()
        .map(|previous| previous.index);

    if let Some(window) = ctx.windows.get(entity)
        && let Some((_, app)) = ctx
            .windows
            .find_parent(window.id())
            .and_then(|(_, _, parent)| apps.get(parent).ok())
    {
        let properties = WindowProperties::new(app, window, &ctx.config);

        // Re-managing an existing window (e.g. after un-floating it) retains
        // its width under the dynamic rule. Fixed rules keep their old behavior.
        if let Some(width_ratio) = properties.fixed_width_ratio() {
            let (_, pad_right, _, pad_left) = ctx.config.edge_padding();
            let padded_width = display_bounds.width() - pad_left - pad_right;
            let width = round_px(f64::from(padded_width) * width_ratio);
            let height = display_bounds.height();
            ctx.commands.resize_entity(entity, Size::new(width, height));
        }

        insert_at = properties.insertion().or(insert_at);
    }

    let previous = previous_strips.get(entity).ok().copied();
    for (_, mut strip, _, _) in &mut workspaces {
        strip.remove(entity);
    }

    // The strip the window ended up in, and whether that strip is the one
    // currently on screen.
    let mut landed_in = None;
    if let Some(previous) = previous {
        for (strip_entity, mut strip, _, active) in &mut workspaces {
            if strip.id() == previous.workspace_id && strip.virtual_index == previous.virtual_index
            {
                strip.insert_at(insert_at.unwrap_or(previous.index), entity);
                landed_in = Some((strip_entity, active));
                break;
            }
        }
    }

    if landed_in.is_none()
        && let Some((strip_entity, mut active_strip, _, _)) =
            workspaces.iter_mut().find(|(_, _, _, active)| *active)
    {
        landed_in = Some((strip_entity, true));
        if let Some(index) = insert_at {
            active_strip.insert_at(index, entity);
        } else {
            // Insert at the column the floating window visually overlaps so the
            // strip doesn't have to scroll to the end to expose the new column.
            let insertion = ctx.windows.frame(entity).and_then(|frame| {
                let center_x = frame.center().x;
                active_strip.all_columns().into_iter().position(|top| {
                    ctx.windows
                        .frame(top)
                        .is_some_and(|col| col.center().x > center_x)
                })
            });
            let insertion = insertion.unwrap_or(active_strip.len());
            active_strip.insert_at(insertion, entity);
        }
    }

    if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
        entity_commands.try_remove::<PreviousManagedStrip>();
    }

    if let Some((strip_entity, false)) = landed_in {
        // This strip isn't on screen, so the window's current frame (possibly
        // popped onto the active display while unmanaged) must not be kept.
        // Marking the strip's position changed forces the layout to re-derive
        // this window's frame from the strip's off-screen origin, instead of
        // painting it over the active row while it still belongs to the hidden one.
        if let Ok((_, _, mut position, _)) = workspaces.get_mut(strip_entity) {
            position.set_changed();
        }
        return;
    }

    if let Some(origin) = ctx.windows.origin(entity) {
        ctx.commands.reposition_entity(entity, origin);
    }
    if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
        entity_commands.try_insert(VerifyWindowPosition::default());
    }
    ctx.commands.reshuffle_around(entity);
}

/// Handles the event when a window is destroyed. The windows itself is not removed from the layout
/// strip. This happens in the On<Remove, Window> trigger.
///
/// # Arguments
///
/// * `messages` - The event stream carrying the ID of the destroyed window.
/// * `active_display` - The active display and its layout strip.
/// * `apps` - A query for all applications.
/// * `global_state` - Focus-follows-mouse and reshuffle flags.
/// * `focus_history` - Per-workspace record of what was focused last.
/// * `windows` - A query for all windows with their parent.
/// * `commands` - Bevy commands to despawn entities and trigger events.
#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn window_destroyed_trigger(
    mut messages: MessageReader<Event>,
    active_display: ActiveDisplay,
    mut apps: Query<&mut Application>,
    mut global_state: GlobalState,
    mut focus_history: ResMut<FocusHistory>,
    windows: Windows,
    mut commands: Commands,
) {
    for event in messages.read() {
        let Event::WindowDestroyed { window_id, source } = event else {
            continue;
        };

        let Some((window, entity, parent)) = windows.find_parent(*window_id) else {
            debug!("Duplicate event: window {window_id} already destroyed.");
            continue;
        };

        // Only the SLS notification is ambiguous — it also fires when a window merely leaves a
        // space, so it needs confirming. A `kAXUIElementDestroyedNotification` means the AX element
        // itself has been torn down and is taken at face value: confirming it against the app is
        // not just unnecessary but actively wrong, because both signals below lag the teardown.
        // `is_alive()` keeps succeeding on the dead element for apps that outlive their windows, and
        // the app's AX window list is still warm for a moment after the close. Re-checking them
        // raced the window back to life, leaving the entity in the strip and a permanent gap where
        // the window had been.
        if matches!(source, DestroySource::SpaceNotification) && window.is_alive() {
            debug!(
                "Window {} still present, this was SLS workspace change.",
                window.id()
            );
            continue;
        }

        let Ok(mut app) = apps.get_mut(parent) else {
            error!("Window {} has no parent!", window.id());
            continue;
        };

        app.unobserve_window(window);

        give_away_focus(
            entity,
            &windows,
            active_display.active_strip(),
            &active_display.bounds(),
            &mut global_state,
            &mut commands,
        );
        focus_history.forget(entity);

        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_despawn();
        }

        // The window entity will be removed from the layout strip in the On<Remove> trigger.
    }
}

/// Drops a window's cached title when its app reports the title changed.
///
/// Must run before the broadcast handler reads titles in `PostUpdate`, so a
/// subscriber sees the new title in the same frame it changed.
pub(super) fn invalidate_window_title(mut messages: MessageReader<Event>, windows: Windows) {
    for event in messages.read() {
        let Event::WindowTitleChanged { window_id } = event else {
            continue;
        };
        if let Some((window, _)) = windows.find(*window_id) {
            window.invalidate_title();
        }
    }
}

/// Moves the focus away to a neighbour window.
fn give_away_focus(
    entity: Entity,
    windows: &Windows,
    active_strip: &LayoutStrip,
    viewport: &IRect,
    config: &mut GlobalState,
    commands: &mut Commands,
) {
    if active_strip.is_tabbed_display(entity)
        && let Some(sibling) = active_strip.tab_display_sibling(entity)
    {
        // Closing/losing focus on the active tab of a blink-tabbed-display
        // stack must focus the next tab, not fall through to the
        // nearest-column search below — that search returns one
        // representative entity per column, and this column's own entry
        // was `entity` itself, so it would otherwise jump to an unrelated
        // neighbouring column.
        config.set_ffm_flag(None);
        commands.focus_entity(sibling, true);
        return;
    }

    if active_strip.tabbed(entity) {
        // Do not give away focus for tabbed windows.
        // Remaining tab gets the focus.
        return;
    }
    // Closing a window in the background leaves focus where it is.
    if windows
        .focused()
        .is_some_and(|(_, focused)| focused != entity)
    {
        return;
    }

    // The window above it in its stack, else the next column the way the
    // last move along the strip went, else the one the other way. Only a
    // window outside the columns (the pin, or one from another strip) falls
    // through to the nearest-to-centre search below.
    if let Some(previous) = previous_window(active_strip, entity, config.strip_heading())
        && windows.get(previous).is_some()
    {
        config.set_ffm_flag(None);
        commands.focus_entity(previous, true);
        return;
    }

    let display_center = viewport.center().x;
    let closest = active_strip
        .all_columns()
        .into_iter()
        .filter(|&candidate| candidate != entity)
        .filter_map(|candidate| {
            let center = windows.moving_frame(candidate)?.center().x;
            let distance = (center - display_center).abs();
            Some((candidate, distance))
        })
        .min_by_key(|(_, dist)| *dist)
        .map(|(e, _)| e)
        .or_else(|| {
            // Fallback when no candidate has a usable frame: pick any other
            // column in the strip. Without this, losing focus on the only
            // geometrically-known window would leave FocusedMarker unset and
            // silently break keybindings.
            active_strip
                .all_columns()
                .into_iter()
                .find(|&candidate| candidate != entity)
        });

    if let Some(neighbour) = closest
        && windows.get(neighbour).is_some()
    {
        config.set_ffm_flag(None);
        // Use focus_entity instead of triggering Event::WindowFocused: the
        // OS has usually handed focus to a different app after the current
        // window closed/hid, so window_focused_trigger's frontmost/focused
        // guards would reject a fabricated event. focus_entity calls the
        // AX API to raise the neighbour and inserts FocusedMarker directly.
        commands.focus_entity(neighbour, true);
    }
}

/// The window focus should go to when `entity` goes away: the one above it
/// in its stack (or below, if it was on top), else the next column the way
/// `heading` points, else the one the other way. `None` if `entity` owns no
/// column in `strip` or is alone there.
fn previous_window(
    strip: &LayoutStrip,
    entity: Entity,
    heading: crate::ecs::focus::StripHeading,
) -> Option<Entity> {
    let index = strip.index_of(entity).ok()?;
    let column = strip.columns().nth(index)?;
    if let Column::Stack(stack) = column
        && let Some(pos) = column.position_of(entity)
    {
        let sibling = pos
            .checked_sub(1)
            .and_then(|above| stack.get(above))
            .or_else(|| stack.get(pos + 1))
            .and_then(StackItem::top);
        if sibling.is_some() {
            return sibling;
        }
    }
    let (ahead, behind) = match heading {
        crate::ecs::focus::StripHeading::West => {
            (strip.left_neighbour(entity), strip.right_neighbour(entity))
        }
        crate::ecs::focus::StripHeading::East => {
            (strip.right_neighbour(entity), strip.left_neighbour(entity))
        }
    };
    ahead.or(behind).filter(|&neighbour| neighbour != entity)
}

/// Handles the event when a new window is created. It adds the window to the manager and sets focus.
///
/// # Arguments
///
/// * `trigger` - The Bevy event trigger containing the new windows.
/// * `windows` - A query for all windows.
/// * `apps` - A query for all applications.
/// * `active_display` - A query for the active display.
/// * `main_cid` - The main connection ID resource.
/// * `commands` - Bevy commands to manage components and trigger events.
#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn spawn_window_trigger(
    mut trigger: On<SpawnWindowTrigger>,
    windows: Query<&Window>,
    mut apps: Query<(Entity, &mut Application)>,
    active_display: ActiveDisplay,
    initializing: Option<Res<Initializing>>,
    restore: Option<Res<crate::ecs::restore::SessionRestore>>,
    mut commands: Commands,
) {
    let new_windows = &mut trigger.event_mut().0;

    while let Some(mut window) = new_windows.pop() {
        let window_id = window.id();

        if windows.iter().any(|window| window.id() == window_id) {
            continue;
        }

        let Ok(pid) = window.pid() else {
            trace!("Unable to get window pid for {window_id}");
            continue;
        };
        let Some((app_entity, mut app)) = apps.iter_mut().find(|(_, app)| app.pid() == pid) else {
            trace!("unable to find application with pid {pid}.");
            continue;
        };

        if tracing::enabled!(Level::DEBUG) {
            let title = window.title().unwrap_or_default();
            let role = window.role().unwrap_or_default();
            let subrole = window.subrole().unwrap_or_default();
            let element = window
                .element()
                .map(|element| format!("{element}"))
                .unwrap_or_default();
            debug!(
                "created {window_id} title: {title} role: {role} subrole: {subrole} element: {element}",
            );
        }

        if app.observe_window(&window).is_err() {
            warn!("Error observing window {window_id}.");
        }

        // update_frame expands the OS rect by the per-window padding, so calling it *after*
        // set_padding produces the correct logical frame for the ECS components below.
        let Ok(frame) = window.update_frame().inspect_err(|err| error!("{err}")) else {
            continue;
        };
        let position = Position(frame.min);
        let bounds = Bounds(frame.size());
        let width_ratio =
            WidthRatio(f64::from(frame.width()) / f64::from(active_display.bounds().width()));
        let layout_position = LayoutPosition::default();

        let title = window.title().unwrap_or_default();
        let role = window.role().ok();
        let subrole = window.subrole().ok();
        let app_name = app.name().to_string();
        let bundle_id = app.bundle_id().unwrap_or_default().clone();
        let window_frame = crate::types::state::Frame {
            x: frame.min.x,
            y: frame.min.y,
            width: frame.width(),
            height: frame.height(),
        };

        // Insert the window into the internal Bevy state.
        // This insertion triggers window attributes observer.
        commands.spawn((
            position,
            bounds,
            width_ratio,
            window,
            layout_position,
            ChildOf(app_entity),
        ));

        commands.trigger(SendMessageTrigger(Event::WindowSpawned {
            window_id,
            pid,
            app_name,
            bundle_id,
            title,
            role,
            subrole,
            frame: window_frame,
            floating: false,
            managed: true,
        }));
    }

    if initializing.is_none() && restore.is_some() {
        commands.trigger(RestoreWindowState);
    }
}

pub(super) fn apply_window_defaults(
    mut windows: WindowDefaultsQueries,
    apps: Query<(Entity, &Application)>,
    active_display: ActiveDisplay,
    config: Res<Config>,
    initializing: Option<Res<Initializing>>,
) {
    let focused_ratio = windows.p1().single().ok().map(|ratio| ratio.0);
    for (ref mut window, mut position, mut bounds, mut width_ratio, child) in windows.p0() {
        let Ok((_, app)) = apps.get(child.parent()) else {
            continue;
        };

        let properties = WindowProperties::new(app, window, &config);
        debug!("Applying window defaults for '{}'", window.id());

        let initializing = initializing.is_some();

        // Do not add padding to floating windows.
        if properties.floating() {
            // Skip grid_ratios during init: we don't know this window's display.
            if !initializing && let Some((rx, ry, rw, rh)) = properties.grid_ratios() {
                let bounds = active_display.actual_bounds(&config);
                let x = bounds.min.x + round_px(f64::from(bounds.width()) * rx);
                let y = bounds.min.y + round_px(f64::from(bounds.height()) * ry);
                let w = round_px(f64::from(bounds.width()) * rw);
                let h = round_px(f64::from(bounds.height()) * rh);
                window.reposition(Origin::new(x, y));
                window.resize(Size::new(w, h));
            }
            continue;
        }
        apply_rule_padding(window, &properties);
        let display_width = f64::from(active_display.bounds().width());
        if let Ok(frame) = window.update_frame() {
            position.0 = frame.min;
            bounds.bypass_change_detection().0 = frame.size();
            width_ratio.0 = f64::from(frame.width()) / display_width;
        }

        // Apply configured width AFTER update_frame so it isn't overwritten.
        // WidthRatio and commit_window_size use the display's raw bounds.
        // Safe during init: this only resizes, it doesn't reposition, so a
        // window on an inactive display stays put.
        if let Some(width) = properties.width_ratio(focused_ratio) {
            let new_width = round_px(display_width * width);
            let height = window.frame().height();
            window.resize(Size::new(new_width, height));
            // Re-read the actual OS size: the app may enforce a minimum width
            // that differs from our request.
            if let Ok(frame) = window.update_frame().inspect_err(|err| error!("{err}")) {
                position.0 = frame.min;
                bounds.bypass_change_detection().0 = frame.size();
                width_ratio.0 = f64::from(frame.width()) / display_width;
            }
        }
    }
}

/// Gives a tiled window the padding its window rules ask for. Floating windows
/// get none.
fn apply_rule_padding(window: &mut Window, properties: &WindowProperties) {
    let vpadding = properties.vertical_padding();
    let hpadding = properties.horizontal_padding();
    window.set_padding(WindowPadding::Vertical(vpadding.clamp(0, 50)));
    window.set_padding(WindowPadding::Horizontal(hpadding.clamp(0, 50)));
}

/// How long after a mouse-up a [`FloatRuleRecheck`] keeps asking the rule
/// again: the app has to see the release and re-enable its button first.
const FLOAT_RULE_SETTLE: Duration = Duration::from_secs(2);
/// How long a window floated over a disabled full-screen button is watched.
/// Long enough to outlast a tab drag.
const FLOAT_RULE_WATCH: Duration = Duration::from_secs(60);

/// Tiles a window that a rule floated on spawn only because its full-screen
/// button read as disabled, once that no longer holds.
///
/// Chromium apps (Edge, Chrome, ...) disable the button on a window torn off a
/// tab strip while the tab is still being dragged, so a `fullscreenable =
/// false` rule floated every such window for good. After each mouse-up the
/// rule is asked again for a short while; if it no longer floats the window,
/// the window joins the strip where it was dropped.
pub(super) fn recheck_float_rules(
    mut messages: MessageReader<InputEvent>,
    rechecks: Populated<(Entity, &mut FloatRuleRecheck)>,
    windows: Query<(&Window, &ChildOf, Option<&Unmanaged>)>,
    apps: Query<&Application>,
    config: Res<Config>,
    clock: Res<Time>,
    mut commands: Commands,
) {
    let released = messages
        .read()
        .any(|InputEvent(event)| matches!(event, Event::MouseUp { .. }));
    let now = clock.elapsed();

    for (recheck_entity, mut recheck) in rechecks {
        let window_entity = recheck.window;
        let done = |commands: &mut Commands| {
            if let Ok(mut entity_commands) = commands.get_entity(recheck_entity) {
                entity_commands.try_despawn();
            }
        };
        let Ok((window, child, unmanaged)) = windows.get(window_entity) else {
            done(&mut commands);
            continue;
        };
        // Gone from floating some other way: tiled by hand, or minimized.
        if !matches!(unmanaged, Some(Unmanaged::Floating)) {
            done(&mut commands);
            continue;
        }

        if released {
            recheck.settle_until = Some(now + FLOAT_RULE_SETTLE);
        }
        let Some(until) = recheck.settle_until else {
            continue;
        };
        if now > until {
            recheck.settle_until = None;
            continue;
        }

        let Ok(app) = apps.get(child.parent()) else {
            continue;
        };
        if WindowProperties::new(app, window, &config).floating() {
            continue;
        }

        debug!(
            "window {} no longer matches a floating rule, tiling it",
            window.id()
        );
        // `pad_managed_window` gives it the padding it spawned without.
        if let Ok(mut entity_commands) = commands.get_entity(window_entity) {
            entity_commands.try_remove::<Unmanaged>();
        }
        done(&mut commands);
    }
}

/// Tiled windows that just gained focus and were not tiled by hand.
type NewlyFocusedTiled<'w, 's> = Populated<
    'w,
    's,
    (Entity, &'static Window, &'static ChildOf),
    (
        Added<FocusedMarker>,
        Without<Unmanaged>,
        Without<TiledByHand>,
    ),
>;

/// Floats a tiled window that a rule floats, when it gains focus.
///
/// Rules are otherwise asked only when a window spawns, and some windows slip
/// past that: an app may finish building a window (e.g. disable its
/// full-screen button) after macOS first reports it, and settings windows are
/// often only hidden on close, so reopening one is not a new window. Focus is
/// the next moment a user sees such a window, so the rules are asked again
/// then. A window tiled by hand ([`TiledByHand`]) is left alone.
pub(super) fn float_focused_by_rule(
    focused: NewlyFocusedTiled,
    workspaces: Query<&LayoutStrip>,
    apps: Query<&Application>,
    config: Res<Config>,
    mut commands: Commands,
) {
    for (entity, window, child) in focused {
        if workspaces.iter().any(|strip| strip.tabbed(entity)) {
            continue;
        }
        let Ok(app) = apps.get(child.parent()) else {
            continue;
        };
        if !WindowProperties::new(app, window, &config).floating() {
            continue;
        }
        debug!(
            "window {} now matches a floating rule, floating it",
            window.id()
        );
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            mark_floating(window, &mut entity_commands);
        }
        watch_float_rule(window, entity, &mut commands);
    }
}

/// Gives a window going from floating back to tiled the padding its rules ask
/// for. A window that spawned floating never got any in
/// [`apply_window_defaults`], so without this a window tiled by hand, or by
/// [`recheck_float_rules`], sits flush against its neighbours.
pub(super) fn pad_managed_window(
    trigger: On<Remove, Unmanaged>,
    mut windows: Query<(&mut Window, &mut Position, &mut Bounds, &ChildOf)>,
    apps: Query<&Application>,
    config: Res<Config>,
    initializing: Option<Res<Initializing>>,
) {
    if initializing.is_some() {
        return;
    }
    let Ok((mut window, mut position, mut bounds, child)) = windows.get_mut(trigger.event().entity)
    else {
        return;
    };
    let Ok(app) = apps.get(child.parent()) else {
        return;
    };
    let properties = WindowProperties::new(app, &window, &config);
    let vpadding = properties.vertical_padding().clamp(0, 50);
    let hpadding = properties.horizontal_padding().clamp(0, 50);
    // Back from minimized or hidden it was tiled before, and already padded.
    if window.vertical_padding() == vpadding && window.horizontal_padding() == hpadding {
        return;
    }
    apply_rule_padding(&mut window, &properties);
    // Also fails when the window is being destroyed, which is fine.
    if let Ok(frame) = window.update_frame() {
        position.0 = frame.min;
        bounds.0 = frame.size();
    }
}

/// A disabled full-screen button may only mean a tab is still being dragged
/// out of this window: ask the floating rule again after the drop.
fn watch_float_rule(window: &Window, entity: Entity, commands: &mut Commands) {
    if !matches!(window.fullscreenable(), Ok(false)) {
        return;
    }
    let timeout = Timeout::new(FLOAT_RULE_WATCH, None, commands);
    commands.spawn((
        FloatRuleRecheck {
            window: entity,
            settle_until: None,
        },
        timeout,
    ));
}

/// Takes a window a float rule matches out of the tiling. One already in the
/// Dock is minimized, not a float on screen; it floats again once it comes
/// back.
fn mark_floating(window: &Window, entity_commands: &mut EntityCommands) {
    if window.is_minimized() {
        entity_commands.try_insert((Unmanaged::Minimized, MinimizedFromFloating));
    } else {
        entity_commands.try_insert(Unmanaged::Floating);
    }
}

#[instrument(level = Level::DEBUG, skip_all)]
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_window_positions(
    added: Populated<Entity, Added<Window>>,
    mut workspaces: Query<(Entity, &mut LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    apps: Query<&Application>,
    initializing: Option<Res<Initializing>>,
    restore: Option<Res<crate::ecs::restore::SessionRestore>>,
    restoration: Option<Res<BlinkState>>,
    mut recollection: crate::ecs::memory::Recollection,
    mut replacements: crate::ecs::replacement::Replacements,
    mut ctx: WindowCtx,
) {
    for entity in added {
        if workspaces.iter().any(|(_, strip, _)| strip.tabbed(entity)) {
            debug!("Ignoring tabbed {entity} attributes.");
            continue;
        }

        let Some((window, _, parent)) = ctx
            .windows
            .get(entity)
            .and_then(|window| ctx.windows.find_parent(window.id()))
        else {
            continue;
        };
        let Ok(app) = apps.get(parent) else {
            continue;
        };

        if crate::ecs::restore::matches_startup_restore_state(
            window,
            app,
            restore.as_deref(),
            restoration.as_deref(),
            &ctx.config,
        ) {
            continue;
        }

        let properties = WindowProperties::new(app, window, &ctx.config);

        if properties.floating() {
            if let Some((strip_entity, mut strip, _)) = workspaces
                .iter_mut()
                .find(|(_, strip, _)| strip.contains(entity))
            {
                ctx.commands
                    .entity(entity)
                    .insert(super::workspace::WorkspaceAnchor(strip_entity));
                strip.remove(entity);
            }
            if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
                // Avoid managing window if it's floating.
                mark_floating(window, &mut entity_commands);
            }
            if initializing.is_none() {
                watch_float_rule(window, entity, &mut ctx.commands);
            }
            continue;
        }

        // During startup, the window is already inserted into some strip by finish_setup.
        let allready_inserted = workspaces
            .iter()
            .any(|(_, strip, _)| strip.contains(entity));
        // A window replacing one its app just closed takes that column back.
        let replaced = (initializing.is_none() && !allready_inserted && restore.is_none())
            .then(|| replacements.take_back(entity, window, &mut workspaces, &mut ctx.commands))
            .flatten();
        // A window sent back to the workspace it lived on before its app
        // relaunched opens there, out of sight, and leaves focus alone; so
        // does one replacing a window of a workspace not on screen.
        let mut sent_away = replaced == Some(false);
        if initializing.is_none()
            && !allready_inserted
            && replaced.is_none()
            && let Some(mut strip) = workspaces
                .iter_mut()
                .find_map(|(_, strip, active)| active.then_some(strip))
        {
            let recalled = if restore.is_none() {
                recollection.place(entity, window, &strip, &mut ctx.commands)
            } else {
                crate::ecs::memory::Recalled::Nothing
            };
            sent_away = matches!(recalled, crate::ecs::memory::Recalled::SentAway);
            // Attempt inserting the window at a pre-defined position.
            let insert_at = properties.insertion().or(match recalled {
                crate::ecs::memory::Recalled::Here(column) => Some(column),
                _ => None,
            });
            let insert_at = insert_at.map_or_else(
                || {
                    // Otherwise attempt inserting it after the current focus.
                    let focused_window = ctx.windows.focused();
                    // Insert to the right of the currently focused window
                    focused_window
                        .and_then(|(_, entity)| strip.index_of(entity).ok())
                        .and_then(|insert_at| {
                            (insert_at + 1 < strip.len()).then_some(insert_at + 1)
                        })
                },
                Some,
            );

            debug!("New window {entity} adding at {}", *strip);
            match insert_at {
                Some(after) => {
                    debug!("New window inserted at {after}");
                    strip.insert_at(after, entity);
                }
                None => strip.append(entity),
            }
            // A new window fills, unless a window rule gives it a width.
            if ctx.config.auto_fill_width()
                && let Ok(mut entity_commands) = ctx.commands.get_entity(entity)
            {
                entity_commands.try_insert(if properties.width_ratio(None).is_some() {
                    WidthIntent::Manual
                } else {
                    WidthIntent::Fill
                });
            }
        }

        // During init, skip per-window reshuffles. finish_setup does a single
        // reshuffle after all windows are added.
        if initializing.is_none() && !sent_away {
            focus_new_window(entity, window.id(), properties.dont_focus(), &mut ctx);
        }
    }
}

/// Focuses a newly placed window, unless its rules say to keep focus where
/// it is.
fn focus_new_window(entity: Entity, window_id: WinID, dont_focus: bool, ctx: &mut WindowCtx) {
    if dont_focus {
        if let Some((focus, prev)) = ctx.windows.focused() {
            debug!(
                "Not focusing new window {entity}, keeping focus on '{}'",
                focus.title().unwrap_or_default()
            );
            ctx.commands.focus_entity(prev, true);
        }
    } else {
        debug!("Synthesizing WindowFocused for newly spawned window {entity}");
        ctx.commands
            .trigger(SendMessageTrigger(Event::WindowFocused { window_id }));
    }
}

/// Splits a config watcher event into the paths that need a reload and the
/// paths that are gone for good and should no longer be watched.
fn classify_config_event(event: &notify::Event) -> (Vec<&std::path::Path>, Vec<&std::path::Path>) {
    let (present, missing): (Vec<_>, Vec<_>) = event
        .paths
        .iter()
        .map(std::path::PathBuf::as_path)
        .partition(|path| path.exists());
    match &event.kind {
        EventKind::Modify(
            // When using the RecommendedWatcher, the event triggers on file data.
            // When using PollWatcher, it triggers on modification time.
            ModifyKind::Metadata(MetadataKind::WriteTime)
            | ModifyKind::Data(DataChange::Content)
            // Saving by writing a new file and renaming it over the old one can
            // reach us as nothing more than a rename or create for the path,
            // with no content flag, so those count as changes too.
            | ModifyKind::Name(_),
        )
        | EventKind::Create(_) => (present, Vec::new()),
        // Such a replace removes the old file but leaves the path in place:
        // reload what is still there, stop watching only what is really gone.
        EventKind::Remove(_) => (present, missing),
        _ => (Vec::new(), Vec::new()),
    }
}

pub(super) fn refresh_configuration_trigger(
    mut messages: MessageReader<Event>,
    window_manager: Res<WindowManager>,
    mut config: ResMut<Config>,
    mut watcher: Option<NonSendMut<Box<dyn Watcher>>>,
    windows: Windows,
    mut displays: Query<&mut Display>,
    applications: Query<&Application>,
) {
    // One save can arrive as several events; reload each file once.
    let mut changed: Vec<std::path::PathBuf> = Vec::new();
    for event in messages.read() {
        let Event::ConfigRefresh(event) = event else {
            continue;
        };

        let Some(ref mut watcher) = watcher else {
            continue;
        };

        let (reload, gone) = classify_config_event(event);
        for path in gone {
            _ = watcher.unwatch(path).inspect_err(|err| {
                error!("unwatching the config '{}': {err}", path.display());
            });
        }
        for path in reload {
            if !changed.iter().any(|known| known == path) {
                changed.push(path.to_path_buf());
            }
        }
    }

    // An init.lua disables the TOML path entirely, so there is nothing here
    // to reload — see `CONFIGURATION_FILE`.
    if changed.is_empty() || crate::config::CONFIGURATION_FILE.is_none() {
        return;
    }
    let Some(ref mut watcher) = watcher else {
        return;
    };

    for path in &changed {
        // The Lua init script shares this watcher and `ConfigRefresh` event;
        // it is reloaded separately by `lua_reload_system`. Skip it here so
        // we never try to TOML-parse a Lua file.
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lua"))
        {
            continue;
        }
        if let Some(symlink) = symlink_target(path) {
            debug!(
                "symlink '{}' changed, replacing the watcher.",
                symlink.display()
            );
            if let Some(new_watcher) = crate::ecs::rewatch_configs(&window_manager, path.as_path())
            {
                **watcher = new_watcher;
            }
        }
        info!("Reloading configuration file; {}", path.display());
        _ = config.reload_config(path.as_path()).inspect_err(|err| {
            error!("loading config '{}': {err}", path.display());
        });
    }

    apply_config_side_effects(&config, &mut displays, &windows, &applications);
}

pub(super) fn window_removal_trigger(
    trigger: On<Remove, Window>,
    mut workspaces: Query<(Entity, &mut LayoutStrip)>,
    windows: Query<(&Position, &Bounds, &ChildOf), With<Window>>,
    apps: Query<&Application>,
    closed: Option<ResMut<crate::ecs::replacement::ClosedSlots>>,
    time: Res<Time>,
) {
    let entity = trigger.event().entity;

    if let Some((strip_entity, mut strip)) = workspaces
        .iter_mut()
        .find(|(_, strip)| strip.contains(entity))
    {
        debug!(
            "Removing despawned entity {entity} from strip {}",
            strip.id()
        );
        // A window alone in its column leaves the column for a replacement
        // its app may open in the same spot straight away.
        let lone = strip
            .index_of(entity)
            .ok()
            .filter(|&column| matches!(strip.get(column), Ok(Column::Single(_))));
        if let Some(column) = lone
            && !strip.is_pinned(entity)
            && let Some(mut closed) = closed
            && let Ok((Position(origin), Bounds(size), child_of)) = windows.get(entity)
            && let Ok(app) = apps.get(child_of.parent())
        {
            let pid = app.pid();
            closed.remember(crate::ecs::replacement::ClosedSlot {
                pid,
                frame: IRect::from_corners(*origin, *origin + *size),
                strip: strip_entity,
                column,
                closed_at: time.elapsed(),
            });
        }
        strip.remove(entity);
    }
}

pub(super) fn send_message_trigger(
    trigger: On<SendMessageTrigger>,
    mut messages: MessageWriter<Event>,
) {
    let event = &trigger.event().0;
    messages.write(event.clone());
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
pub(super) fn cleanup_timeout_trigger(
    trigger: On<Remove, Timeout>,
    all_timeouts: Query<&Timeout>,
    mut commands: Commands,
) {
    if let Ok(timeout) = all_timeouts.get(trigger.entity)
        && let Some(system_id) = timeout.system_id
    {
        commands.unregister_system(system_id);
    }
}

pub(super) fn window_resize_verifier(
    mut removed: RemovedComponents<ResizeMarker>,
    mut windows: Query<(&mut Window, &Position, &mut Bounds)>,
    layout_strips: Query<&LayoutStrip>,
    clamped: Query<&crate::ecs::autofill::ClampedWidth>,
    mut commands: Commands,
) {
    use std::cmp::Ordering;
    for entity in removed.read() {
        let Ok((mut window, _, mut bounds)) = windows.get_mut(entity) else {
            continue;
        };
        let Ok(frame) = window.update_frame() else {
            continue;
        };

        let actual_size = frame.size();
        let expected_size = bounds.0;

        // note: macOS loves to make window sizes to even numbers, so we treat actual+1 as equal.
        let width_ord = fuzzy_equal(actual_size.x, expected_size.x);
        let height_ord = fuzzy_equal(actual_size.y, expected_size.y);

        if width_ord == Ordering::Equal
            && clamped
                .get(entity)
                .is_ok_and(|clamp| actual_size.x < clamp.0 - crate::ecs::autofill::TOLERANCE)
        {
            // It went narrower than it would before: that minimum is moot.
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<crate::ecs::autofill::ClampedWidth>();
            }
        }
        if width_ord == Ordering::Equal && height_ord == Ordering::Equal {
            continue;
        }
        debug!(
            "window '{}'({}) did not fully resized to {}, was {} instead",
            window.title().unwrap_or_default(),
            window.id(),
            expected_size,
            actual_size,
        );
        bounds.0 = actual_size;

        // we may hitting minimum width constraint on this window or this window isn't resizable.
        // if this window is a part of a column, other windows in the column might have resized(shrunk) successfully,
        // which leaves an empty space next to those windows.
        // try to expand those windows to fill the empty space. (it's free real estate after all)
        //
        // note that those windows might have max window constraints or isn't resiable.
        // so we need to ignore cases where windows are failing to expand to the target.
        if width_ord == Ordering::Less {
            // Wider than asked: as narrow as it goes.
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_insert(crate::ecs::autofill::ClampedWidth(actual_size.x));
            }
            let Some(column) = layout_strips.iter().find_map(|strip| {
                strip
                    .index_of(entity)
                    .ok()
                    .and_then(|idx| strip.get(idx).ok())
            }) else {
                continue;
            };

            let get_window_frame = |entity| {
                windows
                    .get(entity)
                    .map(|(_, position, bounds)| {
                        IRect::from_corners(position.0, position.0 + bounds.0)
                    })
                    .ok()
            };

            let Some(column_width) = column.width(&get_window_frame) else {
                continue;
            };

            column
                .window_iter()
                .filter(|e| *e != entity)
                .for_each(|entity| {
                    // Wider, but as tall as it was: a stack's windows each
                    // have their own height.
                    if let Some(frame) = get_window_frame(entity)
                        && frame.width() < column_width
                    {
                        commands.resize_entity(entity, Size::new(column_width, frame.height()));
                    }
                });
        }
    }
}

fn fuzzy_equal<N>(actual_size: N, expected_size: N) -> Ordering
where
    N: std::ops::Sub<Output = N> + Ord + From<i8>,
{
    let diff = expected_size - actual_size;

    if diff < N::from(-1) {
        Ordering::Less
    } else if diff > N::from(1) {
        Ordering::Greater
    } else {
        Ordering::Equal
    }
}

#[cfg(test)]
mod config_event_tests {
    use super::classify_config_event;
    use notify::event::{AccessKind, CreateKind, DataChange, ModifyKind, RemoveKind, RenameMode};
    use notify::{Event, EventKind};
    use std::path::{Path, PathBuf};

    fn temp_config(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "blink-config-event-{name}-{}.toml",
            std::process::id()
        ));
        std::fs::write(&path, "[options]\n").unwrap();
        path
    }

    fn event(kind: EventKind, path: &Path) -> Event {
        Event::new(kind).add_path(path.to_path_buf())
    }

    #[test]
    fn content_and_replace_saves_reload() {
        let path = temp_config("reload");
        for kind in [
            EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            // An atomic save can report only these, with no content flag.
            EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
            EventKind::Create(CreateKind::File),
            EventKind::Remove(RemoveKind::File),
        ] {
            let event = event(kind, &path);
            let (reload, gone) = classify_config_event(&event);
            assert_eq!(reload, vec![path.as_path()], "{kind:?} should reload");
            assert_eq!(gone, Vec::<&Path>::new(), "{kind:?} must keep watching");
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_deleted_config_stops_being_watched() {
        let path = temp_config("deleted");
        std::fs::remove_file(&path).unwrap();
        let event = event(EventKind::Remove(RemoveKind::File), &path);
        let (reload, gone) = classify_config_event(&event);
        assert_eq!(reload, Vec::<&Path>::new());
        assert_eq!(gone, vec![path.as_path()]);
    }

    #[test]
    fn reads_are_ignored() {
        let path = temp_config("access");
        let event = event(EventKind::Access(AccessKind::Any), &path);
        assert_eq!(classify_config_event(&event), (Vec::new(), Vec::new()));
        std::fs::remove_file(&path).unwrap();
    }
}

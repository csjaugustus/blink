use std::time::Duration;

use bevy::app::{PostUpdate, PreUpdate};
use bevy::ecs::entity::{Entity, EntityHashSet};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::message::{MessageReader, MessageWriter};
use bevy::ecs::query::{Has, Or, With, Without};
use bevy::ecs::schedule::IntoScheduleConfigs as _;
use bevy::ecs::schedule::common_conditions::{on_message, resource_changed};
use bevy::ecs::system::{Commands, Query, Res, ResMut, Single, SystemParam};
use bevy::math::IRect;
use tracing::{Level, instrument};
use tracing::{debug, error, info};

mod query;

use crate::config::Config;
use crate::config::snippet::{RuleSubject, SnippetDialect, window_rule_snippet};
use crate::ecs::autofill::{TOLERANCE, WidthIntent, fill_width};
use crate::ecs::columns::ColumnChoices;
use crate::ecs::columns::column_widths;
use crate::ecs::display::FloatingLayer;
use crate::ecs::focus::{FocusHistory, PageHapticRequest};
use crate::ecs::layout::{
    Column, LayoutStrip, MIN_WINDOW_HEIGHT, StackItem, clamp_origin_to_viewport, strip_signature,
};
use crate::ecs::params::{ActiveDisplay, ActiveDisplayMut, Windows};
use crate::ecs::scroll::{PageFocusRequest, PageGestureState, PageInFlight};
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, Bounds, DockPosition, FocusedMarker,
    FullWidthMarker, ManualStripOffset, NativeFullscreenMarker, PinnedWidth, Position, RaiseWindow,
    RepositionMarker, SelectedVirtualMarker, SendMessageTrigger, SpawnCommandsExt, TiledByHand,
    Timeout, Unmanaged,
};
use crate::events::Event;
use crate::manager::{Application, Display, Origin, Size, Window, WindowManager, origin_from};
use crate::platform::{WinID, WorkspaceId};
use crate::util::round_px;

pub use crate::types::commands::{
    Command, Direction, MouseMove, MoveFocus, Operation, ResizeDirection,
};

/// The strips that are selected on their display but not the one on screen —
/// the parked virtual workspaces a window can be handed off to.
type OffscreenStrips<'w, 's> = Query<
    'w,
    's,
    (&'static mut LayoutStrip, &'static ChildOf),
    (With<SelectedVirtualMarker>, Without<ActiveWorkspaceMarker>),
>;

/// Every strip alongside the two flags that say where it sits: whether it is the
/// one currently on screen, and whether it is its display's selected virtual
/// workspace.
type StripsWithVisibility<'w, 's> = Query<
    'w,
    's,
    (
        &'static ChildOf,
        &'static LayoutStrip,
        Entity,
        Has<ActiveWorkspaceMarker>,
        Has<SelectedVirtualMarker>,
    ),
>;

#[derive(SystemParam)]
struct PagingFocusParams<'w, 's> {
    page_requests: MessageReader<'w, 's, PageFocusRequest>,
    page_state: ResMut<'w, PageGestureState>,
    config: Res<'w, Config>,
    strip_positions:
        Query<'w, 's, (&'static Position, Option<&'static RepositionMarker>), With<LayoutStrip>>,
    haptics: MessageWriter<'w, PageHapticRequest>,
}

pub fn register_commands(app: &mut bevy::app::App) {
    app.init_resource::<crate::menubar::MenuBarVisibility>()
        .init_resource::<crate::minimap::MinimapState>()
        .init_resource::<crate::ecs::columns::ColumnChoices>()
        .init_resource::<crate::ecs::memory::WindowMemory>()
        .init_resource::<crate::ecs::journal::AnomalyTracker>()
        .init_resource::<crate::ecs::replacement::ClosedSlots>()
        .add_systems(
            PreUpdate,
            (
                crate::menubar::menu_bar_command_handler,
                crate::minimap::strip_show_handler,
            )
                .in_set(crate::ecs::PreUpdateSet::Dispatch)
                .run_if(on_message::<Event>),
        )
        .add_systems(
            PostUpdate,
            (
                crate::menubar::save_menu_bar_preference
                    .run_if(resource_changed::<crate::menubar::MenuBarVisibility>),
                crate::ecs::columns::save_column_choices
                    .run_if(resource_changed::<crate::ecs::columns::ColumnChoices>),
            )
                .in_set(crate::ecs::PostUpdateSet::Bookkeeping),
        );
    // Registered here (not with the Lua systems) so it's exercised by the mock
    // harness without a running interpreter.
    #[cfg(feature = "lua")]
    app.add_systems(
        PreUpdate,
        crate::ecs::layout_ops::apply_layout_ops.in_set(crate::ecs::PreUpdateSet::Dispatch),
    );

    query::register_query_commands(app);
    // Empty store so the mock harness and saveless runs still have one to
    // answer from; the real app overwrites it from disk.
    app.init_resource::<crate::ecs::script_state::ScriptStateStore>();
    app.add_systems(
        PreUpdate,
        crate::ecs::script_state::script_state_handler.in_set(crate::ecs::PreUpdateSet::Dispatch),
    );
    app.add_systems(
        PreUpdate,
        (
            command_quit_handler,
            command_restart_handler,
            print_internal_state_handler,
            mouse_to_next_display,
            resize_window,
            resize_window_vertical,
            command_center_window,
            full_width_window,
            to_next_display,
            equalize_column,
            (balance_strip, strip_columns_and_widths),
            manage_window,
            stack_windows_handler,
            command_move_focus,
            command_focus_unmanaged,
            command_focus_managed,
            command_raise_floating,
            command_toggle_floating_layer,
            command_swap_focus,
            snap_window,
        )
            .in_set(crate::ecs::PreUpdateSet::Dispatch),
    );
    // A separate registration because the tuple above is already at Bevy's
    // 20-system limit.
    //
    // A default dialect so the mock harness has one; the real app overwrites it
    // once it knows whether a Lua script took over the configuration.
    app.init_resource::<SnippetDialect>();
    app.add_systems(
        PreUpdate,
        (
            copy_window_rule,
            toggle_tabbed_display_handler,
            toggle_fullscreen_handler,
            pin_window,
            minimize_floats_under_strip.before(command_move_focus),
        )
            .in_set(crate::ecs::PreUpdateSet::Dispatch),
    );
}

pub fn filter_window_operations<'a, F: Fn(&Operation) -> bool>(
    messages: &'a mut MessageReader<Event>,
    filter: F,
) -> impl Iterator<Item = &'a Operation> {
    messages.read().filter_map(move |event| {
        if let Event::Command {
            command: Command::Window(op),
        } = event
            && filter(op)
        {
            Some(op)
        } else {
            None
        }
    })
}

/// Retrieves a window `Entity` in a specified direction relative to a `current_window_id` within a `LayoutStrip`.
///
/// # Arguments
///
/// * `direction` - The direction (e.g., `West`, `East`, `First`, `Last`, `North`, `South`).
/// * `current_window_id` - The `Entity` of the current window.
/// * `strip` - A reference to the `LayoutStrip` to search within.
///
/// # Returns
///
/// `Some(Entity)` with the found window's entity, otherwise `None`.
#[instrument(level = Level::DEBUG, ret)]
pub(crate) fn get_window_in_direction(
    direction: &Direction,
    entity: Entity,
    strip: &LayoutStrip,
) -> Option<Entity> {
    // The pinned window sits left of the columns: stepping east from it enters
    // the strip, and stepping west off the strip's start reaches it.
    let pin = strip.pinned();
    if strip.is_pinned(entity) {
        let column = match direction {
            Direction::East | Direction::First => strip.first(),
            Direction::Last => strip.last(),
            Direction::Nth(index) => strip.get(*index),
            _ => return None,
        };
        return column.ok().and_then(|column| column.top());
    }

    let index = strip.index_of(entity).ok()?;

    match direction {
        Direction::West => strip
            .left_neighbour(entity)
            .or_else(|| pin.filter(|_| index == 0).map(|pin| pin.entity)),
        Direction::East => strip.right_neighbour(entity),

        Direction::First => strip.first().ok().and_then(|column| column.top()),

        Direction::Last => strip.last().ok().and_then(|column| column.top()),

        Direction::Nth(index) => strip.get(*index).ok().and_then(|column| column.top()),

        Direction::North => match strip.get(index).ok()? {
            Column::Single(_) | Column::Tabs(_) | Column::Fullscren(_) => None,
            Column::Stack(stack) => stack
                .iter()
                .enumerate()
                .find(|(_, item)| item.contains(entity))
                .and_then(|(index, _)| (index > 0).then(|| stack.get(index - 1)).flatten())
                .and_then(StackItem::top),
        },

        Direction::South => match strip.get(index).ok()? {
            Column::Single(_) | Column::Tabs(_) | Column::Fullscren(_) => None,
            Column::Stack(stack) => stack
                .iter()
                .enumerate()
                .find(|(_, item)| item.contains(entity))
                .and_then(|(index, _)| {
                    (index < stack.len() - 1)
                        .then(|| stack.get(index + 1))
                        .flatten()
                })
                .and_then(StackItem::top),
        },
    }
}

/// 45° direction cone, closest by squared Euclidean distance.
/// `First` / `Last` are strip-only and return `None`.
fn pick_nearest_in_direction(
    direction: &Direction,
    focused_center: bevy::math::IVec2,
    candidates: impl IntoIterator<Item = (Entity, bevy::math::IVec2)>,
) -> Option<Entity> {
    candidates
        .into_iter()
        .filter_map(|(entity, center)| {
            let dx = center.x - focused_center.x;
            let dy = center.y - focused_center.y;
            let in_direction = match direction {
                Direction::East => dx > 0 && dy.abs() <= dx.abs(),
                Direction::West => dx < 0 && dy.abs() <= dx.abs(),
                Direction::North => dy < 0 && dx.abs() <= dy.abs(),
                Direction::South => dy > 0 && dx.abs() <= dy.abs(),
                Direction::First | Direction::Last | Direction::Nth(_) => return None,
            };
            in_direction.then_some((entity, dx * dx + dy * dy))
        })
        .min_by_key(|(_, dist_sq)| *dist_sq)
        .map(|(entity, _)| entity)
}

pub(crate) fn visible_floating_entities(
    windows: &Windows,
    window_manager: &WindowManager,
    workspace_id: WorkspaceId,
    display_bounds: IRect,
) -> Vec<Entity> {
    // The ECS-only checks first: most workspaces have no floating window on
    // screen, and then macOS need not be asked anything.
    let candidates = windows
        .iter()
        .filter_map(|(_, entity)| {
            let (window, _, Some(Unmanaged::Floating)) = windows.get_managed(entity)? else {
                return None;
            };
            let frame = windows.frame(entity)?;
            (!display_bounds.intersect(frame).is_empty()).then_some((entity, window))
        })
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return Vec::new();
    }

    let workspace_window_ids: std::collections::HashSet<_> = window_manager
        .windows_in_workspace(workspace_id)
        .ok()
        .map(|ids| ids.into_iter().collect())
        .unwrap_or_default();

    candidates
        .into_iter()
        // Asked of macOS, not of the Unmanaged marker, which a missed
        // notification can leave stale: focusing a float in the Dock
        // would bring it back up.
        .filter(|(_, window)| workspace_window_ids.contains(&window.id()) && !window.is_minimized())
        .map(|(entity, _)| entity)
        .collect()
}

fn nearest_float_in_direction(
    direction: &Direction,
    focused_entity: Entity,
    windows: &Windows,
    window_manager: &WindowManager,
    workspace_id: WorkspaceId,
    display_bounds: IRect,
) -> Option<Entity> {
    let focused_center = windows.frame(focused_entity)?.center();

    let candidates =
        visible_floating_entities(windows, window_manager, workspace_id, display_bounds)
            .into_iter()
            .filter(|entity| *entity != focused_entity)
            .filter_map(|entity| windows.frame(entity).map(|frame| (entity, frame.center())));

    pick_nearest_in_direction(direction, focused_center, candidates)
}

/// Handles the "focus" command, moving focus to a window in a specified direction.
///
/// # Arguments
///
/// * `direction` - The `Direction` to move focus (e.g., `Direction::East`).
/// * `current_window` - The `Entity` of the currently focused `Window`.
/// * `strip` - A reference to the active `LayoutStrip`.
/// * `windows` - A query for all `Window` components.
///
/// # Returns
///
/// `Some(Entity)` with the entity of the newly focused window, otherwise `None`.
fn focus_with_verification(
    entity: Entity,
    focused_entity: Option<Entity>,
    paging: Option<&mut PageGestureState>,
    commands: &mut Commands,
) {
    if focused_entity != Some(entity)
        && let Ok(mut entity_commands) = commands.get_entity(entity)
    {
        if let Some(paging) = paging {
            paging.await_focus(entity);
        }
        entity_commands.try_insert((
            crate::ecs::VerifyFocus,
            Timeout::for_component::<crate::ecs::VerifyFocus>(
                crate::ecs::focus::VERIFY_FOCUS_TIMEOUT,
            ),
        ));
    }
    commands.focus_entity(entity, true);
}

/// The windows of `home` in native fullscreen, each on a Space of its own, in
/// the order they went fullscreen: the line past the strip's right end that
/// moving right walks along. Each comes with its strip's entity.
fn fullscreen_line(
    home: Entity,
    workspaces: &Query<(&LayoutStrip, Entity, Option<&NativeFullscreenMarker>)>,
) -> Vec<(Entity, Entity)> {
    let mut line = workspaces
        .iter()
        .filter_map(|(strip, entity, fullscreen)| {
            let fullscreen = fullscreen.filter(|marker| marker.layout_strip == home)?;
            let window = strip.first().ok().and_then(|column| column.top())?;
            Some((fullscreen.order, entity, window))
        })
        .collect::<Vec<_>>();
    line.sort_by_key(|(order, ..)| *order);
    line.into_iter()
        .map(|(_, strip, window)| (strip, window))
        .collect()
}

fn active_focus_candidate(
    direction: &Direction,
    focused_entity: Entity,
    active_display: &ActiveDisplay,
    workspaces: &Query<(&LayoutStrip, Entity, Option<&NativeFullscreenMarker>)>,
) -> Option<Entity> {
    let active_strip = active_display.active_strip();
    // Enter the active strip from the appropriate side when focus is outside it.
    if !active_strip.contains(focused_entity) {
        return match direction {
            Direction::East | Direction::First => {
                active_strip.first().ok().and_then(|col| col.top())
            }
            Direction::West | Direction::Last => active_strip.last().ok().and_then(|col| col.top()),
            Direction::Nth(index) => active_strip
                .get(*index)
                .ok()
                .and_then(|column| column.top()),
            Direction::North | Direction::South => None,
        };
    }

    get_window_in_direction(direction, focused_entity, active_strip).or_else(|| {
        // At the right edge going East, enter this strip's first fullscreen
        // window.
        (matches!(direction, Direction::East)
            && active_strip.right_neighbour(focused_entity).is_none())
        .then(|| {
            fullscreen_line(active_display.active_strip_entity(), workspaces)
                .first()
                .map(|&(_, window)| window)
        })
        .flatten()
    })
}

/// Whether `direction` moves along the strip.
fn is_strip_navigation(direction: &Direction) -> bool {
    matches!(
        direction,
        Direction::West | Direction::East | Direction::First | Direction::Last
    )
}

/// The floating windows lying underneath the strip: behind, in `front_to_back`
/// order, a tiled window they overlap. A window missing from the order is not
/// on screen, so it neither covers anything nor is covered.
pub(crate) fn floats_under_strip<T: Copy>(
    front_to_back: &[WinID],
    floats: &[(T, WinID, IRect)],
    tiled: &[(WinID, IRect)],
) -> Vec<T> {
    let rank = |id: WinID| front_to_back.iter().position(|window| *window == id);
    floats
        .iter()
        .filter(|(_, id, frame)| {
            rank(*id).is_some_and(|float_rank| {
                tiled.iter().any(|(tiled_id, tiled_frame)| {
                    rank(*tiled_id).is_some_and(|rank| rank < float_rank)
                        && !frame.intersect(*tiled_frame).is_empty()
                })
            })
        })
        .map(|(item, _, _)| *item)
        .collect()
}

/// On any left or right navigation, minimizes every floating window on this
/// workspace that lies underneath the strip. Parked windows and slivers at the
/// display's edges cover nothing. A focused floating window is left to
/// [`leave_floating_for_strip`].
fn minimize_floats_under_strip(
    mut messages: MessageReader<Event>,
    mut page_requests: MessageReader<PageFocusRequest>,
    windows: Windows,
    active_display: ActiveDisplay,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
) {
    let focus_keys = filter_window_operations(
        &mut messages,
        |op| matches!(op, Operation::Focus(direction) if is_strip_navigation(direction)),
    )
    .count();
    let pages = page_requests
        .read()
        .filter(|request| is_strip_navigation(&request.direction))
        .count();
    if focus_keys + pages == 0 || active_display.fullscreen().is_some() {
        return;
    }

    let strip = active_display.active_strip();
    let display_bounds = active_display.bounds();
    let sliver_width = config.sliver_width();
    let focused = windows.focused().map(|(_, entity)| entity);
    let floats = visible_floating_entities(&windows, &window_manager, strip.id(), display_bounds)
        .into_iter()
        .filter(|entity| Some(*entity) != focused)
        .filter_map(|entity| {
            let (window, _, _) = windows.get_managed(entity)?;
            Some((entity, window.id(), windows.frame(entity)?))
        })
        .collect::<Vec<_>>();
    // No float to minimize: spare the window server's stacking order.
    if floats.is_empty() {
        return;
    }
    let Some(front_to_back) = window_manager.windows_on_screen() else {
        return;
    };
    let tiled = strip
        .all_windows()
        .into_iter()
        .filter_map(|entity| {
            let (window, _, _) = windows.get_managed(entity)?;
            let visible = display_bounds.intersect(windows.frame(entity)?);
            (visible.width() > sliver_width && visible.height() > sliver_width)
                .then(|| (window.id(), visible))
        })
        .collect::<Vec<_>>();
    for entity in floats_under_strip(&front_to_back, &floats, &tiled) {
        if let Some((window, _, _)) = windows.get_managed(entity) {
            window.minimize();
        }
    }
}

/// Left and right from a floating window go back to the strip: the floating
/// window is minimized out of the way, and focus lands on the workspace's
/// last-focused tiled window. Returns whether it did.
fn leave_floating_for_strip(
    direction: &Direction,
    focused: Entity,
    windows: &Windows,
    commands: &mut Commands,
) -> bool {
    let Some((window, _, Some(Unmanaged::Floating))) = windows.get_managed(focused) else {
        return false;
    };
    if !is_strip_navigation(direction) {
        return false;
    }
    window.minimize();
    commands.trigger(SendMessageTrigger(Event::Command {
        command: Command::Window(Operation::FocusManaged),
    }));
    true
}

fn command_move_focus(
    mut messages: MessageReader<Event>,
    windows: Windows,
    workspaces: Query<(&LayoutStrip, Entity, Option<&NativeFullscreenMarker>)>,
    active_display: ActiveDisplay,
    window_manager: Res<WindowManager>,
    mut paging: PagingFocusParams,
    mut commands: Commands,
) {
    let Some((direction, is_page)) =
        filter_window_operations(&mut messages, |op| matches!(op, Operation::Focus(_)))
            .find_map(|op| match op {
                Operation::Focus(direction) => Some((direction.clone(), false)),
                _ => None,
            })
            .or_else(|| {
                let generation = paging.page_state.generation;
                let dispatched =
                    matches!(paging.page_state.in_flight, Some(PageInFlight::Dispatched));
                paging.page_requests.read().find_map(|req| {
                    (dispatched && req.generation == generation)
                        .then(|| (req.direction.clone(), true))
                })
            })
    else {
        return;
    };
    let direction = &direction;
    if is_page {
        paging.page_state.in_flight = None;
    }

    let active_strip = active_display.active_strip();

    // On a fullscreen Space, step along the strip's fullscreen windows.
    let page_state = &mut paging.page_state;
    if step_from_fullscreen(
        direction,
        &active_display,
        &workspaces,
        &windows,
        is_page,
        page_state,
        &mut commands,
    ) {
        return;
    }

    let Some((_, focused_entity)) = windows.focused() else {
        return;
    };

    if leave_floating_for_strip(direction, focused_entity, &windows, &mut commands) {
        return;
    }

    if let Some((_, _, Some(Unmanaged::Floating))) = windows.get_managed(focused_entity)
        && !matches!(direction, Direction::Nth(_))
    {
        if let Some(entity) = nearest_float_in_direction(
            direction,
            focused_entity,
            &windows,
            &window_manager,
            active_strip.id(),
            active_display.bounds(),
        ) {
            focus_with_verification(
                entity,
                Some(focused_entity),
                is_page.then_some(&mut *paging.page_state),
                &mut commands,
            );
        }
        return;
    }

    if is_page
        && reveal_clipped_page(
            direction,
            focused_entity,
            &windows,
            &active_display,
            &mut paging,
            &mut commands,
        )
    {
        return;
    }

    let candidate = active_focus_candidate(direction, focused_entity, &active_display, &workspaces);

    if let Some(entity) = candidate {
        focus_with_verification(
            entity,
            Some(focused_entity),
            is_page.then_some(&mut *paging.page_state),
            &mut commands,
        );
        // Explicitly reshuffle so the target window is brought into view.
        // This avoids a race where focus-follows-mouse leaves skip_reshuffle
        // set, causing the WindowFocused handler to skip the reshuffle.
        commands.reshuffle_around(entity);
        return;
    }

    // Check if the movement can switch to another display.
    let Some(other_display) = active_display.other().next() else {
        return;
    };
    let change_display = match direction {
        Direction::North => active_display.bounds().min.y > other_display.bounds().min.y,
        Direction::South => active_display.bounds().min.y < other_display.bounds().min.y,
        _ => false,
    };
    debug!("moving focus to another display: {change_display}");
    if change_display {
        commands.trigger(SendMessageTrigger(Event::Command {
            command: Command::Mouse(MouseMove::ToNextDisplay),
        }));
    }
}

/// From a fullscreen window in front, focuses the next of its strip's
/// fullscreen windows East or West, or from the first going West the strip's
/// last column. Says whether it took the move: not off a fullscreen Space,
/// nor North or South.
fn step_from_fullscreen(
    direction: &Direction,
    active_display: &ActiveDisplay,
    workspaces: &Query<(&LayoutStrip, Entity, Option<&NativeFullscreenMarker>)>,
    windows: &Windows,
    is_page: bool,
    page_state: &mut PageGestureState,
    commands: &mut Commands,
) -> bool {
    let Some(fullscreen) = active_display.fullscreen() else {
        return false;
    };
    if !matches!(direction, Direction::West | Direction::East) {
        return false;
    }
    let line = fullscreen_line(fullscreen.layout_strip, workspaces);
    let here = line
        .iter()
        .position(|&(strip, _)| strip == active_display.active_strip_entity());
    let next = match direction {
        Direction::West => here.and_then(|index| index.checked_sub(1)),
        _ => here.map(|index| index + 1),
    }
    .and_then(|index| line.get(index));
    if let Some(&(_, window)) = next {
        focus_with_verification(
            window,
            windows.focused().map(|(_, entity)| entity),
            is_page.then_some(page_state),
            commands,
        );
    } else if matches!(direction, Direction::West) {
        focus_from_fullscreen(
            fullscreen, workspaces, windows, is_page, page_state, commands,
        );
    }
    true
}

fn focus_from_fullscreen(
    fullscreen: &NativeFullscreenMarker,
    workspaces: &Query<(&LayoutStrip, Entity, Option<&NativeFullscreenMarker>)>,
    windows: &Windows,
    is_page: bool,
    page_state: &mut PageGestureState,
    commands: &mut Commands,
) {
    let mut strip = workspaces
        .iter()
        .find_map(|(strip, entity, _)| (entity == fullscreen.layout_strip).then_some(strip));
    if strip.is_none() {
        strip = workspaces
            .iter()
            .find_map(|(strip, _, _)| (strip.id() == fullscreen.workspace_id).then_some(strip));
    }

    if let Some(entity) = strip.and_then(|strip| strip.last().ok().and_then(|col| col.top())) {
        debug!("fullscreen: swap raising {entity}");
        focus_with_verification(
            entity,
            windows.focused().map(|(_, e)| e),
            is_page.then_some(page_state),
            commands,
        );
    }
}

fn command_focus_unmanaged(
    mut messages: MessageReader<Event>,
    windows: Windows,
    active_display: ActiveDisplay,
    window_manager: Res<WindowManager>,
    focus_history: Res<FocusHistory>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::FocusUnmanaged))
        .next()
        .is_none()
    {
        return;
    }

    let display_bounds = active_display.bounds();
    let workspace_id = active_display.active_strip().id();
    let visible_floats =
        visible_floating_entities(&windows, &window_manager, workspace_id, display_bounds);
    let is_visible_float = |entity: Entity| -> bool { visible_floats.contains(&entity) };

    let target = focus_history
        .last_floating(workspace_id)
        .filter(|entity| is_visible_float(*entity))
        .or_else(|| visible_floats.into_iter().next());

    if let Some(entity) = target {
        commands.focus_entity(entity, true);
    }
}

fn command_focus_managed(
    mut messages: MessageReader<Event>,
    active_display: ActiveDisplay,
    focus_history: Res<FocusHistory>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::FocusManaged))
        .next()
        .is_none()
    {
        return;
    }

    let active_strip = active_display.active_strip();
    let workspace_id = active_strip.id();

    let target = focus_history
        .last_managed(workspace_id)
        .filter(|entity| active_strip.contains(*entity))
        .or_else(|| active_strip.all_columns().into_iter().next());

    if let Some(entity) = target {
        commands.focus_entity(entity, true);
        commands.reshuffle_around(entity);
    }
}

fn command_raise_floating(
    mut messages: MessageReader<Event>,
    windows: Windows,
    active_display: ActiveDisplay,
    window_manager: Res<WindowManager>,
    focus_history: Res<FocusHistory>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::RaiseFloating))
        .next()
        .is_none()
    {
        return;
    }

    let display_bounds = active_display.bounds();
    let workspace_id = active_display.active_strip().id();
    let visible_floats =
        visible_floating_entities(&windows, &window_manager, workspace_id, display_bounds);
    let is_visible_float = |entity: Entity| -> bool { visible_floats.contains(&entity) };

    let target = focus_history
        .last_floating(workspace_id)
        .filter(|entity| is_visible_float(*entity))
        .or_else(|| visible_floats.first().copied());

    for (_, entity) in windows.iter() {
        if is_visible_float(entity) && Some(entity) != target {
            commands.trigger(RaiseWindow {
                entity,
                with_strip: false,
            });
        }
    }

    if let Some(entity) = target {
        commands.focus_entity(entity, true);
    }
}

/// Focus-and-raise are deliberately coupled here: macOS AX raise can't lift a
/// window above another app's frontmost window, so the target's app must be
/// made frontmost. Other windows in the new top tier are raised within their
/// own apps' stacks as a best-effort.
fn command_toggle_floating_layer(
    mut messages: MessageReader<Event>,
    active_display: ActiveDisplay,
    mut floating_layers: Query<&mut FloatingLayer>,
    focus_history: Res<FocusHistory>,
    window_manager: Res<WindowManager>,
    windows: Windows,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| {
        matches!(op, Operation::ToggleFloatingLayer)
    })
    .next()
    .is_none()
    {
        return;
    }

    let display_bounds = active_display.bounds();
    let active_strip = active_display.active_strip();
    let workspace_id = active_strip.id();

    let floating_front = floating_layers
        .iter_mut()
        .find_map(|mut layer| {
            if layer.workspace_id == workspace_id {
                layer.flip();
                Some(layer.front)
            } else {
                None
            }
        })
        .unwrap_or_else(|| {
            // A workspace without one yet has its tiled tier in front, as a
            // new one starts: this first toggle brings the floats up.
            let mut layer = FloatingLayer::new(workspace_id);
            layer.flip();
            commands.spawn((layer, ChildOf(active_display.entity())));
            layer.front
        });

    let visible_floats =
        visible_floating_entities(&windows, &window_manager, workspace_id, display_bounds);
    let visible_float = |entity: Entity| -> bool {
        visible_floats.contains(&entity) && !active_strip.contains(entity)
    };

    let target = if floating_front {
        focus_history
            .last_floating(workspace_id)
            .filter(|entity| visible_float(*entity))
            .or_else(|| visible_floats.iter().copied().find(|e| visible_float(*e)))
    } else {
        focus_history
            .last_managed(workspace_id)
            .filter(|entity| active_strip.contains(*entity))
            .or_else(|| active_strip.all_columns().into_iter().next())
    };

    if floating_front {
        windows
            .iter()
            .filter_map(|(_, e)| visible_float(e).then_some(e))
            .for_each(|entity| {
                commands.trigger(RaiseWindow {
                    entity,
                    with_strip: false,
                });
            });
    } else if let Some(entity) = target {
        commands.trigger(RaiseWindow {
            entity,
            with_strip: true,
        });
    }
    // Raised last and focused: a raise alone cannot lift a window over
    // another app's front window, so the target's app is made frontmost.
    if let Some(entity) = target {
        commands.focus_entity(entity, true);
    }

    debug!("floating layer -> front: {floating_front}");
}

/// Handles the "swap" command, swapping the positions of the current window with another window in a specified direction.
///
/// # Arguments
///
/// * `direction` - The `Direction` to swap the window (e.g., `Direction::West`).
/// * `current` - The `Entity` of the currently focused `Window`.
/// * `active_display` - A mutable reference to the `ActiveDisplayMut` representing the active display.
/// * `windows` - A mutable query for all `Window` components.
/// * `commands` - Bevy commands to trigger events.
///
/// # Returns
///
/// `Some(Entity)` with the entity that was swapped with, otherwise `None`.
#[instrument(level = Level::DEBUG, skip_all)]
fn command_swap_focus(
    mut messages: MessageReader<Event>,
    windows: Windows,
    mut active_display: ActiveDisplayMut,
    mut commands: Commands,
) {
    let Some(Operation::Swap(direction)) =
        filter_window_operations(&mut messages, |op| matches!(op, Operation::Swap(_))).next()
    else {
        return;
    };

    let active_strip = active_display.active_strip();
    let mut handler = || {
        let (_, current) = windows.focused()?;
        let index = active_strip.index_of(current).ok()?;
        let other_window = get_window_in_direction(direction, current, active_strip)?;
        let new_index = active_strip.index_of(other_window).ok()?;
        debug!(
            "swap {direction:?}: current={current} idx={index}, other={other_window} idx={new_index}, strip_len={}",
            active_strip.len()
        );

        if index == new_index
            && let Some(Column::Stack(stack)) = active_strip.get_column_mut(index)
        {
            let pos_a = stack.iter().position(|i| i.contains(current))?;
            let pos_b = stack.iter().position(|i| i.contains(other_window))?;
            stack.swap(pos_a, pos_b);
        } else if index < new_index {
            (index..new_index).for_each(|idx| active_strip.swap(idx, idx + 1));
        } else {
            (new_index..index)
                .rev()
                .for_each(|idx| active_strip.swap(idx, idx + 1));
        }
        Some(current)
    };

    // Keep the focused window on-screen, but don't anchor it: if its new
    // layout slot is already visible with the strip where it is, the strip
    // stays put and per-window animation slides the window into the slot.
    // Only when the slot would fall off the edge does the strip scroll —
    // and only by the shortfall.
    let swapped = handler();
    if let Some(window) = swapped {
        commands.ensure_visible(window);
    } else {
        debug!(
            "swap {direction:?}: handler returned None (focused={:?}, strip_len={})",
            windows.focused().map(|(_, e)| e),
            active_strip.len()
        );
    }

    // Only fall through to the neighbouring display when there was nothing to
    // swap with in the first place. Re-querying the strip here would look at
    // the layout *after* the swap, where the window has by definition no
    // neighbour left in that direction - which sent every successful vertical
    // swap straight on to the other display.
    if swapped.is_none() {
        // Check if the movement can swap to another display.
        let bounds = active_display.bounds();
        let Some(other_display) = active_display.other().next() else {
            return;
        };
        let change_display = match direction {
            Direction::North => bounds.min.y > other_display.bounds().min.y,
            Direction::South => bounds.min.y < other_display.bounds().min.y,
            _ => false,
        };
        debug!("swapping window to another display: {change_display}");
        if change_display {
            commands.trigger(SendMessageTrigger(Event::Command {
                command: Command::Window(Operation::ToNextDisplay(MoveFocus::Follow)),
            }));
        }
    }
}

/// Records that the user placed this strip's offset by hand, so
/// `reshuffle_layout_strip` keeps it instead of re-deriving one from the
/// focused window's frame. The mark is dropped again as soon as the strip's
/// shape changes, the user swipes, or a window has to be scrolled into view.
fn mark_manual_offset(
    strip_entity: Entity,
    strip: &LayoutStrip,
    windows: &Windows,
    commands: &mut Commands,
) {
    if let Ok(mut entity_commands) = commands.get_entity(strip_entity) {
        entity_commands.try_insert(ManualStripOffset {
            signature: strip_signature(strip, windows),
        });
    }
}

/// Centers the focused window on the active display.
fn command_center_window(
    mut messages: MessageReader<Event>,
    windows: Windows,
    active_display: ActiveDisplay,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::Center))
        .next()
        .is_none()
    {
        return;
    }

    // Centering a strip with a reserved pin slice is intentionally disabled.
    if active_display.active_strip().pinned().is_some() {
        commands.flash_notice("Can't center while a window is pinned".to_owned());
        return;
    }

    if let Some((_, entity)) = windows.focused()
        && let Some(size) = windows.size(entity)
        && let Some(mut origin) = windows.origin(entity)
    {
        let center = active_display.bounds().center().x;
        origin.x = center - size.x / 2;

        if active_display.active_strip().contains(entity)
            && let Some(layout_position) = windows.layout_position(entity)
        {
            // Directly reposition the strip (bypasses hidden_ratio check), and
            // record the placement as deliberate so a later reshuffle — a
            // repeated focus event, a return from another display — does not
            // re-derive the offset and undo the centering.
            let strip_position = origin - layout_position.0;
            let strip_entity = active_display.active_strip_entity();
            commands.reposition_entity(strip_entity, strip_position);
            mark_manual_offset(
                strip_entity,
                active_display.active_strip(),
                &windows,
                &mut commands,
            );
        } else {
            commands.reposition_entity(entity, origin);
        }

        window_manager.warp_mouse(active_display.bounds().center());
    }
}

/// Resizes the focused window based on preset column widths.
///
/// # Arguments
///
/// * `active_display` - A mutable reference to the `Display` resource.
/// * `focused_entity` - The `Entity` of the currently focused window.
/// * `windows` - A mutable query for all `Window` components.
/// * `commands` - Bevy commands to trigger events.
/// * `config` - The `Config` resource.
fn resize_window(
    mut messages: MessageReader<Event>,
    windows: Windows,
    active_display: ActiveDisplay,
    choices: Res<ColumnChoices>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let Some(operation) = filter_window_operations(&mut messages, |op| {
        matches!(
            op,
            Operation::Resize(_) | Operation::SetWidth(_) | Operation::StepWidth(_)
        )
    })
    .next() else {
        return;
    };

    // Presets are relative to the display's usable width.
    let display_width = active_display
        .display()
        .edge_bounds(active_display.dock(), &config)
        .width();
    let strip = active_display.active_strip();
    let pinned = strip.pinned().is_some();
    // A workspace laid out in columns keeps to them: a whole number of columns
    // wide. Until a column count is chosen, the configured presets.
    let screen = active_display.display().screen();
    let columns = choices
        .chosen(strip, &screen)
        .or_else(|| config.configured_columns(screen.builtin));
    // A pin must stay visible, so nothing may outgrow the space it leaves.
    let max_ratio = if pinned {
        f64::from(active_display.actual_bounds(&config).width()) / f64::from(display_width)
    } else {
        1.0
    };
    let widths = match columns {
        Some(count) => column_widths(count, max_ratio),
        None => config.preset_column_widths(),
    };
    let focused = windows.focused().map(|(_, entity)| entity);
    // Beside a pin, only stepping between the column widths that fit is
    // possible, and the pin itself stays a column wide.
    if pinned
        && (!matches!(operation, Operation::Resize(_))
            || columns.is_none()
            || widths.len() < 2
            || focused.is_some_and(|entity| strip.is_pinned(entity)))
    {
        commands.flash_notice("Can't resize while a window is pinned".to_owned());
        return;
    }

    let Some((frame, entity)) = focused.and_then(|entity| windows.frame(entity).zip(Some(entity)))
    else {
        return;
    };
    if windows.full_width(entity).is_some()
        && let Ok(mut cmds) = commands.get_entity(entity)
    {
        cmds.try_remove::<FullWidthMarker>();
    }

    let current_ratio = f64::from(frame.width()) / f64::from(display_width);
    let next_ratio = match operation {
        Operation::SetWidth(ratio) if ratio.is_finite() && *ratio > 0.0 => *ratio,
        Operation::Resize(direction) => next_width_ratio(
            &widths,
            current_ratio,
            *direction,
            config.window_resize_cycle(),
        ),
        Operation::StepWidth(direction) => {
            // Pending resizes count, so holding the key keeps stepping instead
            // of re-reading a mid-animation width.
            let moving = windows.moving_frame(entity).unwrap_or(frame);
            let current_ratio = f64::from(moving.width()) / f64::from(display_width);
            let step = config.window_width_step();
            match direction {
                // Oversized (scrollable) columns are left to the presets.
                ResizeDirection::Grow if current_ratio >= 1.0 => return,
                ResizeDirection::Grow => (current_ratio + step).min(1.0),
                ResizeDirection::Shrink => (current_ratio - step).max(step),
            }
        }
        _ => return,
    };

    let column_ratio = columns.map(|count| 1.0 / f64::from(count.max(1)));
    if config.auto_fill_width()
        && record_width_intent(operation, next_ratio, column_ratio, entity, &mut commands)
    {
        return;
    }

    let new_width = round_px(next_ratio * f64::from(display_width));
    let size = Size::new(new_width, frame.height());

    // Resize all windows in the column so stacked siblings share the new width.
    let strip = active_display.active_strip();
    if let Some(Column::Stack(stack)) = strip
        .index_of(entity)
        .ok()
        .and_then(|idx| strip.get(idx).ok())
    {
        for sibling in stack.iter().flat_map(StackItem::window_iter) {
            if sibling != entity
                && let Some(size) = windows.size(sibling)
            {
                commands.resize_entity(sibling, size.with_x(new_width));
            }
        }
    }

    commands.resize_entity(entity, size);
    commands.reshuffle_around(entity);
}

/// The width after `current` in `widths` (ascending) going `direction`; past
/// either end it wraps around when `cycle` is set, and otherwise stops there.
fn next_width_ratio(widths: &[f64], current: f64, direction: ResizeDirection, cycle: bool) -> f64 {
    let first = *widths.first().unwrap_or(&0.5);
    let last = *widths.last().unwrap_or(&first);
    match direction {
        ResizeDirection::Grow => widths
            .iter()
            .copied()
            .find(|&ratio| ratio > current + 0.05)
            .unwrap_or(if cycle { first } else { last }),
        ResizeDirection::Shrink => widths
            .iter()
            .rev()
            .copied()
            .find(|&ratio| ratio < current - 0.05)
            .unwrap_or(if cycle { last } else { first }),
    }
}

/// With auto-fill, a resize says what the window means to be: toggled up to
/// full width it stays full, to several columns (`column_ratio` being one of
/// them) it keeps that width, toggled back it fills again, and stepped it
/// keeps the width it is given. Returns whether auto-fill now sizes it, so
/// the resize itself is left to it.
fn record_width_intent(
    operation: &Operation,
    next_ratio: f64,
    column_ratio: Option<f64>,
    entity: Entity,
    commands: &mut Commands,
) -> bool {
    let (intent, auto_filled) = match operation {
        Operation::Resize(_) if next_ratio >= 1.0 => (WidthIntent::Full, false),
        Operation::Resize(_) if column_ratio.is_some_and(|column| next_ratio > column + 0.05) => {
            (WidthIntent::Manual, false)
        }
        Operation::Resize(_) => (WidthIntent::Fill, true),
        _ => (WidthIntent::Manual, false),
    };
    if let Ok(mut cmds) = commands.get_entity(entity) {
        cmds.try_insert(intent);
    }
    auto_filled
}

/// Cycles the focused window's height through `preset_stack_heights`, letting
/// the neighbour below (or above, when the window is last) absorb the
/// difference.
///
/// Only stacks are eligible: `binpack_heights` stretches a column's lone member
/// to the full strip height, so a height written anywhere else is overwritten on
/// the next layout pass.
fn resize_window_vertical(
    mut messages: MessageReader<Event>,
    windows: Windows,
    active_display: ActiveDisplay,
    config: Res<Config>,
    mut commands: Commands,
) {
    let (direction, step) = match filter_window_operations(&mut messages, |op| {
        matches!(op, Operation::ResizeVertical(_) | Operation::StepHeight(_))
    })
    .next()
    {
        Some(&Operation::ResizeVertical(direction)) => (direction, None),
        Some(&Operation::StepHeight(direction)) => (direction, Some(config.window_height_step())),
        _ => return,
    };

    let Some((_, entity)) = windows.focused() else {
        return;
    };

    let strip = active_display.active_strip();
    let Some(Column::Stack(items)) = strip
        .index_of(entity)
        .ok()
        .and_then(|index| strip.get(index).ok())
    else {
        return;
    };
    let Some(position) = items.iter().position(|item| item.contains(entity)) else {
        return;
    };
    let neighbour = if position + 1 < items.len() {
        position + 1
    } else if position > 0 {
        position - 1
    } else {
        return;
    };

    // Pending resizes count: holding the key down must keep advancing through
    // the presets instead of re-reading a mid-animation height.
    let Some((frame, neighbour_frame)) = items[position]
        .top()
        .and_then(|entity| windows.moving_frame(entity))
        .zip(
            items[neighbour]
                .top()
                .and_then(|entity| windows.moving_frame(entity)),
        )
    else {
        return;
    };

    let pair = frame.height() + neighbour_frame.height();
    if pair < 2 * MIN_WINDOW_HEIGHT {
        return;
    }

    let viewport = active_display.actual_bounds(&config);
    let current_ratio = f64::from(frame.height()) / f64::from(viewport.height());
    let heights = config.preset_stack_heights();
    let fallback = *heights.first().unwrap_or(&0.5);
    let cycle = config.window_resize_cycle();
    // The presets are assumed sorted ascending, and the `0.05` dead-band keeps
    // float noise from re-selecting the preset the window is already at.
    let next_ratio = match (direction, step) {
        // Fixed steps; the clamp below keeps both windows of the pair usable.
        (ResizeDirection::Grow, Some(step)) => current_ratio + step,
        (ResizeDirection::Shrink, Some(step)) => current_ratio - step,
        (ResizeDirection::Grow, None) => heights
            .iter()
            .copied()
            .find(|&r| r > current_ratio + 0.05)
            .unwrap_or_else(|| {
                if cycle {
                    fallback
                } else {
                    *heights.last().unwrap_or(&fallback)
                }
            }),
        (ResizeDirection::Shrink, None) => heights
            .iter()
            .rev()
            .copied()
            .find(|&r| r < current_ratio - 0.05)
            .unwrap_or_else(|| {
                if cycle {
                    *heights.last().unwrap_or(&fallback)
                } else {
                    fallback
                }
            }),
    };
    let new_height = round_px(next_ratio * f64::from(viewport.height()))
        .clamp(MIN_WINDOW_HEIGHT, pair - MIN_WINDOW_HEIGHT);

    // Leaving the pair's total untouched is what makes the new height survive
    // `binpack_heights`, which hands the column's last item the remainder.
    for (item, height) in [
        (&items[position], new_height),
        (&items[neighbour], pair - new_height),
    ] {
        for entity in item.window_iter() {
            if let Some(size) = windows.size(entity) {
                commands.resize_entity(entity, size.with_y(height));
            }
        }
    }
}

fn full_width_window(
    mut messages: MessageReader<Event>,
    windows: Windows,
    mut active_display: ActiveDisplayMut,
    config: Res<Config>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::FullWidth))
        .next()
        .is_none()
    {
        return;
    }

    let Some((_, entity)) = windows.focused() else {
        return;
    };
    // The pinned window stays a column wide, as resizing it does.
    if active_display.active_strip().is_pinned(entity) {
        commands.flash_notice("Can't resize while a window is pinned".to_owned());
        return;
    }

    let viewport = active_display.actual_bounds(&config);

    if let Some(marker) = windows.full_width(entity) {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<FullWidthMarker>();
            // Back from full width, it fills again.
            if config.auto_fill_width() {
                entity_commands.try_insert(WidthIntent::Fill);
            }
        }
        let w = round_px(marker.width_ratio * f64::from(viewport.width()));
        let bounds = active_display.actual_bounds(&config).size().with_x(w);
        commands.resize_entity(entity, bounds);
        commands.reshuffle_around(entity);
    } else {
        let strip = active_display.active_strip();
        if strip
            .index_of(entity)
            .ok()
            .and_then(|idx| strip.get(idx).ok())
            .is_some_and(|col| matches!(col, Column::Stack(_)))
        {
            _ = strip.unstack(entity);
        }
        let width_ratio = windows.width_ratio(entity).unwrap_or(0.5);
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_insert(FullWidthMarker { width_ratio });
            if config.auto_fill_width() {
                entity_commands.try_insert(WidthIntent::Full);
            }
        }
        commands.resize_entity(entity, Size::new(viewport.width(), viewport.height()));
        commands.reshuffle_around(entity);
    }
}

/// Toggles the managed state of the focused window.
/// If the window is currently unmanaged, it becomes managed. If managed, it becomes unmanaged (floating).
///
/// # Arguments
///
/// * `focused_entity` - The `Entity` of the currently focused window.
/// * `windows` - A mutable query for `Window` components, their `Entity`, and whether they have the `Unmanaged` marker.
/// * `commands` - Bevy commands to modify entities.
fn manage_window(
    mut messages: MessageReader<Event>,
    windows: Windows,
    mut workspaces: Query<(&mut LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::Manage))
        .next()
        .is_none()
    {
        return;
    }

    let Some((window, entity, unmanaged)) = windows
        .focused()
        .and_then(|(_, entity)| windows.get_managed(entity))
    else {
        return;
    };
    debug!(
        "window: {} {entity} unmanaged: {}.",
        window.id(),
        unmanaged.is_some()
    );
    let was_unmanaged = unmanaged.is_some();
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        if was_unmanaged {
            entity_commands
                .try_remove::<Unmanaged>()
                .try_insert(TiledByHand);
        } else {
            entity_commands
                .try_remove::<TiledByHand>()
                .try_insert(Unmanaged::Floating);
        }
    }

    // Going floating -> managed only flips the component. Nothing else in
    // the pipeline reinserts the window into a strip, so if it had been
    // stripped of membership (spawn-floating path in window_unmanaged_trigger
    // strip.removes; orphan rescue in find_orphaned_workspaces despawns the
    // strip) the toggle is invisible — the window stays where it floated
    // and the user thinks the keybind is broken. Append to the active
    // strip and reshuffle so the layout pipeline tiles it.
    if was_unmanaged
        && !workspaces.iter().any(|(strip, _)| strip.contains(entity))
        && let Some(mut strip) = workspaces
            .iter_mut()
            .find_map(|(strip, active)| active.then_some(strip))
    {
        strip.append(entity);
        commands.reshuffle_around(entity);
    }
}

/// Copies a `[windows]` configuration rule for the focused window to the
/// clipboard, so the user can paste a working starting point instead of
/// guessing the app's bundle id and transcribing the title into a regex.
fn copy_window_rule(
    mut messages: MessageReader<Event>,
    windows: Windows,
    apps: Query<&Application>,
    dialect: Res<SnippetDialect>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::CopyRule))
        .next()
        .is_none()
    {
        return;
    }

    let Some((window, app)) = windows
        .focused()
        .and_then(|(window, _)| windows.find_parent(window.id()))
        .and_then(|(window, _, app_entity)| Some((window, apps.get(app_entity).ok()?)))
    else {
        debug!("no focused window to copy a rule for");
        return;
    };

    let bundle_id = app.bundle_id().unwrap_or_default();
    let title = window.title().unwrap_or_default();
    let role = window.role().unwrap_or_default();
    let subrole = window.subrole().unwrap_or_default();
    let snippet = window_rule_snippet(
        *dialect,
        &RuleSubject {
            app_name: app.name(),
            bundle_id: &bundle_id,
            title: &title,
            role: &role,
            subrole: &subrole,
        },
    );

    if crate::pasteboard::copy_to_clipboard(&snippet) {
        info!("copied window rule for {}", app.name());
        commands.flash_message("Window rule copied".to_owned(), 1.5);
    } else {
        error!("unable to copy the window rule to the clipboard");
    }
}

/// Moves the focused window to the next available display.
/// The window will be repositioned to the center of the new display.
///
/// # Arguments
///
/// * `focused_entity` - The `Entity` of the currently focused window.
/// * `windows` - A mutable query for `Window` components, their `Entity`, and whether they have the `Unmanaged` marker.
/// * `active_display` - A mutable reference to the `ActiveDisplayMut` resource.
/// * `commands` - Bevy commands to modify entities and trigger events.
fn to_next_display(
    mut messages: MessageReader<Event>,
    windows: Windows,
    mut active_display: ActiveDisplayMut,
    mut other_workspaces: OffscreenStrips,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let Some(Operation::ToNextDisplay(move_focus)) =
        filter_window_operations(&mut messages, |op| {
            matches!(op, Operation::ToNextDisplay(_))
        })
        .next()
    else {
        return;
    };

    let Some((window, entity, unmanaged)) = windows
        .focused()
        .and_then(|(_, entity)| windows.get_managed(entity))
    else {
        return;
    };
    if unmanaged.is_some() {
        return;
    }

    // Width relative to the source display's usable viewport (dock- and
    // padding-adjusted). Captured before `other()` mutably borrows
    // `active_display`. This matches how `resize_window` computes the ratio
    // against `actual_bounds`, so a fixed (non-auto-hiding) dock is accounted
    // for on both the source and target displays.
    let source_viewport_width = active_display.actual_bounds(&config).width();

    let Some(other) = active_display.other().next() else {
        debug!("no other display to move window to.");
        return;
    };

    debug!(
        "moving window (id {}, {entity}) to display {}: {}.",
        window.id(),
        other.id(),
        other.width() / 2,
    );
    let center = other.bounds().center().x;
    let target_display_id = other.id();

    let Some(size) = windows.size(entity) else {
        return;
    };
    let width_ratio =
        (source_viewport_width > 0).then(|| f64::from(size.x) / f64::from(source_viewport_width));
    let dest = other.bounds().min.with_x(center - size.x / 2);
    commands.reposition_entity(entity, dest);

    if matches!(move_focus, MoveFocus::Follow) {
        window_manager.warp_mouse(other.bounds().center());
    }

    // Remove the window from the source strip.
    let source_neighbour = active_display
        .active_strip()
        .left_neighbour(entity)
        .or_else(|| active_display.active_strip().right_neighbour(entity));
    active_display.active_strip().remove(entity);
    if let Some(neighbour) = source_neighbour {
        commands.reshuffle_around(neighbour);
    }

    if matches!(move_focus, MoveFocus::Stay)
        && let Some(neighbour) = source_neighbour
    {
        commands.focus_entity(neighbour, false);
    }

    // Insert into the target display's selected strip.
    if let Ok(target_space_id) = window_manager.active_display_space(target_display_id)
        && let Some((mut target_strip, child)) = other_workspaces
            .iter_mut()
            .find(|(strip, _)| strip.id() == target_space_id)
    {
        target_strip.append(entity);
        commands.reshuffle_around(entity);

        // Add a delayed refresh of the window size - because the other display can have different bounds.
        let display_entity = child.parent();
        let moved_window = entity;
        let refresh_size = move |windows: Query<&Bounds, With<Window>>,
                                 displays: Query<(&Display, Option<&DockPosition>)>,
                                 mut commands: Commands,
                                 config: Res<Config>| {
            let Ok((display, dock)) = displays.get(display_entity) else {
                return;
            };
            let viewport_bounds = display.actual_display_bounds(dock, &config);
            if let Ok(Bounds(bounds)) = windows.get(moved_window) {
                debug!("Refreshing size of window {entity}");
                // Preserve the window's width ratio relative to the target
                // display's usable viewport (dock- and padding-adjusted), so a
                // fixed dock is accounted for consistently with the source.
                let width = width_ratio.map_or(bounds.x, |ratio| {
                    round_px(ratio * f64::from(viewport_bounds.width()))
                });
                let size = Size::new(width, viewport_bounds.height());
                commands.resize_entity(moved_window, size);
                commands.reshuffle_around(moved_window);
            }
        };
        let system_id = commands.register_system(refresh_size);
        Timeout::callback(Duration::from_millis(150), system_id, &mut commands);
    }
}

/// The strips the Spaces show, not their hidden virtual rows: those share
/// the Space's id.
type ShownStrips<'w, 's> = Query<
    'w,
    's,
    (&'static LayoutStrip, Entity),
    Or<(With<SelectedVirtualMarker>, With<ActiveWorkspaceMarker>)>,
>;

/// Moves the mouse pointer to the next available display.
#[instrument(level = Level::DEBUG, skip_all)]
fn mouse_to_next_display(
    mut messages: MessageReader<Event>,
    windows: Windows,
    layout_strips: ShownStrips,
    displays: Query<&Display>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    if !messages.read().any(|event| {
        matches!(
            event,
            Event::Command {
                command: Command::Mouse(MouseMove::ToNextDisplay),
            }
        )
    }) {
        return;
    }

    let Some(cursor_position) = window_manager.cursor_position().map(origin_from) else {
        return;
    };
    let Some(other) = displays
        .into_iter()
        .find(|display| !display.bounds().contains(cursor_position))
    else {
        debug!("no other display to move mouse to.");
        return;
    };
    let Some((other_strip, _)) = window_manager
        .active_display_space(other.id())
        .ok()
        .and_then(|id| layout_strips.iter().find(|(strip, _)| strip.id() == id))
    else {
        return;
    };

    let visible_width = |frame: IRect| other.bounds().intersect(frame).width();
    let Some((frame, entity)) = other_strip
        .all_windows()
        .iter()
        .filter_map(|entity| windows.frame(*entity).zip(Some(*entity)))
        // Only a window actually on that display's screen.
        .filter(|(frame, _)| visible_width(*frame) > 0)
        .max_by_key(|(frame, _)| visible_width(*frame))
    else {
        debug!("no suitable windows on the other display to move the mouse.");
        window_manager.warp_mouse(other.bounds().center());
        return;
    };

    let visible_frame = other.bounds().intersect(frame);
    debug!("warping mouse to {visible_frame:?}",);
    window_manager.warp_mouse(visible_frame.center());

    commands.focus_entity(entity, true);
}

/// Distributes heights equally among all windows in the currently focused stack.
fn equalize_column(
    mut messages: MessageReader<Event>,
    current_focus: Single<(&Window, Entity), With<FocusedMarker>>,
    windows: Windows,
    active_display: ActiveDisplay,
    config: Res<Config>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::Equalize))
        .next()
        .is_none()
    {
        return;
    }

    let (_, entity) = *current_focus;
    let active_strip = active_display.active_strip();
    let Ok(column) = active_strip
        .index_of(entity)
        .and_then(|index| active_strip.get(index))
    else {
        return;
    };

    if let Column::Stack(stack) = column {
        #[allow(clippy::cast_precision_loss)]
        let equal_height =
            active_display.actual_bounds(&config).height() / i32::try_from(stack.len()).unwrap();

        for item in &stack {
            for entity in item.window_iter() {
                if let Some(size) = windows.size(entity) {
                    commands.resize_entity(entity, size.with_y(equal_height));
                }
            }
        }
    }
}

/// Makes all columns in the active strip the same width as the focused window.
fn balance_strip(
    mut messages: MessageReader<Event>,
    windows: Windows,
    active_display: ActiveDisplay,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::Balance))
        .next()
        .is_none()
    {
        return;
    }

    let Some((_, focused_entity)) = windows.focused() else {
        return;
    };
    let Some(focused_width) = windows.size(focused_entity).map(|s| s.x) else {
        return;
    };

    let strip = active_display.active_strip();

    for column in strip.columns() {
        if matches!(column, Column::Fullscren(_)) {
            continue;
        }

        for entity in column.window_iter() {
            if windows.full_width(entity).is_some()
                && let Ok(mut cmds) = commands.get_entity(entity)
            {
                cmds.try_remove::<FullWidthMarker>();
            }

            if let Some(size) = windows.size(entity) {
                commands.resize_entity(entity, size.with_x(focused_width));
            }
        }
    }

    commands.reshuffle_around(focused_entity);
}

/// Lays the active workspace out in columns, and resets widths. "Reset
/// Widths" sets every window wider than it should be now (see [`fill_width`])
/// back to that width and leaves the rest. Without
/// auto-fill, switching to a different column count resizes the windows that
/// are not full width.
fn strip_columns_and_widths(
    mut messages: MessageReader<Event>,
    windows: Windows,
    mut active_display: ActiveDisplayMut,
    mut choices: ResMut<ColumnChoices>,
    config: Res<Config>,
    mut commands: Commands,
) {
    // `Some(true)` resizes the windows that are not full width (a new column
    // count without auto-fill), `Some(false)` only the ones too wide (Reset
    // Widths: full width or several columns goes back to the width it should
    // have).
    let mut reset = None;
    for operation in filter_window_operations(&mut messages, |op| {
        matches!(op, Operation::SetColumns(_) | Operation::ResetWidths)
    }) {
        match operation {
            Operation::SetColumns(count) => {
                let screen = active_display.display().screen();
                let strip = active_display.active_strip();
                // Auto-fill resizes the filling windows for the new count itself.
                if choices.count(strip, &screen, &config) != *count && !config.auto_fill_width() {
                    reset.get_or_insert(true);
                }
                choices.choose(strip, &screen, *count);
            }
            _ => reset = Some(false),
        }
    }
    let Some(not_full_width) = reset else {
        return;
    };

    // Ratios are of the display's usable width, as `resize_window` takes them;
    // a pinned window caps how wide a column can get.
    let display_width = active_display
        .display()
        .edge_bounds(active_display.dock(), &config)
        .width();
    let screen = active_display.display().screen();
    let columns = choices.count(active_display.active_strip(), &screen, &config);
    let strip = active_display.active_strip();
    // A pinned window takes a column's slice, as auto-fill reckons it, and the
    // viewport is what it leaves.
    let pin_width = strip.pinned().map_or(0, |_| {
        crate::util::round_px(f64::from(display_width) / f64::from(columns.max(1)))
    });
    let viewport_width = display_width - pin_width;
    let width = fill_width(
        strip.columns().count(),
        columns,
        display_width,
        viewport_width,
        pin_width,
    );
    // A pixel or two short of the display still reads as full width. Not of
    // the viewport: beside a pin that can be a single column, and a window
    // that wide is an ordinary column (see `infer_intent`).
    let is_full_width = |entity| {
        windows.full_width(entity).is_some()
            || windows
                .size(entity)
                .is_some_and(|size| size.x >= display_width - TOLERANCE)
    };

    let is_too_wide = |entity| {
        is_full_width(entity)
            || windows
                .size(entity)
                .is_some_and(|size| size.x > width + TOLERANCE)
    };

    let mut anchor = None;
    for column in strip.columns() {
        if matches!(column, Column::Fullscren(_)) {
            continue;
        }
        let keep = if not_full_width {
            column.window_iter().any(is_full_width)
        } else {
            !column.window_iter().any(is_too_wide)
        };
        if keep {
            continue;
        }
        for entity in column.window_iter() {
            if windows.full_width(entity).is_some()
                && let Ok(mut cmds) = commands.get_entity(entity)
            {
                cmds.try_remove::<FullWidthMarker>();
            }
            if let Some(size) = windows.size(entity) {
                commands.resize_entity(entity, size.with_x(width));
                anchor.get_or_insert(entity);
            }
            // Sized as auto-fill would, so it keeps filling as windows come
            // and go, with no earlier width left to go back to.
            if let Ok(mut cmds) = commands.get_entity(entity) {
                cmds.try_insert(WidthIntent::Fill);
                cmds.try_remove::<PinnedWidth>();
            }
        }
    }

    // Keep the focused window in view while the strip settles.
    if let Some(entity) = windows.focused().map(|(_, entity)| entity).or(anchor) {
        commands.reshuffle_around(entity);
    }
}

/// Slides the strip so the focused window is fully visible, snapping to the
/// nearest edge: left-aligned when the window overflows left, right-aligned
/// when it overflows right. No resize — the window keeps its current size.
/// Bypasses the lazy-viewport check since the user explicitly asked to reveal.
fn snap_window(
    mut messages: MessageReader<Event>,
    windows: Windows,
    active_display: ActiveDisplay,
    config: Res<Config>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::Snap))
        .next()
        .is_none()
    {
        return;
    }

    let Some((_, entity)) = windows.focused() else {
        return;
    };
    let Some(strip_position) = snap_strip_position(entity, &windows, &active_display, &config)
    else {
        return;
    };
    reposition_strip_to_snap(strip_position, &active_display, &windows, &mut commands);
}

fn snap_strip_position(
    entity: Entity,
    windows: &Windows,
    active_display: &ActiveDisplay,
    config: &Config,
) -> Option<Origin> {
    let layout_position = windows.layout_position(entity)?;
    let mut frame = windows.moving_frame(entity)?;

    let display_bounds = active_display.actual_bounds(config);

    // Clamp the frame into the display and reposition the *strip* (not the
    // window) so the layout stays consistent.
    let size = frame.size();
    frame.min = clamp_origin_to_viewport(frame.min, size, display_bounds);
    Some(frame.min - layout_position.0)
}

/// A page gesture reveals a mouse-focused window that is clipped on the side
/// being swiped toward before advancing focus to the next window.
fn reveal_clipped_page(
    direction: &Direction,
    focused_entity: Entity,
    windows: &Windows,
    active_display: &ActiveDisplay,
    paging: &mut PagingFocusParams,
    commands: &mut Commands,
) -> bool {
    if !active_display.active_strip().contains(focused_entity) {
        return false;
    }
    let Some(frame) = windows.moving_frame(focused_entity) else {
        return false;
    };
    let bounds = active_display.actual_bounds(&paging.config);
    let clipped_on_swipe_side = match direction {
        Direction::West => frame.min.x < bounds.min.x,
        Direction::East => frame.max.x > bounds.max.x,
        _ => false,
    };
    if !clipped_on_swipe_side {
        return false;
    }

    let Some(target) = snap_strip_position(focused_entity, windows, active_display, &paging.config)
    else {
        return false;
    };
    let Ok((position, reposition)) = paging
        .strip_positions
        .get(active_display.active_strip_entity())
    else {
        return false;
    };
    if target == reposition.map_or(position.0, |pending| pending.0) {
        return false;
    }

    reposition_strip_to_snap(target, active_display, windows, commands);
    if paging.config.swipe_gesture_haptics() {
        paging.haptics.write(PageHapticRequest);
    }
    true
}

fn reposition_strip_to_snap(
    strip_position: Origin,
    active_display: &ActiveDisplay,
    windows: &Windows,
    commands: &mut Commands,
) {
    let strip_entity = active_display.active_strip_entity();
    commands.reposition_entity(strip_entity, strip_position);
    mark_manual_offset(
        strip_entity,
        active_display.active_strip(),
        windows,
        commands,
    );
}

#[instrument(level = Level::DEBUG, skip_all)]
pub fn stack_windows_handler(
    mut messages: MessageReader<Event>,
    windows: Windows,
    mut active_display: ActiveDisplayMut,
    // config: Res<Config>,
    mut commands: Commands,
) {
    let Some(Operation::Stack(stack)) =
        filter_window_operations(&mut messages, |op| matches!(op, Operation::Stack(_))).next()
    else {
        return;
    };

    if let Some((_, entity, unmanaged)) = windows
        .focused()
        .and_then(|(_, entity)| windows.get_managed(entity))
        && unmanaged.is_none()
    {
        if windows.full_width(entity).is_some()
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_remove::<FullWidthMarker>();
        }
        let strip = active_display.active_strip();
        if *stack {
            _ = strip.stack(entity);
        } else {
            _ = strip.unstack(entity);
        }

        // Stacking/unstacking moves the focused window to a new column slot
        // (onto the left master, or out to its own column on the right).
        // Reshuffle around it so it is brought fully back into view; the
        // edge-clamp in reshuffle_layout_strip keeps the strip pinned so the
        // leftmost window touches the left edge and the rightmost the right.
        commands.reshuffle_around(entity);
    }
}

/// Pins the focused window to an edge of the viewport, moves the pin to the
/// other edge, or — asked for the edge it is already on — unpins it, putting
/// it back in the column it came from. The viewport itself is resized by
/// `sync_pinned_viewport` once the strip has changed.
#[instrument(level = Level::DEBUG, skip_all)]
pub fn pin_window(
    mut messages: MessageReader<Event>,
    windows: Windows,
    mut active_display: ActiveDisplayMut,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::Pin))
        .next()
        .is_none()
    {
        return;
    }
    let Some((_, entity)) = windows.focused() else {
        return;
    };

    let strip = active_display.active_strip();
    if !strip.contains(entity) {
        // Floating windows have no place in the strip to be pinned from.
        return;
    }
    let message = if strip.is_pinned(entity) {
        strip.unpin();
        "Unpinned"
    } else {
        if strip.pin(entity).is_err() {
            return;
        }
        "Pinned left"
    };

    // The pin decides its width now, so a full-width toggle no longer applies.
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        entity_commands.try_remove::<FullWidthMarker>();
    }
    commands.reshuffle_around(entity);
    commands.flash_message(message.to_string(), 1.0);
}

/// Toggles the focused window's stack between a normal split display and a
/// tabbed display (one window visible at a time, sharing the full column
/// rect — cycle with the existing `Focus` North/South directions). A no-op
/// on anything that isn't a multi-window `Column::Stack`.
#[instrument(level = Level::DEBUG, skip_all)]
pub fn toggle_tabbed_display_handler(
    mut messages: MessageReader<Event>,
    windows: Windows,
    mut active_display: ActiveDisplayMut,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| {
        matches!(op, Operation::ToggleTabbedDisplay)
    })
    .next()
    .is_none()
    {
        return;
    }

    if let Some((_, entity, unmanaged)) = windows
        .focused()
        .and_then(|(_, entity)| windows.get_managed(entity))
        && unmanaged.is_none()
    {
        let strip = active_display.active_strip();
        // `None` means the toggle wasn't applicable (not in a multi-window
        // Stack) — stay silent rather than reporting it the same way as a
        // real "turned tabs off", which previously made repeated presses on
        // a non-stacked window look like a stuck toggle.
        if let Some(now_tabbed) = strip.toggle_tabbed_display(entity) {
            commands.reshuffle_around(entity);
            commands.flash_message(
                if now_tabbed { "Tabs on" } else { "Tabs off" }.to_string(),
                1.0,
            );
        }
    }
}

/// Takes the focused window into native fullscreen, or out of it. macOS then
/// moves it to a Space of its own or back, which `workspace_change_handler`
/// and `workspace_destroyed_handler` follow as for the green button.
#[instrument(level = Level::DEBUG, skip_all)]
pub fn toggle_fullscreen_handler(
    mut messages: MessageReader<Event>,
    windows: Windows,
    time: Res<bevy::time::Time>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| {
        matches!(op, Operation::ToggleFullscreen)
    })
    .next()
    .is_none()
    {
        return;
    }
    let Some((window, entity)) = windows.focused() else {
        return;
    };
    match window.fullscreenable() {
        Ok(true) => {
            let entering = !window.is_full_screen();
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_insert(crate::ecs::FullscreenTransition {
                    since: time.elapsed(),
                    entering,
                });
            }
            window.set_full_screen(entering);
        }
        Ok(false) => debug!("window {} can not go fullscreen", window.id()),
        Err(err) => tracing::warn!("fullscreen toggle on {}: {err}", window.id()),
    }
}

/// Dispatches a command based on the `CommandTrigger` event.
/// This function is a Bevy system that reacts to `CommandTrigger` events and executes the corresponding window manager command.
///
/// # Arguments
///
/// * `trigger` - The `On<CommandTrigger>` event trigger containing the command to process.
/// * `windows` - A query for `Window` components, their `Entity`, and whether they have the `Unmanaged` marker.
/// * `active_display` - A mutable reference to the `ActiveDisplayMut` resource.
/// * `window_manager` - The `WindowManager` resource for interacting with the window management logic.
/// * `commands` - Bevy commands to trigger events and modify entities.
/// * `config` - The `Config` resource, containing application settings.
#[instrument(level = Level::DEBUG, skip_all)]
pub fn command_quit_handler(
    mut messages: MessageReader<Event>,
    window_manager: Res<WindowManager>,
) {
    if messages.read().any(|event| {
        matches!(
            event,
            Event::Command {
                command: Command::Quit
            }
        )
    }) {
        _ = window_manager.quit();
    }
}

#[instrument(level = Level::DEBUG, skip_all)]
pub fn command_restart_handler(mut messages: MessageReader<Event>) {
    if messages.read().any(|event| {
        matches!(
            event,
            Event::Command {
                command: Command::Restart
            }
        )
    }) && let Err(err) = crate::platform::service::Service::request_restart()
    {
        error!("failed to restart service: {err}");
    }
}

#[instrument(level = Level::DEBUG, skip_all)]
fn print_internal_state_handler(
    mut messages: MessageReader<Event>,
    focused: Query<(&Window, Entity), With<FocusedMarker>>,
    windows: Query<(&Window, Entity, &ChildOf, Option<&Unmanaged>)>,
    apps: Query<&Application>,
    workspaces: StripsWithVisibility,
    displays: Query<(&Display, Entity, Has<ActiveDisplayMarker>)>,
) {
    if !messages.read().any(|event| {
        matches!(
            event,
            Event::Command {
                command: Command::PrintState,
            }
        )
    }) {
        return;
    }

    let focused = focused.single().ok();
    let print_window = |(window, entity, child, unmanaged): (
        &Window,
        Entity,
        &ChildOf,
        Option<_>,
    )| {
        let bundle_id = apps
            .get(child.parent())
            .ok()
            .and_then(|app| app.bundle_id())
            .unwrap_or_default();
        format!(
            "\tid: {}, {entity}, {}:{}, {}x{}{}{}, bundle: {}, role: {}, subrole: {}, fullscreenable: {}, title: '{:.70}'",
            window.id(),
            window.frame().min.x,
            window.frame().min.y,
            window.frame().width(),
            window.frame().height(),
            if focused.is_some_and(|(_, focus)| focus == entity) {
                ", focused"
            } else {
                ""
            },
            unmanaged.map(|m| format!(", {m:?}")).unwrap_or_default(),
            bundle_id,
            window.role().unwrap_or_default(),
            window.subrole().unwrap_or_default(),
            window
                .fullscreenable()
                .map_or_else(|_| "?".to_string(), |f| f.to_string()),
            window.title().unwrap_or_default()
        )
    };

    let mut seen = EntityHashSet::new();

    for (display, display_entity, active) in displays {
        for (_, strip, strip_entity, active_workspace, selected) in workspaces
            .iter()
            .filter(|child| child.0.parent() == display_entity)
        {
            let windows = strip
                .all_windows()
                .iter()
                .filter_map(|entity| windows.get(*entity).ok())
                .inspect(|(_, entity, _, _)| {
                    seen.insert(*entity);
                })
                .map(print_window)
                .collect::<Vec<_>>();

            let display_id = display.id();
            info!(
                "Display {display_id}{}, workspace id {} ({strip_entity}){}{}: {strip}:\n{}",
                if active { ", active" } else { "" },
                strip.id(),
                if active_workspace { ", active" } else { "" },
                if selected { ", selected" } else { "" },
                windows.join("\n")
            );
        }
    }

    let remaining = windows
        .iter()
        .filter(|entity| !seen.contains(&entity.1))
        .map(print_window)
        .collect::<Vec<_>>();
    info!("Remaining:\n{}", remaining.join("\n"));

    if let Some(pool) = bevy::tasks::ComputeTaskPool::try_get() {
        info!("Running with {} threads", pool.thread_num());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::prelude::*;

    fn setup_world_with_layout() -> (World, LayoutStrip, Vec<Entity>) {
        let mut world = World::new();
        // e0, e1 are stacked, e2 is single, e3 is single
        let entities = world
            .spawn_batch(vec![(), (), (), ()])
            .collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        strip.append(entities[0]); // This will become a stack
        strip.append(entities[1]);
        strip.append(entities[2]);
        strip.append(entities[3]);
        strip.stack(entities[1]).unwrap(); // Stack e1 onto e0

        (world, strip, entities)
    }

    #[test]
    fn test_get_window_in_direction_simple() {
        let (_world, strip, entities) = setup_world_with_layout();
        let e0 = entities[0];
        let e2 = entities[2];
        let e3 = entities[3];
        let east = Direction::East;
        let west = Direction::West;

        // From e2, east should be e3, west should be e0 (top of stack)
        assert_eq!(get_window_in_direction(&east, e2, &strip), Some(e3));
        assert_eq!(get_window_in_direction(&west, e2, &strip), Some(e0));

        // From e3, west is e2, east is None
        assert_eq!(get_window_in_direction(&west, e3, &strip), Some(e2));
        assert_eq!(get_window_in_direction(&east, e3, &strip), None);

        // From e0, east is e2, west is None
        assert_eq!(get_window_in_direction(&east, e0, &strip), Some(e2));
        assert_eq!(get_window_in_direction(&west, e0, &strip), None);
    }

    #[test]
    fn test_get_window_in_direction_stacked() {
        let (_world, strip, entities) = setup_world_with_layout();
        let e0 = entities[0];
        let e1 = entities[1];
        let north = Direction::North;
        let south = Direction::South;

        // From e0 (top of stack), south should be e1, north is None
        assert_eq!(get_window_in_direction(&south, e0, &strip), Some(e1));
        assert_eq!(get_window_in_direction(&north, e0, &strip), None);

        // From e1 (bottom of stack), north should be e0, south is None
        assert_eq!(get_window_in_direction(&north, e1, &strip), Some(e0));
        assert_eq!(get_window_in_direction(&south, e1, &strip), None);
    }

    #[test]
    fn test_get_window_in_direction_adjacent_stacks() {
        // Layout: [Stack(e0, e1), Stack(e2, e3)]
        let mut world = World::new();
        let entities = world
            .spawn_batch(vec![(), (), (), ()])
            .collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        strip.append(entities[0]);
        strip.append(entities[1]);
        strip.append(entities[2]);
        strip.append(entities[3]);
        strip.stack(entities[1]).unwrap(); // Stack e1 onto e0: [Stack(e0, e1), e2, e3]
        strip.stack(entities[3]).unwrap(); // Stack e3 onto e2: [Stack(e0, e1), Stack(e2, e3)]

        let east = Direction::East;
        let west = Direction::West;

        // From e0 (top-left), east should go to e2 (top-right)
        assert_eq!(
            get_window_in_direction(&east, entities[0], &strip),
            Some(entities[2])
        );
        // From e1 (bottom-left), east should go to e3 (bottom-right)
        assert_eq!(
            get_window_in_direction(&east, entities[1], &strip),
            Some(entities[3])
        );
        // From e2 (top-right), west should go to e0 (top-left)
        assert_eq!(
            get_window_in_direction(&west, entities[2], &strip),
            Some(entities[0])
        );
        // From e3 (bottom-right), west should go to e1 (bottom-left)
        assert_eq!(
            get_window_in_direction(&west, entities[3], &strip),
            Some(entities[1])
        );
    }

    #[test]
    fn pick_nearest_in_direction_east_picks_closer() {
        let mut world = World::new();
        let near = world.spawn(()).id();
        let far = world.spawn(()).id();
        let focused = bevy::math::IVec2::new(0, 0);
        let candidates = vec![
            (near, bevy::math::IVec2::new(10, 0)),
            (far, bevy::math::IVec2::new(50, 0)),
        ];
        assert_eq!(
            pick_nearest_in_direction(&Direction::East, focused, candidates),
            Some(near),
        );
    }

    #[test]
    fn pick_nearest_in_direction_respects_cone() {
        let mut world = World::new();
        let candidate = world.spawn(()).id();
        let focused = bevy::math::IVec2::new(0, 0);
        // y/x ratio > 1 → outside the 45° east cone.
        let candidates = vec![(candidate, bevy::math::IVec2::new(10, 20))];
        assert_eq!(
            pick_nearest_in_direction(&Direction::East, focused, candidates),
            None,
        );
    }

    #[test]
    fn pick_nearest_in_direction_ignores_wrong_side() {
        let mut world = World::new();
        let west_one = world.spawn(()).id();
        let focused = bevy::math::IVec2::new(0, 0);
        let candidates = vec![(west_one, bevy::math::IVec2::new(-10, 0))];
        assert_eq!(
            pick_nearest_in_direction(&Direction::East, focused, candidates),
            None,
        );
    }

    #[test]
    fn pick_nearest_in_direction_first_last_return_none() {
        let mut world = World::new();
        let any = world.spawn(()).id();
        let focused = bevy::math::IVec2::new(0, 0);
        let candidates = vec![(any, bevy::math::IVec2::new(10, 0))];
        assert_eq!(
            pick_nearest_in_direction(&Direction::First, focused, candidates.clone()),
            None,
        );
        assert_eq!(
            pick_nearest_in_direction(&Direction::Last, focused, candidates),
            None,
        );
    }
}

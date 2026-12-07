use std::sync::mpsc::Receiver;
use std::time::Duration;

use bevy::MinimalPlugins;
use bevy::app::App as BevyApp;
use bevy::app::{First, Last, PostUpdate, PreUpdate, Startup};
use bevy::ecs::change_detection::DetectChanges;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::query::{Added, Changed, With};
use bevy::ecs::resource::Resource;
use bevy::ecs::schedule::SystemCondition;
use bevy::ecs::schedule::common_conditions::{not, on_message, resource_changed, resource_exists};
use bevy::ecs::schedule::{ScheduleLabel as _, SingleThreadedExecutor, SystemSet};
use bevy::ecs::system::{Commands, EntityCommands, Query, Res, SystemId};
use bevy::prelude::Event as BevyEvent;
use bevy::tasks::Task;
use bevy::time::Timer;
use bevy::time::common_conditions::on_timer;
use bevy::time::{Time, Virtual};
use bevy::{
    app::Update,
    ecs::{component::Component, entity::Entity, schedule::IntoScheduleConfigs},
};
use derive_more::{Deref, DerefMut};
use tracing::{Level, error, instrument, warn};

use crate::commands::register_commands;
use crate::config::snippet::SnippetDialect;
use crate::config::{CONFIGURATION_FILE, Config, InitialWindowWidth, WindowParams};
use crate::ecs::layout::LayoutStrip;
use crate::ecs::state::BlinkState;
use crate::errors::Result;
use crate::events::{Event, EventSender, InputEvent};
#[cfg(feature = "lua")]
use crate::lua;
use crate::manager::{
    Application, Origin, ProcessApi, Size, Window, WindowManager, WindowManagerApi, WindowManagerOS,
};
use crate::overlay::{FlashMessageManager, OverlayManager};
use crate::platform::{Modifiers, PlatformCallbacks, WinID, WorkspaceId};

pub mod autofill;
pub mod columns;
pub mod display;
pub mod focus;
pub mod journal;
pub mod layout;
#[cfg(feature = "lua")]
pub mod layout_ops;
pub mod memory;
pub mod mouse;
pub mod numbering;
pub mod params;
pub mod parking;
pub mod replacement;
pub(crate) mod restore;
pub mod script_state;
pub mod scroll;
pub mod state;
pub(crate) mod systems;
mod triggers;
pub mod workspace;

// Shared by the Lua reload system so a `blink.setup{...}` reload applies the
// same menubar/passthrough side effects as a TOML reload.
#[cfg(feature = "lua")]
pub(crate) use triggers::apply_config_side_effects;

/// Deterministic execution phases for the [`PreUpdate`] schedule.
///
/// Bevy's topological sort breaks ties between unconstrained systems using its
/// internal node-insertion order, and `DagGroups::flatten` uses `swap_remove`
/// whenever a system tuple carries a `.run_if(...)` condition (creating an
/// anonymous set). Codifying explicit phase sets guarantees that adding or
/// modifying a `.run_if(...)` anywhere in the schedule can never permute
/// unrelated systems.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub enum PreUpdateSet {
    /// Answer pending Lua queries from the previous frame and pump OS events.
    Pump,
    /// Split high-rate pointer/gesture events out of `Messages<Event>` before
    /// command and trigger readers iterate the main queue.
    Demux,
    /// Process commands, display changes, and window creation events pumped this
    /// frame.
    Dispatch,
}

/// Deterministic execution phases for the [`Update`] schedule.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub enum UpdateSet {
    /// Pointer and touchpad gesture handling (`MouseEventsPlugin`,
    /// `ScrollEventsPlugin`).
    Input,
    /// OS event triggers, external window move/resize frame sync, and workspace
    /// switching / cleanup handlers.
    Events,
    /// Startup and runtime process/application/window spawning, default sizing,
    /// floating-rule classification, and initial workspace strip population.
    Spawn,
    /// Focus event handling and focus-driven window size verification.
    Focus,
    /// Workspace visibility restoration (`show_active_workspace`). Runs after
    /// `Events`, `Spawn`, and `Focus` have flushed any `ActiveWorkspaceMarker`
    /// additions, and before `Layout` so newly unparked strips have their
    /// on-screen `Position` before window layout positions are computed.
    Workspace,
    /// Tiling layout calculation (`LayoutEventsPlugin`).
    Layout,
    /// Timers, marker cleanup, state persistence, and Lua event forwarding.
    Housekeeping,
}

/// Deterministic execution phases for the [`PostUpdate`] schedule.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub enum PostUpdateSet {
    /// Interpolate and commit window positions and sizes to the OS.
    Animate,
    /// Update dim overlays, flash messages, mouse-follows-focus, and menu bar.
    Ui,
    /// Clean up destroyed workspaces, save preferences, and broadcast state.
    Bookkeeping,
}

/// Registers the Bevy systems for the `WindowManager`.
/// This function adds various systems to the `Update` schedule, including event dispatchers,
/// process/application/window lifecycle management, animation, and periodic watchers.
///
/// # Arguments
///
/// * `app` - The Bevy application to register the systems with.
#[allow(clippy::too_many_lines)]
pub fn register_systems(app: &mut bevy::app::App) {
    const CLOSED_WINDOW_CHECK_FREQ: Duration = Duration::from_secs(1);
    const LOW_POWER_MODE_CHECK: Duration = Duration::from_mins(1);
    const APP_OBSERVABILITY_CHECK_FREQ: Duration = Duration::from_millis(200);

    let not_swiping = |scrolling: Query<&Scrolling, With<ActiveWorkspaceMarker>>| {
        scrolling
            .iter()
            .next()
            .is_none_or(|marker| !marker.is_user_swiping)
    };
    let overlays_dirty =
        |config: Option<Res<Config>>,
         theme: Option<Res<SystemTheme>>,
         strip_changed: Query<(), (With<ActiveWorkspaceMarker>, Changed<LayoutStrip>)>,
         focus_gained: Query<(), Added<FocusedMarker>>,
         workspace_changed: Query<(), Added<ActiveWorkspaceMarker>>,
         focused_moved: Query<(), (With<FocusedMarker>, Changed<Position>)>,
         focused_resized: Query<(), (With<FocusedMarker>, Changed<Bounds>)>,
         drag: Option<Res<crate::dropbar::PaneDrag>>| {
            let Some(config) = config else {
                return false;
            };
            let enabled = config.has_dim_inactive_color() || config.border_active_window();
            config.is_changed()
                || (enabled
                    && (theme.is_some_and(|theme| theme.is_changed())
                        || !strip_changed.is_empty()
                        || !focus_gained.is_empty()
                        || !workspace_changed.is_empty()
                        || !focused_moved.is_empty()
                        || !focused_resized.is_empty()
                        || drag.is_some_and(|drag| drag.is_changed())))
        };
    let native_tabs_enabled =
        |config: Option<Res<Config>>| config.is_none_or(|config| config.native_tabs_enabled());

    app.configure_sets(
        PreUpdate,
        (
            PreUpdateSet::Pump,
            PreUpdateSet::Demux,
            PreUpdateSet::Dispatch,
        )
            .chain(),
    );
    app.configure_sets(
        Update,
        (
            UpdateSet::Input,
            UpdateSet::Events,
            UpdateSet::Spawn,
            UpdateSet::Focus,
            UpdateSet::Workspace,
            UpdateSet::Layout,
            UpdateSet::Housekeeping,
        )
            .chain(),
    );
    app.configure_sets(
        PostUpdate,
        (
            PostUpdateSet::Animate,
            PostUpdateSet::Ui,
            PostUpdateSet::Bookkeeping,
        )
            .chain(),
    );

    app.add_systems(
        Startup,
        (
            systems::gather_displays,
            systems::gather_initial_processes,
            systems::initialise_workspaces,
        )
            .chain(),
    );
    // Registered with `add_message`, not `init_resource`, so the buffer is
    // double-buffered and dropped after a frame like any other message stream.
    app.add_message::<InputEvent>();
    app.init_resource::<crate::point_mode::PointMode>();
    app.init_resource::<crate::point_mode::PointGlide>();
    app.init_resource::<crate::hints::Hints>();
    app.add_systems(
        Update,
        (
            crate::point_mode::drive_point_mode.run_if(on_message::<Event>),
            // Every frame, point mode on or off, so a focus change from
            // before it started is not taken for a new one.
            crate::point_mode::hints_follow_focus,
            crate::point_mode::rehint_settled
                .run_if(|mode: Res<crate::point_mode::PointMode>| mode.rehint.is_some()),
            crate::point_mode::receive_hints
                .run_if(|hints: Res<crate::hints::Hints>| hints.pending.is_some()),
            crate::point_mode::glide_pointer
                .run_if(|glide: Res<crate::point_mode::PointGlide>| glide.gliding()),
        )
            .chain()
            .in_set(UpdateSet::Input),
    );
    app.add_systems(
        PreUpdate,
        (
            systems::pump_events.in_set(PreUpdateSet::Pump),
            systems::demux_input_events.in_set(PreUpdateSet::Demux),
            // Read creation notifications in the same frame that pumps them.
            // Otherwise an idle pump can wait up to its next timeout before
            // the first resize of a newly visible window.
            systems::window_creation_event.in_set(PreUpdateSet::Dispatch),
        ),
    );
    app.add_systems(
        Update,
        (
            (
                systems::window_resized_update_frame,
                systems::window_moved_update_frame,
                parking::repark_drifted_windows.run_if(not(resource_exists::<Initializing>)),
            )
                .chain()
                .run_if(not_swiping),
            workspace::cleanup_unordered_windows
                .run_if(not(resource_exists::<Initializing>))
                .run_if(on_timer(CLOSED_WINDOW_CHECK_FREQ)),
            systems::regroup_stray_native_tabs
                .run_if(native_tabs_enabled)
                .run_if(not(resource_exists::<Initializing>))
                .run_if(on_timer(CLOSED_WINDOW_CHECK_FREQ)),
            systems::auto_discover_unmanaged_focused_windows,
            systems::retry_front_switch,
            triggers::recheck_float_rules,
            triggers::float_focused_by_rule.run_if(not(resource_exists::<Initializing>)),
        )
            .in_set(UpdateSet::Events),
    );
    app.add_systems(
        Update,
        (
            systems::add_launched_process.run_if(on_timer(APP_OBSERVABILITY_CHECK_FREQ)),
            systems::add_launched_application.run_if(on_timer(APP_OBSERVABILITY_CHECK_FREQ)),
            systems::recheck_after_wake.run_if(on_message::<Event>),
            systems::end_fullscreen_transitions,
            (
                systems::add_existing_process,
                systems::add_existing_application,
            )
                .chain()
                .run_if(resource_exists::<Initializing>),
            (
                memory::recall_relaunched_apps.run_if(not(resource_exists::<Initializing>)),
                triggers::apply_window_defaults,
                systems::detect_tabbed_windows.run_if(native_tabs_enabled),
                triggers::apply_window_positions,
            )
                .chain()
                .after(systems::add_launched_application)
                .after(systems::add_existing_application),
            systems::finish_setup
                .after(triggers::apply_window_positions)
                .run_if(resource_exists::<Initializing>),
        )
            .in_set(UpdateSet::Spawn),
    );
    app.add_systems(
        Update,
        (
            systems::fresh_marker_cleanup,
            systems::timeout_ticker,
            systems::update_low_power_state
                .run_if(resource_exists::<LowPowerMode>)
                .run_if(on_timer(LOW_POWER_MODE_CHECK)),
            systems::cleanup_on_exit,
            restore::tick_restore_grace.run_if(resource_exists::<restore::SessionRestore>),
            memory::remember_window_placements
                .run_if(not(resource_exists::<Initializing>))
                .run_if(on_timer(Duration::from_secs(1))),
            journal::journal_arrangement
                .run_if(not(resource_exists::<Initializing>))
                .run_if(on_timer(journal::CHECK_EVERY)),
            state::periodic_state_save.run_if(on_timer(Duration::from_mins(5))),
            state::cleanup_on_exit,
            script_state::periodic_script_state_save.run_if(on_timer(Duration::from_mins(5))),
            script_state::script_state_cleanup_on_exit,
        )
            .in_set(UpdateSet::Housekeeping),
    );
    app.add_systems(
        PostUpdate,
        (
            (
                systems::animate_entities,
                layout::ride_strips,
                systems::commit_window_position.run_if(not(resource_exists::<Initializing>)),
                systems::verify_window_position.run_if(not(resource_exists::<Initializing>)),
            )
                .chain(),
            (
                systems::animate_resize_entities,
                systems::commit_window_size.run_if(not(resource_exists::<Initializing>)),
            )
                .chain(),
        )
            .in_set(PostUpdateSet::Animate),
    );
    app.add_systems(
        PostUpdate,
        (
            (
                systems::update_overlays.run_if(overlays_dirty),
                (
                    crate::minimap::minimap_on_command.run_if(on_message::<Event>),
                    crate::minimap::minimap_on_swipe,
                )
                    .run_if(|config: Res<Config>| config.minimap_enabled()),
                crate::minimap::minimap_on_workspace_switch,
                crate::minimap::update_minimap.run_if(crate::minimap::minimap_active),
                systems::update_flash_messages.run_if(systems::flash_messages_active),
            )
                .chain(),
            crate::dropbar::update_drop_bar.run_if(resource_changed::<crate::dropbar::PaneDrag>),
            crate::point_mode::update_point_indicator
                .run_if(resource_changed::<crate::point_mode::PointMode>),
            crate::menubar::update_menu_bar.run_if(
                crate::menubar::menu_bar_dirty
                    .or_eager(resource_changed::<Config>)
                    .or_eager(resource_changed::<crate::menubar::MenuBarVisibility>)
                    .or_eager(resource_changed::<columns::ColumnChoices>),
            ),
        )
            .in_set(PostUpdateSet::Ui),
    );
}

/// Registers all the event triggers for the window manager.
pub fn register_triggers(app: &mut bevy::app::App) {
    app.add_systems(
        Update,
        (
            triggers::front_switched_trigger,
            triggers::mission_control_trigger,
            triggers::application_event_trigger,
            triggers::dispatch_application_messages,
            triggers::window_destroyed_trigger,
            triggers::invalidate_window_title,
            triggers::refresh_configuration_trigger,
            triggers::theme_change_trigger,
            triggers::window_resize_verifier,
        )
            .in_set(UpdateSet::Events),
    );
    app.add_systems(
        Update,
        triggers::window_focused_trigger
            .in_set(UpdateSet::Focus)
            .before(focus::fix_window_size_on_focus),
    );
    app.add_systems(
        Update,
        autofill::auto_fill_widths
            .in_set(UpdateSet::Focus)
            .after(triggers::window_focused_trigger)
            .run_if(|config: Res<Config>| config.auto_fill_width())
            .run_if(autofill::fill_inputs_changed),
    );
    app.add_observer(triggers::window_unmanaged_trigger)
        .add_observer(triggers::pad_managed_window)
        .add_observer(triggers::window_managed_trigger)
        .add_observer(triggers::window_minimized_trigger)
        .add_observer(triggers::spawn_window_trigger)
        .add_observer(triggers::send_message_trigger)
        .add_observer(triggers::window_removal_trigger)
        .add_observer(crate::minimap::minimap_on_window_removed)
        .add_observer(triggers::cleanup_timeout_trigger)
        .add_observer(restore::restore_window_state);
}

/// Marker component for the currently focused window.
#[derive(Component)]
pub struct FocusedMarker;

#[derive(Component)]
pub struct ActiveWorkspaceMarker;

/// Whether a workspace other than those active at the last call is active
/// now: a switch. A strip rebuilt with its marker (session restore does this
/// for a few seconds after launch) is the same workspace, not a switch. The
/// first call only takes note of what is active.
pub(crate) fn workspace_switched(
    active: impl Iterator<Item = crate::platform::WorkspaceId>,
    seen: &mut Option<std::collections::HashSet<crate::platform::WorkspaceId>>,
) -> bool {
    let now: std::collections::HashSet<_> = active.collect();
    let switched = seen
        .as_ref()
        .is_some_and(|seen| now.iter().any(|id| !seen.contains(id)));
    *seen = Some(now);
    switched
}

#[derive(Component)]
pub struct SelectedVirtualMarker;

#[derive(Component)]
pub struct FlashMessage(pub String);

/// A brief command explanation placed below the active display's menu bar.
#[derive(Component)]
pub struct TopCenterMessage;

/// Marker component for the currently active display.
#[derive(Component)]
pub struct ActiveDisplayMarker;

/// Marker component signifying a freshly created process, application, or window.
#[derive(Component)]
pub struct FreshMarker;

/// How long a launched process gets to finish launching and become a regular
/// app before blink stops polling it. The process is kept either way: a late
/// `finishedLaunching` or `activationPolicy` change starts the polling again.
pub const PROCESS_READY_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a freshly observed application is polled for its windows. Windows
/// it opens later still arrive through its `AXCreated` notification.
pub const APP_WINDOWS_TIMEOUT: Duration = Duration::from_secs(10);

/// Rides along with [`FreshMarker`] on a process or application blink is
/// looking at again because it may have lost track of it: the app came to the
/// front with a window blink does not know, or the system woke from sleep.
/// Anything found this way was missed, so it is reported.
#[derive(Component)]
pub struct Rechecking;

/// Marker component used to gather existing processes and windows during initialization.
#[derive(Component)]
pub struct ExistingMarker;

/// Component representing a request to reposition a window.
#[derive(Component, Debug, Deref, DerefMut)]
pub struct RepositionMarker(pub Origin);

/// Component representing a request to resize a window.
#[derive(Component, Debug, Deref, DerefMut)]
pub struct ResizeMarker(pub Size);

/// The spring carrying a window towards its [`RepositionMarker`], at sub-pixel
/// precision, so its velocity survives the target moving mid-flight.
#[derive(Component, Debug, Clone, Copy)]
pub struct MoveMotion(pub crate::motion::Spring2);

/// The spring carrying a window towards its [`ResizeMarker`].
#[derive(Component, Debug, Clone, Copy)]
pub struct ResizeMotion(pub crate::motion::Spring2);

/// Marker component indicating that windows around the marked entity need to be reshuffled.
#[derive(Component)]
pub struct ReshuffleAroundMarker;

/// Marker component requesting that the strip scroll *minimally* to keep the
/// entity's NEW layout position inside the viewport. Unlike
/// [`ReshuffleAroundMarker`], this does not anchor the entity to its old visual
/// position — if the new layout slot is already on-screen, the strip is left
/// alone and the entity is free to slide there. Only when the new slot would
/// fall off the edge does the strip scroll just enough to expose it.
#[derive(Component)]
pub struct EnsureVisibleMarker {
    /// Assign the corrected scroll directly instead of animating toward it.
    /// Needed for the one-tick-delayed correction issued after a virtual
    /// workspace restore (`show_active_workspace`): its own `ensure_visible`
    /// call is skipped on the activation tick by
    /// `ensure_visible_in_strip`'s `is_added(ActiveWorkspaceMarker)` guard,
    /// so by the time it actually runs (the next tick), it has no way to
    /// tell this apart from an ordinary reshuffle-driven correction — which
    /// must keep animating regardless of `virtual_workspace_animations`.
    /// `false` for every other caller, which should keep animating.
    pub snap: bool,
}

/// Marks a [`LayoutStrip`](crate::ecs::layout::LayoutStrip) whose offset was
/// placed deliberately by the user (`Operation::Center`, `Operation::Snap`)
/// rather than derived from a window frame. While it is present and still
/// current, `reshuffle_layout_strip` leaves the offset alone — edge invariant
/// included — for any window that is already fully visible.
///
/// Currency is a value comparison, not change detection: the animator writes
/// `Position` every frame and `layout_sizes_changed` turns that into a
/// `LayoutStrip` change, so a tick would go stale immediately. `signature`
/// holds the ordered column tops with their target widths, which survives
/// scrolling and tab reordering but not an add, remove, reorder or resize.
#[derive(Component, Debug)]
pub struct ManualStripOffset {
    pub signature: Vec<(Entity, i32)>,
}

#[derive(Component, Debug)]
pub struct Scrolling {
    pub velocity: f64,
    pub position: f64,
    /// When true, the user's fingers are on the trackpad.
    pub is_user_swiping: bool,
    /// Last time a physical swipe event was received.
    pub last_event: Duration,
}

#[derive(Component, Clone, Debug, Default, Deref, DerefMut)]
pub struct LayoutPosition(pub Origin);

#[derive(Component, Clone, Debug, Deref, DerefMut)]
pub struct Position(pub Origin);

#[derive(Component, Clone, Debug, Deref, DerefMut)]
pub struct Bounds(pub Size);

#[derive(Component, Clone, Debug, Deref, DerefMut)]
pub struct WidthRatio(pub f64);

/// Marks the strip of a window on a native macOS fullscreen Space. The window
/// has been removed from its tiled position in `layout_strip`, at `index`.
/// `order` counts up as windows go fullscreen, so those of one strip line up
/// left to right in that order past its right end, for navigation and the
/// strip map alike.
#[derive(Clone, Component, Debug)]
pub struct NativeFullscreenMarker {
    pub layout_strip: Entity,
    pub workspace_id: WorkspaceId,
    pub index: usize,
    pub order: u64,
    /// The window's size in the strip, given back when it returns there:
    /// its frame on the way out is the app's animation, not its size.
    pub size: Option<bevy::math::IVec2>,
}

/// On a window blink is taking into native fullscreen or out of it, from
/// `since` (elapsed time). Until it arrives, its moves and resizes are the
/// app animating, not a hand at its edges: following them shoved the strip
/// about and fought the animation (IINA animates its own). Ends once the
/// window is in its fullscreen strip (`entering`) or back in its own strip,
/// or after [`FULLSCREEN_TRANSITION_TIMEOUT`]. Going in, the window's frame
/// is then read; coming out it is laid out at its old size instead.
#[derive(Component)]
pub struct FullscreenTransition {
    pub since: Duration,
    pub entering: bool,
}

/// The longest a [`FullscreenTransition`] lasts, should the window never go
/// fullscreen after all.
pub const FULLSCREEN_TRANSITION_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Component)]
pub struct FullWidthMarker {
    pub width_ratio: f64,
}

/// The width of the left pin slice a strip's origin was last placed against.
/// See `sync_pinned_viewport`.
#[derive(Component, Clone, Copy, Debug)]
pub struct StripPinBasis(pub i32);

/// A window kept narrower than it wants by a pin, and the width it wants.
#[derive(Component, Clone, Copy, Debug)]
pub struct PinnedWidth {
    /// What it gets back once no pin is in the way.
    pub wanted: i32,
    /// Squeezed for the focused window, so it regrows as soon as that is over.
    /// Otherwise it is only too wide for the space a pin leaves.
    pub giving_way: bool,
}

/// Enum component indicating the unmanaged state of a window.
#[derive(Component, Debug)]
pub enum Unmanaged {
    /// The window is floating and not part of the tiling layout.
    Floating,
    /// The window is minimized.
    Minimized,
    /// The window is hidden.
    Hidden,
}

/// Marks a minimized window that was floating, so it floats again when it is
/// restored instead of joining the strip.
#[derive(Component, Debug)]
pub struct MinimizedFromFloating;

#[derive(Clone, Component, Copy, Debug)]
pub struct PreviousManagedStrip {
    pub workspace_id: WorkspaceId,
    pub virtual_index: u32,
    pub index: usize,
}

/// Wrapper component for a `ProcessApi` trait object, enabling dynamic dispatch for process-related operations within Bevy.
#[derive(Component, Deref, DerefMut)]
pub struct BProcess(pub Box<dyn ProcessApi>);

/// Component to manage a timeout, often used for delaying actions or retries.
#[derive(Component)]
pub struct Timeout {
    /// The Bevy timer instance.
    pub timer: Timer,
    /// An optional system to execute on timeout.
    pub system_id: Option<SystemId>,
    /// Optional custom expiry action. When `None`, the owning entity is
    /// despawned on timeout; when `Some`, the callback runs on the entity
    /// (e.g. removing temporary marker components without despawning the entity).
    pub on_expire: Option<fn(&mut EntityCommands)>,
}

impl Timeout {
    /// Creates a new `Timeout` with a specified duration and an optional message.
    /// The timer is set to run once.
    ///
    /// # Arguments
    ///
    /// * `duration` - The `Duration` for the timeout.
    /// * `message` - An `Option<String>` containing a message to associate with the timeout.
    ///
    /// # Returns
    ///
    /// A new `Timeout` instance.
    pub fn new(duration: Duration, message: Option<String>, commands: &mut Commands) -> Self {
        let timer = Timer::new(duration, bevy::time::TimerMode::Once);
        let system_id = message.map(|message| {
            commands.register_system(move || {
                tracing::debug!("{message}");
            })
        });
        Self {
            timer,
            system_id,
            on_expire: None,
        }
    }

    /// Creates a timeout attached to an existing entity that removes `Timeout`
    /// and `C` when the timer expires instead of despawning the entity.
    #[must_use]
    pub fn for_component<C: Component>(duration: Duration) -> Self {
        let timer = Timer::new(duration, bevy::time::TimerMode::Once);
        Self {
            timer,
            system_id: None,
            on_expire: Some(|entity_commands| {
                entity_commands.try_remove::<(Self, C)>();
            }),
        }
    }

    /// Creates a timeout for a process or application still being polled
    /// ([`FreshMarker`]): when it runs out the polling stops, but the entity,
    /// and the OS observers it holds, stay. Despawning it instead would lose
    /// the app for good, since nothing announces it again.
    pub fn for_fresh(duration: Duration, message: String, commands: &mut Commands) -> Self {
        Self {
            on_expire: Some(|entity_commands| {
                entity_commands.try_remove::<(Self, FreshMarker, Rechecking)>();
            }),
            ..Self::new(duration, Some(message), commands)
        }
    }

    /// Creates an action timeout, which oneshots a provided system id.
    pub fn callback(duration: Duration, system_id: SystemId, commands: &mut Commands) {
        let timer = Timer::new(duration, bevy::time::TimerMode::Once);
        commands.spawn(Self {
            timer,
            system_id: Some(system_id),
            on_expire: None,
        });
    }
}

/// Marks a window the user tiled by hand out of floating, so
/// [`triggers::float_focused_by_rule`] does not float it again on its next
/// focus.
#[derive(Component)]
pub struct TiledByHand;

/// Re-checks the window rule that floated a window on spawn because its
/// full-screen button read as disabled. Chromium apps disable that button on a
/// window torn off a tab strip until the tab is dropped, so the rule is asked
/// again once the mouse button comes up. Lives on its own entity, with a
/// [`Timeout`] bounding how long the window is watched.
#[derive(Component)]
pub struct FloatRuleRecheck {
    pub window: Entity,
    /// Until when, after the latest mouse-up, the rule is re-checked each frame.
    pub settle_until: Option<Duration>,
}

/// Component used as a retry mechanism for stray focus events that arrive before the target window is fully created.
#[derive(Component)]
pub struct StrayFocusEvent(pub WinID);

/// Component used as a retry mechanism when `focused_window_id()` fails during
/// an `ApplicationFrontSwitched` event (e.g. transient `kAXErrorCannotComplete`).
#[derive(Component)]
pub struct RetryFrontSwitch(pub Entity);

/// Marker component attached to a window after a keyboard focus request to
/// verify whether the application accepted or rejected focus once the settle
/// [`Timeout`] completes.
#[derive(Component)]
pub struct VerifyFocus;

#[derive(Component)]
pub struct BruteforceWindows(Task<Vec<Window>>);

#[derive(Component, Debug)]
pub enum DockPosition {
    Bottom(i32),
    Left(i32),
    Right(i32),
    Hidden,
}

#[derive(Component)]
pub struct VerifyWindowPosition {
    remaining: u8,
}

impl Default for VerifyWindowPosition {
    fn default() -> Self {
        Self { remaining: 3 }
    }
}

impl VerifyWindowPosition {
    pub fn tick(&mut self) -> bool {
        self.remaining = self.remaining.saturating_sub(1);
        self.remaining == 0
    }
}

/// Marker attached to windows after a display change so [`focus::fix_window_size_on_focus`]
/// re-reads their OS frame once when focused instead of polling AX on every focus change.
#[derive(Component)]
pub struct VerifyWindowSize;

#[derive(Deref, DerefMut, Resource)]
pub struct LowPowerMode(pub bool);

#[derive(Resource)]
pub struct SystemTheme {
    pub is_dark: bool,
}

/// Resource to control whether window reshuffling should be skipped.
#[derive(Resource)]
pub struct SkipReshuffle(pub bool);

/// Component marking a deferred reshuffle while the mouse button is held down.
/// Spawned with a `Timeout` so it auto-despawns if the mouse-up event is lost.
#[derive(Component)]
pub struct MouseHeldMarker(pub Entity);

/// Resource indicating whether Mission Control is currently active.
#[derive(Resource)]
pub struct MissionControlActive(pub bool);

/// Resource holding the `WinID` of a window that should gain focus when focus-follows-mouse is enabled.
#[derive(Resource)]
pub struct FocusFollowsMouse(pub Option<WinID>);

#[derive(Resource)]
pub struct Initializing;

/// Bevy event trigger for spawning new windows.
#[derive(BevyEvent)]
pub struct SpawnWindowTrigger(pub Vec<Window>);

#[derive(BevyEvent)]
pub struct ReadDisplayProperties(pub Entity);

#[derive(BevyEvent)]
pub struct SendMessageTrigger(pub Event);

#[derive(BevyEvent)]
pub struct RestoreWindowState;

#[derive(BevyEvent)]
pub struct RaiseWindow {
    pub entity: Entity,
    pub with_strip: bool,
}

pub trait SpawnCommandsExt {
    fn reposition_entity(&mut self, entity: Entity, origin: Origin);

    fn resize_entity(&mut self, entity: Entity, size: Size);

    fn reshuffle_around(&mut self, entity: Entity);

    fn ensure_visible(&mut self, entity: Entity);

    /// Like [`SpawnCommandsExt::ensure_visible`], but `snap` controls whether
    /// `ensure_visible_in_strip`'s correction is animated or assigned
    /// directly. Only `show_active_workspace` needs this — everyone else
    /// wants the correction to keep animating.
    fn ensure_visible_snap(&mut self, entity: Entity, snap: bool);

    fn focus_entity(&mut self, entity: Entity, raise: bool);

    fn flash_message(&mut self, message: String, duration: f32);

    fn flash_notice(&mut self, message: String);

    // Spawns a layout strip in a single place, to properly insert all components.
    fn spawn_layout_strip(
        &mut self,
        layout_strip: LayoutStrip,
        origin: Origin,
        display_entity: Entity,
        active: bool,
    ) -> EntityCommands<'_>;
}

impl SpawnCommandsExt for Commands<'_, '_> {
    #[instrument(level = Level::TRACE, skip(self))]
    fn reposition_entity(&mut self, entity: Entity, origin: Origin) {
        if let Ok(mut entity_commands) = self.get_entity(entity) {
            entity_commands.try_insert(RepositionMarker(origin));
        }
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn resize_entity(&mut self, entity: Entity, size: Size) {
        if size.x <= 0 || size.y <= 0 {
            return;
        }
        if let Ok(mut entity_commands) = self.get_entity(entity) {
            entity_commands.try_insert(ResizeMarker(size));
        }
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn reshuffle_around(&mut self, entity: Entity) {
        if let Ok(mut entity_commands) = self.get_entity(entity) {
            entity_commands.try_insert(ReshuffleAroundMarker);
        }
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn ensure_visible(&mut self, entity: Entity) {
        self.ensure_visible_snap(entity, false);
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn ensure_visible_snap(&mut self, entity: Entity, snap: bool) {
        if let Ok(mut entity_commands) = self.get_entity(entity) {
            entity_commands.try_insert(EnsureVisibleMarker { snap });
        }
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn focus_entity(&mut self, entity: Entity, raise: bool) {
        if let Ok(mut entity_commands) = self.get_entity(entity) {
            entity_commands.try_insert(FocusedMarker);
            self.trigger(focus::FocusWindow { entity, raise });
        }
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn flash_message(&mut self, message: String, duration: f32) {
        let timeout = Timeout::new(Duration::from_secs_f32(duration), None, self);
        self.spawn((timeout, FlashMessage(message)));
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn flash_notice(&mut self, message: String) {
        let timeout = Timeout::new(Duration::from_millis(1600), None, self);
        self.spawn((timeout, FlashMessage(message), TopCenterMessage));
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn spawn_layout_strip(
        &mut self,
        layout_strip: LayoutStrip,
        origin: Origin,
        display_entity: Entity,
        active: bool,
    ) -> EntityCommands<'_> {
        let mut spawned = self.spawn((layout_strip, Position(origin), ChildOf(display_entity)));
        if active {
            spawned.insert(ActiveWorkspaceMarker);
        } else {
            spawned.insert(SelectedVirtualMarker);
        }
        spawned
    }
}

/// Rebuilds the config watcher around `changed`, then re-registers every other
/// config file. Editors that save atomically (write-new-then-rename) break the
/// original watch, and since the TOML and Lua script share one watcher,
/// rebuilding it for just the changed file would otherwise silently stop the
/// other one from hot-reloading.
pub(crate) fn rewatch_configs(
    window_manager: &WindowManager,
    changed: &std::path::Path,
) -> Option<Box<dyn notify::Watcher>> {
    let mut watcher = window_manager
        .setup_config_watcher(changed)
        .inspect_err(|err| error!("watching the config '{}': {err}", changed.display()))
        .ok()?;

    let others = [
        CONFIGURATION_FILE.clone(),
        #[cfg(feature = "lua")]
        crate::config::discover_lua_file(),
    ];
    for other in others.into_iter().flatten() {
        if other == changed {
            continue;
        }
        if let Err(err) = watcher.watch(&other, notify::RecursiveMode::NonRecursive) {
            warn!("re-watching config '{}': {err}", other.display());
        }
    }
    Some(watcher)
}

/// Runs the Bevy schedule loop with each tick wrapped in an Objective-C
/// `NSAutoreleasePool`.
///
/// `MinimalPlugins`'s default `ScheduleRunnerPlugin` runs `app.update()` in a
/// bare Rust loop with no pool. While `pump_cocoa_event_loop` wraps
/// `nextEventMatchingMask` in its own pool, every Bevy system in `Startup`,
/// `PreUpdate` (after the pump), `Update`, and `PostUpdate` (`OverlayManager`,
/// `FlashMessageManager`, `MenuBarManager`, `NSScreen`, `NSWorkspace`,
/// `CoreAnimation` `CATransaction`s) runs outside that pool and would otherwise
/// push autoreleased objects into the root pool for the lifetime of the daemon.
fn autorelease_runner(mut app: BevyApp) -> bevy::app::AppExit {
    if app.plugins_state() != bevy::app::PluginsState::Cleaned {
        while app.plugins_state() == bevy::app::PluginsState::Adding {
            bevy::tasks::tick_global_task_pools_on_main_thread();
        }
        objc2::rc::autoreleasepool(|_| {
            app.finish();
            app.cleanup();
        });
    }

    loop {
        objc2::rc::autoreleasepool(|_| {
            app.update();
        });
        if let Some(exit) = app.should_exit() {
            return exit;
        }
    }
}

pub fn setup_bevy_app(sender: EventSender, receiver: Receiver<Event>) -> Result<BevyApp> {
    crate::manager::app::bound_ax_messaging_timeout()?;

    let window_manager: Box<dyn WindowManagerApi> = Box::new(WindowManagerOS::new(sender.clone()));

    // Discover (or create) the Lua init script first: whether it exists decides
    // whether the TOML path runs at all, so it has to be settled before
    // `CONFIGURATION_FILE` is first read.
    #[cfg(feature = "lua")]
    let lua_path = crate::config::ensure_lua_file()
        .inspect_err(|err| warn!("preparing Lua script: {err}"))
        .ok()
        .flatten();

    // With an init.lua there is no TOML at all, so watch whichever config files
    // actually exist. Both feed the same `ConfigRefresh` event.
    let toml_path = CONFIGURATION_FILE.as_deref();
    #[cfg(feature = "lua")]
    let primary = toml_path.or(lua_path.as_deref());
    #[cfg(not(feature = "lua"))]
    let primary = toml_path;
    let primary = primary.ok_or_else(|| {
        crate::errors::Error::InvalidConfig("no configuration file to watch".to_string())
    })?;

    #[cfg_attr(not(feature = "lua"), allow(unused_mut))]
    let mut watcher = window_manager.setup_config_watcher(primary)?;

    #[cfg(feature = "lua")]
    if let Some(path) = &lua_path
        && path.as_path() != primary
        && let Err(err) = watcher.watch(path, notify::RecursiveMode::NonRecursive)
    {
        warn!("watching Lua script '{}': {err}", path.display());
    }

    let mut app = BevyApp::new();

    app.add_plugins(MinimalPlugins)
        // `add_message`, not `init_resource`: the latter never registers the
        // buffer with bevy's `MessageRegistry`, so it's never double-buffered
        // and grows unbounded instead — every event lived for the process's
        // lifetime. Messages now live two frames, which every reader here
        // tolerates: readers gated on `not_swiping` or IPC subscribers would
        // rather drop a missed frame than act on a backlog.
        .add_message::<Event>()
        .insert_resource(Time::<Virtual>::from_max_delta(Duration::from_secs(10)))
        .insert_resource(WindowManager(window_manager))
        .insert_resource(SkipReshuffle(false))
        .insert_resource(SystemTheme {
            is_dark: crate::util::is_dark_mode(),
        })
        .insert_resource(MissionControlActive(false))
        .insert_resource(FocusFollowsMouse(None))
        .insert_resource(Initializing)
        .insert_non_send(watcher)
        .add_plugins(mouse::MouseEventsPlugin)
        .add_plugins(scroll::ScrollEventsPlugin)
        .add_plugins(workspace::WorkspaceEventsPlugin)
        .add_plugins(layout::LayoutEventsPlugin)
        .add_plugins(focus::FocusEventsPlugin)
        .add_plugins(display::DisplayEventsPlugin)
        .add_plugins((register_triggers, register_systems, register_commands));

    // Run every schedule inline rather than fanning systems out across the task
    // pool: the task-pool handoff measured ~45% of main-thread time against
    // ~16% actually spent on accessibility calls, dropping to ~10% once
    // inlined. The expensive systems here all take `&mut Window` and are
    // already mutually exclusive, so the fan-out bought little; genuine
    // parallelism (`par_iter_mut`) still goes through `ComputeTaskPool`
    // directly. `First`/`Last` are included even though unused because an
    // empty schedule still costs a task-pool scope per frame.
    for label in [
        First.intern(),
        PreUpdate.intern(),
        Update.intern(),
        PostUpdate.intern(),
        Last.intern(),
    ] {
        app.edit_schedule(label, |schedule| {
            schedule.set_executor(SingleThreadedExecutor::new());
        });
    }

    app.set_runner(autorelease_runner);

    crate::menubar::load_menu_bar_preference(&mut app);
    columns::load_column_choices(&mut app);
    let menu_events = sender.clone();
    let mut platform_callbacks = PlatformCallbacks::new(sender);
    let initial_config = platform_callbacks.setup_handlers()?;
    let mtm = platform_callbacks.main_thread_marker;
    let minimap_manager = crate::minimap::MinimapManager::new(mtm, menu_events.clone());
    app.insert_non_send(platform_callbacks)
        .insert_non_send(OverlayManager::new(mtm))
        .insert_non_send(FlashMessageManager::new(mtm))
        .insert_non_send(minimap_manager)
        .insert_non_send(crate::dropbar::DropBarManager::new(mtm))
        .insert_non_send(crate::point_mode::PointIndicatorManager::new(mtm))
        .insert_non_send(receiver);

    // `CONFIGURATION_FILE` is `None` exactly when an `init.lua` took the TOML
    // file out of play, so copied rules have to be written in Lua instead.
    app.insert_resource(if CONFIGURATION_FILE.is_none() {
        SnippetDialect::Lua
    } else {
        SnippetDialect::Toml
    });

    if let Some(previous_state) = BlinkState::load_from_file(&BlinkState::default_state_file_path())
    {
        app.insert_resource(previous_state);
    }

    // Overwrites the empty store `register_commands` put there, which is what
    // the mock harness keeps: only the real app reads the user's file.
    app.insert_resource(script_state::ScriptStateStore::load());

    // Do not insert this in mocks.
    app.insert_resource(LowPowerMode(false));

    // Start the Lua worker and install its hot-reload plugin (kept out of the
    // mock harness). A missing/broken script falls back to an empty runtime so
    // the watcher can still pick up a later fix. `spawn` blocks until the
    // script finishes loading, so its keybinds are published before the event
    // tap can see a keypress.
    #[cfg(feature = "lua")]
    if let Some(path) = lua_path {
        // `blink.bind` resolves chords on the worker, and the layout-aware
        // keymap behind that goes through Carbon/TIS — must capture it here,
        // on the main thread, before the worker can ask for it.
        crate::config::prime_virtual_keymap();
        // The worker caches the script state store and watches this stamp to
        // know when its copy is stale — including when the writer was a client
        // rather than the script itself.
        let revision = app
            .world()
            .resource::<script_state::ScriptStateStore>()
            .revision_handle();
        let worker = lua::LuaWorker::spawn(lua::LuaSource::Path(path.clone()), revision);
        // A script that called `blink.setup{...}` is authoritative: insert its
        // config now, before `app.run()`, so it exists ahead of the Startup
        // schedule and wins over the TOML `InitialConfig` (see
        // `gather_initial_processes`). Without `setup`, the TOML config is used.
        if let Some(config) = worker.built_config() {
            app.insert_resource(config);
        }
        app.insert_resource(worker);
        app.insert_resource(lua::LuaScriptPath(path));
        app.add_plugins(lua::LuaPlugin {});
    }

    crate::menubar::setup_menu_bar(&mut app, mtm, menu_events, &initial_config);

    Ok(app)
}

struct WindowProperties {
    params: Vec<WindowParams>,
}

impl WindowProperties {
    pub fn new(app: &Application, window: &Window, config: &Config) -> Self {
        let bundle_id = app.bundle_id().unwrap_or_default();
        let title = window.title().unwrap_or_default();
        // ponytail: a transient AX failure here yields None, so rules keyed on
        // role/subrole silently miss this window and are never re-matched.
        // Retry the match once the role becomes readable if this bites.
        let role = window.role().ok();
        let subrole = window.subrole().ok();
        let fullscreenable = window.fullscreenable().ok();
        let params = config.find_window_properties(
            &title,
            &bundle_id,
            role.as_deref(),
            subrole.as_deref(),
            fullscreenable,
        );
        Self { params }
    }

    pub fn floating(&self) -> bool {
        self.params
            .iter()
            .find_map(|props| props.floating)
            .unwrap_or(false)
    }

    pub fn insertion(&self) -> Option<usize> {
        self.params.iter().find_map(|props| props.index)
    }

    pub fn dont_focus(&self) -> bool {
        self.params
            .iter()
            .find_map(|props| props.dont_focus)
            .unwrap_or(false)
    }

    pub fn border_radius(&self) -> Option<f64> {
        self.params.iter().find_map(|p| p.border_radius)
    }

    pub fn grid_ratios(&self) -> Option<(f64, f64, f64, f64)> {
        self.params.iter().find_map(WindowParams::grid_ratios)
    }

    pub fn passthrough_keys(&self) -> Vec<(u8, Modifiers)> {
        self.params
            .iter()
            .flat_map(|p| p.passthrough_keys().to_vec())
            .collect::<Vec<_>>()
    }

    pub fn width_ratio(&self, focused_ratio: Option<f64>) -> Option<f64> {
        self.params
            .iter()
            .find_map(|props| props.width)
            .map(|width| width.ratio(focused_ratio))
    }

    pub fn fixed_width_ratio(&self) -> Option<f64> {
        match self.params.iter().find_map(|props| props.width) {
            Some(InitialWindowWidth::Ratio(ratio)) => Some(ratio),
            _ => None,
        }
    }

    pub fn vertical_padding(&self) -> i32 {
        self.params
            .iter()
            .find_map(|props| props.vertical_padding)
            .unwrap_or(0)
    }

    pub fn horizontal_padding(&self) -> i32 {
        self.params
            .iter()
            .find_map(|props| props.horizontal_padding)
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::SystemTheme;
    use crate::{config::Config, tests::TestHarness};
    use bevy::prelude::*;

    fn overlays_last_run(harness: &TestHarness) -> bevy::ecs::change_detection::Tick {
        let target = IntoSystem::into_system(crate::ecs::systems::update_overlays).system_type();
        let schedules = harness.app.world().resource::<Schedules>();
        let mut systems = schedules.get(PostUpdate).unwrap().systems().unwrap();
        systems
            .find(|(_, system)| system.system_type() == target)
            .map(|(_, system)| system.get_last_run())
            .unwrap()
    }

    fn border_config(enabled: bool) -> Config {
        Config::try_from(&*format!(
            "[options]\n[bindings]\n[decorations.active.border]\nenabled = {enabled}"
        ))
        .unwrap()
    }

    #[test]
    fn overlays_rerun_on_theme_and_config_changes_only() {
        let mut harness = TestHarness::new()
            .with_config(border_config(true))
            .with_windows(1);
        harness
            .world()
            .insert_resource(SystemTheme { is_dark: false });
        harness.advance(Duration::from_secs(1));

        let overlay_runs_after = |harness: &mut TestHarness, change: &dyn Fn(&mut World)| {
            let before = overlays_last_run(harness);
            change(harness.world());
            harness.app.update();
            overlays_last_run(harness) != before
        };

        assert!(!overlay_runs_after(&mut harness, &|_| {}), "idle frame");
        assert!(overlay_runs_after(&mut harness, &|world| {
            world.resource_mut::<SystemTheme>().is_dark = true;
        }));
        assert!(
            !overlay_runs_after(&mut harness, &|_| {}),
            "idle frame after theme change"
        );
        assert!(overlay_runs_after(&mut harness, &|world| {
            world.insert_resource(border_config(true));
        }));
        assert!(overlay_runs_after(&mut harness, &|world| {
            world.insert_resource(border_config(false));
        }));
        assert!(
            !overlay_runs_after(&mut harness, &|world| {
                world.resource_mut::<SystemTheme>().is_dark = false;
            }),
            "theme change while disabled"
        );
    }

    #[test]
    fn overlays_run_without_system_theme() {
        let mut harness = TestHarness::new()
            .with_config(border_config(true))
            .with_windows(1);
        harness.advance(Duration::from_secs(1));
        assert!(harness.world().get_resource::<SystemTheme>().is_none());

        let before = overlays_last_run(&harness);
        harness.world().insert_resource(border_config(true));
        harness.app.update();
        assert_ne!(overlays_last_run(&harness), before);
    }
}

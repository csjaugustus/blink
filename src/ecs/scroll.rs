use bevy::app::{App, Plugin, PreUpdate, Update};
use bevy::ecs::entity::Entity;
use bevy::ecs::message::{Message, MessageReader, MessageWriter};
use bevy::ecs::query::{With, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::schedule::IntoScheduleConfigs as _;
use bevy::ecs::schedule::SystemCondition as _;
use bevy::ecs::system::{Commands, Local, Populated, Res, ResMut, Single};
use bevy::math::IRect;
use bevy::time::Time;
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use tracing::{Level, instrument};

use crate::commands::{Command, Direction, Operation};
use crate::config::Config;
use crate::config::swipe::{PagingConfig, SwipeGestureDirection, focus_direction};
use crate::ecs::layout::{Column, LayoutStrip};
use crate::ecs::params::{ActiveDisplay, Windows};
use crate::ecs::{
    ActiveWorkspaceMarker, ManualStripOffset, MissionControlActive, Position, PreUpdateSet,
    RepositionMarker, Scrolling, SendMessageTrigger, SpawnCommandsExt, UpdateSet,
};
use crate::errors::Result;
use bevy::ecs::schedule::common_conditions::on_message;

use crate::events::{Event, InputEvent};
use crate::manager::{Origin, Window, WindowManager};
use crate::platform::Modifiers;
use crate::util::round_px;

pub struct ScrollEventsPlugin;

const PAGE_GESTURE_TIMEOUT: Duration = Duration::from_millis(150);

/// One gesture-earned focus step, routed to [`crate::commands::command_move_focus`].
#[derive(Message, Debug, Clone)]
pub(crate) struct PageFocusRequest {
    pub(crate) direction: Direction,
    pub(crate) generation: u64,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum PageInFlight {
    Dispatched,
    AwaitingFocus {
        target: Entity,
        deadline: Option<Duration>,
    },
}

#[derive(Default, Resource)]
pub(crate) struct PageGestureState {
    accumulated_cm: f64,
    pending: VecDeque<(Direction, u64)>,
    pub(crate) in_flight: Option<PageInFlight>,
    last_event: Option<Duration>,
    active: bool,
    config: Option<PagingConfig>,
    /// Steps earned since the fingers went down, for `pages_per_swipe`.
    earned_this_swipe: u64,
    pub(crate) generation: u64,
}

impl PageGestureState {
    pub(crate) fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.accumulated_cm = 0.0;
        self.pending.clear();
        self.in_flight = None;
        self.last_event = None;
        self.active = false;
        self.earned_this_swipe = 0;
    }

    fn has_work(&self) -> bool {
        self.active || !self.pending.is_empty() || self.in_flight.is_some()
    }

    pub(crate) fn await_focus(&mut self, target: Entity) {
        self.in_flight = Some(PageInFlight::AwaitingFocus {
            target,
            deadline: None,
        });
    }

    fn earn_steps(
        &mut self,
        threshold_cm: f64,
        gesture_direction: SwipeGestureDirection,
        per_swipe: Option<u64>,
    ) {
        let travel = self.accumulated_cm.abs();
        if travel < threshold_cm {
            return;
        }
        let direction = focus_direction(gesture_direction, self.accumulated_cm);
        // Saturating float-to-integer conversion bounds an implausibly large
        // gesture while preserving the earned count for normal device input.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let earned = (travel / threshold_cm).floor() as u64;
        let remainder = travel % threshold_cm;
        self.accumulated_cm = self.accumulated_cm.signum() * remainder;
        // Past this swipe's allowance, the rest of the swipe moves nothing.
        let steps = match per_swipe {
            Some(limit) => earned.min(limit.saturating_sub(self.earned_this_swipe)),
            None => earned,
        };
        if steps == 0 {
            self.accumulated_cm = 0.0;
            return;
        }
        self.earned_this_swipe = self.earned_this_swipe.saturating_add(steps);
        if let Some((last_direction, count)) = self.pending.back_mut()
            && *last_direction == direction
            && let Some(merged) = count.checked_add(steps)
        {
            *count = merged;
            return;
        }
        self.pending.push_back((direction, steps));
    }

    fn next_step(&mut self) -> Option<Direction> {
        let (direction, count) = self.pending.front_mut()?;
        let direction = direction.clone();
        *count -= 1;
        if *count == 0 {
            self.pending.pop_front();
        }
        Some(direction)
    }
}

fn paging_enabled(config: Res<Config>, state: Res<PageGestureState>) -> bool {
    config.swipe_gesture_paging() || state.has_work() || state.config.as_ref().is_some_and(|c| c.0)
}

fn paging_active(config: Res<Config>, state: Res<PageGestureState>) -> bool {
    state.has_work()
        || (!config.swipe_gesture_paging() && state.config.as_ref().is_some_and(|c| c.0))
}

#[cfg(test)]
mod paging_tests {
    use super::*;

    #[test]
    fn large_swipe_preserves_every_earned_step_without_expanding_the_queue() {
        let mut state = PageGestureState {
            accumulated_cm: 80.5,
            ..Default::default()
        };
        state.earn_steps(2.0, SwipeGestureDirection::Natural, None);
        assert_eq!(state.pending.len(), 1);
        assert!((state.accumulated_cm - 0.5).abs() < f64::EPSILON);

        let expected = focus_direction(SwipeGestureDirection::Natural, 1.0);
        for _ in 0..40 {
            assert_eq!(state.next_step(), Some(expected.clone()));
        }
        assert_eq!(state.next_step(), None);
    }

    #[test]
    fn a_swipe_limited_to_one_page_moves_one_window_however_far_it_goes() {
        let mut state = PageGestureState {
            accumulated_cm: 9.0,
            ..Default::default()
        };
        let direction = focus_direction(SwipeGestureDirection::Natural, 1.0);
        state.earn_steps(2.0, SwipeGestureDirection::Natural, Some(1));
        assert_eq!(state.next_step(), Some(direction.clone()));
        assert_eq!(state.next_step(), None, "one window, not four");

        // Still the same swipe: more travel earns nothing.
        state.accumulated_cm = 6.0;
        state.earn_steps(2.0, SwipeGestureDirection::Natural, Some(1));
        assert_eq!(state.next_step(), None);
        assert_eq!(state.accumulated_cm, 0.0);

        // The next swipe gets its one window.
        state.reset();
        state.accumulated_cm = 2.5;
        state.earn_steps(2.0, SwipeGestureDirection::Natural, Some(1));
        assert_eq!(state.next_step(), Some(direction));
    }

    #[test]
    fn in_flight_focus_keeps_paging_system_active_after_finger_lift() {
        let state = PageGestureState {
            in_flight: Some(PageInFlight::Dispatched),
            ..Default::default()
        };
        assert!(state.has_work());
    }
}

/// Upper bound on the timestep used to *advance* the strip.
///
/// `Time::<Virtual>` is deliberately given a 10s `max_delta` (see [`crate::ecs`])
/// so `elapsed()` keeps tracking wall-clock across a stalled frame — the
/// finger-lift timeout below depends on that. It is the wrong bound for
/// integration: a frame delayed by a blocking AX round trip would otherwise
/// advance the strip by `velocity * dt * viewport_width` in one step and slam
/// it into the far clamp bound. Integrate at most one 30fps frame per update,
/// however long the frame actually took.
const MAX_STEP_SECS: f64 = 1.0 / 30.0;

/// Lower bound on the timestep used to *derive* a velocity from a gesture delta.
///
/// Here the true delta is what we want — a backlog drained after a stall really
/// does represent that much finger travel over that much time. The hazard is
/// the opposite one: on a catch-up frame `dt` approaches zero, and
/// `gesture_delta / dt` diverges.
const MIN_STEP_SECS: f64 = 1.0 / 1000.0;

/// The on-screen strip, its origin, and the scroll state being applied to it.
type ScrollingStrip<'w, 's> = Single<
    'w,
    's,
    (
        &'static LayoutStrip,
        &'static mut Position,
        &'static mut Scrolling,
    ),
    (With<ActiveWorkspaceMarker>, Without<Window>),
>;

impl Plugin for ScrollEventsPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<PageGestureState>();
        app.add_message::<PageFocusRequest>();
        let mission_control_inactive = |mission_control: Option<Res<MissionControlActive>>| {
            mission_control.is_none_or(|active| !active.0)
        };

        app.add_systems(
            PreUpdate,
            paging_gesture
                .in_set(PreUpdateSet::Demux)
                .after(super::systems::demux_input_events)
                .run_if(mission_control_inactive)
                .run_if(paging_enabled)
                .run_if(on_message::<InputEvent>.or_else(paging_active)),
        );

        // Only the two gesture systems are gated on an input event. The rest of
        // the chain (inertia, snap force, integrator) must keep running after
        // the fingers stop sending events, since that's when they take over.
        app.add_systems(
            Update,
            (
                vertical_swipe_gesture
                    .run_if(mission_control_inactive)
                    .run_if(on_message::<InputEvent>),
                (
                    swipe_gesture
                        .run_if(mission_control_inactive)
                        .run_if(on_message::<InputEvent>),
                    apply_inertia,
                    apply_snap_force,
                    scrolling_integrator,
                    apply_scrolling_constraints,
                    swiping_timeout,
                )
                    .chain(),
            )
                .in_set(UpdateSet::Input),
        );
    }
}

fn paging_gesture(
    mut messages: MessageReader<InputEvent>,
    active_workspace: Single<Entity, With<ActiveWorkspaceMarker>>,
    config: Res<Config>,
    time: Res<Time>,
    mut state: ResMut<PageGestureState>,
    mut events: MessageWriter<PageFocusRequest>,
    mut commands: Commands,
) {
    let current_config = config.swipe_paging_config();
    if state.config.as_ref() != Some(&current_config) {
        state.reset();
        state.config = Some(current_config.clone());
    }
    if !current_config.0 {
        return;
    }

    if state
        .last_event
        .is_some_and(|last| time.elapsed().abs_diff(last) > PAGE_GESTURE_TIMEOUT)
    {
        state.accumulated_cm = 0.0;
        state.last_event = None;
        state.active = false;
        state.earned_this_swipe = 0;
    }

    for InputEvent(event) in messages.read() {
        match event {
            Event::TouchpadDown => {
                state.reset();
                state.active = true;
            }
            Event::TouchpadUp => {
                state.accumulated_cm = 0.0;
                state.last_event = None;
                state.active = false;
                state.earned_this_swipe = 0;
            }
            Event::Swipe {
                distance_cm,
                fingers,
                ..
            } if Some(*fingers) == current_config.1 => {
                state.last_event = Some(time.elapsed());
                state.active = true;
                if !distance_cm.is_finite() {
                    continue;
                }
                state.accumulated_cm += *distance_cm;
                if !state.accumulated_cm.is_finite() {
                    state.accumulated_cm = 0.0;
                    continue;
                }
                commands.entity(*active_workspace).try_remove::<Scrolling>();
                state.earn_steps(current_config.3, current_config.2.clone(), current_config.5);
            }
            Event::Swipe { .. } => state.reset(),
            _ => {}
        }
    }

    if state.in_flight.is_none()
        && let Some(direction) = state.next_step()
    {
        state.in_flight = Some(PageInFlight::Dispatched);
        events.write(PageFocusRequest {
            direction,
            generation: state.generation,
        });
    }
}

#[instrument(level = Level::TRACE, skip_all)]
fn swipe_gesture(
    mut messages: MessageReader<InputEvent>,
    active_display: ActiveDisplay,
    mut active_workspace: Single<
        (Entity, &Position, Option<&mut Scrolling>),
        With<ActiveWorkspaceMarker>,
    >,
    time: Res<Time>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let swipe_sensitivity = config.swipe_sensitivity();
    let mut total_delta = 0.0;
    let mut gesture_delta = 0.0;
    let mut touchpad_down = false;
    let mut has_scroll_event = false;
    let mut has_gesture_event = false;

    // Normalization: Touchpad deltas are typically small fractions.
    // Scroll wheel deltas can be larger. We scale it down slightly
    // to match the "feel" of a finger swipe.
    const SCROLL_SCALE_UPPER: f64 = 0.15;
    const SCROLL_SCALE_LOWER: f64 = 0.005;
    const SCROLL_FULL_RANGE: f64 = 2.0;
    let scroll_scale = SCROLL_SCALE_LOWER
        + ((SCROLL_SCALE_UPPER - SCROLL_SCALE_LOWER) / SCROLL_FULL_RANGE) * swipe_sensitivity;

    for InputEvent(event) in messages.read() {
        match event {
            Event::TouchpadDown => {
                touchpad_down = true;
                total_delta = 0.0;
            }
            Event::Scroll { delta } => {
                total_delta += *delta * scroll_scale;
                has_scroll_event = true;
            }
            Event::Swipe { delta, fingers, .. }
                if config
                    .swipe_gesture_fingers()
                    .is_some_and(|fingers_configured| fingers_configured == *fingers)
                    && !config.swipe_gesture_paging() =>
            {
                total_delta += delta;
                gesture_delta += delta;
                has_scroll_event = true;
                has_gesture_event = true;
            }
            _ => (),
        }
    }

    if !touchpad_down && !has_scroll_event {
        return;
    }

    let (entity, position, scrolling) = &mut *active_workspace;

    // The user is driving the strip by hand now, so an earlier deliberate
    // placement (center, snap) no longer describes where they want it.
    if let Ok(mut entity_commands) = commands.get_entity(*entity) {
        entity_commands.try_remove::<ManualStripOffset>();
    }

    if touchpad_down && let Some(scrolling) = scrolling.as_mut() {
        scrolling.velocity = 0.0;
        scrolling.is_user_swiping = true;
        scrolling.last_event = time.elapsed();
    }

    if has_scroll_event {
        let viewport_width = f64::from(active_display.bounds().width());
        let direction_modifier = match config.swipe_gesture_direction() {
            SwipeGestureDirection::Natural => -1.0,
            SwipeGestureDirection::Reversed => 1.0,
        };

        // Floored, not capped: dividing by the real elapsed time is correct
        // here, but a catch-up frame can drive `dt` arbitrarily close to zero.
        let dt = time.delta_secs_f64().max(MIN_STEP_SECS);
        let new_velocity = if has_gesture_event {
            gesture_delta * swipe_sensitivity / dt
        } else {
            0.0
        };

        if let Some(scrolling) = scrolling.as_mut() {
            // Native modifier-scroll events already include macOS momentum.
            // Add synthetic inertia only for raw multi-finger gestures.
            scrolling.velocity = if has_gesture_event {
                // Smoothen gesture velocity changes using EMA.
                0.3 * new_velocity + 0.7 * scrolling.velocity
            } else {
                0.0
            };
            scrolling.is_user_swiping = true;
            scrolling.last_event = time.elapsed();
            scrolling.position +=
                total_delta * viewport_width * direction_modifier * swipe_sensitivity;
        } else if let Ok(mut entity_commands) = commands.get_entity(*entity) {
            entity_commands.try_insert(Scrolling {
                velocity: new_velocity,
                position: f64::from(position.0.x)
                    + total_delta * viewport_width * direction_modifier * swipe_sensitivity,
                is_user_swiping: true,
                last_event: time.elapsed(),
            });
        }
    }
}

/// Each column's layout x and width, the input to [`snap_targets`].
fn column_spans(strip: &LayoutStrip, windows: &Windows) -> Vec<(i32, i32)> {
    strip
        .all_columns()
        .into_iter()
        .filter_map(|entity| {
            let x = windows.layout_position(entity)?.0.x;
            let width = windows.moving_frame(entity).map_or(0, |f| f.width());
            Some((x, width))
        })
        .collect()
}

/// Strip offsets that leave a column flush left, centred, or flush right in
/// `viewport`. With `centred_only`, just the centred ones — the `auto_center`
/// pull.
fn snap_targets(columns: &[(i32, i32)], viewport: &IRect, centred_only: bool) -> Vec<i32> {
    let center = viewport.center().x;
    columns
        .iter()
        .flat_map(|&(x, width)| {
            let centred = center - (x + width / 2);
            if centred_only {
                vec![centred]
            } else {
                vec![viewport.min.x - x, centred, viewport.max.x - (x + width)]
            }
        })
        .collect()
}

/// The sign the integrator applies to `Scrolling::velocity`.
fn gesture_direction_modifier(config: &Config) -> f64 {
    match config.swipe_gesture_direction() {
        SwipeGestureDirection::Natural => -1.0,
        SwipeGestureDirection::Reversed => 1.0,
    }
}

/// Where the remaining momentum would leave the strip on its own: the
/// integrator moves `velocity * width * direction` per second while
/// `apply_inertia` decays the velocity at `deceleration` per second.
fn projected_rest(scroll: &Scrolling, viewport_width: f64, config: &Config) -> f64 {
    scroll.position
        + scroll.velocity * viewport_width * gesture_direction_modifier(config)
            / config.swipe_deceleration()
}

/// The target closest to `offset`, if there are any.
fn nearest_snap_target(offset: i32, targets: &[i32]) -> Option<i32> {
    targets
        .iter()
        .copied()
        .min_by_key(|target| (offset - target).abs())
}

#[instrument(level = Level::TRACE, skip_all)]
pub(super) fn swiping_timeout(
    strips: Populated<(Entity, &LayoutStrip, &Position, &mut Scrolling)>,
    active_display: ActiveDisplay,
    windows: Windows,
    config: Res<Config>,
    time: Res<Time>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    const FINGER_LIFT_THRESHOLD: Duration = Duration::from_millis(50);
    const MIN_VELOCITY_PX: f64 = 5.0;
    // Predicts the distance the integrator is about to move, so it has to use
    // the same bounded step the integrator does.
    let dt = time.delta_secs_f64().min(MAX_STEP_SECS);
    let viewport_width = f64::from(active_display.bounds().width());

    for (entity, strip, position, mut scroll) in strips {
        if time.elapsed().abs_diff(scroll.last_event) > FINGER_LIFT_THRESHOLD {
            scroll.is_user_swiping = false;

            if scroll.velocity.abs() * dt * viewport_width < MIN_VELOCITY_PX
                && let Ok(mut entity_commands) = commands.get_entity(entity)
            {
                entity_commands.try_remove::<Scrolling>();

                // The snap force may not have closed the gap before momentum
                // ran out, so finish the settle as an animated reposition.
                if config.swipe_snap() {
                    let viewport = active_display.actual_bounds(&config);
                    let targets = snap_targets(&column_spans(strip, &windows), &viewport, false);
                    let get_window_frame = |entity| windows.moving_frame(entity);
                    let rest = projected_rest(&scroll, f64::from(viewport.width()), &config);
                    if let Some(target) =
                        nearest_snap_target(round_px(rest), &targets).and_then(|target| {
                            clamp_viewport_offset(
                                target,
                                strip,
                                &windows,
                                &get_window_frame,
                                &viewport,
                                &config,
                            )
                        })
                        && target != position.x
                    {
                        entity_commands
                            .try_insert(RepositionMarker(Origin::new(target, position.y)));
                    }
                }
            }
            if let Some(point) = window_manager.cursor_position() {
                commands.trigger(SendMessageTrigger(Event::MouseMoved {
                    point,
                    modifiers: Modifiers::empty(),
                }));
            }
        }
    }
}

#[instrument(level = Level::TRACE, skip_all)]
fn apply_inertia(
    mut strips: Populated<(Entity, &mut Scrolling), With<LayoutStrip>>,
    time: Res<Time>,
    config: Res<Config>,
) {
    let dt = time.delta_secs_f64();
    for (_, mut scroll) in &mut strips {
        if scroll.is_user_swiping {
            continue;
        }

        if scroll.velocity.abs() > 0.001 {
            // Unbounded on purpose: decay is monotonic toward zero, so a long
            // frame can only shed more momentum, never overshoot. After a stall
            // that is what we want.
            let decay_rate = config.swipe_deceleration();
            scroll.velocity *= (-decay_rate * dt).exp();
        } else {
            scroll.velocity = 0.0;
        }
    }
}

#[instrument(level = Level::TRACE, skip_all)]
fn apply_snap_force(
    mut strip: Single<(&LayoutStrip, &Position, &mut Scrolling)>,
    active_display: ActiveDisplay,
    windows: Windows,
    config: Res<Config>,
    time: Res<Time>,
) {
    const CENTER_MAGNETIC_FORCE: f64 = 10.0;
    const SNAP_DISPLAY_RATIO: f64 = 0.45;

    let viewport = active_display.actual_bounds(&config);
    let (strip, position, ref mut scroll) = *strip;

    if config.swipe_snap() {
        if scroll.is_user_swiping {
            return;
        }
        let width = f64::from(viewport.width());
        let rest = projected_rest(scroll, width, &config);

        let targets = snap_targets(&column_spans(strip, &windows), &viewport, false);
        if let Some(target) = nearest_snap_target(round_px(rest), &targets) {
            // Re-aim the glide so the same decay lands it on the target. Run
            // every frame, this also corrects the drift of the discrete steps.
            scroll.velocity = (f64::from(target) - scroll.position) * config.swipe_deceleration()
                / (width * gesture_direction_modifier(&config));
        }
        return;
    }

    if !config.auto_center() {
        return;
    }

    let snap_threshold = SNAP_DISPLAY_RATIO * f64::from(viewport.width());
    if scroll.is_user_swiping || scroll.velocity.abs() > 0.5 {
        return;
    }

    let targets = snap_targets(&column_spans(strip, &windows), &viewport, true);
    let target_offset = nearest_snap_target(position.x, &targets).unwrap_or(position.x);

    let dist_to_snap = f64::from(position.x - target_offset);
    if dist_to_snap.abs() < snap_threshold {
        // This is an exponential approach, and it only pulls *toward* the
        // target while the factor stays under 1. Past that it overshoots to the
        // far side; at a 10s delta it would fling the strip 100x the distance
        // the wrong way. Clamping the factor rather than `dt` keeps that true
        // for any timestep and any `CENTER_MAGNETIC_FORCE`.
        let approach = (time.delta_secs_f64() * CENTER_MAGNETIC_FORCE).min(1.0);
        scroll.position -= dist_to_snap * approach;
    }
}

#[instrument(level = Level::TRACE, skip_all)]
fn scrolling_integrator(
    mut strip: Single<&mut Scrolling, With<LayoutStrip>>,
    time: Res<Time>,
    active_display: ActiveDisplay,
    config: Res<Config>,
) {
    let dt = time.delta_secs_f64().min(MAX_STEP_SECS);
    let viewport = active_display.actual_bounds(&config);
    let viewport_width = f64::from(viewport.width());

    // Direction modifier: Natural moves strip left (negative offset) for positive delta (finger left)
    let direction_modifier = match config.swipe_gesture_direction() {
        SwipeGestureDirection::Natural => -1.0,
        SwipeGestureDirection::Reversed => 1.0,
    };

    let scroll = &mut *strip;
    if scroll.velocity.abs() > 0.0001 {
        scroll.position += scroll.velocity * dt * viewport_width * direction_modifier;
    }
}

#[instrument(level = Level::TRACE, skip_all)]
fn apply_scrolling_constraints(
    mut strip: ScrollingStrip,
    active_display: ActiveDisplay,
    windows: Windows,
    config: Res<Config>,
    mut commands: Commands,
) {
    let viewport = active_display.actual_bounds(&config);
    let (strip, ref mut position, ref mut scroll) = *strip;

    let get_window_frame = |entity| windows.moving_frame(entity);
    if let Some(clamped_offset) = clamp_viewport_offset(
        round_px(scroll.position),
        strip,
        &windows,
        &get_window_frame,
        &viewport,
        &config,
    ) {
        // An outward gesture at a clamp must still reach the edge window,
        // even when the previously focused window remains on screen.
        let edge_target =
            if scroll.is_user_swiping && scroll.position < f64::from(clamped_offset) - 1.0 {
                strip.last().ok().and_then(|column| column.top())
            } else if scroll.is_user_swiping && scroll.position > f64::from(clamped_offset) + 1.0 {
                strip.first().ok().and_then(|column| column.top())
            } else {
                None
            };
        position.x = clamped_offset;
        scroll.position = f64::from(clamped_offset);

        // Use layout coordinates: native frames can lag behind the gesture.
        // Keep focus stable until its window's centre leaves the viewport.
        if let Some((_, focused)) = windows.focused()
            && strip.contains(focused)
            && !strip.is_pinned(focused)
        {
            let center_x = |entity| {
                let layout = windows.layout_position(entity)?;
                let frame = windows.moving_frame(entity)?;
                Some(layout.x + clamped_offset + frame.width() / 2)
            };
            let visible_target = || {
                strip
                    .columns()
                    .filter_map(Column::top)
                    .filter_map(|entity| center_x(entity).map(|x| (entity, x)))
                    .filter(|(_, x)| *x >= viewport.min.x && *x < viewport.max.x)
                    .min_by_key(|(_, x)| (x - viewport.center().x).abs())
                    .map(|(entity, _)| entity)
            };
            let target = edge_target.or_else(|| {
                center_x(focused)
                    .is_some_and(|x| x < viewport.min.x || x >= viewport.max.x)
                    .then(visible_target)
                    .flatten()
            });
            if let Some(target) = target.filter(|target| *target != focused) {
                commands.focus_entity(target, false);
            }
        }
    } else {
        scroll.velocity = 0.0;
    }
}

#[instrument(level = Level::TRACE, skip_all)]
fn clamp_viewport_offset<W>(
    current_offset: i32,
    layout_strip: &LayoutStrip,
    windows: &Windows,
    get_window_frame: &W,
    viewport: &IRect,
    config: &Config,
) -> Option<i32>
where
    W: Fn(Entity) -> Option<IRect>,
{
    let total_strip_width = layout_strip
        .last()
        .ok()
        .and_then(|column| column.top())
        .and_then(|entity| {
            windows
                .layout_position(entity)
                .zip(get_window_frame(entity))
        })
        .map(|(position, frame)| position.x + frame.width())?;

    let continuous_swipe = config.continuous_swipe();
    let strip_position = |column: Result<Column>| {
        column
            .ok()
            .and_then(|column| column.top())
            .and_then(|entity| windows.layout_position(entity))
            .map(|position| position.0.x)
    };

    let left_snap = strip_position(layout_strip.last());
    // NOTE: this snaps to the second window on purpose.
    // For a single colum workspace this will return None
    let right_snap = strip_position(layout_strip.get(1));

    Some(
        if continuous_swipe && let Some((left_snap, right_snap)) = left_snap.zip(right_snap) {
            // Allow to scroll away until the last or first window snaps.
            current_offset.clamp(viewport.min.x - left_snap, viewport.max.x - right_snap)
        } else if viewport.width() < total_strip_width {
            // Snap the strip directly to the edges.
            current_offset.clamp(viewport.max.x - total_strip_width, viewport.min.x)
        } else {
            // Snap the strip directly to the edges.
            current_offset.clamp(viewport.min.x, viewport.max.x - total_strip_width)
        },
    )
}

#[derive(Default)]
struct VerticalGestureState {
    accumulated: f64,
    last_event: Option<Instant>,
    fired: bool,
}

#[instrument(level = Level::TRACE, skip_all)]
fn vertical_swipe_gesture(
    mut messages: MessageReader<InputEvent>,
    active_display: ActiveDisplay,
    config: Res<Config>,
    mut commands: Commands,
    mut state: Local<VerticalGestureState>,
) {
    const GESTURE_TIMEOUT: Duration = Duration::from_millis(150);

    if active_display.fullscreen().is_some() {
        return;
    }

    // Reset state when the gesture times out (fingers lifted).
    if let Some(last) = state.last_event
        && last.elapsed() > GESTURE_TIMEOUT
    {
        state.accumulated = 0.0;
        state.fired = false;
    }

    for InputEvent(event) in messages.read() {
        match event {
            Event::VerticalScrollTick { delta } => {
                switch_virtual_workspace(*delta, &config, &mut commands);
            }
            Event::VerticalSwipe { delta, fingers }
                if config
                    .swipe_gesture_fingers()
                    .is_some_and(|fingers_configured| fingers_configured == *fingers) =>
            {
                state.last_event = Some(Instant::now());

                if !state.fired {
                    state.accumulated += delta;
                }
            }
            _ => {}
        }
    }

    // Threshold needs to be high enough that incidental vertical movement
    // during horizontal swipes doesn't trigger a workspace switch.
    let threshold = 0.15 / config.swipe_sensitivity();
    if state.accumulated.abs() >= threshold {
        switch_virtual_workspace(state.accumulated, &config, &mut commands);
        state.accumulated = 0.0;
        state.fired = true;
    }
}

fn switch_virtual_workspace(delta: f64, config: &Config, commands: &mut Commands) {
    let physical_finger_direction = if delta > 0.0 {
        Direction::South
    } else {
        Direction::North
    };
    let direction = match config.swipe_gesture_direction() {
        SwipeGestureDirection::Natural => physical_finger_direction.reverse(),
        SwipeGestureDirection::Reversed => physical_finger_direction,
    };
    commands.trigger(SendMessageTrigger(Event::Command {
        command: Command::Window(Operation::Virtual(direction)),
    }));
}

#[cfg(test)]
mod snap_tests {
    use super::*;

    const VIEWPORT: IRect = IRect {
        min: bevy::math::IVec2::new(0, 0),
        max: bevy::math::IVec2::new(1000, 800),
    };

    #[test]
    fn every_column_offers_left_centre_and_right() {
        let columns = [(0, 400), (400, 600)];
        assert_eq!(
            snap_targets(&columns, &VIEWPORT, false),
            vec![0, 300, 600, -400, -200, 0]
        );
        assert_eq!(snap_targets(&columns, &VIEWPORT, true), vec![300, -200]);
    }

    #[test]
    fn nearest_target_wins() {
        let targets = [0, 300, 600, -400, -200];
        assert_eq!(nearest_snap_target(-260, &targets), Some(-200));
        assert_eq!(nearest_snap_target(420, &targets), Some(300));
        assert_eq!(nearest_snap_target(10, &[]), None);
    }
}

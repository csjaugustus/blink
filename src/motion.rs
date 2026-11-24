//! Pure motion math: a critically damped spring stepped in closed form.
//!
//! Each step solves the spring exactly over the frame's time, so the motion is
//! the same however irregularly frames arrive. Velocity carries over when the
//! target moves, so a second key press mid-glide bends the same motion toward
//! the new target instead of restarting it.

use bevy::math::Vec2;

/// Position and velocity of a spring, in the caller's units (points, points/s).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SpringState {
    pub position: f64,
    pub velocity: f64,
}

/// Steps a critically damped spring with angular frequency `omega` (rad/s)
/// towards `target` over `dt` seconds.
///
/// Critically damped: `x(t) = e^(-ωt) (x0 + (ωx0 + v0) t)` with `x` measured
/// from the target. It never overshoots and settles in about `4.7 / ω`
/// seconds to within 5% of the distance.
#[must_use]
pub fn step(state: SpringState, target: f64, omega: f64, dt: f64) -> SpringState {
    if !(omega.is_finite() && omega > 0.0) || dt <= 0.0 {
        return state;
    }
    let x0 = state.position - target;
    let v0 = state.velocity;
    let decay = (-omega * dt).exp();
    let b = omega * x0 + v0;
    SpringState {
        position: target + decay * (x0 + b * dt),
        velocity: decay * (v0 - omega * b * dt),
    }
}

/// A spring moving in two dimensions, one independent spring per axis.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Spring2 {
    pub position: Vec2,
    pub velocity: Vec2,
}

impl Spring2 {
    #[must_use]
    pub fn at_rest(position: Vec2) -> Self {
        Self {
            position,
            velocity: Vec2::ZERO,
        }
    }

    /// Steps both axes towards `target`.
    #[must_use]
    #[allow(
        clippy::cast_possible_truncation,
        reason = "screen coordinates are well within f32's range"
    )]
    pub fn step(self, target: Vec2, omega: f64, dt: f64) -> Self {
        let axis = |position: f32, velocity: f32, target: f32| {
            step(
                SpringState {
                    position: f64::from(position),
                    velocity: f64::from(velocity),
                },
                f64::from(target),
                omega,
                dt,
            )
        };
        let x = axis(self.position.x, self.velocity.x, target.x);
        let y = axis(self.position.y, self.velocity.y, target.y);
        Self {
            position: Vec2::new(x.position as f32, y.position as f32),
            velocity: Vec2::new(x.velocity as f32, y.velocity as f32),
        }
    }

    /// Whether the spring has visibly arrived: within `tolerance` of `target`
    /// and slow enough to cover less than that in `1 / omega` seconds, so a
    /// fast pass through the target never counts.
    #[must_use]
    #[allow(
        clippy::cast_possible_truncation,
        reason = "a frequency in rad/s, well within f32's range"
    )]
    pub fn settled(&self, target: Vec2, omega: f64, tolerance: f32) -> bool {
        let omega = (omega as f32).max(f32::EPSILON);
        (target - self.position).length() <= tolerance
            && self.velocity.length() / omega <= tolerance
    }
}

/// A spring for a single value that also remembers its target, for UI
/// elements (the minimap marker, its fade) that are aimed and then left to
/// settle frame by frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Animated {
    state: SpringState,
    target: f64,
    omega: f64,
}

impl Animated {
    /// A value resting at `value`. `duration` is roughly how long a move takes
    /// to look finished, in seconds.
    #[must_use]
    pub fn new(value: f64, duration: f64) -> Self {
        Self {
            state: SpringState {
                position: value,
                velocity: 0.0,
            },
            target: value,
            omega: omega_for(duration),
        }
    }

    #[must_use]
    pub fn value(&self) -> f64 {
        self.state.position
    }

    #[must_use]
    pub fn target(&self) -> f64 {
        self.target
    }

    /// Aims at `target`, keeping the current position and velocity, and takes about `duration` seconds from here on, so
    /// one edge of a shape can lead and the other trail.
    pub fn aim_over(&mut self, target: f64, duration: f64) {
        self.target = target;
        self.omega = omega_for(duration);
    }

    /// Jumps straight to `value` and stops there.
    pub fn snap(&mut self, value: f64) {
        self.state = SpringState {
            position: value,
            velocity: 0.0,
        };
        self.target = value;
    }

    /// Advances by `dt` seconds. Returns whether it is still moving.
    pub fn tick(&mut self, dt: f64) -> bool {
        if self.settled() {
            return false;
        }
        self.state = step(self.state, self.target, self.omega, dt);
        if self.settled() {
            self.snap(self.target);
            return false;
        }
        true
    }

    #[must_use]
    pub fn settled(&self) -> bool {
        const TOLERANCE: f64 = 0.01;
        (self.state.position - self.target).abs() <= TOLERANCE
            && self.state.velocity.abs() / self.omega <= TOLERANCE
    }
}

/// The angular frequency of a critically damped spring that looks done after
/// about `duration` seconds, taken as covering 99% of the distance
/// (`e^(-ωt)(1 + ωt) = 0.01` at `ωt ≈ 6.64`).
#[must_use]
pub fn omega_for(duration: f64) -> f64 {
    6.64 / duration.max(1e-3)
}

#[cfg(test)]
mod tests {
    use super::{Animated, Spring2, SpringState, omega_for, step};
    use bevy::math::Vec2;

    #[test]
    fn steps_compose_into_one_long_step() {
        let start = SpringState {
            position: 0.0,
            velocity: 120.0,
        };
        let whole = step(start, 100.0, 28.0, 0.2);
        let mut parts = start;
        for _ in 0..20 {
            parts = step(parts, 100.0, 28.0, 0.01);
        }
        assert!((whole.position - parts.position).abs() < 1e-9);
        assert!((whole.velocity - parts.velocity).abs() < 1e-9);
    }

    #[test]
    fn never_overshoots_from_rest() {
        let mut state = SpringState::default();
        for _ in 0..200 {
            state = step(state, 100.0, 28.0, 1.0 / 120.0);
            assert!(state.position <= 100.0 + 1e-9);
        }
        assert!((state.position - 100.0).abs() < 0.01);
    }

    #[test]
    fn retargeting_keeps_velocity() {
        let mut spring = Spring2::at_rest(Vec2::ZERO);
        for _ in 0..5 {
            spring = spring.step(Vec2::new(100.0, 0.0), 28.0, 1.0 / 60.0);
        }
        let moving = spring.velocity.x;
        assert!(moving > 0.0);
        // A new, further target picks up from the same speed.
        let next = spring.step(Vec2::new(300.0, 0.0), 28.0, 0.0);
        assert!((next.velocity.x - moving).abs() < f32::EPSILON);
    }

    #[test]
    fn a_huge_frequency_lands_in_one_frame() {
        let spring = Spring2::at_rest(Vec2::ZERO).step(Vec2::new(500.0, -200.0), 2e6, 1.0 / 30.0);
        assert!(spring.settled(Vec2::new(500.0, -200.0), 2e6, 0.5));
    }

    #[test]
    fn animated_settles_in_about_its_duration() {
        let mut value = Animated::new(0.0, 0.2);
        value.aim_over(1.0, 0.2);
        let mut elapsed = 0.0;
        while value.tick(1.0 / 120.0) {
            elapsed += 1.0 / 120.0;
            assert!(elapsed < 1.0, "never settled");
        }
        assert!((value.value() - 1.0).abs() < f64::EPSILON);
        assert!(elapsed > 0.1 && elapsed < 0.4, "took {elapsed}");
        assert!((omega_for(0.2) - 33.2).abs() < 1e-9);
    }
}

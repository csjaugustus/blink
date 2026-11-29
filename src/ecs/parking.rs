//! Keeps the windows of workspaces that are not on screen out of sight.
//!
//! A workspace's windows are parked in the corner of the display while
//! another one is shown. Some apps put a window back where they think it
//! belongs on their own, Electron apps when screen parameters change for
//! instance, and it then sits over the workspace you are looking at. Such a
//! window is parked again. An app that keeps putting it back wins after
//! [`MAX_REPARKS`] tries within [`REPARK_SPAN`]: blink stops fighting it until
//! the window has been left alone for that long.
//!
//! Inspired by spaceman's parking drift handling.

use std::time::Duration;

use bevy::ecs::change_detection::DetectChangesMut;
use bevy::ecs::component::Component;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::query::{Changed, Has, With, Without};
use bevy::ecs::system::{Commands, Populated, Query, Res};
use bevy::math::IRect;
use bevy::time::Time;
use tracing::{debug, warn};

use crate::config::Config;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::{
    ActiveWorkspaceMarker, Bounds, DockPosition, LayoutPosition, Position, RepositionMarker,
    Scrolling,
};
use crate::manager::{Display, Window};

/// How many times a window is parked again before its app is left to it.
pub(crate) const MAX_REPARKS: u8 = 3;
/// The span those tries are counted over.
pub(crate) const REPARK_SPAN: Duration = Duration::from_secs(60);
/// How much of a window has to show, each way, to count as in the way rather
/// than parked: well over the slivers parking leaves on screen.
const VISIBLE_SIDE: i32 = 40;

/// How often a window has been parked again lately.
#[derive(Component, Debug)]
pub(crate) struct Reparks {
    count: u8,
    since: Duration,
}

/// Whether `frame` shows enough inside `viewport` to be in the way.
pub(crate) fn in_view(frame: IRect, viewport: IRect) -> bool {
    let visible = frame.intersect(viewport);
    !visible.is_empty() && visible.width() >= VISIBLE_SIDE && visible.height() >= VISIBLE_SIDE
}

/// Counts one more try at `now`, starting over once the last run of tries is
/// older than [`REPARK_SPAN`]. Returns whether to park the window again.
fn try_again(reparks: &mut Reparks, now: Duration) -> bool {
    if now.saturating_sub(reparks.since) > REPARK_SPAN {
        reparks.count = 0;
        reparks.since = now;
    }
    reparks.count = reparks.count.saturating_add(1);
    reparks.count <= MAX_REPARKS
}

type MovedWindows<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static Position,
        &'static Bounds,
        &'static mut LayoutPosition,
        Option<&'static mut Reparks>,
    ),
    (
        Changed<Position>,
        With<Window>,
        Without<RepositionMarker>,
        Without<LayoutStrip>,
    ),
>;

/// Parks again any window of a workspace that is not on screen which moved
/// into view, by laying it out with its strip once more.
pub(crate) fn repark_drifted_windows(
    mut moved: MovedWindows,
    strips: Query<(
        &LayoutStrip,
        Has<ActiveWorkspaceMarker>,
        Has<Scrolling>,
        &ChildOf,
    )>,
    displays: Query<(&Display, Option<&DockPosition>)>,
    config: Res<Config>,
    time: Res<Time>,
    mut commands: Commands,
) {
    let now = time.elapsed();
    for (entity, Position(origin), Bounds(size), mut layout_position, reparks) in &mut moved {
        let Some((_, _, _, child_of)) = strips
            .iter()
            .find(|(strip, active, scrolling, _)| !active && !scrolling && strip.contains(entity))
        else {
            continue;
        };
        let Ok((display, dock)) = displays.get(child_of.parent()) else {
            continue;
        };
        let viewport = display.actual_display_bounds(dock, &config);
        if !in_view(IRect::from_corners(*origin, *origin + *size), viewport) {
            continue;
        }

        let again = if let Some(mut reparks) = reparks {
            try_again(&mut reparks, now)
        } else {
            commands.entity(entity).try_insert(Reparks {
                count: 1,
                since: now,
            });
            true
        };
        if again {
            debug!("window {entity} of a hidden workspace moved into view, parking it again");
            layout_position.set_changed();
        } else {
            warn!("window {entity} keeps moving into view from a hidden workspace; leaving it be");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_REPARKS, REPARK_SPAN, Reparks, in_view, try_again};
    use bevy::math::{IRect, IVec2};
    use std::time::Duration;

    #[test]
    fn a_parked_sliver_is_out_of_the_way() {
        let viewport = IRect::new(0, 25, 1440, 900);
        let corner = IVec2::new(1430, 890);
        assert!(!in_view(
            IRect::from_corners(corner, corner + IVec2::new(800, 600)),
            viewport
        ));
        assert!(in_view(IRect::new(200, 100, 1000, 700), viewport));
    }

    #[test]
    fn gives_up_after_a_few_tries_and_starts_over_later() {
        let mut reparks = Reparks {
            count: 1,
            since: Duration::ZERO,
        };
        for _ in 1..MAX_REPARKS {
            assert!(try_again(&mut reparks, Duration::from_secs(1)));
        }
        assert!(!try_again(&mut reparks, Duration::from_secs(2)));
        let later = REPARK_SPAN + Duration::from_secs(5);
        assert!(try_again(&mut reparks, later), "left alone long enough");
    }
}

//! Lets a window an app recreates take back the column of the one it replaced.
//!
//! Some apps do not keep a window across a change of state: they close it and
//! straight away open a new one in the same spot. Taken at face value that is
//! a column closing, the strip sliding shut, and a new window opening beside
//! whatever has focus at the default width. Instead, the slot a lone window
//! leaves is remembered for [`HOLD`]; a new window of the same process opening
//! at the same frame in that time goes back into that column, as wide as the
//! old one was. Close and reopen usually arrive together, so the strip is
//! back as it was before anything moves on screen.
//!
//! Inspired by spaceman's pending rebinding of logical windows.

use std::time::Duration;

use bevy::ecs::entity::Entity;
use bevy::ecs::query::Has;
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{Commands, Query, Res, ResMut, SystemParam};
use bevy::math::IRect;
use bevy::time::Time;
use tracing::debug;

use crate::ecs::layout::LayoutStrip;
use crate::ecs::{ActiveWorkspaceMarker, SpawnCommandsExt};
use crate::manager::Window;
use crate::platform::Pid;

/// How long a closed window's column is kept for a replacement.
pub(crate) const HOLD: Duration = Duration::from_secs(1);
/// How far a replacement may open from where the old window was, in points.
const FRAME_MATCH_TOLERANCE: i32 = 8;
/// Closed slots remembered at once.
const MAX_SLOTS: usize = 16;

/// The column a lone window left behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClosedSlot {
    pub pid: Pid,
    pub frame: IRect,
    pub strip: Entity,
    pub column: usize,
    pub closed_at: Duration,
}

#[derive(Debug, Default, Resource)]
pub(crate) struct ClosedSlots {
    slots: Vec<ClosedSlot>,
}

impl ClosedSlots {
    /// Remembers a slot, dropping any too old to be claimed.
    pub(crate) fn remember(&mut self, slot: ClosedSlot) {
        self.forget_stale(slot.closed_at);
        if self.slots.len() >= MAX_SLOTS {
            self.slots.remove(0);
        }
        self.slots.push(slot);
    }

    /// The slot a new window of `pid` opening at `frame` at `now` takes back:
    /// the most recent one of the same process at the same frame.
    pub(crate) fn claim(&mut self, now: Duration, pid: Pid, frame: IRect) -> Option<ClosedSlot> {
        self.forget_stale(now);
        let close = |a: IRect, b: IRect| {
            (a.min - b.min).abs().max_element() <= FRAME_MATCH_TOLERANCE
                && (a.size() - b.size()).abs().max_element() <= FRAME_MATCH_TOLERANCE
        };
        let index = self
            .slots
            .iter()
            .rposition(|slot| slot.pid == pid && close(slot.frame, frame))?;
        let slot = self.slots.remove(index);
        // Later slots of the same strip sat to the right of this one; the
        // column it takes back pushes them along again.
        for other in &mut self.slots {
            if other.strip == slot.strip && other.column >= slot.column {
                other.column += 1;
            }
        }
        Some(slot)
    }

    fn forget_stale(&mut self, now: Duration) {
        self.slots
            .retain(|slot| now.saturating_sub(slot.closed_at) <= HOLD);
    }
}

/// The closed slots with the clock they run on, for placing new windows.
#[derive(SystemParam)]
pub(crate) struct Replacements<'w> {
    slots: Option<ResMut<'w, ClosedSlots>>,
    time: Res<'w, Time>,
}

impl Replacements<'_> {
    /// Puts a new `window` back into the column of the window it replaces,
    /// as wide as that one was, if it replaces one. Returns whether that
    /// column is on the workspace on screen.
    pub(crate) fn take_back(
        &mut self,
        entity: Entity,
        window: &Window,
        workspaces: &mut Query<(Entity, &mut LayoutStrip, Has<ActiveWorkspaceMarker>)>,
        commands: &mut Commands,
    ) -> Option<bool> {
        let now = self.time.elapsed();
        let slot = self
            .slots
            .as_mut()?
            .claim(now, window.pid().ok()?, window.frame())?;
        let (_, mut strip, active) = workspaces.get_mut(slot.strip).ok()?;
        debug!(
            "window {entity} replaces a closed one, back into column {}",
            slot.column
        );
        if slot.column < strip.len() {
            strip.insert_at(slot.column, entity);
        } else {
            strip.append(entity);
        }
        commands.resize_entity(entity, slot.frame.size());
        Some(active)
    }
}

#[cfg(test)]
mod tests {
    use super::{ClosedSlot, ClosedSlots, HOLD};
    use bevy::ecs::entity::Entity;
    use bevy::math::{IRect, IVec2};
    use std::time::Duration;

    fn frame(x: i32) -> IRect {
        IRect::from_corners(IVec2::new(x, 25), IVec2::new(x + 700, 900))
    }

    fn slot(pid: i32, x: i32, column: usize, at_ms: u64) -> ClosedSlot {
        ClosedSlot {
            pid,
            frame: frame(x),
            strip: Entity::PLACEHOLDER,
            column,
            closed_at: Duration::from_millis(at_ms),
        }
    }

    #[test]
    fn the_same_process_at_the_same_spot_takes_the_column_back() {
        let mut slots = ClosedSlots::default();
        slots.remember(slot(7, 700, 1, 0));
        let ms = Duration::from_millis;
        assert_eq!(slots.claim(ms(50), 8, frame(700)), None, "another process");
        assert_eq!(slots.claim(ms(50), 7, frame(1500)), None, "somewhere else");
        assert_eq!(slots.claim(ms(50), 7, frame(703)), Some(slot(7, 700, 1, 0)));
        assert_eq!(slots.claim(ms(60), 7, frame(700)), None, "claimed once");
    }

    #[test]
    fn a_slot_is_held_only_briefly() {
        let mut slots = ClosedSlots::default();
        slots.remember(slot(7, 700, 1, 0));
        let late = HOLD + Duration::from_millis(1);
        assert_eq!(slots.claim(late, 7, frame(700)), None);
    }

    #[test]
    fn taking_a_column_back_shifts_later_slots_along() {
        let mut slots = ClosedSlots::default();
        // Columns 1 and 2 closed; 2 became 1 once 1 was gone.
        slots.remember(slot(7, 0, 1, 0));
        slots.remember(slot(7, 700, 1, 10));
        let ms = Duration::from_millis;
        assert_eq!(slots.claim(ms(20), 7, frame(0)).map(|s| s.column), Some(1));
        assert_eq!(
            slots.claim(ms(20), 7, frame(700)).map(|s| s.column),
            Some(2)
        );
    }
}

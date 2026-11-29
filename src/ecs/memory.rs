//! Per-app memory of where each app's windows lived, so an app that quits and
//! comes straight back (an update, a crash, a restart) gets its windows back
//! on the workspaces and in the columns they were in.
//!
//! Window identity (process, window number) does not survive a relaunch, so
//! the memory keys on the bundle identifier and records, per app, each tiled
//! window's workspace, column and frame. A relaunched app's new windows claim
//! those placements: one whose frame matches a remembered frame first, then in
//! the order they open.
//!
//! Only a quick relaunch recalls: the app quit at most [`RELAUNCH`] before it
//! started again, and its windows open within [`RECALL`] of that. An app you
//! open later opens where you are. blink's own restarts are left to session
//! restore. Placements are recorded only once an app's windows have stayed
//! put for [`SETTLE`], so an app closing its windows one by one as it quits
//! never overwrites what it had.
//!
//! Inspired by spaceman's `window_memory`.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::query::Added;
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{Commands, Populated, Query, Res, ResMut, SystemParam};
use bevy::math::IRect;
use bevy::time::Time;
use tracing::debug;

use crate::ecs::layout::LayoutStrip;
use crate::ecs::{Bounds, Position};
use crate::manager::{Application, Window};
use crate::platform::{Pid, WorkspaceId};

/// How soon after quitting an app has to start again for its windows to be
/// recalled.
pub(crate) const RELAUNCH: Duration = Duration::from_secs(30);
/// How long after a relaunch its windows may still claim placements.
pub(crate) const RECALL: Duration = Duration::from_secs(60);
/// How long an app's windows have to stay put before they are remembered.
pub(crate) const SETTLE: Duration = Duration::from_secs(10);
/// Apps restore saved frames with small adjustments, so a remembered frame
/// matches within this many points.
const FRAME_MATCH_TOLERANCE: i32 = 8;
/// Windows remembered per app.
const MAX_WINDOWS_PER_APP: usize = 32;
/// Apps remembered at once; the least recently recorded is dropped.
const MAX_APPS: usize = 128;

/// Where one window lived.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Placement {
    pub workspace: WorkspaceId,
    pub virtual_index: u32,
    pub column: usize,
    pub frame: IRect,
}

/// An app's windows that are still settling, and since when.
#[derive(Debug)]
struct Pending {
    placements: Vec<Placement>,
    since: Duration,
}

/// A relaunched app whose new windows are claiming its placements.
#[derive(Debug)]
struct Recall {
    placements: Vec<Placement>,
    claimed: Vec<bool>,
    started: Duration,
}

#[derive(Debug, Default, Resource)]
pub(crate) struct WindowMemory {
    /// Settled placements by bundle identifier, with when each was recorded.
    apps: HashMap<String, (Vec<Placement>, Duration)>,
    pending: HashMap<String, Pending>,
    /// Apps seen running at the last look.
    running: HashSet<String>,
    /// When each app was last seen to quit.
    quit_at: HashMap<String, Duration>,
    recalls: HashMap<Pid, Recall>,
}

impl WindowMemory {
    /// Takes in where every running app's tiled windows are at `now`,
    /// remembering each app's placements once they have settled, and noting
    /// the apps that quit since the last look.
    pub(crate) fn observe(
        &mut self,
        now: Duration,
        running: HashSet<String>,
        mut current: HashMap<String, Vec<Placement>>,
    ) {
        for quit in self.running.difference(&running) {
            debug!("window memory: {quit} quit");
            self.quit_at.insert(quit.clone(), now);
            self.pending.remove(quit);
        }
        self.running = running;
        self.quit_at
            .retain(|_, quit| now.saturating_sub(*quit) <= RELAUNCH);
        self.recalls
            .retain(|_, recall| now.saturating_sub(recall.started) <= RECALL);

        for (bundle, placements) in &mut current {
            placements.truncate(MAX_WINDOWS_PER_APP);
            let pending = self
                .pending
                .entry(bundle.clone())
                .or_insert_with(|| Pending {
                    placements: Vec::new(),
                    since: now,
                });
            if pending.placements != *placements {
                pending.placements.clone_from(placements);
                pending.since = now;
                continue;
            }
            let settled = now.saturating_sub(pending.since) >= SETTLE;
            let known = self
                .apps
                .get(bundle)
                .is_some_and(|(known, _)| known == placements);
            if settled && !placements.is_empty() && !known {
                debug!(
                    "window memory: remembering {} window(s) of {bundle}",
                    placements.len()
                );
                self.apps.insert(bundle.clone(), (placements.clone(), now));
            }
        }
        // An app whose windows all closed keeps what it had for next time.
        self.pending
            .retain(|bundle, _| current.contains_key(bundle));

        while self.apps.len() > MAX_APPS {
            let Some(oldest) = self
                .apps
                .iter()
                .min_by_key(|(_, (_, recorded))| *recorded)
                .map(|(bundle, _)| bundle.clone())
            else {
                break;
            };
            self.apps.remove(&oldest);
        }
    }

    /// A process of `bundle` started at `now`: if the app quit just before,
    /// its windows will claim their old placements as they open.
    pub(crate) fn launched(&mut self, now: Duration, pid: Pid, bundle: &str) {
        let quick = self
            .quit_at
            .get(bundle)
            .is_some_and(|quit| now.saturating_sub(*quit) <= RELAUNCH);
        let Some((placements, _)) = self.apps.get(bundle).filter(|_| quick) else {
            return;
        };
        debug!(
            "window memory: {bundle} relaunched, recalling {} window(s)",
            placements.len()
        );
        self.recalls.insert(
            pid,
            Recall {
                claimed: vec![false; placements.len()],
                placements: placements.clone(),
                started: now,
            },
        );
    }

    /// The placement a new window of `pid` opening at `frame` takes back, if
    /// its app is being recalled: the first unclaimed one with a matching
    /// frame, or else the first unclaimed one.
    pub(crate) fn claim(&mut self, now: Duration, pid: Pid, frame: IRect) -> Option<Placement> {
        let recall = self.recalls.get_mut(&pid)?;
        if now.saturating_sub(recall.started) > RECALL {
            self.recalls.remove(&pid);
            return None;
        }
        let close = |a: IRect, b: IRect| {
            (a.min - b.min).abs().max_element() <= FRAME_MATCH_TOLERANCE
                && (a.size() - b.size()).abs().max_element() <= FRAME_MATCH_TOLERANCE
        };
        let unclaimed = |index: &usize| !recall.claimed[*index];
        let index = (0..recall.placements.len())
            .filter(unclaimed)
            .find(|&index| close(recall.placements[index].frame, frame))
            .or_else(|| (0..recall.placements.len()).find(unclaimed))?;
        recall.claimed[index] = true;
        Some(recall.placements[index])
    }
}

/// Where a new window goes, as far as the memory is concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Recalled {
    /// Not a relaunched app's window, or nothing left to claim.
    Nothing,
    /// Into this column of the active strip, where it lived.
    Here(usize),
    /// Back to the workspace it lived on, out of sight.
    SentAway,
}

/// The window memory with the clock it runs on, for placing new windows.
#[derive(SystemParam)]
pub(crate) struct Recollection<'w> {
    memory: Option<ResMut<'w, WindowMemory>>,
    time: Res<'w, Time>,
}

impl Recollection<'_> {
    /// Claims a placement for a new `window` about to go into the active
    /// `strip`: its old column if it lived there, or else a move back to its
    /// old workspace, as long as one window stays behind to keep the view.
    pub(crate) fn place(
        &mut self,
        entity: Entity,
        window: &Window,
        strip: &LayoutStrip,
        commands: &mut Commands,
    ) -> Recalled {
        let now = self.time.elapsed();
        let Some(place) = self
            .memory
            .as_mut()
            .zip(window.pid().ok())
            .and_then(|(memory, pid)| memory.claim(now, pid, window.frame()))
        else {
            return Recalled::Nothing;
        };
        if place.workspace == strip.id() && place.virtual_index == strip.virtual_index {
            return if place.column < strip.len() {
                Recalled::Here(place.column)
            } else {
                Recalled::Nothing
            };
        }
        if strip.len() == 0 {
            return Recalled::Nothing;
        }
        let Ok(mut entity_commands) = commands.get_entity(entity) else {
            return Recalled::Nothing;
        };
        debug!(
            "window memory: {entity} goes back to workspace {}",
            place.virtual_index
        );
        entity_commands.try_insert(crate::ecs::workspace::VirtualMoveMarker {
            target_virtual_index: place.virtual_index,
            move_focus: crate::commands::MoveFocus::Stay,
            column: Some(place.column),
        });
        Recalled::SentAway
    }
}

/// Every running app's tiled windows, by bundle, in the order of the strips
/// and their columns.
pub(crate) fn remember_window_placements(
    strips: Query<&LayoutStrip>,
    windows: Query<(&Position, &Bounds, &ChildOf), bevy::ecs::query::With<Window>>,
    apps: Query<&Application>,
    time: Res<Time>,
    mut memory: ResMut<WindowMemory>,
) {
    let bundle_of = |entity: Entity| {
        apps.get(entity)
            .ok()
            .and_then(|app: &Application| app.bundle_id())
    };
    let running = apps
        .iter()
        .filter_map(|app: &Application| app.bundle_id())
        .collect();
    let mut current: HashMap<String, Vec<Placement>> = HashMap::new();
    let mut strips = strips.iter().collect::<Vec<_>>();
    strips.sort_by_key(|strip| (strip.id(), strip.virtual_index));
    for strip in strips {
        for (column, windows_in_column) in strip.columns().enumerate() {
            for entity in windows_in_column.window_iter() {
                let Ok((Position(origin), Bounds(size), child_of)) = windows.get(entity) else {
                    continue;
                };
                let Some(bundle) = bundle_of(child_of.parent()) else {
                    continue;
                };
                current.entry(bundle).or_default().push(Placement {
                    workspace: strip.id(),
                    virtual_index: strip.virtual_index,
                    column,
                    frame: IRect::from_corners(*origin, *origin + *size),
                });
            }
        }
    }
    memory.observe(time.elapsed(), running, current);
}

/// Starts recalling the placements of apps that relaunched straight after
/// quitting.
pub(crate) fn recall_relaunched_apps(
    launched: Populated<&Application, Added<Application>>,
    time: Res<Time>,
    mut memory: ResMut<WindowMemory>,
) {
    for app in &launched {
        if let Some(bundle) = app.bundle_id() {
            memory.launched(time.elapsed(), app.pid(), &bundle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Placement, RECALL, RELAUNCH, SETTLE, WindowMemory};
    use bevy::math::{IRect, IVec2};
    use std::collections::{HashMap, HashSet};
    use std::time::Duration;

    const APP: &str = "com.example.editor";

    fn frame(x: i32) -> IRect {
        IRect::from_corners(IVec2::new(x, 0), IVec2::new(x + 800, 600))
    }

    fn placed(virtual_index: u32, column: usize, x: i32) -> Placement {
        Placement {
            workspace: 1,
            virtual_index,
            column,
            frame: frame(x),
        }
    }

    fn secs(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    fn look(memory: &mut WindowMemory, at: u64, placements: &[Placement]) {
        let running: HashSet<String> = if placements.is_empty() {
            HashSet::new()
        } else {
            HashSet::from([APP.to_string()])
        };
        let current = if placements.is_empty() {
            HashMap::new()
        } else {
            HashMap::from([(APP.to_string(), placements.to_vec())])
        };
        memory.observe(secs(at), running, current);
    }

    /// Two windows that sat still long enough, then the app quit at `quit`.
    fn settled_then_quit(quit: u64) -> WindowMemory {
        let mut memory = WindowMemory::default();
        let windows = [placed(0, 2, 0), placed(3, 0, 900)];
        look(&mut memory, 0, &windows);
        look(&mut memory, SETTLE.as_secs(), &windows);
        look(&mut memory, quit, &[]);
        memory
    }

    #[test]
    fn a_quick_relaunch_gets_its_windows_back() {
        let mut memory = settled_then_quit(20);
        memory.launched(secs(25), 42, APP);
        // The second window comes back first, at its old frame.
        assert_eq!(
            memory.claim(secs(26), 42, frame(903)),
            Some(placed(3, 0, 900))
        );
        assert_eq!(
            memory.claim(secs(26), 42, frame(5000)),
            Some(placed(0, 2, 0))
        );
        assert_eq!(
            memory.claim(secs(27), 42, frame(0)),
            None,
            "no more remembered"
        );
    }

    #[test]
    fn an_app_opened_later_opens_where_you_are() {
        let mut memory = settled_then_quit(20);
        let later = 20 + RELAUNCH.as_secs() + 1;
        look(&mut memory, later, &[]);
        memory.launched(secs(later), 42, APP);
        assert_eq!(memory.claim(secs(later), 42, frame(0)), None);
    }

    #[test]
    fn windows_opening_long_after_the_relaunch_are_left_alone() {
        let mut memory = settled_then_quit(20);
        memory.launched(secs(21), 42, APP);
        let late = 21 + RECALL.as_secs() + 1;
        assert_eq!(memory.claim(secs(late), 42, frame(0)), None);
    }

    #[test]
    fn closing_windows_while_quitting_does_not_overwrite_the_memory() {
        let mut memory = WindowMemory::default();
        let windows = [placed(0, 0, 0), placed(1, 0, 900)];
        look(&mut memory, 0, &windows);
        look(&mut memory, 10, &windows);
        // One window closes a moment before the app goes.
        look(&mut memory, 30, &windows[..1]);
        look(&mut memory, 31, &[]);
        memory.launched(secs(35), 7, APP);
        assert!(memory.claim(secs(35), 7, frame(0)).is_some());
        assert!(
            memory.claim(secs(35), 7, frame(0)).is_some(),
            "both windows remembered"
        );
    }

    #[test]
    fn unsettled_windows_are_not_remembered() {
        let mut memory = WindowMemory::default();
        look(&mut memory, 0, &[placed(0, 0, 0)]);
        look(&mut memory, 5, &[placed(0, 0, 0)]);
        look(&mut memory, 6, &[]);
        memory.launched(secs(7), 7, APP);
        assert_eq!(memory.claim(secs(7), 7, frame(0)), None);
    }

    #[test]
    fn another_process_is_not_recalled() {
        let mut memory = settled_then_quit(20);
        memory.launched(secs(21), 42, APP);
        assert_eq!(memory.claim(secs(21), 43, frame(0)), None);
    }
}

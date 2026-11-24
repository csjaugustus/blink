use std::time::Duration;

use bevy::ecs::query::Has;
use bevy::ecs::world::World;
use bevy::math::IRect;

use crate::commands::{Command, Direction, MoveFocus, Operation};
use crate::ecs::layout::LayoutStrip;
use crate::ecs::{ActiveWorkspaceMarker, BProcess, SpawnWindowTrigger};
use crate::events::Event;
use crate::platform::{Pid, WinID};

use super::*;

const EDITOR: &str = "com.example.editor";

/// The virtual index of the strip holding window `id`, and whether it is the
/// active one.
fn strip_of(world: &mut World, id: WinID) -> (u32, bool) {
    let entity = find_window_entity(id, world);
    let mut strips = world.query::<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>();
    strips
        .iter(world)
        .find(|(strip, _)| strip.contains(entity))
        .map(|(strip, active)| (strip.virtual_index, active))
        .expect("window in a strip")
}

fn open_windows(harness: &mut TestHarness, pid: Pid, ids: &[WinID]) {
    let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let windows = ids
        .iter()
        .map(|id| {
            harness
                .mock_state
                .spawn_window(pid, TEST_WORKSPACE_ID, *id, frame)
        })
        .collect();
    harness.world().trigger(SpawnWindowTrigger(windows));
}

fn quit(harness: &mut TestHarness, pid: Pid) {
    let world = harness.world();
    let process = world
        .query::<(bevy::ecs::entity::Entity, &BProcess)>()
        .iter(world)
        .find(|(_, process)| process.pid() == pid)
        .map(|(entity, _)| entity)
        .expect("the app's process");
    world.despawn(process);
}

/// An editor with one window here and one sent to workspace 2, settled, then
/// quit and relaunched under a new process.
fn relaunch_after(gap: Duration) -> TestHarness {
    let mut harness = TestHarness::new()
        .with_app(500, EDITOR, "Editor", |_| {})
        .with_windows(1);
    open_windows(&mut harness, 500, &[10, 11]);
    harness.advance(Duration::from_millis(500));
    harness.mock_state.focus_window(11);
    harness.advance(Duration::from_millis(500));
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::VirtualMove(Direction::South, MoveFocus::Stay)),
    }]);
    assert_eq!(strip_of(harness.world(), 11), (1, false));
    assert!(strip_of(harness.world(), 10).1);

    // Long enough for the placements to settle and be remembered.
    harness.advance(Duration::from_secs(12));
    quit(&mut harness, 500);
    harness.advance(gap);

    let mut harness = harness.with_app(501, EDITOR, "Editor", |_| {});
    harness.advance(Duration::from_millis(100));
    open_windows(&mut harness, 501, &[20, 21]);
    harness.advance(Duration::from_secs(1));
    harness
}

#[test]
fn a_quickly_relaunched_app_gets_its_windows_back() {
    let mut harness = relaunch_after(Duration::from_secs(2));
    let mut placed = [strip_of(harness.world(), 20), strip_of(harness.world(), 21)];
    placed.sort_unstable();
    assert_eq!(
        placed,
        [(0, true), (1, false)],
        "one window here, the other back on workspace 2, out of sight"
    );
}

#[test]
fn an_app_reopened_later_opens_where_you_are() {
    let mut harness = relaunch_after(crate::ecs::memory::RELAUNCH + Duration::from_secs(2));
    assert_eq!(strip_of(harness.world(), 20), (0, true));
    assert_eq!(strip_of(harness.world(), 21), (0, true));
}

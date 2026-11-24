use std::time::Duration;

use bevy::ecs::query::With;
use bevy::ecs::world::World;
use bevy::math::{IRect, IVec2};

use crate::ecs::layout::LayoutStrip;
use crate::ecs::{ActiveWorkspaceMarker, Bounds, SpawnWindowTrigger};
use crate::platform::WinID;

use super::*;

/// The column window `id` is in on the workspace on screen.
fn column_of(world: &mut World, id: WinID) -> usize {
    let entity = find_window_entity(id, world);
    let mut query = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
    query
        .single(world)
        .expect("one active strip")
        .index_of(entity)
        .expect("window in the active strip")
}

fn os_frame(harness: &TestHarness, id: WinID) -> IRect {
    let mut frame = IRect::default();
    harness
        .mock_state
        .update_window(id, |window| frame = window.frame);
    frame
}

/// Three windows with the last one focused; window 1, in the middle, is
/// closed and its app opens window 10 at `frame(old frame)`.
fn replace_middle_window(frame: impl FnOnce(IRect) -> IRect) -> (TestHarness, usize, i32) {
    let mut harness = TestHarness::new().with_windows(3);
    harness.advance(Duration::from_millis(500));
    harness.mock_state.focus_window(2);
    harness.advance(Duration::from_millis(500));
    let column = column_of(harness.world(), 1);
    let old = os_frame(&harness, 1);
    let old_width = {
        let world = harness.world();
        let entity = find_window_entity(1, world);
        world.get::<Bounds>(entity).expect("bounds").0.x
    };

    harness.mock_state.os_close_window(1);
    harness.advance(Duration::from_millis(40));
    let window =
        harness
            .mock_state
            .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 10, frame(old));
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.advance(Duration::from_millis(500));
    (harness, column, old_width)
}

#[test]
fn a_recreated_window_takes_its_column_back() {
    // Opened narrower than the old window, it gets the old width back.
    let (mut harness, column, old_width) = replace_middle_window(|old| {
        IRect::from_corners(old.min, IVec2::new(old.max.x - 6, old.max.y))
    });
    assert_eq!(column_of(harness.world(), 10), column);
    let world = harness.world();
    let entity = find_window_entity(10, world);
    assert_eq!(world.get::<Bounds>(entity).expect("bounds").0.x, old_width);
}

#[test]
fn a_window_opening_elsewhere_opens_beside_the_focus() {
    let (mut harness, column, _) =
        replace_middle_window(|old| IRect::from_corners(old.min + 300, old.max + 300));
    assert_ne!(column_of(harness.world(), 10), column);
}

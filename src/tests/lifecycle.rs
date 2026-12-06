//! Window and application lifecycle: destroy notifications, Mission Control,
//! where focus goes when the focused window closes, app hide/unhide and app
//! termination.

use std::time::Duration;

use bevy::prelude::*;

use crate::assert_focused;
use crate::commands::{Command, Direction, Operation};
use crate::ecs::layout::LayoutStrip;
use crate::ecs::{ActiveWorkspaceMarker, FocusedMarker, MissionControlActive, Unmanaged};
use crate::events::{DestroySource, Event};
use crate::platform::{ProcessSerialNumber, WinID};

use super::*;

/// Long enough for a command or notification to play out.
const SETTLE: Duration = Duration::from_millis(500);

fn step(harness: &mut TestHarness, operation: Operation) {
    harness.world().write_message(Event::Command {
        command: Command::Window(operation),
    });
    harness.advance(SETTLE);
}

fn send(harness: &mut TestHarness, event: Event) {
    harness.world().write_message(event);
    harness.advance(SETTLE);
}

/// Closes window `id` the way macOS reports it for an app that stays running.
fn close(harness: &mut TestHarness, id: WinID) {
    harness.mock_state.os_close_window(id);
    harness.advance(SETTLE);
    harness.mock_state.os_settle_window_list();
    harness.advance(SETTLE);
}

fn window_exists(world: &mut World, id: WinID) -> bool {
    let mut query = world.query::<&crate::manager::Window>();
    query.iter(world).any(|window| window.id() == id)
}

fn focused_ids(world: &mut World) -> Vec<WinID> {
    let mut query = world.query_filtered::<&crate::manager::Window, With<FocusedMarker>>();
    query.iter(world).map(|window| window.id()).collect()
}

/// The ids of the windows in the active strip, column by column, top to
/// bottom within a column.
fn active_columns(world: &mut World) -> Vec<Vec<WinID>> {
    let columns: Vec<Vec<Entity>> = {
        let mut query = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
        let strip = query.single(world).expect("a single active strip");
        strip
            .columns()
            .map(|column| column.window_iter().collect())
            .collect()
    };
    let mut windows = world.query::<&crate::manager::Window>();
    columns
        .into_iter()
        .map(|column| {
            column
                .into_iter()
                .map(|entity| {
                    windows
                        .get(world, entity)
                        .expect("a strip entry is a live window")
                        .id()
                })
                .collect()
        })
        .collect()
}

fn in_active_strip(world: &mut World, id: WinID) -> bool {
    active_columns(world)
        .iter()
        .flatten()
        .any(|&window| window == id)
}

/// The window's `Unmanaged` state, by name: the component compares by nothing
/// else.
fn unmanaged(world: &mut World, id: WinID) -> Option<String> {
    let entity = find_window_entity(id, world);
    world
        .get::<Unmanaged>(entity)
        .map(|state| format!("{state:?}"))
}

/// A space notification also fires when a window merely changes space. For a
/// window that is still alive it must not be taken as a close.
#[test]
fn space_notification_for_a_live_window_keeps_it() {
    let mut harness = TestHarness::new().with_windows(3);
    harness.advance(SETTLE);
    step(&mut harness, Operation::Focus(Direction::Nth(1)));
    assert_focused!(harness.world(), 1);

    // No `os_vanish_window`: the window is still there.
    send(
        &mut harness,
        Event::WindowDestroyed {
            window_id: 1,
            source: DestroySource::SpaceNotification,
        },
    );

    assert!(window_exists(harness.world(), 1), "the window survives");
    assert_eq!(
        active_columns(harness.world()),
        vec![vec![0], vec![1], vec![2]]
    );
    assert_focused!(harness.world(), 1);
}

/// Mission Control is tracked while it is up, and a window dragged to another
/// space from it is dropped from this strip when it closes; the rest stay.
#[test]
fn mission_control_exit_drops_windows_moved_to_another_space() {
    const OTHER_SPACE: u64 = 99;

    let mut harness = TestHarness::new().with_windows(3);
    harness.advance(SETTLE);
    assert!(!harness.world().resource::<MissionControlActive>().0);

    send(&mut harness, Event::MissionControlShowAllWindows);
    assert!(
        harness.world().resource::<MissionControlActive>().0,
        "Mission Control is up"
    );

    // Dragged to another space while Mission Control was showing.
    harness
        .mock_state
        .update_window(1, |window| window.workspace_id = OTHER_SPACE);
    send(&mut harness, Event::MissionControlExit);

    assert!(!harness.world().resource::<MissionControlActive>().0);
    assert!(
        !in_active_strip(harness.world(), 1),
        "the moved window leaves this strip"
    );
    assert!(in_active_strip(harness.world(), 0));
    assert!(in_active_strip(harness.world(), 2));
}

/// Closing the focused window steps focus back to the column on its left.
#[test]
fn closing_the_focused_window_focuses_the_column_to_its_left() {
    let mut harness = TestHarness::new().with_windows(3);
    harness.advance(SETTLE);
    step(&mut harness, Operation::Focus(Direction::Nth(2)));
    assert_focused!(harness.world(), 2);

    close(&mut harness, 2);
    assert!(!window_exists(harness.world(), 2));
    assert_eq!(focused_ids(harness.world()), vec![1]);
}

/// The first column has nothing on its left, so focus goes right.
#[test]
fn closing_the_focused_first_column_focuses_the_one_to_its_right() {
    let mut harness = TestHarness::new().with_windows(3);
    harness.advance(SETTLE);
    step(&mut harness, Operation::Focus(Direction::First));
    assert_focused!(harness.world(), 0);

    close(&mut harness, 0);
    assert!(!window_exists(harness.world(), 0));
    assert_eq!(focused_ids(harness.world()), vec![1]);
}

/// Moving right and then closing the focused window carries on right.
#[test]
fn closing_after_moving_right_focuses_the_column_to_its_right() {
    let mut harness = TestHarness::new().with_windows(4);
    harness.advance(SETTLE);
    step(&mut harness, Operation::Focus(Direction::First));
    step(&mut harness, Operation::Focus(Direction::East));
    assert_focused!(harness.world(), 1);

    close(&mut harness, 1);
    assert_eq!(focused_ids(harness.world()), vec![2]);
}

/// Moving right into the last column, with nothing further right, turns back.
#[test]
fn closing_the_last_column_after_moving_right_focuses_the_one_to_its_left() {
    let mut harness = TestHarness::new().with_windows(3);
    harness.advance(SETTLE);
    step(&mut harness, Operation::Focus(Direction::Nth(1)));
    step(&mut harness, Operation::Focus(Direction::East));
    assert_focused!(harness.world(), 2);

    close(&mut harness, 2);
    assert_eq!(focused_ids(harness.world()), vec![1]);
}

/// Moving left and then closing carries on left.
#[test]
fn closing_after_moving_left_focuses_the_column_to_its_left() {
    let mut harness = TestHarness::new().with_windows(4);
    harness.advance(SETTLE);
    step(&mut harness, Operation::Focus(Direction::Last));
    step(&mut harness, Operation::Focus(Direction::West));
    assert_focused!(harness.world(), 2);

    close(&mut harness, 2);
    assert_eq!(focused_ids(harness.world()), vec![1]);
}

/// Builds one column stacking windows 0, 1 and 2, with window 3 in a column
/// of its own after it.
fn stacked_three() -> TestHarness {
    let mut harness = TestHarness::new().with_windows(4);
    harness.advance(SETTLE);
    step(&mut harness, Operation::Focus(Direction::Nth(1)));
    step(&mut harness, Operation::Stack(true));
    step(&mut harness, Operation::Focus(Direction::Nth(1)));
    step(&mut harness, Operation::Stack(true));
    assert_eq!(
        active_columns(harness.world()),
        vec![vec![0, 1, 2], vec![3]],
        "set-up: one stack of three, one column beside it"
    );
    harness
}

fn focus_window(harness: &mut TestHarness, id: WinID) {
    harness.mock_state.focus_window(id);
    harness.advance(SETTLE);
    assert_focused!(harness.world(), id);
}

/// In a stack, closing the focused window focuses the one above it, not a
/// neighbouring column.
#[test]
fn closing_a_focused_stacked_window_focuses_the_one_above() {
    let mut harness = stacked_three();
    focus_window(&mut harness, 2);

    close(&mut harness, 2);
    assert_eq!(focused_ids(harness.world()), vec![1]);
}

/// The top of a stack has nothing above it, so focus goes to the one below.
#[test]
fn closing_the_focused_top_of_a_stack_focuses_the_one_below() {
    let mut harness = stacked_three();
    focus_window(&mut harness, 0);

    close(&mut harness, 0);
    assert_eq!(focused_ids(harness.world()), vec![1]);
}

/// Hiding an app takes its tiled windows out and showing it puts them back,
/// but a floating or minimized window keeps the state it had.
#[test]
fn hide_and_unhide_keeps_floating_and_minimized_windows_as_they_were() {
    let mut harness = TestHarness::new().with_windows(4);
    harness.advance(SETTLE);
    step(&mut harness, Operation::Focus(Direction::Nth(1)));
    step(&mut harness, Operation::Manage);
    assert_eq!(unmanaged(harness.world(), 1), Some("Floating".into()));
    harness.mock_state.os_minimize_window(3, true);
    harness.advance(SETTLE);
    assert_eq!(unmanaged(harness.world(), 3), Some("Minimized".into()));
    assert_eq!(active_columns(harness.world()), vec![vec![0], vec![2]]);

    send(
        &mut harness,
        Event::ApplicationHidden {
            pid: TEST_PROCESS_ID,
        },
    );
    assert_eq!(unmanaged(harness.world(), 0), Some("Hidden".into()));
    assert_eq!(unmanaged(harness.world(), 2), Some("Hidden".into()));
    assert_eq!(unmanaged(harness.world(), 1), Some("Floating".into()));
    assert_eq!(unmanaged(harness.world(), 3), Some("Minimized".into()));

    send(
        &mut harness,
        Event::ApplicationVisible {
            pid: TEST_PROCESS_ID,
        },
    );
    assert_eq!(unmanaged(harness.world(), 0), None);
    assert_eq!(unmanaged(harness.world(), 2), None);
    assert_eq!(unmanaged(harness.world(), 1), Some("Floating".into()));
    assert_eq!(unmanaged(harness.world(), 3), Some("Minimized".into()));
    assert_eq!(
        active_columns(harness.world()),
        vec![vec![0], vec![2]],
        "the tiled windows are back in their slots"
    );
}

/// When an app with tiled, stacked and floating windows quits, every one of
/// them leaves the strips and another app's window is focused.
#[test]
fn terminating_an_app_leaves_no_dead_windows_in_the_strips() {
    const OTHER_PID: i32 = 2;
    const OTHER_WINDOW: WinID = 10;

    let mut harness = TestHarness::new().with_app(OTHER_PID, "other", "OtherApp", |app| {
        app.is_frontmost = false;
    });
    let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let other = harness
        .mock_state
        .spawn_window(OTHER_PID, TEST_WORKSPACE_ID, OTHER_WINDOW, frame);
    harness
        .world()
        .trigger(crate::ecs::SpawnWindowTrigger(vec![other]));
    let mut harness = harness.with_windows(4);
    harness.advance(SETTLE);

    // Windows 0 and 1 share a stack, 2 is a column of its own, 3 floats.
    focus_window(&mut harness, 1);
    step(&mut harness, Operation::Stack(true));
    focus_window(&mut harness, 3);
    step(&mut harness, Operation::Manage);
    assert_eq!(unmanaged(harness.world(), 3), Some("Floating".into()));
    assert_eq!(
        active_columns(harness.world()),
        vec![vec![0, 1], vec![2], vec![OTHER_WINDOW]],
        "set-up: a stack and a column, then the other app's window"
    );
    focus_window(&mut harness, 2);

    harness
        .mock_state
        .update_app(TEST_PROCESS_ID, |app| app.is_frontmost = false);
    harness
        .mock_state
        .update_app(OTHER_PID, |app| app.is_frontmost = true);
    send(
        &mut harness,
        Event::ApplicationTerminated {
            psn: ProcessSerialNumber {
                high: 0,
                low: TEST_PROCESS_ID.cast_unsigned(),
            },
        },
    );

    for id in 0..4 {
        assert!(!window_exists(harness.world(), id), "window {id} is gone");
    }
    let world = harness.world();
    let live: Vec<Entity> = world
        .query_filtered::<Entity, With<crate::manager::Window>>()
        .iter(world)
        .collect();
    let mut strips = world.query::<&LayoutStrip>();
    for strip in strips.iter(world) {
        for entity in strip.all_windows() {
            assert!(
                live.contains(&entity),
                "strip {} holds dead entity {entity}",
                strip.id()
            );
        }
    }
    assert_eq!(active_columns(world), vec![vec![OTHER_WINDOW]]);
    assert_eq!(
        focused_ids(world),
        vec![OTHER_WINDOW],
        "a window keeps focus"
    );
}

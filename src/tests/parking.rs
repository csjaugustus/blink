use std::time::Duration;

use bevy::math::IRect;

use crate::commands::{Command, Direction, MoveFocus, Operation};
use crate::ecs::parking::{MAX_REPARKS, in_view};
use crate::events::Event;
use crate::manager::Origin;
use crate::platform::WinID;

use super::*;

fn viewport() -> IRect {
    IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT)
}

/// Where the mocked OS has window `id`.
fn os_frame(harness: &TestHarness, id: WinID) -> IRect {
    let mut frame = IRect::default();
    harness
        .mock_state
        .update_window(id, |window| frame = window.frame);
    frame
}

/// Windows 0 and 1, with 1 sent to a second workspace out of sight.
fn one_window_hidden() -> TestHarness {
    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(Duration::from_millis(500));
    harness.mock_state.focus_window(1);
    harness.advance(Duration::from_millis(500));
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::VirtualMove(Direction::South, MoveFocus::Stay)),
    }]);
    assert!(
        !in_view(os_frame(&harness, 1), viewport()),
        "window 1 starts out of sight"
    );
    harness
}

#[test]
fn a_hidden_window_moved_into_view_is_parked_again() {
    let mut harness = one_window_hidden();
    harness.mock_state.os_move_window(1, Origin::new(200, 100));
    harness.advance(Duration::from_millis(300));
    assert!(!in_view(os_frame(&harness, 1), viewport()));
}

#[test]
fn an_app_that_keeps_at_it_is_left_alone() {
    let mut harness = one_window_hidden();
    for _ in 0..MAX_REPARKS {
        harness.mock_state.os_move_window(1, Origin::new(200, 100));
        harness.advance(Duration::from_millis(300));
        assert!(!in_view(os_frame(&harness, 1), viewport()));
    }
    harness.mock_state.os_move_window(1, Origin::new(200, 100));
    harness.advance(Duration::from_millis(300));
    assert!(in_view(os_frame(&harness, 1), viewport()));
}

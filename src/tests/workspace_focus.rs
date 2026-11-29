//! Switching virtual workspaces must never leave focus on a window of the
//! workspace being left: it moves to what the destination remembers, to a
//! sensible pane of it, to a floating window still on screen, or — for a
//! workspace with nothing in it — nowhere at all, until the user comes back.

use bevy::ecs::query::With;
use bevy::ecs::world::World;

use crate::assert_focused;
use crate::commands::{Command, Direction, MoveFocus, Operation};
use crate::ecs::FocusedMarker;
use crate::events::Event;
use crate::manager::Window;

use super::*;

fn command(operation: Operation) -> Event {
    Event::Command {
        command: Command::Window(operation),
    }
}

fn focused_ids(world: &mut World) -> Vec<i32> {
    world
        .query_filtered::<&Window, With<FocusedMarker>>()
        .iter(world)
        .map(|window| window.id())
        .collect()
}

#[test]
fn an_empty_workspace_takes_focus_away_and_returning_gives_it_back() {
    TestHarness::new()
        .with_windows(2)
        .on_iteration(1, |world, state| {
            assert_focused!(world, 1);
            assert_eq!(state.focus_releases(), 0);
        })
        .on_iteration(2, |world, state| {
            assert!(
                focused_ids(world).is_empty(),
                "nothing on an empty workspace can hold focus, got {:?}",
                focused_ids(world)
            );
            assert_eq!(
                state.focus_releases(),
                1,
                "and macOS stops sending keys to the window left behind"
            );
        })
        .on_iteration(3, |world, state| {
            assert_eq!(focused_ids(world), vec![1]);
            assert_eq!(state.focus_releases(), 1, "only the empty one lets go");
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            command(Operation::Focus(Direction::East)),
            command(Operation::VirtualAdd),
            command(Operation::VirtualNumber(0)),
        ]);
}

#[test]
fn a_numbered_switch_to_a_new_workspace_takes_focus_away() {
    TestHarness::new()
        .with_windows(2)
        .on_iteration(1, |world, state| {
            assert!(
                focused_ids(world).is_empty(),
                "got {:?}",
                focused_ids(world)
            );
            assert_eq!(state.focus_releases(), 1);
        })
        .on_iteration(2, |world, _| assert_eq!(focused_ids(world), vec![0]))
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            command(Operation::VirtualNumber(1)),
            command(Operation::VirtualNumber(0)),
        ]);
}

#[test]
fn a_window_parked_in_a_workspace_left_empty_gets_focus_there() {
    TestHarness::new()
        .with_windows(3)
        .on_iteration(4, |world, _| assert_eq!(focused_ids(world), vec![0]))
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            // Visit VW1 while it is empty, so it is parked remembering nothing.
            command(Operation::VirtualNumber(1)),
            command(Operation::VirtualNumber(0)),
            // Send window 0 there without following it.
            command(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
            command(Operation::VirtualNumber(1)),
        ]);
}

#[test]
fn a_workspace_whose_remembered_window_closed_focuses_one_that_is_left() {
    TestHarness::new()
        .with_windows(3)
        // VW1 remembers window 0, then also gets window 1; window 0 then
        // closes while VW1 is out of sight.
        .on_iteration(2, |_, state| state.os_close_window(0))
        .on_iteration(4, |world, _| assert_eq!(focused_ids(world), vec![1]))
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            command(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
            command(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
            Event::Command {
                command: Command::PrintState,
            },
            command(Operation::VirtualNumber(1)),
        ]);
}

#[test]
fn the_last_tiled_window_focused_is_remembered_past_a_float() {
    TestHarness::new()
        .with_windows(3)
        .on_iteration(4, |world, _| assert_focused!(world, 2))
        .on_iteration(6, |world, _| assert_eq!(focused_ids(world), vec![0]))
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            // Float window 2, then focus it: tiled focus was last on window 0.
            command(Operation::Focus(Direction::Nth(2))),
            command(Operation::Manage),
            command(Operation::FocusManaged),
            command(Operation::FocusUnmanaged),
            // Away and back: the strip must come back to window 0, not to
            // whichever column happens to sit mid-screen.
            command(Operation::VirtualAdd),
            command(Operation::VirtualNumber(0)),
        ]);
}

#[test]
fn an_empty_workspace_hands_focus_to_a_float_still_on_screen() {
    TestHarness::new()
        .with_windows(2)
        .on_iteration(3, |world, _| assert_focused!(world, 0))
        .on_iteration(4, |world, _| assert_eq!(focused_ids(world), vec![1]))
        .on_iteration(5, |world, _| assert_eq!(focused_ids(world), vec![0]))
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            command(Operation::Focus(Direction::Nth(1))),
            command(Operation::Manage),
            command(Operation::FocusManaged),
            command(Operation::VirtualAdd),
            command(Operation::VirtualNumber(0)),
        ]);
}

#[test]
fn an_empty_workspace_leaves_a_minimized_float_minimized() {
    // Window 1 floats, then is minimized behind blink's back: macOS has it
    // in the Dock while blink still has it down as a float on screen (as a
    // float rule left it when blink started up with it minimized).
    TestHarness::new()
        .with_windows(2)
        .on_iteration(3, |world, state| {
            assert_focused!(world, 0);
            state.update_window(1, |window| window.minimized = true);
        })
        .on_iteration(4, |world, state| {
            assert_eq!(
                focused_ids(world),
                Vec::<i32>::new(),
                "nothing to focus: the float is in the Dock"
            );
            assert!(state.is_minimized(1), "and stays there");
            assert_eq!(state.focus_releases(), 1);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            command(Operation::Focus(Direction::Nth(1))),
            command(Operation::Manage),
            command(Operation::FocusManaged),
            command(Operation::VirtualAdd),
        ]);
}

use bevy::prelude::*;

use super::*;
use crate::commands::{Command, Direction, Operation};
use crate::config::Config;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::workspace::PreviousStripPosition;
use crate::ecs::{ActiveWorkspaceMarker, Position};
use crate::events::Event;

fn split_workspace(world: &mut World, window_id: i32) {
    let window = find_window_entity(window_id, world);
    let (entity, display, space, origin) = world
        .query::<(Entity, &LayoutStrip, &ChildOf, &Position)>()
        .iter(world)
        .find(|(_, strip, _, _)| strip.contains(window))
        .map(|(entity, strip, parent, position)| (entity, parent.parent(), strip.id(), position.0))
        .unwrap();
    world.get_mut::<LayoutStrip>(entity).unwrap().remove(window);
    let mut strip = LayoutStrip::new(space, 1);
    strip.insert_at(0, window);
    world.spawn((
        strip,
        Position(origin),
        ChildOf(display),
        PreviousStripPosition {
            origin,
            focus: Some(window),
        },
    ));
}

fn two_displays() -> TestHarness {
    TestHarness::new()
        .with_config(
            Config::try_from("[options]\ncompact_workspaces = true\nfocus_follows_mouse = false\n")
                .unwrap(),
        )
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(2)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {})
        .with_workspace_window(101, EXT_WORKSPACE_ID, |_| {})
        .with_focused_window(0)
        .on_iteration(0, |world, _| {
            split_workspace(world, 1);
            split_workspace(world, 101);
        })
}

fn command(operation: Operation) -> Event {
    Event::Command {
        command: Command::Window(operation),
    }
}

fn assert_active(world: &mut World, space: u64, index: u32) {
    let mut active = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
    let strip = active.single(world).unwrap();
    assert_eq!((strip.id(), strip.virtual_index), (space, index));
}

#[test]
fn the_same_number_selects_a_workspace_on_each_focused_display() {
    two_displays()
        .on_iteration(1, |world, state| {
            assert_active(world, TEST_WORKSPACE_ID, 1);
            crate::assert_focused!(world, 1);
            state.focus_window(100);
            state.activate_display(EXT_DISPLAY_ID);
        })
        .on_iteration(3, |world, _| {
            assert_active(world, EXT_WORKSPACE_ID, 1);
            crate::assert_focused!(world, 101);
        })
        .on_iteration(4, |world, _| {
            assert_active(world, EXT_WORKSPACE_ID, 0);
            crate::assert_focused!(world, 100);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            command(Operation::VirtualNumber(1)),
            Event::Command {
                command: Command::PrintState,
            },
            command(Operation::VirtualNumber(1)),
            command(Operation::VirtualNumber(0)),
        ]);
}

#[test]
fn occupied_shortcuts_wrap_within_the_focused_display() {
    two_displays()
        .on_iteration(1, |world, _| {
            assert_active(world, TEST_WORKSPACE_ID, 1);
            crate::assert_focused!(world, 1);
        })
        .on_iteration(2, |world, _| {
            assert_active(world, TEST_WORKSPACE_ID, 0);
            crate::assert_focused!(world, 0);
        })
        .on_iteration(3, |world, _| {
            assert_active(world, TEST_WORKSPACE_ID, 1);
            crate::assert_focused!(world, 1);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            command(Operation::VirtualOccupied(Direction::South)),
            command(Operation::VirtualOccupied(Direction::South)),
            command(Operation::VirtualOccupied(Direction::North)),
        ]);
}

use bevy::prelude::*;

use super::*;
use crate::commands::{Command, Direction, MoveFocus, Operation};
use crate::config::Config;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::{ActiveWorkspaceMarker, FocusedMarker, Position, PreviousManagedStrip, Unmanaged};
use crate::events::Event;
use crate::manager::{Origin, Window};

fn config() -> Config {
    Config::try_from("[options]\ncompact_workspaces = true\n").unwrap()
}

fn rows(world: &mut World) -> Vec<(Entity, u32)> {
    let mut rows = world
        .query::<(Entity, &LayoutStrip)>()
        .iter(world)
        .map(|(entity, strip)| (entity, strip.virtual_index))
        .collect::<Vec<_>>();
    rows.sort_by_key(|(_, index)| *index);
    rows
}

fn command(operation: Operation) -> Event {
    Event::Command {
        command: Command::Window(operation),
    }
}

#[test]
fn compaction_closes_sparse_indexes_and_preserves_workspace_identity() {
    TestHarness::new()
        .with_config(config())
        .with_windows(2)
        .with_focused_window(0)
        .on_iteration(0, |world, _| {
            let original = rows(world)[0].0;
            let other = find_window_entity(1, world);
            let display = world.get::<ChildOf>(original).unwrap().parent();
            let mut source = world.get_mut::<LayoutStrip>(original).unwrap();
            source.remove(other);
            source.virtual_index = 1;
            let mut strip = LayoutStrip::new(TEST_WORKSPACE_ID, 4);
            strip.insert_at(0, other);
            world.spawn((strip, Position(Origin::new(0, 0)), ChildOf(display)));
        })
        .on_iteration(1, |world, _| {
            let rows = rows(world);
            assert_eq!(
                rows.iter().map(|(_, index)| *index).collect::<Vec<_>>(),
                vec![0, 1]
            );
            let first_window = find_window_entity(0, world);
            let second_window = find_window_entity(1, world);
            let first = world.get::<LayoutStrip>(rows[0].0).unwrap();
            assert!(first.contains(first_window));
            assert!(world.get::<ActiveWorkspaceMarker>(rows[0].0).is_some());
            assert!(
                world
                    .get::<LayoutStrip>(rows[1].0)
                    .unwrap()
                    .contains(second_window)
            );
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            command(Operation::Virtual(Direction::First)),
        ]);
}

#[test]
fn active_empty_workspace_survives_until_left_then_closes_gap() {
    TestHarness::new()
        .with_config(config())
        .with_windows(2)
        .with_focused_window(0)
        .on_iteration(1, |_, state| {
            state.os_close_window(1);
        })
        .on_iteration(2, |world, _| {
            assert_eq!(rows(world).len(), 2);
            let mut active = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
            assert_eq!(
                active.single(world).unwrap().all_windows(),
                Vec::<Entity>::new()
            );
        })
        .on_iteration(3, |world, _| {
            assert_eq!(
                rows(world)
                    .iter()
                    .map(|(_, index)| *index)
                    .collect::<Vec<_>>(),
                vec![0]
            );
            let focused = world
                .query_filtered::<&Window, With<FocusedMarker>>()
                .single(world)
                .unwrap();
            assert_eq!(focused.id(), 0);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            command(Operation::VirtualMoveNumber(4, MoveFocus::Stay)),
            Event::WindowDestroyed {
                window_id: 1,
                source: crate::events::DestroySource::Accessibility,
            },
            command(Operation::Virtual(Direction::Last)),
        ]);
}

#[test]
fn floating_windows_follow_selection_and_release_the_old_empty_workspace() {
    TestHarness::new()
        .with_config(config())
        .with_windows(2)
        .with_focused_window(0)
        .on_iteration(3, |world, _| {
            assert_eq!(rows(world).len(), 1);
            assert_eq!(rows(world)[0].1, 0);
            let float = find_window_entity(1, world);
            assert!(matches!(
                world.get::<Unmanaged>(float),
                Some(Unmanaged::Floating)
            ));
            let owner = world
                .get::<crate::ecs::workspace::WorkspaceAnchor>(float)
                .unwrap()
                .0;
            assert!(world.get::<ActiveWorkspaceMarker>(owner).is_some());
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            command(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
            command(Operation::Manage),
            command(Operation::Virtual(Direction::Last)),
        ]);
}

#[test]
fn minimized_window_releases_empty_workspace_and_restores_into_current_one() {
    TestHarness::new()
        .with_config(config())
        .with_windows(2)
        .with_focused_window(0)
        .on_iteration(3, |world, _| {
            assert_eq!(rows(world).len(), 1);
            assert_eq!(rows(world)[0].1, 0);
            let minimized = find_window_entity(1, world);
            assert!(world.get::<PreviousManagedStrip>(minimized).is_none());
            assert!(
                world
                    .get::<crate::ecs::workspace::WorkspaceAnchor>(minimized)
                    .is_none()
            );
        })
        .on_iteration(4, |world, _| {
            let restored = find_window_entity(1, world);
            let mut active = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
            assert!(active.single(world).unwrap().contains(restored));
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            command(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
            Event::WindowMinimized { window_id: 1 },
            command(Operation::Virtual(Direction::Last)),
            Event::WindowDeminimized { window_id: 1 },
        ]);
}

#[test]
fn compaction_numbers_native_spaces_and_displays_independently() {
    TestHarness::new()
        .with_config(config())
        .with_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            vec![TEST_WORKSPACE_ID, TEST_WORKSPACE_ID + 1],
        )
        .with_display(
            TEST_DISPLAY_ID + 1,
            IRect::new(
                TEST_DISPLAY_WIDTH,
                0,
                2 * TEST_DISPLAY_WIDTH,
                TEST_DISPLAY_HEIGHT,
            ),
            vec![TEST_WORKSPACE_ID + 2],
        )
        .with_workspace_window(0, TEST_WORKSPACE_ID, |_| {})
        .with_workspace_window(1, TEST_WORKSPACE_ID + 1, |_| {})
        .with_workspace_window(2, TEST_WORKSPACE_ID + 2, |_| {})
        .on_iteration(0, |world, _| {
            for mut strip in world.query::<&mut LayoutStrip>().iter_mut(world) {
                strip.virtual_index = 4;
            }
        })
        .on_iteration(1, |world, _| {
            let rows = rows(world);
            assert_eq!(rows.len(), 3);
            assert!(rows.iter().all(|(_, index)| *index == 0));
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::MenuOpened { window_id: 0 },
        ]);
}

#[test]
fn enabling_compaction_reindexes_existing_single_workspace() {
    TestHarness::new()
        .with_windows(1)
        .on_iteration(0, |world, _| {
            let entity = rows(world)[0].0;
            world.get_mut::<LayoutStrip>(entity).unwrap().virtual_index = 1;
        })
        .on_iteration(1, |world, _| {
            assert_eq!(rows(world)[0].1, 1);
            world.insert_resource(config());
        })
        .on_iteration(2, |world, _| {
            assert_eq!(rows(world)[0].1, 0);
        })
        .run((0..3).map(|_| Event::MenuOpened { window_id: 0 }).collect());
}

#[test]
fn workspace_popup_uses_the_compacted_number_in_the_activation_frame() {
    TestHarness::new()
        .with_config(config())
        .with_windows(1)
        .on_iteration(1, |world, _| {
            assert_eq!(rows(world)[0].1, 0);
            assert!(
                world
                    .query::<&crate::ecs::FlashMessage>()
                    .iter(world)
                    .any(|message| message.0 == "1")
            );
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            command(Operation::VirtualMoveNumber(4, MoveFocus::Follow)),
        ]);
}

#[test]
fn unminimizing_joins_current_workspace_even_when_original_still_exists() {
    TestHarness::new()
        .with_config(config())
        .with_windows(3)
        .with_focused_window(0)
        .on_iteration(4, |world, _| {
            assert_eq!(rows(world).len(), 2);
            let restored = find_window_entity(1, world);
            let mut active = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
            let strip = active.single(world).unwrap();
            assert_eq!(strip.virtual_index, 1);
            assert!(strip.contains(restored));
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            command(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
            Event::WindowMinimized { window_id: 1 },
            command(Operation::Virtual(Direction::Last)),
            Event::WindowDeminimized { window_id: 1 },
        ]);
}

#[test]
fn minimizing_a_float_releases_ownership_then_restores_floating_here() {
    TestHarness::new()
        .with_config(config())
        .with_windows(2)
        .with_focused_window(0)
        .on_iteration(4, |world, _| {
            assert_eq!(rows(world).len(), 1);
            let minimized = find_window_entity(1, world);
            assert!(
                world
                    .get::<crate::ecs::workspace::WorkspaceAnchor>(minimized)
                    .is_none()
            );
        })
        .on_iteration(5, |world, _| {
            let restored = find_window_entity(1, world);
            assert!(matches!(
                world.get::<Unmanaged>(restored),
                Some(Unmanaged::Floating)
            ));
            let owner = world
                .get::<crate::ecs::workspace::WorkspaceAnchor>(restored)
                .unwrap()
                .0;
            assert!(world.get::<ActiveWorkspaceMarker>(owner).is_some());
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            command(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
            command(Operation::Manage),
            Event::WindowMinimized { window_id: 1 },
            command(Operation::Virtual(Direction::Last)),
            Event::WindowDeminimized { window_id: 1 },
        ]);
}

#[test]
fn configured_float_does_not_reserve_workspace_one_after_moving_the_strip() {
    let config = Config::try_from("[options]\ncompact_workspaces = true\n[windows.float]\ntitle = '^Window 100$'\nfloating = true\n").unwrap();
    TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .with_workspace_window(100, TEST_WORKSPACE_ID, |_| {})
        .with_focused_window(0)
        .on_iteration(1, |world, _| {
            let rows = rows(world);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1, 0);
            assert!(world.get::<ActiveWorkspaceMarker>(rows[0].0).is_some());
            let floated = find_window_entity(100, world);
            assert!(matches!(
                world.get::<Unmanaged>(floated),
                Some(Unmanaged::Floating)
            ));
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            command(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
        ]);
}

#[test]
fn floating_ownership_stays_on_its_display_when_another_display_switches() {
    let config = Config::try_from("[options]\ncompact_workspaces = true\n[windows.float]\ntitle = '^Window 100$'\nfloating = true\n").unwrap();
    TestHarness::new()
        .with_config(config)
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(1)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {})
        .with_focused_window(0)
        .on_iteration(1, |world, _| {
            let floated = find_window_entity(100, world);
            let owner = world
                .get::<crate::ecs::workspace::WorkspaceAnchor>(floated)
                .unwrap()
                .0;
            assert_eq!(
                world.get::<LayoutStrip>(owner).unwrap().id(),
                EXT_WORKSPACE_ID
            );
            assert!(
                world
                    .get::<crate::ecs::SelectedVirtualMarker>(owner)
                    .is_some()
            );
            assert!(world.get::<ActiveWorkspaceMarker>(owner).is_none());
            assert_eq!(rows(world).len(), 2);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            command(Operation::VirtualMoveNumber(1, MoveFocus::Follow)),
        ]);
}

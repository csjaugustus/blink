use bevy::ecs::entity::Entity;
use bevy::ecs::query::With;
use bevy::ecs::world::World;
use bevy::math::IRect;

use crate::commands::{Command, Direction, Operation};
use crate::config::{Config, MainOptions, WindowParams};
use crate::ecs::layout::LayoutStrip;
use crate::ecs::{FocusedMarker, Unmanaged};
use crate::events::Event;

use super::*;

fn assert_floating(world: &mut World, window_id: i32) {
    let entity = find_window_entity(window_id, world);
    assert!(
        matches!(world.get::<Unmanaged>(entity), Some(Unmanaged::Floating)),
        "window {window_id} should be floating"
    );
    let mut strips = world.query::<&LayoutStrip>();
    assert!(
        strips.iter(world).all(|strip| !strip.contains(entity)),
        "window {window_id} should stay out of the strip"
    );
}

fn minimize_and_restore(window_id: i32) -> [Event; 2] {
    [
        Event::WindowMinimized { window_id },
        Event::WindowDeminimized { window_id },
    ]
}

#[test]
fn rule_floated_window_floats_again_after_minimize() {
    let mut params = WindowParams::new(".*", Some("test".to_string()));
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();

    let mut commands = vec![Event::Command {
        command: Command::PrintState,
    }];
    commands.extend(minimize_and_restore(0));
    TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .on_iteration(0, |world, _state| assert_floating(world, 0))
        .on_iteration(2, |world, _state| assert_floating(world, 0))
        .run(commands);
}

#[test]
fn hand_floated_window_floats_again_after_minimize() {
    let mut commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Nth(1))),
        },
        Event::Command {
            command: Command::Window(Operation::Manage),
        },
    ];
    commands.extend(minimize_and_restore(1));
    TestHarness::new()
        .with_windows(3)
        .on_iteration(2, |world, _state| assert_floating(world, 1))
        .on_iteration(4, |world, _state| assert_floating(world, 1))
        .run(commands);
}

#[test]
fn tiled_window_returns_to_the_strip_after_minimize() {
    TestHarness::new()
        .with_windows(2)
        .on_iteration(2, |world, _state| {
            let entity = find_window_entity(1, world);
            assert!(world.get::<Unmanaged>(entity).is_none());
            let mut strips = world.query::<&LayoutStrip>();
            assert!(strips.iter(world).any(|strip| strip.contains(entity)));
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::WindowMinimized { window_id: 1 },
            Event::WindowDeminimized { window_id: 1 },
        ]);
}

#[test]
fn left_or_right_from_a_floating_window_minimizes_it_and_returns_to_the_strip() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Nth(1))),
        },
        Event::Command {
            command: Command::Window(Operation::Manage),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::West)),
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];
    TestHarness::new()
        .with_windows(3)
        .on_iteration(2, |world, _state| assert_floating(world, 1))
        .on_iteration(4, |world, state| {
            assert!(
                state.is_minimized(1),
                "the floating window is minimized out of the way"
            );
            let mut focused = world.query_filtered::<Entity, With<FocusedMarker>>();
            let focused = focused.single(world).expect("a focused window");
            assert!(
                world.get::<Unmanaged>(focused).is_none(),
                "focus is back on a tiled window"
            );
        })
        .run(commands);
}

fn focus(direction: Direction) -> Event {
    Event::Command {
        command: Command::Window(Operation::Focus(direction)),
    }
}

fn harness_with_floats_over_the_strip() -> TestHarness {
    let config = Config::try_from(
        r#"
[options]

[bindings]

[windows.floats]
title = "float"
floating = true
"#,
    )
    .expect("config should parse");
    let float = |window: &mut crate::tests::mocks::MockWindowData| {
        window.title = "float".to_string();
    };
    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .with_window(2, float)
        .with_window(3, float)
        .with_window(4, float)
}

/// Left or right minimizes all the floating windows underneath the strip, and
/// leaves the one on top of it.
#[test]
fn left_or_right_minimizes_every_floating_window_under_the_strip() {
    harness_with_floats_over_the_strip()
        .on_iteration(0, |_world, state| {
            state.set_screen_order(vec![4, 0, 1, 2, 3]);
        })
        .on_iteration(2, |world, state| {
            assert!(state.is_minimized(2), "behind the strip");
            assert!(state.is_minimized(3), "behind the strip");
            assert!(!state.is_minimized(4), "on top of the strip");
            assert_floating(world, 4);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            focus(Direction::East),
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}

/// Other navigation leaves floating windows under the strip alone.
#[test]
fn numbered_focus_keeps_floating_windows_under_the_strip() {
    harness_with_floats_over_the_strip()
        .on_iteration(0, |_world, state| {
            state.set_screen_order(vec![0, 1, 2, 3, 4]);
        })
        .on_iteration(2, |_world, state| {
            assert!((2..=4).all(|id| !state.is_minimized(id)));
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            focus(Direction::Nth(1)),
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}

#[test]
fn a_float_is_under_the_strip_only_behind_a_window_it_overlaps() {
    use crate::commands::floats_under_strip;
    let tiled = [(1, IRect::new(0, 0, 100, 100))];
    let overlapping = IRect::new(50, 50, 150, 150);
    let apart = IRect::new(200, 0, 300, 100);
    let floats = [
        ("behind", 2, overlapping),
        ("in front", 3, overlapping),
        ("behind, elsewhere", 4, apart),
        ("off screen", 5, overlapping),
    ];
    assert_eq!(
        floats_under_strip(&[3, 1, 2, 4], &floats, &tiled),
        ["behind"]
    );
}

/// A window a float rule matches, found already in the Dock (as when blink
/// starts with it minimized), is minimized rather than a float on screen, and
/// floats again when it comes back.
#[test]
fn a_float_found_minimized_counts_as_minimized_until_it_comes_back() {
    let config = Config::try_from(
        r#"
[windows.floats]
title = "float"
floating = true
"#,
    )
    .expect("config should parse");
    let tick = || Event::Command {
        command: Command::PrintState,
    };
    TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .with_window(2, |window| {
            window.title = "float".to_string();
            window.minimized = true;
        })
        .on_iteration(0, |world, state| {
            let entity = find_window_entity(2, world);
            assert!(
                matches!(world.get::<Unmanaged>(entity), Some(Unmanaged::Minimized)),
                "in the Dock, not on screen"
            );
            state.os_minimize_window(2, false);
        })
        .on_iteration(1, |world, _state| assert_floating(world, 2))
        .run(vec![tick(), tick()]);
}

/// Toggling the floating layer focuses the tier it brings up: a raise alone
/// cannot lift a window over another app's.
#[test]
fn toggling_the_floating_layer_focuses_the_tier_it_brings_up() {
    fn focused_floats(world: &mut World) -> bool {
        let mut focused = world.query_filtered::<Entity, With<FocusedMarker>>();
        let focused = focused.single(world).expect("a focused window");
        matches!(world.get::<Unmanaged>(focused), Some(Unmanaged::Floating))
    }
    let toggle = || Event::Command {
        command: Command::Window(Operation::ToggleFloatingLayer),
    };
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        focus(Direction::Nth(1)),
        Event::Command {
            command: Command::Window(Operation::Manage),
        },
        // The floats come up (focus already on one).
        toggle(),
        // The tiled windows come back up, and focus with them.
        toggle(),
        // And the floats again.
        toggle(),
    ];
    TestHarness::new()
        .with_windows(3)
        .on_iteration(2, |world, _state| assert_floating(world, 1))
        .on_iteration(3, |world, _state| assert!(focused_floats(world)))
        .on_iteration(4, |world, _state| {
            assert!(!focused_floats(world), "focus is back on a tiled window");
        })
        .on_iteration(5, |world, _state| {
            assert!(focused_floats(world), "focus is on the floating window");
        })
        .run(commands);
}

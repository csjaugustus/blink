use crate::commands::{Command, Direction, Operation};
use crate::config::Config;
use crate::events::Event;
use crate::minimap::MinimapState;
use bevy::ecs::world::World;

use super::*;

fn minimap_visible(world: &World) -> bool {
    world.resource::<MinimapState>().visible()
}

#[test]
fn navigating_shows_the_minimap_when_enabled() {
    let config = Config::try_from("[decorations.minimap]\nenabled = true\n[bindings]\n")
        .expect("config should parse");

    TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .on_iteration(0, |world, _state| {
            assert!(!minimap_visible(world), "startup is not navigation");
        })
        .on_iteration(1, |world, _state| {
            assert!(minimap_visible(world), "moving focus shows the minimap");
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::Window(Operation::Focus(Direction::First)),
            },
        ]);
}

#[test]
fn navigating_leaves_the_minimap_hidden_by_default() {
    TestHarness::new()
        .with_windows(3)
        .on_iteration(1, |world, _state| {
            assert!(!minimap_visible(world));
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::Window(Operation::Focus(Direction::First)),
            },
        ]);
}

#[test]
fn strip_show_toggles_the_minimap() {
    TestHarness::new()
        .with_windows(2)
        .on_iteration(0, |world, _state| assert!(minimap_visible(world)))
        .on_iteration(1, |world, _state| assert!(!minimap_visible(world)))
        .run(vec![
            Event::Command {
                command: Command::StripShow,
            },
            Event::Command {
                command: Command::StripShow,
            },
        ]);
}

#[test]
fn stepping_through_workspaces_shows_every_row_and_a_jump_shows_none() {
    let config = Config::try_from("[decorations.minimap]\nenabled = true\n[bindings]\n")
        .expect("config should parse");

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(1, |world, _state| {
            let state = world.resource::<MinimapState>();
            assert!(state.visible());
            assert!(
                state.shows_every_workspace(),
                "up / down shows every workspace's row"
            );
        })
        .on_iteration(2, |world, _state| {
            assert!(
                !minimap_visible(world),
                "a jump to a numbered workspace takes the minimap down"
            );
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::Window(Operation::VirtualOccupied(Direction::South)),
            },
            Event::Command {
                command: Command::Window(Operation::VirtualNumber(1)),
            },
        ]);
}

#[test]
fn switching_workspaces_mid_navigation_keeps_the_minimap_up() {
    let config = Config::try_from("[decorations.minimap]\nenabled = true\n[bindings]\n")
        .expect("config should parse");

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(1, |world, _state| assert!(minimap_visible(world)))
        .on_iteration(2, |world, _state| {
            assert!(
                minimap_visible(world),
                "stepping to another workspace turns the strip into every workspace's rows"
            );
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::Window(Operation::Focus(Direction::First)),
            },
            Event::Command {
                command: Command::Window(Operation::VirtualOccupied(Direction::South)),
            },
        ]);
}

#[test]
fn the_minimap_replaces_the_workspace_number_popup() {
    use crate::commands::MoveFocus;

    let config = Config::try_from("[decorations.minimap]\nenabled = true\n[bindings]\n")
        .expect("config should parse");

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(2, |world, _state| {
            let mut messages = world.query::<&crate::ecs::FlashMessage>();
            assert!(
                messages.iter(world).next().is_none(),
                "the minimap's rows show the number instead"
            );
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
            },
            Event::Command {
                command: Command::Window(Operation::VirtualNumber(1)),
            },
        ]);
}

#[test]
fn jumping_to_a_workspace_shows_neither_strip_nor_number() {
    let config = Config::try_from("[decorations.minimap]\nenabled = true\n[bindings]\n")
        .expect("config should parse");

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(1, |world, _state| {
            let mut messages = world.query::<&crate::ecs::FlashMessage>();
            assert!(messages.iter(world).next().is_none(), "no number popup");
            assert!(
                !minimap_visible(world),
                "no strip for a jump to an empty workspace"
            );
        })
        .on_iteration(2, |world, _state| {
            assert!(
                !minimap_visible(world),
                "no strip for a jump to the current one"
            );
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::Window(Operation::VirtualNumber(1)),
            },
            Event::Command {
                command: Command::Window(Operation::VirtualNumber(1)),
            },
        ]);
}

#[test]
fn reshaping_the_strip_does_not_show_the_minimap() {
    let config = Config::try_from("[decorations.minimap]\nenabled = true\n[bindings]\n")
        .expect("config should parse");

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(1, |world, _state| {
            assert!(
                !minimap_visible(world),
                "only moving left or right shows it"
            );
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::Window(Operation::Center),
            },
        ]);
}

#[test]
fn pinning_shows_the_minimap() {
    let config = Config::try_from("[decorations.minimap]\nenabled = true\n[bindings]\n")
        .expect("config should parse");

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(1, |world, _state| {
            assert!(minimap_visible(world), "pinning flashes the strip");
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::Window(Operation::Pin),
            },
        ]);
}

fn minimap_config() -> Config {
    Config::try_from("[decorations.minimap]\nenabled = true\nduration = 1.0\n[bindings]\n")
        .expect("config should parse")
}

fn focus_second(harness: &mut TestHarness) {
    harness.world().write_message(Event::KeybindPressed);
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::Nth(1))),
    });
}

/// Closing a window while the strip is up keeps it up, so focus is seen to
/// land on the next window instead of the strip timing out under it.
#[test]
fn closing_a_window_keeps_the_minimap_up() {
    use std::time::Duration;

    let mut harness = TestHarness::new()
        .with_config(minimap_config())
        .with_windows(3);
    harness.advance(Duration::from_millis(500));
    focus_second(&mut harness);
    harness.advance(Duration::from_millis(700));
    assert!(minimap_visible(harness.world()), "navigation shows it");

    harness.mock_state.os_close_window(1);
    harness.advance(Duration::from_millis(100));
    harness.mock_state.os_settle_window_list();
    harness.advance(Duration::from_millis(600));
    assert!(
        minimap_visible(harness.world()),
        "the close keeps it up past the navigation's countdown"
    );

    harness.advance(Duration::from_millis(1500));
    assert!(!minimap_visible(harness.world()), "then it times out");
}

/// Quitting the focused app while the strip is up keeps it up too.
#[test]
fn quitting_an_app_keeps_the_minimap_up() {
    use std::time::Duration;

    let mut harness = TestHarness::new()
        .with_config(minimap_config())
        .with_windows(3);
    harness.advance(Duration::from_millis(500));
    focus_second(&mut harness);
    harness.advance(Duration::from_millis(700));
    assert!(minimap_visible(harness.world()));

    harness.world().write_message(Event::ApplicationTerminated {
        psn: crate::platform::ProcessSerialNumber {
            high: 0,
            low: TEST_PROCESS_ID.cast_unsigned(),
        },
    });
    harness.advance(Duration::from_millis(700));
    assert!(
        minimap_visible(harness.world()),
        "the quit keeps it up past the navigation's countdown"
    );
}

/// A window closing while the strip is down does not bring it up.
#[test]
fn closing_a_window_does_not_show_the_minimap() {
    use std::time::Duration;

    let mut harness = TestHarness::new()
        .with_config(minimap_config())
        .with_windows(3);
    harness.advance(Duration::from_millis(500));
    harness.mock_state.os_close_window(1);
    harness.advance(Duration::from_millis(100));
    harness.mock_state.os_settle_window_list();
    harness.advance(Duration::from_millis(500));
    assert!(!minimap_visible(harness.world()));
}

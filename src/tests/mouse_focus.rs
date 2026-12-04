use crate::assert_focused;
use crate::commands::{Command, Direction, MoveFocus, Operation};
use crate::config::{Config, MainOptions};
use crate::events::Event;
use crate::manager::{Origin, Window};
use crate::platform::Modifiers;
use objc2_core_foundation::CGPoint;
use std::time::Duration;

use super::*;

#[test]
fn mouse_focus_resumes_after_slide_without_intermediate_mouse_events() {
    let config: Config = (
        MainOptions {
            auto_center: Some(true),
            focus_follows_mouse: Some(true),
            animation_speed: Some(30.0),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];
    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(2, |world, _state| {
            assert_focused!(world, 0);
            let previous = find_window_entity(1, world);
            let center = world.get::<Window>(previous).unwrap().frame().center();
            world.write_message(Event::MouseMoved {
                point: CGPoint {
                    x: f64::from(center.x),
                    y: f64::from(center.y),
                },
                modifiers: Modifiers::empty(),
            });
        })
        .on_iteration(3, |world, _state| assert_focused!(world, 1))
        .run(commands);
}

#[test]
fn keyboard_focus_survives_mouse_movement_during_slide() {
    for (direction, start, target) in [
        (Direction::East, Direction::First, 2),
        (Direction::West, Direction::Last, 0),
    ] {
        for (same_frame, mouse_follows_focus, auto_center) in [
            (false, false, false),
            (false, true, false),
            (true, false, false),
            (true, true, false),
            (false, false, true),
            (false, true, true),
            (true, false, true),
            (true, true, true),
        ] {
            let previous = 1;
            let config: Config = (
                MainOptions {
                    auto_center: Some(auto_center),
                    mouse_follows_focus: Some(mouse_follows_focus),
                    focus_follows_mouse: Some(true),
                    animation_speed: Some(12.0),
                    ..Default::default()
                },
                vec![],
            )
                .into();
            let mut harness = TestHarness::new().with_config(config).with_windows(4);
            harness.run(vec![
                Event::Command {
                    command: Command::PrintState,
                },
                Event::Command {
                    command: Command::Window(Operation::Focus(start.clone())),
                },
                Event::Command {
                    command: Command::Window(Operation::Focus(Direction::Nth(1))),
                },
            ]);
            harness.advance(Duration::from_secs(1));
            assert_focused!(harness.world(), previous);

            harness.world().write_message(Event::Command {
                command: Command::Window(Operation::Focus(direction.clone())),
            });
            if !same_frame {
                harness.advance(Duration::from_millis(20));
                assert_focused!(harness.world(), target);
                assert!(
                    harness
                        .world()
                        .query::<&crate::ecs::RepositionMarker>()
                        .iter(harness.world())
                        .next()
                        .is_some(),
                    "the mouse event must arrive during the slide"
                );
            }

            let previous_entity = find_window_entity(previous, harness.world());
            let center = harness
                .world()
                .get::<Window>(previous_entity)
                .unwrap()
                .frame()
                .center();
            harness.world().write_message(Event::MouseMoved {
                point: CGPoint {
                    x: f64::from(center.x),
                    y: f64::from(center.y),
                },
                modifiers: Modifiers::empty(),
            });
            harness.advance(Duration::from_millis(20));
            assert_focused!(harness.world(), target);
            harness.advance(Duration::from_secs(2));
            assert_focused!(harness.world(), target);

            // Mouse focus must resume once the keyboard-driven slide finishes.
            let center = harness
                .world()
                .get::<Window>(previous_entity)
                .unwrap()
                .frame()
                .center();
            harness.world().write_message(Event::MouseMoved {
                point: CGPoint {
                    x: f64::from(center.x),
                    y: f64::from(center.y),
                },
                modifiers: Modifiers::empty(),
            });
            harness.advance(Duration::from_millis(100));
            assert_focused!(harness.world(), previous);
        }
    }
}

#[test]
fn keyboard_focus_warps_mouse_to_centered_window() {
    for speed in [12.0, 30.0] {
        let config: Config = (
            MainOptions {
                auto_center: Some(true),
                mouse_follows_focus: Some(true),
                focus_follows_mouse: Some(false),
                animation_speed: Some(speed),
                ..Default::default()
            },
            vec![],
        )
            .into();
        let mut harness = TestHarness::new().with_config(config).with_windows(3);
        let mut commands = vec![Event::Command {
            command: Command::PrintState,
        }];

        // Include a jump to a window initially outside the viewport.
        for (direction, window_id) in [
            (Direction::First, 0),
            (Direction::Last, 2),
            (Direction::West, 1),
            (Direction::East, 2),
        ] {
            commands.push(Event::Command {
                command: Command::Window(Operation::Focus(direction)),
            });
            // Allow another command interval for the slower animation to settle.
            commands.push(Event::Command {
                command: Command::PrintState,
            });
            harness = harness.on_iteration(commands.len() - 1, move |world, state| {
                assert_focused!(world, window_id);
                let window = world.query::<&Window>().iter(world)
                    .find(|window| window.id() == window_id)
                    .expect("focused window");
                let center = window.frame().center();
                assert!((center.x - TEST_DISPLAY_WIDTH / 2).abs() <= 2,
                    "window should have finished centering: {center:?}");
                let cursor = state.cursor_position();
                assert!(window.frame().contains(cursor),
                    "speed {speed}: pointer {cursor:?} was left behind after window {window_id} centered at {center:?}");
            });
        }
        harness.run(commands);
    }
}

#[test]
fn keyboard_focus_warps_mouse_without_auto_center() {
    for speed in [12.0, 30.0] {
        let config: Config = (
            MainOptions {
                auto_center: Some(false),
                mouse_follows_focus: Some(true),
                focus_follows_mouse: Some(false),
                animation_speed: Some(speed),
                ..Default::default()
            },
            vec![],
        )
            .into();
        let mut harness = TestHarness::new().with_config(config).with_windows(4);
        let mut commands = vec![Event::Command {
            command: Command::PrintState,
        }];

        // Include jumps to windows partially and completely outside the viewport.
        for (direction, window_id) in [
            (Direction::First, 0),
            (Direction::Last, 3),
            (Direction::West, 2),
            (Direction::East, 3),
            (Direction::First, 0),
        ] {
            commands.push(Event::Command {
                command: Command::Window(Operation::Focus(direction)),
            });
            // Allow another command interval for the slower animation to settle.
            commands.push(Event::Command {
                command: Command::PrintState,
            });
            harness = harness.on_iteration(commands.len() - 1, move |world, state| {
                assert_focused!(world, window_id);
                let window = world.query::<&Window>().iter(world)
                    .find(|window| window.id() == window_id)
                    .expect("focused window");
                let frame = window.frame();
                let cursor = state.cursor_position();
                assert!(frame.contains(cursor),
                    "speed {speed}: pointer {cursor:?} missed focused window {window_id} at {frame:?}");
            });
        }
        harness.run(commands);
    }
}

#[test]
fn keyboard_focus_does_not_warp_mouse_when_disabled() {
    let config: Config = (
        MainOptions {
            auto_center: Some(true),
            mouse_follows_focus: Some(false),
            focus_follows_mouse: Some(false),
            animation_speed: Some(30.0),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ];
    TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .on_iteration(1, |world, state| {
            assert_focused!(world, 2);
            assert_eq!(state.cursor_position(), MockState::CURSOR_START);
        })
        .run(commands);
}

#[test]
fn virtual_workspace_focus_warps_mouse_to_restored_window() {
    for animations in [false, true] {
        let config: Config = (
            MainOptions {
                auto_center: Some(true),
                mouse_follows_focus: Some(true),
                focus_follows_mouse: Some(false),
                animation_speed: Some(30.0),
                virtual_workspace_animations: Some(animations),
                ..Default::default()
            },
            vec![],
        )
            .into();
        let mut harness = TestHarness::new().with_config(config).with_windows(3);
        let mut commands = vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::Window(Operation::VirtualMoveNumber(1, MoveFocus::Stay)),
            },
        ];
        for (iteration, (direction, window_id)) in [
            (Direction::South, 0),
            (Direction::North, 1),
            (Direction::South, 0),
        ]
        .into_iter()
        .enumerate()
        {
            commands.push(Event::Command {
                command: Command::Window(Operation::FocusOrVirtual(direction)),
            });
            harness = harness.on_iteration(iteration + 2, move |world, state| {
                assert_focused!(world, window_id);
                let window = world.query::<&Window>().iter(world)
                    .find(|window| window.id() == window_id)
                    .expect("restored window");
                let frame = window.frame();
                let cursor = state.cursor_position();
                assert!(frame.contains(cursor),
                    "animations {animations}: pointer {cursor:?} missed restored window {window_id} at {frame:?}");
            });
        }
        harness.run(commands);
    }
}

/// Keyboard focus onto a window the pointer has never been on puts the
/// pointer in its middle, even when the pointer is on the window already
/// (the strip may just have slid it in under the pointer).
#[test]
fn a_window_never_visited_gets_the_pointer_in_its_middle() {
    let config: Config = (
        MainOptions {
            mouse_follows_focus: Some(true),
            focus_follows_mouse: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();
    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(0, move |world, state| {
            let entity = find_window_entity(1, world);
            let frame = world.get::<Window>(entity).unwrap().frame();
            state.set_cursor_position(frame.min + Origin::new(10, 10));
        })
        .on_iteration(1, move |world, state| {
            assert_focused!(world, 1);
            let frame = focused_frame(world);
            assert_eq!(state.cursor_position(), frame.center());
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::Window(Operation::Focus(Direction::Nth(1))),
            },
        ]);
}

/// The user moving the mouse to `at`: the pointer goes there, and an event
/// says so.
fn user_moves(world: &mut bevy::ecs::world::World, state: &MockState, at: Origin) {
    state.set_cursor_position(at);
    world.write_message(Event::MouseMoved {
        point: crate::manager::origin_to(at),
        modifiers: Modifiers::empty(),
    });
}

fn memory_config() -> Config {
    (
        MainOptions {
            mouse_follows_focus: Some(true),
            focus_follows_mouse: Some(false),
            auto_center: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into()
}

fn focused_frame(world: &mut bevy::ecs::world::World) -> bevy::math::IRect {
    let mut focused =
        world.query_filtered::<&Window, bevy::ecs::query::With<crate::ecs::FocusedMarker>>();
    focused.single(world).expect("a focused window").frame()
}

fn focus(direction: Direction) -> Event {
    Event::Command {
        command: Command::Window(Operation::Focus(direction)),
    }
}

/// Each window remembers where the pointer last was on it: leaving by the
/// keyboard and coming back puts the pointer back there. A window the
/// pointer has never been on gets it in its middle.
#[test]
fn keyboard_focus_returns_the_pointer_to_where_it_was_on_the_window() {
    TestHarness::new()
        .with_config(memory_config())
        .with_windows(2)
        .on_iteration(0, |world, state| {
            let frame = focused_frame(world);
            // A quarter across, three quarters down window 0.
            user_moves(
                world,
                &state,
                frame.min + Origin::new(frame.width() / 4, frame.height() * 3 / 4),
            );
        })
        .on_iteration(2, |world, state| {
            assert_focused!(world, 1);
            let frame = focused_frame(world);
            let visible = frame.intersect(bevy::math::IRect::new(
                0,
                0,
                TEST_DISPLAY_WIDTH,
                TEST_DISPLAY_HEIGHT,
            ));
            let cursor = state.cursor_position();
            assert!(
                (cursor - visible.center()).abs().max_element() <= 2,
                "never been on window 1: its middle, not {cursor:?} on {frame:?}"
            );
            // Somewhere else on window 1 before leaving it.
            user_moves(world, &state, frame.min + Origin::new(40, 60));
        })
        .on_iteration(3, |world, state| {
            assert_focused!(world, 0);
            let frame = focused_frame(world);
            let expected = frame.min + Origin::new(frame.width() / 4, frame.height() * 3 / 4);
            let cursor = state.cursor_position();
            assert!(
                (cursor - expected).abs().max_element() <= 1,
                "back on window 0 where it was: {expected:?}, not {cursor:?}"
            );
        })
        .on_iteration(4, |world, state| {
            assert_focused!(world, 1);
            let frame = focused_frame(world);
            assert_eq!(state.cursor_position(), frame.min + Origin::new(40, 60));
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            // The mouse move is taken in before the key that follows.
            Event::Command {
                command: Command::PrintState,
            },
            focus(Direction::East),
            focus(Direction::West),
            focus(Direction::East),
        ]);
}

/// The memory holds even when the window starts off screen and has to
/// slide into view first.
#[test]
fn keyboard_focus_returns_the_pointer_to_a_window_coming_from_off_screen() {
    let spot = std::rc::Rc::new(std::cell::Cell::new(Origin::ZERO));
    let set = spot.clone();
    TestHarness::new()
        .with_config(memory_config())
        .with_windows(5)
        .on_iteration(0, move |world, state| {
            let frame = focused_frame(world);
            let offset = Origin::new(frame.width() / 4, frame.height() * 3 / 4);
            set.set(offset);
            user_moves(world, &state, frame.min + offset);
        })
        .on_iteration(2, |world, _state| assert_focused!(world, 4))
        .on_iteration(4, move |world, state| {
            assert_focused!(world, 0);
            let frame = focused_frame(world);
            let cursor = state.cursor_position();
            assert!(
                (cursor - (frame.min + spot.get())).abs().max_element() <= 1,
                "pointer {cursor:?} should be back where it was on {frame:?}"
            );
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            // The mouse move is taken in before the key that follows.
            Event::Command {
                command: Command::PrintState,
            },
            focus(Direction::Last),
            focus(Direction::First),
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}

/// A window resized since the pointer was last on it gets the pointer back
/// at the same place, fitted to its new size.
#[test]
fn a_resized_window_gets_its_remembered_place_fitted_to_its_size() {
    let memory = std::rc::Rc::new(std::cell::Cell::new(None));
    let set = memory.clone();
    TestHarness::new()
        .with_config(memory_config())
        .with_windows(2)
        .on_iteration(1, move |world, _state| {
            // Focus is on window 1 now. Window 0 was remembered when it was
            // twice as wide and a bit taller: 20 in from the right edge, half
            // way down.
            let entity = find_window_entity(0, world);
            let frame = world.get::<Window>(entity).unwrap().frame();
            let size = Origin::new(frame.width() * 2, frame.height() + 100);
            let remembered =
                crate::ecs::focus::PointerMemory::new(Origin::new(size.x - 20, size.y / 2), size);
            set.set(Some(remembered));
            world.entity_mut(entity).insert(remembered);
        })
        .on_iteration(2, move |world, state| {
            assert_focused!(world, 0);
            let frame = focused_frame(world);
            let cursor = state.cursor_position();
            assert_eq!(cursor, memory.get().unwrap().recall(frame));
            assert_eq!(cursor.x, frame.max.x - 20, "still 20 in from the right");
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            focus(Direction::East),
            focus(Direction::West),
        ]);
}

/// Focus that changes without a key binding - a window closing, a click, an
/// app switch - leaves the pointer where it is.
#[test]
fn focus_from_outside_the_keyboard_leaves_the_pointer_alone() {
    let config: Config = (
        MainOptions {
            mouse_follows_focus: Some(true),
            focus_follows_mouse: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();
    TestHarness::new()
        .with_config(config)
        .with_windows(3)
        // macOS moves focus to another window on its own, as when the window
        // that had it closes.
        .on_iteration(0, |_world, state| state.set_focused_window(1))
        .on_iteration(1, |world, state| {
            assert_focused!(world, 1);
            assert_eq!(state.cursor_position(), MockState::CURSOR_START);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::WindowFocused { window_id: 1 },
        ]);
}

fn frame_of(world: &mut bevy::ecs::world::World, id: crate::platform::WinID) -> bevy::math::IRect {
    let entity = find_window_entity(id, world);
    world.get::<Window>(entity).unwrap().frame()
}

/// Scrolling slides windows under a pointer that is resting still, and moves
/// focus as it goes. None of that is the user putting the pointer anywhere,
/// so it must not overwrite what the windows remember.
#[test]
fn scrolling_under_a_resting_pointer_keeps_every_window_memory() {
    let config = Config::try_from(
        "[options]\nmouse_follows_focus = true\nfocus_follows_mouse = false\nauto_center = false\n\
         [swipe.gesture]\nfingers_count = 3\n",
    )
    .unwrap();
    let mut h = TestHarness::new().with_config(config).with_windows(5);
    h.run(vec![Event::Command {
        command: Command::PrintState,
    }]);
    let frame = frame_of(h.world(), 0);
    let spot = Origin::new(frame.width() / 4, frame.height() * 3 / 4);
    h.mock_state.set_cursor_position(frame.min + spot);
    h.world().write_message::<Event>(Event::MouseMoved {
        point: crate::manager::origin_to(frame.min + spot),
        modifiers: Modifiers::empty(),
    });
    h.advance(Duration::from_millis(50));
    h.run(vec![focus(Direction::East)]);
    assert_focused!(h.world(), 1);

    // Scroll the strip a long way and back, the pointer resting still.
    for delta in [0.3, 0.3, 0.3, -0.3, -0.2] {
        h.world().write_message::<Event>(Event::Swipe {
            delta,
            fingers: 3,
            distance_cm: delta * 10.0,
        });
        h.advance(Duration::from_millis(60));
    }
    h.advance(Duration::from_millis(2000));
    let mut focused = h
        .world()
        .query_filtered::<&Window, bevy::ecs::query::With<crate::ecs::FocusedMarker>>();
    let now = focused.single(h.world()).unwrap().id();
    assert_ne!(now, 1, "the scroll moved focus");
    // Window 1 has its middle remembered, from when the keyboard focused it.
    for id in 2..5 {
        let entity = find_window_entity(id, h.world());
        assert!(
            h.world()
                .get::<crate::ecs::focus::PointerMemory>(entity)
                .is_none(),
            "window {id} only slid under the pointer, but remembers it"
        );
    }

    h.run(vec![
        focus(Direction::First),
        Event::Command {
            command: Command::PrintState,
        },
    ]);
    assert_focused!(h.world(), 0);
    let frame = frame_of(h.world(), 0);
    let cursor = h.mock_state.cursor_position();
    assert!(
        (cursor - (frame.min + spot)).abs().max_element() <= 1,
        "pointer {cursor:?} should be back at {:?} on window 0 at {frame:?}",
        frame.min + spot
    );
}

/// Every window keeps its own spot through a tour of the strip: the pointer
/// put somewhere different on each, pages swiped back and forth, then focus
/// sent around by the keyboard in a jumbled order, windows sliding in from
/// off screen. Each landing is checked once the window has settled.
#[test]
fn every_window_keeps_its_spot_through_scrolling_and_jumping_about() {
    let config = Config::try_from(
        "[options]\nmouse_follows_focus = true\nfocus_follows_mouse = false\nauto_center = false\n\
         [swipe]\nsnap = true\n\
         [swipe.gesture]\nfingers_count = 4\npaging = true\npages_per_swipe = 1\n",
    )
    .unwrap();
    let count = 6;
    let spot = |id: crate::platform::WinID| Origin::new(30 + 50 * id, 100 + 90 * id);
    let mut h = TestHarness::new().with_config(config).with_windows(count);
    h.run(vec![Event::Command {
        command: Command::PrintState,
    }]);
    let settle = |h: &mut TestHarness| h.advance(Duration::from_millis(1500));

    for index in 0..6 {
        let id = crate::platform::WinID::try_from(index).unwrap();
        h.run(vec![focus(Direction::Nth(index))]);
        settle(&mut h);
        assert_focused!(h.world(), id);
        // The user moves the mouse to a spot of its own on each window.
        let at = frame_of(h.world(), id).min + spot(id);
        h.mock_state.set_cursor_position(at);
        h.world().write_message::<Event>(Event::MouseMoved {
            point: crate::manager::origin_to(at),
            modifiers: Modifiers::empty(),
        });
        h.advance(Duration::from_millis(50));
    }

    // Page back and forth, the pointer resting where it is.
    for delta in [-0.3, -0.3, -0.3, 0.3, -0.3, 0.3] {
        h.world().write_message::<Event>(Event::Swipe {
            delta,
            fingers: 4,
            distance_cm: delta * 10.0,
        });
        h.advance(Duration::from_millis(100));
        h.world().write_message::<Event>(Event::TouchpadUp);
        settle(&mut h);
        h.world().write_message::<Event>(Event::TouchpadDown);
    }

    for index in [0, 5, 2, 4, 1, 3, 0, 5] {
        let id = crate::platform::WinID::try_from(index).unwrap();
        h.run(vec![focus(Direction::Nth(index))]);
        settle(&mut h);
        assert_focused!(h.world(), id);
        let frame = frame_of(h.world(), id);
        let cursor = h.mock_state.cursor_position();
        assert!(
            (cursor - (frame.min + spot(id))).abs().max_element() <= 1,
            "window {id}: pointer {cursor:?} should be back at {:?} on {frame:?}",
            frame.min + spot(id)
        );
    }
}

/// The frame the strip has a window at, as the pointer sees it.
fn placed_frame(
    world: &mut bevy::ecs::world::World,
    id: crate::platform::WinID,
) -> bevy::math::IRect {
    let entity = find_window_entity(id, world);
    let origin = world.get::<crate::ecs::Position>(entity).unwrap().0;
    let size = world.get::<crate::ecs::Bounds>(entity).unwrap().0;
    bevy::math::IRect::from_corners(origin, origin + size)
}

/// A window keyboard focus brings in from off screen carries the pointer in
/// with it: on every frame of the slide the pointer is on the window's spot
/// (or at the edge, waiting for it), never jumping ahead and back.
#[test]
fn the_pointer_rides_in_with_a_window_sliding_into_view() {
    let mut h = TestHarness::new()
        .with_config(memory_config())
        .with_windows(5);
    h.run(vec![Event::Command {
        command: Command::PrintState,
    }]);
    // Give window 4 a memory: visit it, put the pointer somewhere, go back.
    h.run(vec![focus(Direction::Last)]);
    h.advance(Duration::from_millis(1500));
    let spot = Origin::new(60, 500);
    let at = placed_frame(h.world(), 4).min + spot;
    h.mock_state.set_cursor_position(at);
    h.world().write_message::<Event>(Event::MouseMoved {
        point: crate::manager::origin_to(at),
        modifiers: Modifiers::empty(),
    });
    h.advance(Duration::from_millis(50));
    h.run(vec![focus(Direction::First)]);
    h.advance(Duration::from_millis(1500));
    assert!(
        placed_frame(h.world(), 4).min.x >= TEST_DISPLAY_WIDTH - 10,
        "window 4 is off screen, but for the sliver at the edge"
    );

    h.world().write_message::<Event>(Event::KeybindPressed);
    h.world().write_message::<Event>(focus(Direction::Last));
    let display = bevy::math::IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
    let memory = {
        let entity = find_window_entity(4, h.world());
        *h.world()
            .get::<crate::ecs::focus::PointerMemory>(entity)
            .unwrap()
    };
    let mut path = Vec::new();
    for _ in 0..60 {
        h.advance(Duration::from_millis(20));
        let frame = placed_frame(h.world(), 4);
        let cursor = h.mock_state.cursor_position();
        path.push(cursor.x);
        assert_eq!(
            cursor,
            crate::ecs::focus::ride_target(&memory, frame, display),
            "the pointer keeps to window 4 at {frame:?} as it slides"
        );
    }
    assert_focused!(h.world(), 4);
    assert!(
        path.windows(2).all(|pair| pair[1] <= pair[0]),
        "it only ever moves the way the window does: {path:?}"
    );
    let frame = placed_frame(h.world(), 4);
    assert_eq!(h.mock_state.cursor_position(), frame.min + spot);
}

/// Bringing a window out of parking with the keyboard slides it in with
/// the strip: on every frame, windows on screen side by side stay exactly
/// their layout distance apart, so no desktop shows between them.
#[test]
fn a_window_brought_out_of_parking_moves_in_step_with_its_neighbours() {
    let config: Config = (
        MainOptions {
            mouse_follows_focus: Some(true),
            focus_follows_mouse: Some(false),
            auto_center: Some(false),
            animation_speed: Some(14.0),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut h = TestHarness::new().with_config(config).with_windows(5);
    h.run(vec![Event::Command {
        command: Command::PrintState,
    }]);
    h.advance(Duration::from_millis(1500));
    let entities: Vec<_> = (0..5).map(|id| find_window_entity(id, h.world())).collect();
    let parked = |world: &mut bevy::ecs::world::World| {
        world.get::<crate::ecs::Position>(entities[4]).unwrap().0.x >= TEST_DISPLAY_WIDTH - 10
    };
    assert!(parked(h.world()), "window 4 starts parked");

    h.world().write_message::<Event>(Event::KeybindPressed);
    h.world().write_message::<Event>(focus(Direction::Last));
    for frame in 0..60 {
        h.advance(Duration::from_millis(20));
        let world = h.world();
        let placed: Vec<_> = entities
            .iter()
            .map(|entity| {
                let x = world.get::<crate::ecs::Position>(*entity).unwrap().0.x;
                let width = world.get::<crate::ecs::Bounds>(*entity).unwrap().0.x;
                let slot = world
                    .get::<crate::ecs::LayoutPosition>(*entity)
                    .unwrap()
                    .0
                    .x;
                (x, width, slot)
            })
            .collect();
        for pair in placed.windows(2) {
            let ((x0, w0, slot0), (x1, _, slot1)) = (pair[0], pair[1]);
            let both_on_screen = x0 + w0 > 0
                && x0 < TEST_DISPLAY_WIDTH - 10
                && x1 < TEST_DISPLAY_WIDTH - 10
                && x1 > 0;
            if both_on_screen {
                assert_eq!(
                    x1 - x0,
                    slot1 - slot0,
                    "frame {frame}: neighbours drifted apart: {placed:?}"
                );
            }
        }
    }
    assert_focused!(h.world(), 4);
    assert!(!parked(h.world()), "window 4 came in");
}

/// Moves the real mouse to `at`, as the user would.
fn mouse_to(h: &mut TestHarness, at: Origin) {
    h.mock_state.set_cursor_position(at);
    h.world().write_message::<Event>(Event::MouseMoved {
        point: crate::manager::origin_to(at),
        modifiers: Modifiers::empty(),
    });
    h.advance(Duration::from_millis(20));
}

/// A window the strip slides in under the pointer (still where it was on
/// the window there before) gets the pointer back at its own spot, and so
/// keeps that spot, rather than taking over the other window's.
#[test]
fn a_window_slid_in_under_the_pointer_gets_its_own_spot() {
    let mut h = TestHarness::new()
        .with_config(memory_config())
        .with_windows(2);
    h.run(vec![
        Event::Command {
            command: Command::PrintState,
        },
        focus(Direction::East),
    ]);
    assert_focused!(h.world(), 1);
    // Window 0 remembers a spot near its bottom; the pointer is on window 0
    // too, but somewhere else (where the window before it had its spot).
    let frame = frame_of(h.world(), 0);
    let spot = Origin::new(120, frame.height() - 80);
    let entity = find_window_entity(0, h.world());
    h.world()
        .entity_mut(entity)
        .insert(crate::ecs::focus::PointerMemory::of(frame.min + spot, frame).unwrap());
    h.mock_state.set_cursor_position(frame.center());

    h.run(vec![focus(Direction::West)]);
    assert_focused!(h.world(), 0);
    let frame = frame_of(h.world(), 0);
    assert_eq!(h.mock_state.cursor_position(), frame.min + spot);
}

/// The plain case: the pointer moved to a spot on a window (a chat box, say),
/// focus taken away until the window is off screen, and brought back: the
/// pointer is at the spot again.
#[test]
fn the_pointer_comes_back_to_its_spot_after_the_window_went_off_screen() {
    let mut h = TestHarness::new()
        .with_config(memory_config())
        .with_windows(5);
    h.run(vec![Event::Command {
        command: Command::PrintState,
    }]);
    let frame = frame_of(h.world(), 0);
    let spot = Origin::new(frame.width() / 2, frame.height() - 60);
    mouse_to(&mut h, frame.min + spot);

    h.run(vec![focus(Direction::Last)]);
    h.advance(Duration::from_millis(500));
    assert!(
        frame_of(h.world(), 0).max.x <= 10,
        "window 0 is off screen now"
    );
    h.run(vec![focus(Direction::First)]);
    h.advance(Duration::from_millis(500));
    assert_focused!(h.world(), 0);
    let frame = frame_of(h.world(), 0);
    assert_eq!(h.mock_state.cursor_position(), frame.min + spot);
}

/// The user's mouse moving to `at` on the way somewhere, a frame later.
fn mouse_passes(h: &mut TestHarness, at: Origin) {
    h.mock_state.set_cursor_position(at);
    h.world().write_message::<Event>(Event::MouseMoved {
        point: crate::manager::origin_to(at),
        modifiers: Modifiers::empty(),
    });
    h.advance(Duration::from_millis(16));
}

/// The pointer's way out of a window, to click the one beside it, says
/// nothing about where the user keeps it there: the window remembers where
/// the pointer rested, not where it crossed its edge.
#[test]
fn the_pointer_on_its_way_out_does_not_move_a_windows_spot() {
    let mut h = TestHarness::new()
        .with_config(memory_config())
        .with_windows(2);
    h.run(vec![Event::Command {
        command: Command::PrintState,
    }]);
    assert_focused!(h.world(), 0);
    let frame = frame_of(h.world(), 0);
    let spot = frame.min + Origin::new(frame.width() / 3, frame.height() / 2);
    mouse_passes(&mut h, spot);
    h.advance(Duration::from_millis(600));

    // Off to the right, across window 0's edge and onto window 1.
    let y = spot.y;
    for x in [spot.x + 80, spot.x + 200, frame.max.x - 30, frame.max.x - 4] {
        mouse_passes(&mut h, Origin::new(x, y));
    }
    mouse_passes(&mut h, Origin::new(frame.max.x + 40, y));

    h.run(vec![focus(Direction::East), focus(Direction::West)]);
    assert_focused!(h.world(), 0);
    let offset = spot - frame.min;
    let frame = frame_of(h.world(), 0);
    let expected = frame.min + offset;
    let cursor = h.mock_state.cursor_position();
    assert!(
        (cursor - expected).abs().max_element() <= 1,
        "back at the spot rested on, {expected:?}, not the edge: {cursor:?}"
    );
}

/// A window the pointer only ever crossed keeps its middle.
#[test]
fn a_window_the_pointer_only_crossed_keeps_its_middle() {
    let mut h = TestHarness::new()
        .with_config(memory_config())
        .with_windows(2);
    h.run(vec![Event::Command {
        command: Command::PrintState,
    }]);
    let frame = frame_of(h.world(), 0);
    let y = frame.min.y + frame.height() / 4;
    for x in [frame.min.x + 20, frame.min.x + 300, frame.max.x - 10] {
        mouse_passes(&mut h, Origin::new(x, y));
    }
    mouse_passes(&mut h, Origin::new(frame.max.x + 40, y));

    h.run(vec![focus(Direction::East), focus(Direction::West)]);
    assert_focused!(h.world(), 0);
    let frame = frame_of(h.world(), 0);
    let visible = frame.intersect(bevy::math::IRect::new(
        0,
        0,
        TEST_DISPLAY_WIDTH,
        TEST_DISPLAY_HEIGHT,
    ));
    let cursor = h.mock_state.cursor_position();
    assert!(
        (cursor - visible.center()).abs().max_element() <= 2,
        "its middle, not where the pointer crossed: {cursor:?} on {frame:?}"
    );
}

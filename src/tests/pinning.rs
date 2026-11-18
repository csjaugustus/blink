//! Tests for `Operation::Pin` (`window_pin_left` / `window_pin_right`): a
//! window held at one edge of the display while the strip scrolls in the
//! remaining space. The pin belongs to its strip's virtual workspace.

use bevy::prelude::*;

use crate::assert_focused;
use crate::commands::{Command, Direction, MoveFocus, Operation};
use crate::config::Config;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::{ActiveDisplayMarker, ActiveWorkspaceMarker};
use crate::events::Event;
use crate::manager::{Display, Window};

use super::*;

/// Half the 1024px test display.
const PIN_WIDTH: i32 = TEST_DISPLAY_WIDTH / 2;
const VIEWPORT_HEIGHT: i32 = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;

fn frame(world: &mut World, id: i32) -> IRect {
    let mut query = world.query::<&Window>();
    query
        .iter(world)
        .find(|window| window.id() == id)
        .unwrap_or_else(|| panic!("window {id} not found"))
        .frame()
}

/// The active strip's pin, and the column of window `id` (if it has one).
fn pin_and_column(world: &mut World, id: i32) -> (Option<crate::ecs::layout::Pin>, Option<usize>) {
    let entity = find_window_entity(id, world);
    let mut query = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
    let strip = query.single(world).expect("one active strip");
    (strip.pinned(), strip.index_of(entity).ok())
}

fn pin_inset(world: &mut World) -> Option<(bool, i32)> {
    let mut query = world.query_filtered::<&Display, With<ActiveDisplayMarker>>();
    query.single(world).expect("one active display").pin_inset()
}

fn command(operation: Operation) -> Event {
    Event::Command {
        command: Command::Window(operation),
    }
}

#[test]
fn pinned_window_holds_the_left_edge_while_focus_moves_through_the_strip() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::Nth(1))), // 1
        command(Operation::Pin(Direction::West)),     // 2
        command(Operation::Focus(Direction::East)),   // 3: pin -> first column
        command(Operation::Focus(Direction::East)),   // 4
        command(Operation::Focus(Direction::West)),   // 5
        command(Operation::Focus(Direction::West)),   // 6: first column -> pin
        command(Operation::Pin(Direction::West)),     // 7: unpin
    ];

    TestHarness::new()
        .with_windows(4)
        .on_iteration(2, |world, _state| {
            assert_eq!(
                frame(world, 1),
                IRect::new(0, 20, PIN_WIDTH, 20 + VIEWPORT_HEIGHT)
            );
            assert_eq!(pin_inset(world), Some((false, PIN_WIDTH)));
            // The strip starts where the pinned slice ends.
            assert_eq!(frame(world, 0).min.x, PIN_WIDTH);
        })
        .on_iteration(3, |world, _state| {
            assert_focused!(world, 0);
        })
        .on_iteration(4, |world, _state| {
            assert_focused!(world, 2);
            // Scrolling the strip leaves the pinned window where it is.
            assert_eq!(frame(world, 1).min.x, 0);
            assert_eq!(frame(world, 2).max.x, TEST_DISPLAY_WIDTH);
        })
        .on_iteration(6, |world, _state| {
            assert_focused!(world, 1);
            assert_eq!(frame(world, 1).min.x, 0);
        })
        .on_iteration(7, |world, _state| {
            assert_eq!(
                pin_and_column(world, 1),
                (None, Some(1)),
                "back in its column"
            );
            assert_eq!(pin_inset(world), None);
        })
        .run(commands);
}

#[test]
fn full_width_window_fits_beside_a_pin_and_regains_its_width() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::First)), // 1
        command(Operation::FullWidth),               // 2
        command(Operation::Focus(Direction::East)),  // 3
        command(Operation::Pin(Direction::East)),    // 4
        command(Operation::Pin(Direction::East)),    // 5: unpin
    ];

    TestHarness::new()
        .with_windows(2)
        .on_iteration(2, |world, _state| {
            assert_eq!(frame(world, 0).width(), TEST_DISPLAY_WIDTH);
        })
        .on_iteration(4, |world, _state| {
            assert_eq!(
                frame(world, 1),
                IRect::new(
                    TEST_DISPLAY_WIDTH - PIN_WIDTH,
                    20,
                    TEST_DISPLAY_WIDTH,
                    20 + VIEWPORT_HEIGHT
                )
            );
            assert_eq!(
                frame(world, 0),
                IRect::new(0, 20, PIN_WIDTH, 20 + VIEWPORT_HEIGHT)
            );
        })
        .on_iteration(5, |world, _state| {
            assert_eq!(frame(world, 0).width(), TEST_DISPLAY_WIDTH);
        })
        .run(commands);
}

#[test]
fn pin_belongs_to_its_virtual_workspace() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::First)), // 1
        command(Operation::Pin(Direction::West)),    // 2
        command(Operation::Focus(Direction::East)),  // 3: window 1
        command(Operation::VirtualMoveNumber(1, MoveFocus::Stay)), // 4
        command(Operation::VirtualNumber(1)),        // 5
        command(Operation::VirtualNumber(0)),        // 6
    ];

    TestHarness::new()
        .with_windows(3)
        .on_iteration(2, |world, _state| {
            assert_eq!(pin_inset(world), Some((false, PIN_WIDTH)));
        })
        .on_iteration(5, |world, _state| {
            // The other workspace has the whole display, and the pinned window
            // has gone with its own workspace.
            assert_eq!(pin_inset(world), None);
            assert_eq!(frame(world, 1).min.x, 0);
            let pinned = frame(world, 0);
            assert!(
                pinned.min.y >= TEST_DISPLAY_HEIGHT - 50,
                "pinned window should be parked with its strip, got {pinned:?}"
            );
        })
        .on_iteration(6, |world, _state| {
            assert_eq!(pin_inset(world), Some((false, PIN_WIDTH)));
            assert_eq!(
                frame(world, 0),
                IRect::new(0, 20, PIN_WIDTH, 20 + VIEWPORT_HEIGHT)
            );
            assert_eq!(frame(world, 2).min.x, PIN_WIDTH);
        })
        .run(commands);
}

#[test]
fn closing_the_pinned_window_gives_its_space_back() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::First)), // 1
        command(Operation::Pin(Direction::West)),    // 2
        Event::Command {
            command: Command::PrintState,
        }, // 3
        Event::Command {
            command: Command::PrintState,
        }, // 4
    ];

    TestHarness::new()
        .with_windows(3)
        .on_iteration(2, |_world, state| {
            state.os_close_window(0);
        })
        .on_iteration(4, |world, _state| {
            assert_eq!(pin_and_column(world, 1).0, None);
            assert_eq!(pin_inset(world), None);
            assert_eq!(
                frame(world, 1).min.x,
                0,
                "the strip uses the whole display again"
            );
        })
        .run(commands);
}

#[test]
fn stepping_off_a_right_pin_lands_on_the_last_column() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::First)), // 1
        command(Operation::Pin(Direction::East)),    // 2
        command(Operation::Focus(Direction::East)),  // 3: nothing past the edge
        command(Operation::Focus(Direction::West)),  // 4
    ];

    TestHarness::new()
        .with_windows(3)
        .on_iteration(3, |world, _state| {
            assert_focused!(world, 0);
        })
        .on_iteration(4, |world, _state| {
            assert_focused!(world, 2);
            // Scrolled into the viewport, which ends where the pin begins.
            assert_eq!(frame(world, 2).max.x, TEST_DISPLAY_WIDTH - PIN_WIDTH);
            assert_eq!(frame(world, 0).min.x, TEST_DISPLAY_WIDTH - PIN_WIDTH);
        })
        .run(commands);
}

/// Fails if any strip window other than `pinned` shows inside the pinned
/// slice: over the pinned window, or behind it. Parked windows don't count.
fn assert_nothing_enters_the_left_pin(world: &mut World, pinned: i32, when: &str) {
    let mut query = world.query::<&Window>();
    for window in query.iter(world) {
        let frame = window.frame();
        let parked = frame.min.y >= TEST_DISPLAY_HEIGHT - 50;
        assert!(
            window.id() == pinned || parked || frame.min.x >= PIN_WIDTH,
            "{when}: window {} at {frame:?} reaches into the pinned slice",
            window.id()
        );
    }
}

#[test]
fn scrolling_beside_a_left_pin_never_enters_the_pinned_slice() {
    let config = Config::try_from("[swipe.gesture]\nfingers_count = 3\n").unwrap();
    let mut harness = TestHarness::new().with_config(config).with_windows(5);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::First)),
        command(Operation::Pin(Direction::West)),
    ]);

    // Keyboard: walk the free pane through every column and back.
    let walk =
        std::iter::repeat_n(Direction::East, 4).chain(std::iter::repeat_n(Direction::West, 4));
    for (step, direction) in walk.enumerate() {
        harness
            .world()
            .write_message::<Event>(command(Operation::Focus(direction)));
        for frame in 0..15 {
            harness.advance(std::time::Duration::from_millis(20));
            assert_nothing_enters_the_left_pin(
                harness.world(),
                0,
                &format!("focus step {step}, frame {frame}"),
            );
        }
    }

    // Swiping: a brisk swipe in each direction, frame by frame.
    for delta in [0.04, -0.04] {
        for _ in 0..3 {
            harness.world().write_message::<Event>(Event::Swipe {
                delta,
                fingers: 3,
                distance_cm: 0.0,
            });
            harness.advance(std::time::Duration::from_millis(20));
        }
        for frame in 0..60 {
            harness.advance(std::time::Duration::from_millis(20));
            assert_nothing_enters_the_left_pin(
                harness.world(),
                0,
                &format!("swipe {delta}, frame {frame}"),
            );
        }
    }
    assert_eq!(frame(harness.world(), 0).min.x, 0, "the pin never moved");
}

#[test]
fn scrolling_beside_a_right_pin_never_enters_the_pinned_slice() {
    let mut harness = TestHarness::new().with_windows(5);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::Last)),
        command(Operation::Pin(Direction::East)),
    ]);
    let free_edge = TEST_DISPLAY_WIDTH - PIN_WIDTH;

    let walk =
        std::iter::repeat_n(Direction::West, 4).chain(std::iter::repeat_n(Direction::East, 4));
    for (step, direction) in walk.enumerate() {
        harness
            .world()
            .write_message::<Event>(command(Operation::Focus(direction)));
        for frame in 0..15 {
            harness.advance(std::time::Duration::from_millis(20));
            let mut query = harness.world().query::<&Window>();
            for window in query.iter(harness.world()) {
                let rect = window.frame();
                let parked = rect.min.y >= TEST_DISPLAY_HEIGHT - 50;
                assert!(
                    window.id() == 4 || parked || rect.max.x <= free_edge,
                    "focus step {step}, frame {frame}: window {} at {rect:?} reaches into the pinned slice",
                    window.id()
                );
            }
        }
    }
    assert_eq!(
        frame(harness.world(), 4).min.x,
        free_edge,
        "the pin never moved"
    );
}

/// A pinned window takes one of the workspace's columns: a third with three.
#[test]
fn a_pinned_window_takes_one_column() {
    let mut harness = TestHarness::new().with_windows(3);
    harness.advance(std::time::Duration::from_millis(100));
    let command = |harness: &mut TestHarness, operation| {
        harness
            .app
            .world_mut()
            .write_message::<Event>(Event::Command {
                command: Command::Window(operation),
            });
        harness.advance(std::time::Duration::from_millis(500));
    };
    let pinned_width = |harness: &mut TestHarness| {
        let world = harness.world();
        let mut strips = world.query::<&LayoutStrip>();
        let pin = strips
            .iter(world)
            .find_map(LayoutStrip::pinned)
            .expect("a pinned window");
        world
            .get::<crate::manager::Window>(pin.entity)
            .expect("the pinned window")
            .frame()
            .width()
    };

    command(&mut harness, Operation::SetColumns(3));
    command(&mut harness, Operation::Pin(Direction::West));
    assert_eq!(pinned_width(&mut harness), TEST_DISPLAY_WIDTH / 3);

    command(&mut harness, Operation::SetColumns(2));
    assert_eq!(pinned_width(&mut harness), TEST_DISPLAY_WIDTH / 2);
}

/// A tab dragged out of a half-width browser window is floated by a
/// `fullscreenable = false` rule, then tiled on the drop with no width intent.
/// Beside a pin in two columns it is exactly as wide as the viewport, which is
/// one column and not full width on purpose: it still follows the column count.
#[test]
fn window_tiled_beside_a_pin_follows_the_column_count() {
    let config = Config::try_from(
        r#"
[options]
auto_fill_width = true

[columns]
builtin = 2
external = 2

[bindings]

[windows.utility]
title = ".*"
fullscreenable = false
floating = true
"#,
    )
    .expect("config should parse");
    let settle = std::time::Duration::from_millis(500);
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(settle);
    harness
        .app
        .world_mut()
        .write_message(command(Operation::Pin(Direction::West)));
    harness.advance(settle);

    let dragged_out = 3;
    let window = harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        dragged_out,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH / 2, TEST_WINDOW_HEIGHT),
    );
    harness
        .mock_state
        .update_window(dragged_out, |window| window.fullscreenable = false);
    harness
        .app
        .world_mut()
        .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    harness.advance(settle);

    harness
        .mock_state
        .update_window(dragged_out, |window| window.fullscreenable = true);
    harness.app.world_mut().write_message(Event::MouseUp {
        point: objc2_core_foundation::CGPoint::new(0.0, 0.0),
        modifiers: crate::platform::Modifiers::empty(),
    });
    harness.advance(settle);
    assert!(
        pin_and_column(harness.world(), dragged_out).1.is_some(),
        "the dropped window is tiled"
    );

    harness
        .app
        .world_mut()
        .write_message(command(Operation::SetColumns(3)));
    harness.advance(settle);
    for id in 0..=dragged_out {
        let width = frame(harness.world(), id).width();
        assert!(
            (width - TEST_DISPLAY_WIDTH / 3).abs() <= 1,
            "window {id} is {width} wide"
        );
    }
}

/// Three columns, auto-fill on, two windows open: pinning one leaves a third
/// of the screen to the other, which grows into the empty space beside it,
/// and is back to a column once a third window comes.
fn pin_with_three_columns_and_two_windows(focus: Direction, side: Direction) {
    let config = Config::try_from(
        "[options]\nauto_fill_width = true\n[columns]\nbuiltin = 3\nexternal = 3\n[bindings]\n",
    )
    .expect("config should parse");
    let column = TEST_DISPLAY_WIDTH / 3;
    let rest = TEST_DISPLAY_WIDTH - column;
    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    harness.advance(std::time::Duration::from_millis(500));
    assert_eq!(frame(harness.world(), 0).width(), TEST_DISPLAY_WIDTH / 2);

    for operation in [Operation::Focus(focus), Operation::Pin(side)] {
        harness.app.world_mut().write_message(command(operation));
        harness.advance(std::time::Duration::from_millis(500));
    }
    let pinned = (0..2)
        .find(|id| pin_and_column(harness.world(), *id).1.is_none())
        .expect("a pinned window");
    let other = 1 - pinned;
    assert_eq!(frame(harness.world(), pinned).width(), column);
    assert_eq!(
        frame(harness.world(), other).width(),
        rest,
        "the other window fills what the pin leaves"
    );

    let window = harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        2,
        IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );
    harness
        .app
        .world_mut()
        .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    harness.advance(std::time::Duration::from_millis(500));
    // The two share what the pin leaves: a column each, give or take the
    // rounding of half of it.
    for id in [other, 2] {
        let width = frame(harness.world(), id).width();
        assert!((width - column).abs() <= 1, "window {id} is {width} wide");
    }
}

#[test]
fn pinning_the_left_window_of_two_in_three_columns_fills_the_rest() {
    pin_with_three_columns_and_two_windows(Direction::First, Direction::West);
}

#[test]
fn pinning_the_right_window_of_two_in_three_columns_fills_the_rest() {
    pin_with_three_columns_and_two_windows(Direction::Last, Direction::East);
}

#[test]
fn horizontal_resize_is_blocked_with_either_pin_and_works_after_unpinning() {
    use crate::commands::ResizeDirection;
    use crate::ecs::{FlashMessage, TopCenterMessage};
    for east in [false, true] {
        for operation in [
            Operation::Resize(ResizeDirection::Grow),
            Operation::Resize(ResizeDirection::Shrink),
            Operation::StepWidth(ResizeDirection::Grow),
            Operation::StepWidth(ResizeDirection::Shrink),
            Operation::SetWidth(0.75),
        ] {
            let config = Config::try_from(
                "[options]\nauto_fill_width = true\npreset_column_widths = [0.5, 1.0]\n",
            )
            .unwrap();
            TestHarness::new()
                .with_config(config)
                .with_windows(2)
                .with_focused_window(0)
                .on_iteration(3, move |world, _| {
                    let pin_x = if east { PIN_WIDTH } else { 0 };
                    let pane_x = if east { 0 } else { PIN_WIDTH };
                    assert_eq!(
                        frame(world, 0),
                        IRect::new(
                            pin_x,
                            TEST_MENUBAR_HEIGHT,
                            pin_x + PIN_WIDTH,
                            TEST_DISPLAY_HEIGHT
                        )
                    );
                    assert_eq!(
                        frame(world, 1),
                        IRect::new(
                            pane_x,
                            TEST_MENUBAR_HEIGHT,
                            pane_x + PIN_WIDTH,
                            TEST_DISPLAY_HEIGHT
                        )
                    );
                    assert_focused!(world, 1);
                    let mut notices =
                        world.query_filtered::<&FlashMessage, With<TopCenterMessage>>();
                    assert_eq!(
                        notices.single(world).unwrap().0,
                        "Can't resize while a window is pinned"
                    );
                })
                .on_iteration(7, |world, _| {
                    assert_eq!(pin_inset(world), None);
                    assert_eq!(frame(world, 1).width(), TEST_DISPLAY_WIDTH);
                })
                .run(vec![
                    Event::MenuOpened { window_id: 0 },
                    command(Operation::Pin(if east {
                        Direction::East
                    } else {
                        Direction::West
                    })),
                    command(Operation::Focus(if east {
                        Direction::West
                    } else {
                        Direction::East
                    })),
                    command(operation),
                    command(Operation::Focus(if east {
                        Direction::East
                    } else {
                        Direction::West
                    })),
                    command(Operation::Pin(if east {
                        Direction::East
                    } else {
                        Direction::West
                    })),
                    command(Operation::Focus(Direction::Nth(1))),
                    command(Operation::Resize(ResizeDirection::Grow)),
                ]);
        }
    }
}

#[test]
fn blocked_center_explains_why_in_a_brief_top_notice() {
    use crate::ecs::{FlashMessage, TopCenterMessage};
    for direction in [Direction::West, Direction::East] {
        TestHarness::new()
            .with_windows(2)
            .with_focused_window(0)
            .on_iteration(1, |_, state| {
                state.set_cursor_position(crate::manager::Origin::new(123, 123));
            })
            .on_iteration(2, |world, state| {
                let mut notices = world.query_filtered::<&FlashMessage, With<TopCenterMessage>>();
                assert_eq!(
                    notices.single(world).unwrap().0,
                    "Can't center while a window is pinned"
                );
                assert_eq!(state.cursor_position(), IVec2::new(123, 123));
                assert_focused!(world, 0);
            })
            .on_iteration(6, |world, _| {
                let mut notices = world.query_filtered::<Entity, With<TopCenterMessage>>();
                assert_eq!(
                    notices.iter(world).count(),
                    0,
                    "the notice expires automatically"
                );
            })
            .run(vec![
                Event::MenuOpened { window_id: 0 },
                command(Operation::Pin(direction)),
                command(Operation::Center),
                command(Operation::Center),
                Event::MenuOpened { window_id: 0 },
                Event::MenuOpened { window_id: 0 },
                Event::MenuOpened { window_id: 0 },
            ]);
    }
}

/// Narrowing the windows beside a pin keeps the focused one centred where it
/// was, which cuts its neighbour at the pin's edge. That neighbour is parked,
/// so the strip has to move or a gap is left beside the pin.
#[test]
fn changing_columns_leaves_no_gap_beside_a_pin() {
    let config = Config::try_from(
        "[options]\nauto_fill_width = true\n[columns]\nbuiltin = 2\nexternal = 2\n[bindings]\n",
    )
    .expect("config should parse");
    let settle = std::time::Duration::from_millis(500);
    let mut harness = TestHarness::new().with_config(config).with_windows(5);
    harness.advance(settle);
    for operation in [
        Operation::Focus(Direction::First),
        Operation::Pin(Direction::West),
        Operation::Focus(Direction::Nth(2)),
        Operation::SetColumns(3),
    ] {
        harness.app.world_mut().write_message(command(operation));
        harness.advance(settle);
    }

    let (pinned, _) = (0..5)
        .map(|id| (id, pin_and_column(harness.world(), id).1))
        .find(|(_, column)| column.is_none())
        .expect("a pinned window");
    let pin_edge = frame(harness.world(), pinned).max.x;
    let nearest = (0..5)
        .filter(|id| *id != pinned)
        .map(|id| frame(harness.world(), id))
        .filter(|frame| frame.min.y < VIEWPORT_HEIGHT / 2 && frame.min.x < TEST_DISPLAY_WIDTH - 20)
        .map(|frame| frame.min.x)
        .min()
        .expect("a window beside the pin");
    assert!(
        (nearest - pin_edge).abs() <= 2,
        "the nearest window starts at {nearest}, the pin ends at {pin_edge}"
    );
}

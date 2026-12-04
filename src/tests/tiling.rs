use std::time::Duration;

use crate::commands::{Command, Direction, Operation, ResizeDirection};
use crate::config::{
    Config, InitialWindowWidth, InitialWindowWidthMode, MainOptions, WindowParams,
};
use crate::ecs::SpawnWindowTrigger;
use crate::ecs::layout::LayoutStrip;
use crate::events::{DestroySource, Event};
use crate::{assert_window_at, assert_window_size};
use bevy::math::IRect;
use bevy::prelude::*;

use super::*;

#[test]
fn new_window_starts_at_complement_of_focused_width() {
    let mut params = WindowParams::new(".*", None);
    params.width = Some(InitialWindowWidth::Mode(
        InitialWindowWidthMode::ComplementFocused,
    ));
    let config: Config = (MainOptions::default(), vec![params]).into();

    TestHarness::new()
        .with_windows(1)
        .with_focused_window(0)
        .on_iteration(0, move |world, state| {
            world.insert_resource(config.clone());
            let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let window = state.spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 1, frame);
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(1, |world, _state| {
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, 748);
            assert_window_size!(world, 1, TEST_DISPLAY_WIDTH - TEST_WINDOW_WIDTH, 748);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}

#[test]
fn new_window_starts_full_width_after_full_width_focus() {
    let mut fixed = WindowParams::new(".*", None);
    fixed.width = Some(InitialWindowWidth::Ratio(1.0));
    let fixed_config: Config = (MainOptions::default(), vec![fixed]).into();

    let mut dynamic = WindowParams::new(".*", None);
    dynamic.width = Some(InitialWindowWidth::Mode(
        InitialWindowWidthMode::ComplementFocused,
    ));
    let dynamic_config: Config = (MainOptions::default(), vec![dynamic]).into();

    TestHarness::new()
        .with_config(fixed_config)
        .with_windows(1)
        .with_focused_window(0)
        .on_iteration(0, move |world, state| {
            assert_window_size!(world, 0, TEST_DISPLAY_WIDTH, 748);
            world.insert_resource(dynamic_config.clone());
            let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let window = state.spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 1, frame);
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(1, |world, _state| {
            assert_window_size!(world, 1, TEST_DISPLAY_WIDTH, 748);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}

#[test]
fn configured_width_uses_raw_display_bounds_with_edge_padding() {
    let options = MainOptions {
        padding_left: Some(20),
        padding_right: Some(30),
        ..MainOptions::default()
    };
    let mut params = WindowParams::new(".*", None);
    params.width = Some(InitialWindowWidth::Ratio(0.5));
    let config: Config = (options, vec![params]).into();

    TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .on_iteration(0, |world, state| {
            let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let window = state.spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 1, frame);
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(1, |world, _state| {
            assert_window_size!(world, 1, TEST_DISPLAY_WIDTH / 2, 748);
            let mut query = world.query::<(&crate::manager::Window, &crate::ecs::WidthRatio)>();
            let ratio = query
                .iter(world)
                .find_map(|(window, ratio)| (window.id() == 1).then_some(ratio.0));
            assert_eq!(ratio, Some(0.5));
        })
        .run(vec![Event::MenuOpened { window_id: 0 }]);
}

#[test]
#[allow(clippy::too_many_lines)]
fn test_window_shuffle() {
    const PADDING_LEFT: u16 = 3;
    const PADDING_RIGHT: u16 = 5;
    const PADDING_TOP: u16 = 7;
    const PADDING_BOTTOM: u16 = 9;
    const SLIVER_WIDTH: u16 = 5;

    let commands = vec![
        Event::MenuOpened { window_id: 0 }, // 0
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        }, // 2
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        }, // 3
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        }, // 4
        Event::Command {
            command: Command::Window(Operation::Stack(true)),
        }, // 5
        Event::Command {
            command: Command::Window(Operation::Center),
        }, // 6
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        }, // 7
        Event::Command {
            command: Command::Window(Operation::Stack(true)),
        }, // 8
        Event::Command {
            command: Command::Window(Operation::Center),
        }, // 9
        Event::Command {
            command: Command::PrintState,
        }, // 10
    ];

    // Logical width includes padding expansion on each side.
    let logical_width = TEST_WINDOW_WIDTH;
    let top_edge = TEST_MENUBAR_HEIGHT + i32::from(PADDING_TOP);
    let left_edge = i32::from(PADDING_LEFT);
    let right_edge = TEST_DISPLAY_WIDTH - i32::from(PADDING_RIGHT);
    let offscreen_right = right_edge - i32::from(SLIVER_WIDTH) + i32::from(PADDING_RIGHT);
    let offscreen_left =
        left_edge - logical_width + i32::from(SLIVER_WIDTH) - i32::from(PADDING_LEFT);
    let centered = (TEST_DISPLAY_WIDTH - logical_width) / 2;

    let mut params = WindowParams::new(".*", None);
    params.vertical_padding = Some(3);
    params.horizontal_padding = Some(2);
    let config: Config = (
        MainOptions {
            padding_left: Some(PADDING_LEFT),
            padding_right: Some(PADDING_RIGHT),
            padding_top: Some(PADDING_TOP),
            padding_bottom: Some(PADDING_BOTTOM),
            ..Default::default()
        },
        vec![params],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(5)
        .on_iteration(2, move |world, _state| {
            assert_window_at!(world, 0, offscreen_left, top_edge);
            assert_window_at!(world, 1, offscreen_left, top_edge);
            assert_window_at!(world, 2, right_edge - 3 * logical_width, top_edge);
            assert_window_at!(world, 3, right_edge - 2 * logical_width, top_edge);
            assert_window_at!(world, 4, right_edge - logical_width, top_edge);
        })
        .on_iteration(3, move |world, _state| {
            assert_window_at!(world, 0, left_edge, top_edge);
            assert_window_at!(world, 1, left_edge + logical_width, top_edge);
            assert_window_at!(world, 2, left_edge + 2 * logical_width, top_edge);
            assert_window_at!(world, 3, offscreen_right, top_edge);
            assert_window_at!(world, 4, offscreen_right, top_edge);
        })
        .on_iteration(6, move |world, _state| {
            assert_window_at!(world, 0, centered, top_edge);
            assert_window_at!(world, 1, centered, 393);
            assert_window_at!(world, 2, centered + logical_width, top_edge);
            assert_window_at!(world, 3, offscreen_right, top_edge);
            assert_window_at!(world, 4, offscreen_right, top_edge);
        })
        .on_iteration(10, move |world, _state| {
            assert_window_at!(world, 0, centered, top_edge);
            assert_window_at!(world, 1, centered, 271);
            assert_window_at!(world, 2, centered, 515);
            assert_window_at!(world, 3, centered + logical_width, top_edge);
            assert_window_at!(world, 4, offscreen_right, top_edge);
        })
        .run(commands);
}

#[test]
fn test_window_balance() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Resize(ResizeDirection::Grow)),
        },
        Event::Command {
            command: Command::Window(Operation::Balance),
        },
    ];

    TestHarness::new()
        .with_windows(3)
        .on_iteration(1, |world, _state| {
            // After grow, window 0 should be 512 (50% of 1024).
            assert_window_size!(world, 0, 512, 748);
        })
        .on_iteration(2, |world, _state| {
            // After balance, all windows should match window 0's width.
            assert_window_size!(world, 0, 512, 748);
            assert_window_size!(world, 1, 512, 748);
            assert_window_size!(world, 2, 512, 748);
        })
        .run(commands);
}

#[test]
fn test_startup_windows() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_windows(5)
        .on_iteration(4, |world, _state| {
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 1, 400, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 2, 800, TEST_MENUBAR_HEIGHT);
        })
        .run(commands);
}

#[test]
fn test_window_resize_grow_and_shrink_cycle() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Resize(ResizeDirection::Grow)),
        },
        Event::Command {
            command: Command::Window(Operation::Resize(ResizeDirection::Grow)),
        },
        Event::Command {
            command: Command::Window(Operation::Resize(ResizeDirection::Grow)),
        },
        Event::Command {
            command: Command::Window(Operation::Resize(ResizeDirection::Shrink)),
        },
    ];

    let config: Config = (
        MainOptions {
            preset_column_widths: vec![0.25, 0.5, 0.75],
            continuous_swipe: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .on_iteration(1, |world, _state| {
            assert_window_size!(world, 0, 512, 748);
        })
        .on_iteration(2, |world, _state| {
            assert_window_size!(world, 0, 768, 748);
        })
        .on_iteration(3, |world, _state| {
            assert_window_size!(world, 0, 256, 748);
        })
        .on_iteration(4, |world, _state| {
            assert_window_size!(world, 0, 768, 748);
        })
        .run(commands);
}

/// Stacks two windows, then cycles the focused one's height through the
/// presets. The window above it — the only neighbour, since the focused one is
/// last in the stack — absorbs the whole difference, and the column keeps
/// filling the viewport.
#[test]
fn test_window_vertical_resize_grow_and_shrink_cycle() {
    // The viewport is `TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT` tall and the
    // two stacked windows split it evenly to start with.
    const VIEWPORT_HEIGHT: i32 = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;

    let commands = vec![
        Event::MenuOpened { window_id: 0 }, // 0
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        }, // 1
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        }, // 2
        Event::Command {
            command: Command::Window(Operation::Stack(true)),
        }, // 3
        Event::Command {
            command: Command::Window(Operation::ResizeVertical(ResizeDirection::Grow)),
        }, // 4
        Event::Command {
            command: Command::Window(Operation::ResizeVertical(ResizeDirection::Grow)),
        }, // 5
        Event::Command {
            command: Command::Window(Operation::ResizeVertical(ResizeDirection::Shrink)),
        }, // 6
    ];

    let config: Config = (
        MainOptions {
            preset_stack_heights: vec![0.3, 0.5, 0.7],
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(3, |world, _state| {
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT / 2);
            assert_window_size!(world, 1, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT / 2);
        })
        .on_iteration(4, |world, _state| {
            // 0.7 of the viewport, with window 0 giving up exactly the delta.
            assert_window_size!(world, 1, TEST_WINDOW_WIDTH, 524);
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT - 524);
        })
        .on_iteration(5, |world, _state| {
            // Past the last preset, so it cycles back to the smallest.
            assert_window_size!(world, 1, TEST_WINDOW_WIDTH, 224);
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT - 224);
        })
        .on_iteration(6, |world, _state| {
            // Below the smallest preset, so shrinking cycles to the largest.
            assert_window_size!(world, 1, TEST_WINDOW_WIDTH, 524);
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT - 524);
        })
        .run(commands);
}

/// `window_wider` / `window_narrower` move the width by a fixed fraction of
/// the display instead of jumping between presets, and stop at full width.
#[test]
fn test_window_step_width() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::StepWidth(ResizeDirection::Grow)),
        },
        Event::Command {
            command: Command::Window(Operation::StepWidth(ResizeDirection::Grow)),
        },
        Event::Command {
            command: Command::Window(Operation::StepWidth(ResizeDirection::Shrink)),
        },
    ];

    // 400px of a 1024px display, stepping by 5% (51.2px) at a time.
    TestHarness::new()
        .with_windows(1)
        .on_iteration(1, |world, _state| {
            assert_window_size!(world, 0, 451, 748);
        })
        .on_iteration(2, |world, _state| {
            assert_window_size!(world, 0, 502, 748);
        })
        .on_iteration(3, |world, _state| {
            assert_window_size!(world, 0, 451, 748);
        })
        .run(commands);
}

#[test]
fn test_window_step_width_stops_at_full_width() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::StepWidth(ResizeDirection::Grow)),
        },
        Event::Command {
            command: Command::Window(Operation::StepWidth(ResizeDirection::Grow)),
        },
        Event::Command {
            command: Command::Window(Operation::StepWidth(ResizeDirection::Grow)),
        },
    ];

    let config: Config = (
        MainOptions {
            window_width_step: Some(0.4),
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .on_iteration(1, |world, _state| {
            assert_window_size!(world, 0, 810, 748);
        })
        .on_iteration(2, |world, _state| {
            assert_window_size!(world, 0, TEST_DISPLAY_WIDTH, 748);
        })
        .on_iteration(3, |world, _state| {
            assert_window_size!(world, 0, TEST_DISPLAY_WIDTH, 748);
        })
        .run(commands);
}

/// `window_taller` / `window_shorter` step a stacked window's height by 10% of
/// the viewport, with the neighbour absorbing the difference.
#[test]
fn test_window_step_height_in_stack() {
    const VIEWPORT_HEIGHT: i32 = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;

    let commands = vec![
        Event::MenuOpened { window_id: 0 }, // 0
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        }, // 1
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        }, // 2
        Event::Command {
            command: Command::Window(Operation::Stack(true)),
        }, // 3
        Event::Command {
            command: Command::Window(Operation::StepHeight(ResizeDirection::Grow)),
        }, // 4
        Event::Command {
            command: Command::Window(Operation::StepHeight(ResizeDirection::Shrink)),
        }, // 5
    ];

    TestHarness::new()
        .with_windows(2)
        .on_iteration(3, |world, _state| {
            assert_window_size!(world, 1, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT / 2);
        })
        .on_iteration(4, |world, _state| {
            // 0.5 + 0.1 of the 748px viewport.
            assert_window_size!(world, 1, TEST_WINDOW_WIDTH, 449);
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT - 449);
        })
        .on_iteration(5, |world, _state| {
            assert_window_size!(world, 1, TEST_WINDOW_WIDTH, 374);
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT - 374);
        })
        .run(commands);
}

/// A preset that would starve the neighbour is clamped to leave it the minimum
/// window height, rather than letting the binpacker average the column.
#[test]
fn test_window_vertical_resize_leaves_the_neighbour_its_minimum() {
    const VIEWPORT_HEIGHT: i32 = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;
    const MIN_WINDOW_HEIGHT: i32 = 200;

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(true)),
        },
        Event::Command {
            command: Command::Window(Operation::ResizeVertical(ResizeDirection::Grow)),
        },
    ];

    let config: Config = (
        MainOptions {
            // 0.9 of the viewport would leave the neighbour 75px.
            preset_stack_heights: vec![0.5, 0.9],
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(4, |world, _state| {
            assert_window_size!(
                world,
                1,
                TEST_WINDOW_WIDTH,
                VIEWPORT_HEIGHT - MIN_WINDOW_HEIGHT
            );
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, MIN_WINDOW_HEIGHT);
        })
        .run(commands);
}

/// Outside a stack the binpacker always stretches a column's lone member to the
/// full viewport, so the command is a no-op there.
#[test]
fn test_window_vertical_resize_is_a_noop_outside_a_stack() {
    const VIEWPORT_HEIGHT: i32 = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::ResizeVertical(ResizeDirection::Shrink)),
        },
    ];

    let config: Config = (
        MainOptions {
            preset_stack_heights: vec![0.3, 0.5, 0.7],
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(1, |world, _state| {
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT);
            assert_window_size!(world, 1, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT);
        })
        .run(commands);
}

#[test]
fn test_window_can_resize_to_two_display_widths_and_scroll() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::SetWidth(2.0)),
        },
        Event::Swipe {
            delta: 0.3,
            fingers: 3,
            distance_cm: 0.0,
        },
        Event::Command {
            command: Command::Window(Operation::Snap),
        },
    ];

    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            animation_speed: Some(10000.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .on_iteration(1, |world, _state| {
            assert_window_size!(world, 0, 2048, 748);
            assert_oversized_window_is_pannable(world, 0);
        })
        .on_iteration(2, |world, _state| {
            assert_window_size!(world, 0, 2048, 748);
            assert_oversized_window_is_pannable(world, 0);
        })
        .on_iteration(3, |world, _state| {
            assert_window_size!(world, 0, 2048, 748);
            assert_oversized_window_is_pannable(world, 0);
        })
        .run(commands);
}

/// A `LayoutOp::SetWidth` handed back by a Lua handler must resize the focused
/// window just like the interactive `Operation::SetWidth` path, instead of only
/// storing a `WidthRatio` that nothing consumes and the next bounds sync
/// overwrites from the live frame.
#[test]
fn test_lua_set_width_layout_op_resizes_the_focused_window() {
    use crate::types::windowset::LayoutOp;

    const VIEWPORT_HEIGHT: i32 = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;

    let commands = vec![Event::Command {
        command: Command::Layout(vec![LayoutOp::SetWidth {
            window: 0,
            ratio: 0.5,
        }]),
    }];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(2, |world, _state| {
            assert_window_size!(world, 0, TEST_DISPLAY_WIDTH / 2, VIEWPORT_HEIGHT);
        })
        .run(commands);
}

fn assert_oversized_window_is_pannable(world: &mut World, id: i32) {
    let mut query = world.query::<&crate::manager::Window>();
    let window = query
        .iter(world)
        .find(|window| window.id() == id)
        .expect("window not found");
    let x = window.frame().min.x;
    assert!(
        (-TEST_DISPLAY_WIDTH..=0).contains(&x),
        "oversized window must stay within its pannable range, got x={x}"
    );
}

/// A floating window is out of the tiling layout, so it must not keep a slot in
/// the strip: the tiler lays columns out left to right by accumulated width, so
/// a floating member reserves space no tiled window occupies — a gap.
#[test]
fn test_floating_window_does_not_hold_a_slot_in_the_strip() {
    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        }, // 0
        Event::Command {
            command: Command::Window(Operation::Manage),
        }, // 1 — float the focused window
        Event::Command {
            command: Command::PrintState,
        }, // 2
    ];

    TestHarness::new()
        .with_windows(3)
        .on_iteration(0, |world, _state| {
            // Window 0 holds the focus, so it is the one about to float.
            assert_eq!(window_x(world, 0), 0);
            assert_eq!(window_x(world, 1), TEST_WINDOW_WIDTH);
            assert_eq!(window_x(world, 2), 2 * TEST_WINDOW_WIDTH);
        })
        .on_iteration(2, |world, _state| {
            let entity = find_window_entity(0, world);
            let mut query = world.query::<&LayoutStrip>();
            assert!(
                !query.iter(world).any(|strip| strip.contains(entity)),
                "a floating window must not stay in any layout strip"
            );
            // The slot it vacated has to close up: window 1 slides to the left
            // edge rather than leaving an empty column where window 0 was.
            assert_eq!(
                window_x(world, 1),
                0,
                "the tiled windows must close the gap the floating one left"
            );
            assert_eq!(window_x(world, 2), TEST_WINDOW_WIDTH);
        })
        .run(commands);
}

#[test]
fn test_unordered_window_releases_its_layout_space() {
    let mut harness = TestHarness::new().with_windows(3);

    // Allow initial layout to settle.
    harness.advance(Duration::from_millis(100));
    assert_eq!(window_x(harness.app.world_mut(), 0), 0);
    assert_eq!(window_x(harness.app.world_mut(), 1), TEST_WINDOW_WIDTH);
    assert_eq!(window_x(harness.app.world_mut(), 2), TEST_WINDOW_WIDTH * 2);

    // Window 1 disappears silently from the OS (unordered on WindowServer and dead in AX).
    harness.mock_state.os_vanish_window(1);

    // Step past the 1-second periodic CLOSED_WINDOW_CHECK_FREQ timer.
    harness.advance(Duration::from_millis(1100));

    let mut query = harness.app.world_mut().query::<&crate::manager::Window>();
    assert!(
        query
            .iter(harness.app.world())
            .all(|window| window.id() != 1),
        "unordered window 1 should be removed within periodic check"
    );
    assert_eq!(window_x(harness.app.world_mut(), 0), 0);
    assert_eq!(window_x(harness.app.world_mut(), 2), TEST_WINDOW_WIDTH);
}

/// The same invariant for a window floated by a config rule rather than by the
/// toggle. This is the path that runs while the window is being spawned, so it
/// races the strip insertion the tiling path is doing at the same time.
#[test]
fn test_rule_floated_window_does_not_hold_a_slot_in_the_strip() {
    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    // Only window 1 floats; 0 and 2 tile as usual.
    let mut params = WindowParams::new("^Window 1$", None);
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();

    TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .on_iteration(1, |world, _state| {
            let entity = find_window_entity(1, world);
            let mut query = world.query::<&LayoutStrip>();
            assert!(
                !query.iter(world).any(|strip| strip.contains(entity)),
                "a rule-floated window must not stay in any layout strip"
            );
            assert_eq!(
                window_x(world, 2) - window_x(world, 0),
                TEST_WINDOW_WIDTH,
                "the tiled windows must close the gap the floating one left"
            );
        })
        .run(commands);
}

/// Closing a window while its application stays alive must free its slot in
/// the strip. The AX element of such a window often keeps answering queries
/// after the window is gone, which used to make `window_destroyed_trigger`
/// mistake the destroy event for a space change and leave a gap where the
/// window had been.
#[test]
fn test_closing_window_of_live_app_closes_the_gap() {
    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        }, // 0
        Event::Command {
            command: Command::PrintState,
        }, // 1
        Event::Command {
            command: Command::PrintState,
        }, // 2
    ];

    TestHarness::new()
        .with_windows(3)
        .on_iteration(0, |world, state| {
            let left = window_x(world, 0);
            assert_eq!(
                window_x(world, 2) - left,
                2 * TEST_WINDOW_WIDTH,
                "three windows should tile side by side before the close"
            );
            state.os_close_window(1);
        })
        .on_iteration(2, |world, _state| {
            assert!(
                !window_exists(world, 1),
                "closed window must be dropped from the world"
            );
            assert_eq!(
                window_x(world, 2) - window_x(world, 0),
                TEST_WINDOW_WIDTH,
                "surviving windows must close the gap left by window 1"
            );
        })
        .run(commands);
}

/// A space notification for a window whose AX element is gone is a real close,
/// not a space change. It must be recognised on its own, without waiting for
/// the periodic unordered-window sweep, even though `role()` is cached.
#[test]
fn test_space_notification_for_dead_window_removes_it() {
    let mut harness = TestHarness::new().with_windows(3);
    harness.advance(Duration::from_millis(100));

    harness.mock_state.os_vanish_window(1);
    harness
        .app
        .world_mut()
        .write_message::<Event>(Event::WindowDestroyed {
            window_id: 1,
            source: DestroySource::SpaceNotification,
        });
    // Well short of the 1-second CLOSED_WINDOW_CHECK_FREQ sweep, so only the
    // destroy event can remove the window.
    harness.advance(Duration::from_millis(60));

    assert!(
        !window_exists(harness.app.world_mut(), 1),
        "a space notification for a dead window must remove it"
    );
}

/// Closing a floating window despawns it, which removes its `Unmanaged` marker.
/// That removal must not put the dying window back into the layout strip.
#[test]
fn test_closing_floating_window_does_not_reinsert_it_into_the_strip() {
    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    let mut params = WindowParams::new("^Window 1$", None);
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();

    TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .on_iteration(0, |_world, state| state.os_close_window(1))
        .on_iteration(1, |world, _state| {
            assert!(!window_exists(world, 1), "closed window must be despawned");
            let mut strips = world.query::<&LayoutStrip>();
            let entities = strips
                .iter(world)
                .flat_map(LayoutStrip::all_windows)
                .collect::<Vec<_>>();
            for entity in entities {
                assert!(
                    world.get::<crate::manager::Window>(entity).is_some(),
                    "strip holds {entity}, which is no longer a window"
                );
            }
        })
        .run(commands);
}

fn window_x(world: &mut World, id: i32) -> i32 {
    let mut query = world.query::<&crate::manager::Window>();
    query
        .iter(world)
        .find(|window| window.id() == id)
        .unwrap_or_else(|| panic!("window {id} not found"))
        .frame()
        .min
        .x
}

fn window_exists(world: &mut World, id: i32) -> bool {
    let mut query = world.query::<&crate::manager::Window>();
    query.iter(world).any(|window| window.id() == id)
}

/// A `subrole` window rule applies its effects only to windows reporting that
/// subrole: an app's dialog floats while its standard window stays tiled.
#[test]
fn test_subrole_window_rule_floats_only_matching_windows() {
    let config = Config::try_from(
        r#"
[options]

[bindings]

[windows.dialogs]
title = ".*"
subrole = "AXDialog"
floating = true
"#,
    )
    .expect("config should parse");

    let commands = vec![Event::Command {
        command: Command::PrintState,
    }];

    TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .with_window(1, |window| window.subrole = "AXDialog".to_string())
        // Iterations are 0-indexed: this is the only command's iteration.
        .on_iteration(0, |world, _state| {
            let is_floating = |world: &mut World, id| {
                let entity = find_window_entity(id, world);
                matches!(
                    world.entity(entity).get::<crate::ecs::Unmanaged>(),
                    Some(crate::ecs::Unmanaged::Floating)
                )
            };
            assert!(!is_floating(world, 0), "standard window must stay tiled");
            assert!(is_floating(world, 1), "dialog must float");
        })
        .run(commands);
}

/// A `fullscreenable = false` rule floats windows without a full-screen button
/// (e.g. Finder's copy progress window, which reports `AXStandardWindow`)
/// while ordinary windows of the same app stay tiled.
#[test]
fn test_fullscreenable_window_rule_floats_utility_windows() {
    let config = Config::try_from(
        r#"
[options]

[bindings]

[windows.utility]
title = ".*"
fullscreenable = false
floating = true
"#,
    )
    .expect("config should parse");

    let commands = vec![Event::Command {
        command: Command::PrintState,
    }];

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .with_window(1, |window| window.fullscreenable = false)
        // Iterations are 0-indexed: this is the only command's iteration.
        .on_iteration(0, |world, _state| {
            let is_floating = |world: &mut World, id| {
                let entity = find_window_entity(id, world);
                matches!(
                    world.entity(entity).get::<crate::ecs::Unmanaged>(),
                    Some(crate::ecs::Unmanaged::Floating)
                )
            };
            assert!(
                !is_floating(world, 0),
                "a fullscreenable window must stay tiled"
            );
            assert!(is_floating(world, 1), "a utility window must float");
        })
        .run(commands);
}

fn tick() -> Event {
    Event::Command {
        command: Command::PrintState,
    }
}

fn utility_rule_config() -> Config {
    Config::try_from(
        r#"
[options]

[bindings]

[windows.utility]
title = ".*"
fullscreenable = false
floating = true
"#,
    )
    .expect("config should parse")
}

fn floating_rule_state(world: &mut World, id: crate::platform::WinID) -> (bool, bool) {
    let entity = find_window_entity(id, world);
    let floating = matches!(
        world.entity(entity).get::<crate::ecs::Unmanaged>(),
        Some(crate::ecs::Unmanaged::Floating)
    );
    let tiled = world
        .query::<&LayoutStrip>()
        .iter(world)
        .any(|strip| strip.contains(entity));
    (floating, tiled)
}

fn release_mouse(world: &mut World) {
    world.write_message(Event::MouseUp {
        point: objc2_core_foundation::CGPoint::new(0.0, 0.0),
        modifiers: crate::platform::Modifiers::empty(),
    });
}

/// A window torn off a Chromium tab strip shows a disabled full-screen button
/// until the tab is dropped, so a `fullscreenable = false` rule floats it on
/// spawn. Once the button is enabled after the mouse-up, it joins the strip.
#[test]
fn torn_off_tab_window_tiles_after_the_drop() {
    TestHarness::new()
        .with_config(utility_rule_config())
        .with_windows(1)
        .on_iteration(0, |world, state| {
            let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let window = state.spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 1, frame);
            state.update_window(1, |window| window.fullscreenable = false);
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(1, |world, _state| {
            assert_eq!(
                floating_rule_state(world, 1),
                (true, false),
                "mid-drag, the rule floats it"
            );
            // Released before the app re-enables the button.
            release_mouse(world);
        })
        .on_iteration(2, |world, state| {
            assert_eq!(floating_rule_state(world, 1), (true, false));
            state.update_window(1, |window| window.fullscreenable = true);
        })
        .on_iteration(3, |world, _state| {
            assert_eq!(
                floating_rule_state(world, 1),
                (false, true),
                "after the drop it tiles"
            );
        })
        .run(vec![tick(), tick(), tick(), tick()]);
}

/// A window that really has no full-screen button keeps floating however
/// often the mouse comes up.
#[test]
fn utility_window_keeps_floating_after_a_mouse_up() {
    TestHarness::new()
        .with_config(utility_rule_config())
        .with_windows(1)
        .on_iteration(0, |world, state| {
            let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let window = state.spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 1, frame);
            state.update_window(1, |window| window.fullscreenable = false);
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(1, |world, _state| release_mouse(world))
        .on_iteration(2, |world, _state| {
            assert_eq!(floating_rule_state(world, 1), (true, false));
        })
        .run(vec![tick(), tick(), tick()]);
}

/// A window floated by the rule and then tiled by hand is left alone.
#[test]
fn hand_tiled_utility_window_is_not_rechecked() {
    TestHarness::new()
        .with_config(utility_rule_config())
        .with_windows(1)
        .on_iteration(0, |world, state| {
            let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let window = state.spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 1, frame);
            state.update_window(1, |window| window.fullscreenable = false);
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(1, |world, _state| {
            let entity = find_window_entity(1, world);
            world.entity_mut(entity).remove::<crate::ecs::Unmanaged>();
        })
        .on_iteration(2, |world, _state| {
            let mut rechecks = world.query::<&crate::ecs::FloatRuleRecheck>();
            assert_eq!(rechecks.iter(world).count(), 0);
        })
        .run(vec![tick(), tick(), tick()]);
}

/// A tiled window that a rule floats by the time it next gains focus floats
/// then: e.g. a settings window built with its full-screen button enabled and
/// disabled a moment later, or one its app only hides on close and shows again.
#[test]
fn tiled_window_floats_on_focus_once_a_rule_matches() {
    TestHarness::new()
        .with_config(utility_rule_config())
        .with_windows(2)
        .on_iteration(0, |_world, state| state.focus_window(0))
        .on_iteration(1, |world, state| {
            crate::assert_focused!(world, 0);
            assert_eq!(
                floating_rule_state(world, 1),
                (false, true),
                "spawned with a full-screen button, it tiles"
            );
            state.update_window(1, |window| window.fullscreenable = false);
            state.focus_window(1);
        })
        .on_iteration(3, |world, _state| {
            crate::assert_focused!(world, 1);
            assert_eq!(
                floating_rule_state(world, 1),
                (true, false),
                "focused without one, it floats"
            );
            assert_eq!(
                floating_rule_state(world, 0),
                (false, true),
                "its neighbour stays tiled"
            );
        })
        .run(vec![tick(), tick(), tick(), tick()]);
}

/// A window the user tiled by hand out of floating stays tiled on focus, even
/// though its rule still floats it.
#[test]
fn hand_tiled_window_stays_tiled_on_focus() {
    let manage = Event::Command {
        command: Command::Window(Operation::Manage),
    };
    let commands = vec![tick(), tick(), manage, tick(), tick(), tick()];

    TestHarness::new()
        .with_config(utility_rule_config())
        .with_windows(2)
        .with_window(1, |window| window.fullscreenable = false)
        .on_iteration(0, |world, state| {
            assert_eq!(floating_rule_state(world, 1), (true, false));
            state.focus_window(1);
        })
        .on_iteration(1, |world, _state| crate::assert_focused!(world, 1))
        .on_iteration(3, |world, state| {
            assert_eq!(
                floating_rule_state(world, 1),
                (false, true),
                "the toggle tiles it"
            );
            state.focus_window(0);
        })
        .on_iteration(4, |world, state| {
            crate::assert_focused!(world, 0);
            state.focus_window(1);
        })
        .on_iteration(5, |world, _state| {
            crate::assert_focused!(world, 1);
            assert_eq!(
                floating_rule_state(world, 1),
                (false, true),
                "tiled by hand, it stays tiled"
            );
        })
        .run(commands);
}

/// Regression test: during startup (`Initializing`), `apply_window_defaults` and
/// `apply_window_positions` must classify floating windows as `Unmanaged::Floating`
/// *before* `finish_setup` populates the workspace strip and selects the initial
/// focused window. Otherwise, a floating window that appears first in the
/// workspace window list is treated as managed by `finish_setup` and steals
/// `FocusedMarker` from the first tiled window, or `finish_setup` removes
/// `Initializing` before `apply_window_positions` runs and causes startup
/// windows to be treated as runtime spawns.
#[test]
fn test_startup_floating_window_does_not_steal_initial_focus_or_enter_strip() {
    let mut params = WindowParams::new("^Window 0$", None);
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();

    let commands = vec![Event::Command {
        command: Command::PrintState,
    }];

    TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .on_iteration(0, |world, _state| {
            let win0 = find_window_entity(0, world);
            let win1 = find_window_entity(1, world);
            let win2 = find_window_entity(2, world);

            assert!(
                matches!(
                    world.entity(win0).get::<crate::ecs::Unmanaged>(),
                    Some(crate::ecs::Unmanaged::Floating)
                ),
                "window 0 must be marked Unmanaged::Floating during startup"
            );
            assert!(
                world
                    .entity(win0)
                    .get::<crate::ecs::FocusedMarker>()
                    .is_none(),
                "floating window 0 must not receive initial FocusedMarker"
            );
            assert!(
                world
                    .entity(win1)
                    .get::<crate::ecs::FocusedMarker>()
                    .is_some(),
                "first tiled window (1) must receive initial FocusedMarker"
            );

            let mut strips = world.query::<&LayoutStrip>();
            let strip = strips.single(world).expect("single active strip");
            assert_eq!(
                strip.all_windows(),
                vec![win1, win2],
                "strip must contain only tiled windows in workspace order without holes"
            );
            assert_window_at!(world, 1, 0, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 2, TEST_WINDOW_WIDTH, TEST_MENUBAR_HEIGHT);
        })
        .run(commands);
}

/// Regression test: stacking an already-focused window (`Operation::Stack(true)`)
/// when `auto_center = false` and `continuous_swipe = false` must compute the
/// strip offset from the window's new layout slot (`layout_position.0 + strip_target`)
/// and clamp the strip to `display_bounds.min.x` (`0`) when the stacked strip fits
/// inside the viewport, rather than anchoring the strip to the window's pre-stack
/// `moving_frame` X coordinate (`400`).
#[test]
fn test_stacking_focused_window_pins_strip_to_left_edge_when_strip_fits_viewport() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(true)),
        },
    ];

    TestHarness::new()
        .with_windows(2)
        .on_iteration(1, |world, _state| {
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 1, TEST_WINDOW_WIDTH, TEST_MENUBAR_HEIGHT);
        })
        .on_iteration(2, |world, _state| {
            let mut query = world
                .query_filtered::<&crate::ecs::Position, With<crate::ecs::ActiveWorkspaceMarker>>();
            let strip_pos = query.single(world).expect("active strip").0;
            assert_eq!(
                strip_pos.x, 0,
                "single-column stacked strip that fits the display must stay pinned at x = 0"
            );
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 1, 0, 394);
        })
        .run(commands);
}

#[test]
fn test_window_resize_moves_subsequent_windows_in_strip() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Resize(ResizeDirection::Grow)),
        },
        Event::Command {
            command: Command::Window(Operation::Resize(ResizeDirection::Shrink)),
        },
    ];

    let config: Config = (
        MainOptions {
            preset_column_widths: vec![0.25, 0.5, 0.75],
            continuous_swipe: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .on_iteration(0, |world, _state| {
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 1, 400, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 2, 800, TEST_MENUBAR_HEIGHT);
        })
        .on_iteration(1, |world, _state| {
            // Window 0 grows from 400 -> 512; windows 1 and 2 must shift right.
            assert_window_size!(world, 0, 512, 748);
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 1, 512, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 2, 912, TEST_MENUBAR_HEIGHT);
        })
        .on_iteration(2, |world, _state| {
            // Window 0 shrinks from 512 -> 256; windows 1 and 2 must shift left.
            assert_window_size!(world, 0, 256, 748);
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 1, 256, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 2, 656, TEST_MENUBAR_HEIGHT);
        })
        .run(commands);
}

#[test]
fn test_window_resize_middle_column_centers_around_window_and_shifts_strip() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Resize(ResizeDirection::Shrink)),
        },
    ];

    let config: Config = (
        MainOptions {
            preset_column_widths: vec![0.25, 0.5, 0.75],
            continuous_swipe: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .on_iteration(1, |world, _state| {
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 1, 400, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 2, 800, TEST_MENUBAR_HEIGHT);
        })
        .on_iteration(2, |world, _state| {
            // Window 1 shrinks from 400 -> 256 around its center (600):
            // its new screen x is 600 - 128 = 472, so the strip shifts right
            // by +72: window 0 moves to 72, window 1 to 472, and window 2 to 728.
            assert_window_size!(world, 1, 256, 748);
            assert_window_at!(world, 0, 72, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 1, 472, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 2, 728, TEST_MENUBAR_HEIGHT);
        })
        .run(commands);
}

#[test]
fn test_full_width_centers_and_fills_viewport_when_window_was_partially_offscreen() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Center),
        },
        Event::Command {
            command: Command::Window(Operation::FullWidth),
        },
        Event::Command {
            command: Command::Window(Operation::FullWidth),
        },
    ];

    let config: Config = (
        MainOptions {
            window_hidden_ratio: Some(0.5),
            continuous_swipe: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(1, |world, _state| {
            // Window 0 (width 400) is centered at x = 312.
            assert_window_at!(world, 0, 312, TEST_MENUBAR_HEIGHT);
        })
        .on_iteration(2, |world, _state| {
            // Even when `window_hidden_ratio` is set (312 / 1024 = 0.30 < 0.5)
            // and window 0 was off-origin, `FullWidth` must bring it fully on
            // screen (`x = 0`, `width = 1024`).
            assert_window_size!(world, 0, 1024, 748);
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
        })
        .on_iteration(3, |world, _state| {
            // Toggling `FullWidth` off restores the original width (400) and
            // centers it in place (`512 - 200 = 312`).
            assert_window_size!(world, 0, 400, 748);
            assert_window_at!(world, 0, 312, TEST_MENUBAR_HEIGHT);
        })
        .run(commands);
}

fn auto_fill_window_width(world: &mut World, window_id: i32) -> i32 {
    let entity = find_window_entity(window_id, world);
    world
        .get::<crate::manager::Window>(entity)
        .unwrap()
        .frame()
        .width()
}

fn spawn_runtime_window(harness: &mut TestHarness, id: i32) {
    let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let window = harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, id, frame);
    harness
        .app
        .world_mut()
        .trigger(SpawnWindowTrigger(vec![window]));
}

#[test]
fn auto_fill_fills_one_window_and_halves_two() {
    let config: Config = (
        MainOptions {
            auto_fill_width: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(0);
    harness.advance(Duration::from_millis(100));

    spawn_runtime_window(&mut harness, 0);
    harness.advance(Duration::from_millis(500));
    assert_eq!(
        auto_fill_window_width(harness.world(), 0),
        TEST_DISPLAY_WIDTH,
        "the first window on an empty workspace fills the screen"
    );

    spawn_runtime_window(&mut harness, 1);
    harness.advance(Duration::from_millis(500));
    assert_eq!(
        auto_fill_window_width(harness.world(), 0),
        TEST_DISPLAY_WIDTH / 2
    );
    assert_eq!(
        auto_fill_window_width(harness.world(), 1),
        TEST_DISPLAY_WIDTH / 2,
        "a second window splits the screen with the first"
    );

    harness.mock_state.os_vanish_window(1);
    harness
        .app
        .world_mut()
        .write_message::<Event>(Event::WindowDestroyed {
            window_id: 1,
            source: DestroySource::SpaceNotification,
        });
    harness.advance(Duration::from_millis(500));
    assert_eq!(
        auto_fill_window_width(harness.world(), 0),
        TEST_DISPLAY_WIDTH,
        "a window left on its own fills the screen again"
    );
}

#[test]
fn auto_fill_leaves_a_resized_window_alone() {
    let config: Config = (
        MainOptions {
            auto_fill_width: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(0);
    harness.advance(Duration::from_millis(100));
    spawn_runtime_window(&mut harness, 0);
    harness.advance(Duration::from_millis(500));

    harness
        .app
        .world_mut()
        .write_message::<Event>(Event::Command {
            command: Command::Window(Operation::StepWidth(ResizeDirection::Shrink)),
        });
    harness.advance(Duration::from_millis(500));
    let resized = auto_fill_window_width(harness.world(), 0);
    assert!(resized < TEST_DISPLAY_WIDTH);

    spawn_runtime_window(&mut harness, 1);
    harness.advance(Duration::from_millis(500));
    assert_eq!(
        auto_fill_window_width(harness.world(), 0),
        resized,
        "a window the user resized keeps its width"
    );
}

#[test]
fn reset_widths_brings_full_width_windows_back_and_leaves_the_rest() {
    let mut harness = TestHarness::new().with_windows(3);
    harness.advance(Duration::from_millis(100));
    let focused = |harness: &mut TestHarness| {
        let world = harness.world();
        let mut query = world
            .query_filtered::<(&crate::manager::Window, Entity), With<crate::ecs::FocusedMarker>>();
        let (window, _) = query.single(world).expect("a focused window");
        (window.id(), window.frame().width())
    };
    let (full_id, _) = focused(&mut harness);
    harness
        .app
        .world_mut()
        .write_message::<Event>(Event::Command {
            command: Command::Window(Operation::FullWidth),
        });
    harness.advance(Duration::from_millis(500));
    assert_eq!(focused(&mut harness).1, TEST_DISPLAY_WIDTH);

    harness
        .app
        .world_mut()
        .write_message::<Event>(Event::Command {
            command: Command::Window(Operation::ResetWidths),
        });
    harness.advance(Duration::from_millis(500));
    for window_id in 0..3 {
        let expected = if window_id == full_id {
            TEST_DISPLAY_WIDTH / 2
        } else {
            TEST_WINDOW_WIDTH
        };
        assert_eq!(
            auto_fill_window_width(harness.world(), window_id),
            expected,
            "window {window_id}"
        );
    }
}

#[test]
fn three_columns_make_resize_and_reset_use_thirds() {
    let mut harness = TestHarness::new().with_windows(3);
    harness.advance(Duration::from_millis(100));
    let command = |harness: &mut TestHarness, operation| {
        harness
            .app
            .world_mut()
            .write_message::<Event>(Event::Command {
                command: Command::Window(operation),
            });
        harness.advance(Duration::from_millis(500));
    };

    // Switching to a different column count resets the widths to it.
    command(&mut harness, Operation::SetColumns(3));
    for window_id in 0..3 {
        assert_eq!(
            auto_fill_window_width(harness.world(), window_id),
            TEST_DISPLAY_WIDTH / 3,
            "window {window_id} should be a third of the display"
        );
    }

    // Resize steps through a column, two of them and the full width.
    let focused = |harness: &mut TestHarness| {
        let world = harness.world();
        let mut query =
            world.query_filtered::<&crate::manager::Window, With<crate::ecs::FocusedMarker>>();
        query
            .single(world)
            .expect("a focused window")
            .frame()
            .width()
    };
    command(&mut harness, Operation::Resize(ResizeDirection::Grow));
    assert_eq!(focused(&mut harness), two_thirds());
    command(&mut harness, Operation::Resize(ResizeDirection::Grow));
    assert_eq!(focused(&mut harness), TEST_DISPLAY_WIDTH);
    command(&mut harness, Operation::Resize(ResizeDirection::Grow));
    assert_eq!(focused(&mut harness), TEST_DISPLAY_WIDTH / 3);

    // Choosing the count it already has leaves the widths alone.
    command(&mut harness, Operation::Resize(ResizeDirection::Grow));
    command(&mut harness, Operation::Resize(ResizeDirection::Grow));
    command(&mut harness, Operation::SetColumns(3));
    assert_eq!(focused(&mut harness), TEST_DISPLAY_WIDTH);

    // Switching count resets the windows a column wide, not a full-width
    // one: that is full width on purpose.
    command(&mut harness, Operation::SetColumns(2));
    assert_eq!(focused(&mut harness), TEST_DISPLAY_WIDTH);
    let mut widths = (0..3)
        .map(|window_id| auto_fill_window_width(harness.world(), window_id))
        .collect::<Vec<_>>();
    widths.sort_unstable();
    assert_eq!(
        widths,
        [
            TEST_DISPLAY_WIDTH / 2,
            TEST_DISPLAY_WIDTH / 2,
            TEST_DISPLAY_WIDTH
        ]
    );

    // Reset widths resets every window, the full-width one too.
    command(&mut harness, Operation::ResetWidths);
    assert_eq!(focused(&mut harness), TEST_DISPLAY_WIDTH / 2);
}

fn two_thirds() -> i32 {
    crate::util::round_px(f64::from(TEST_DISPLAY_WIDTH) * 2.0 / 3.0)
}

#[test]
fn auto_fill_keeps_a_window_two_of_three_columns_wide_until_reset() {
    let config = Config::try_from(
        "[options]\nauto_fill_width = true\n[columns]\nbuiltin = 3\nexternal = 3\n[bindings]\n",
    )
    .expect("config should parse");
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(500));
    let command = |harness: &mut TestHarness, operation| {
        harness
            .app
            .world_mut()
            .write_message::<Event>(Event::Command {
                command: Command::Window(operation),
            });
        harness.advance(Duration::from_millis(500));
    };
    let focused = |harness: &mut TestHarness| {
        let world = harness.world();
        let mut query =
            world.query_filtered::<&crate::manager::Window, With<crate::ecs::FocusedMarker>>();
        query
            .single(world)
            .expect("a focused window")
            .frame()
            .width()
    };
    assert_eq!(focused(&mut harness), TEST_DISPLAY_WIDTH / 3);

    command(&mut harness, Operation::Resize(ResizeDirection::Grow));
    assert_eq!(focused(&mut harness), two_thirds());
    command(&mut harness, Operation::ResetWidths);
    assert_eq!(focused(&mut harness), TEST_DISPLAY_WIDTH / 3);

    command(&mut harness, Operation::Resize(ResizeDirection::Grow));
    command(&mut harness, Operation::Resize(ResizeDirection::Grow));
    assert_eq!(focused(&mut harness), TEST_DISPLAY_WIDTH);
    command(&mut harness, Operation::Resize(ResizeDirection::Grow));
    assert_eq!(focused(&mut harness), TEST_DISPLAY_WIDTH / 3);
}

fn close_runtime_window(harness: &mut TestHarness, id: i32) {
    harness.mock_state.os_vanish_window(id);
    harness
        .app
        .world_mut()
        .write_message::<Event>(Event::WindowDestroyed {
            window_id: id,
            source: DestroySource::SpaceNotification,
        });
    harness.advance(Duration::from_millis(500));
}

#[test]
fn closing_a_third_widens_the_rest_and_opening_one_narrows_them_back() {
    let config: Config = (
        MainOptions {
            auto_fill_width: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(0);
    harness.advance(Duration::from_millis(100));
    harness
        .app
        .world_mut()
        .write_message::<Event>(Event::Command {
            command: Command::Window(Operation::SetColumns(3)),
        });
    harness.advance(Duration::from_millis(100));
    let widths = |harness: &mut TestHarness, ids: &[i32]| {
        ids.iter()
            .map(|id| auto_fill_window_width(harness.world(), *id))
            .collect::<Vec<_>>()
    };

    for id in 0..3 {
        spawn_runtime_window(&mut harness, id);
        harness.advance(Duration::from_millis(500));
    }
    let third = TEST_DISPLAY_WIDTH / 3;
    assert_eq!(widths(&mut harness, &[0, 1, 2]), [third, third, third]);

    close_runtime_window(&mut harness, 2);
    let half = TEST_DISPLAY_WIDTH / 2;
    assert_eq!(
        widths(&mut harness, &[0, 1]),
        [half, half],
        "two windows in three columns share the screen"
    );

    spawn_runtime_window(&mut harness, 3);
    harness.advance(Duration::from_millis(500));
    assert_eq!(
        widths(&mut harness, &[0, 1, 3]),
        [third, third, third],
        "a third window brings back the thirds"
    );

    // Two columns: the last window left fills the screen.
    harness
        .app
        .world_mut()
        .write_message::<Event>(Event::Command {
            command: Command::Window(Operation::SetColumns(2)),
        });
    harness.advance(Duration::from_millis(500));
    close_runtime_window(&mut harness, 3);
    close_runtime_window(&mut harness, 1);
    assert_eq!(widths(&mut harness, &[0]), [TEST_DISPLAY_WIDTH]);
}

fn window_frame(world: &mut World, window_id: i32) -> IRect {
    let entity = find_window_entity(window_id, world);
    world.get::<crate::manager::Window>(entity).unwrap().frame()
}

#[test]
fn auto_filled_windows_all_land_in_view() {
    // As in the shipped config: no auto-centre, and the strip kept against
    // the screen edges.
    let config = Config::try_from(
        "[options]\nauto_fill_width = true\nauto_center = false\nanimation_speed = 30\n[swipe]\ncontinuous = false\n[bindings]\n",
    )
    .expect("config should parse");
    let mut harness = TestHarness::new().with_config(config).with_windows(0);
    harness.advance(Duration::from_millis(100));
    harness
        .app
        .world_mut()
        .write_message::<Event>(Event::Command {
            command: Command::Window(Operation::SetColumns(3)),
        });
    harness.advance(Duration::from_millis(100));

    for (count, ids) in [(1, vec![0]), (2, vec![0, 1]), (3, vec![0, 1, 2])] {
        // Apps open new windows mid-screen, not at the left edge.
        let frame = IRect::from_center_size(
            IVec2::new(TEST_DISPLAY_WIDTH / 2, TEST_DISPLAY_HEIGHT / 2),
            IVec2::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
        );
        let window =
            harness
                .mock_state
                .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, count - 1, frame);
        harness
            .app
            .world_mut()
            .trigger(SpawnWindowTrigger(vec![window]));
        harness.advance(Duration::from_secs(1));
        let mut frames = ids
            .iter()
            .map(|id| window_frame(harness.world(), *id))
            .collect::<Vec<_>>();
        frames.sort_by_key(|frame| frame.min.x);
        assert_eq!(
            frames[0].min.x, 0,
            "{count} windows should start at the left edge: {frames:?}"
        );
        // Thirds of an odd width round down by a pixel.
        assert!(
            (frames.last().unwrap().max.x - TEST_DISPLAY_WIDTH).abs() <= 2,
            "{count} windows should end at the right edge: {frames:?}"
        );
    }
}

/// A window made full width on purpose stays full as windows come and go and
/// the column count changes; the filling windows share what is left. Only
/// resetting the widths makes it fill again.
#[test]
fn a_window_made_full_on_purpose_keeps_its_width() {
    let config = Config::try_from(
        "[options]\nauto_fill_width = true\nauto_center = false\n[swipe]\ncontinuous = false\n[bindings]\n",
    )
    .expect("config should parse");
    let mut harness = TestHarness::new().with_config(config).with_windows(0);
    harness.advance(Duration::from_millis(100));
    let command = |harness: &mut TestHarness, operation| {
        harness
            .app
            .world_mut()
            .write_message::<Event>(Event::Command {
                command: Command::Window(operation),
            });
        harness.advance(Duration::from_millis(500));
    };
    let width = |harness: &mut TestHarness, id| auto_fill_window_width(harness.world(), id);
    command(&mut harness, Operation::SetColumns(3));

    spawn_runtime_window(&mut harness, 0);
    harness.advance(Duration::from_millis(500));
    spawn_runtime_window(&mut harness, 1);
    harness.advance(Duration::from_millis(500));
    let half = TEST_DISPLAY_WIDTH / 2;
    assert_eq!(
        [width(&mut harness, 0), width(&mut harness, 1)],
        [half, half]
    );

    // Window 1 has focus: step it up through two columns to full width, on
    // purpose.
    command(&mut harness, Operation::Resize(ResizeDirection::Grow));
    assert_eq!(width(&mut harness, 1), two_thirds());
    command(&mut harness, Operation::Resize(ResizeDirection::Grow));
    assert_eq!(width(&mut harness, 1), TEST_DISPLAY_WIDTH);
    let third = TEST_DISPLAY_WIDTH / 3;
    assert_eq!(
        width(&mut harness, 0),
        third,
        "beside a full-width window there is no empty space: a column"
    );

    // A new window is a column too; window 1 stays full.
    spawn_runtime_window(&mut harness, 2);
    harness.advance(Duration::from_millis(500));
    assert_eq!(
        width(&mut harness, 1),
        TEST_DISPLAY_WIDTH,
        "full on purpose stays full"
    );
    assert_eq!(
        [width(&mut harness, 0), width(&mut harness, 2)],
        [third, third]
    );

    // A column change leaves it too; the others take the new column.
    command(&mut harness, Operation::SetColumns(2));
    assert_eq!(width(&mut harness, 1), TEST_DISPLAY_WIDTH);
    assert_eq!(
        [width(&mut harness, 0), width(&mut harness, 2)],
        [half, half]
    );

    // Closing a filling window leaves the other a column.
    close_runtime_window(&mut harness, 2);
    assert_eq!(width(&mut harness, 0), half);
    assert_eq!(width(&mut harness, 1), TEST_DISPLAY_WIDTH);

    // Reset widths makes every window fill again.
    command(&mut harness, Operation::ResetWidths);
    assert_eq!(
        [width(&mut harness, 0), width(&mut harness, 1)],
        [half, half]
    );
}

/// A window that spawned floating never got the rule padding; tiling it by
/// hand gives it the same gaps as its neighbours.
#[test]
fn hand_tiled_floating_window_gets_rule_padding() {
    let config = Config::try_from(
        r#"
[options]

[bindings]

[windows.gaps]
title = ".*"
horizontal_padding = 4
vertical_padding = 4

[windows.utility]
title = ".*"
fullscreenable = false
floating = true
"#,
    )
    .expect("config should parse");

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .with_window(1, |window| window.fullscreenable = false)
        .on_iteration(0, move |world, state| {
            assert_eq!(floating_rule_state(world, 1), (true, false));
            assert_eq!(
                state.requested_padding(1),
                (0, 0),
                "floating windows get none"
            );
            assert_eq!(state.requested_padding(0), (4, 4));
            state.focus_window(1);
        })
        .on_iteration(1, |world, _state| crate::assert_focused!(world, 1))
        .on_iteration(2, move |world, state| {
            assert_eq!(floating_rule_state(world, 1), (false, true));
            assert_eq!(state.requested_padding(1), (4, 4), "tiled, it is padded");
        })
        .run(vec![
            tick(),
            tick(),
            Event::Command {
                command: Command::Window(Operation::Manage),
            },
        ]);
}

/// Windows kept against the edges, 400px each on a 1024px screen: three of
/// them overflow it.
fn edge_kept_config() -> Config {
    (
        MainOptions {
            auto_center: Some(false),
            continuous_swipe: Some(false),
            animation_speed: Some(10000.0),
            ..Default::default()
        },
        vec![],
    )
        .into()
}

fn active_strip_x(world: &mut World) -> i32 {
    let mut query =
        world.query_filtered::<&crate::ecs::Position, With<crate::ecs::ActiveWorkspaceMarker>>();
    query.single(world).expect("active strip").0.x
}

/// However the strip got there, a strip wider than the screen that leaves
/// empty space past its last window slides back until that window is flush
/// with the right edge — the rightmost window is never shown centred by
/// accident.
#[test]
fn test_overflowing_strip_never_leaves_a_gap_at_the_right_edge() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];
    let flush_right = TEST_DISPLAY_WIDTH - 3 * TEST_WINDOW_WIDTH;
    let centred = (TEST_DISPLAY_WIDTH - TEST_WINDOW_WIDTH) / 2 - 2 * TEST_WINDOW_WIDTH;

    TestHarness::new()
        .with_config(edge_kept_config())
        .with_windows(3)
        .on_iteration(1, move |world, _state| {
            assert_eq!(active_strip_x(world), flush_right);
            // Something leaves the last window centred, with nothing beside it.
            let mut query = world.query_filtered::<&mut crate::ecs::Position, With<
                crate::ecs::ActiveWorkspaceMarker,
            >>();
            query.single_mut(world).expect("active strip").0.x = centred;
        })
        .on_iteration(3, move |world, _state| {
            assert_eq!(active_strip_x(world), flush_right);
            assert_window_at!(
                world,
                2,
                TEST_DISPLAY_WIDTH - TEST_WINDOW_WIDTH,
                TEST_MENUBAR_HEIGHT
            );
        })
        .run(commands);
}

/// Centring the rightmost window on purpose is the one way to leave space
/// past it, and the strip keeps that placement.
#[test]
fn test_centring_the_rightmost_window_on_purpose_keeps_it_centred() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
        Event::Command {
            command: Command::Window(Operation::Center),
        },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];
    let centred = (TEST_DISPLAY_WIDTH - TEST_WINDOW_WIDTH) / 2;

    TestHarness::new()
        .with_config(edge_kept_config())
        .with_windows(3)
        .on_iteration(2, move |world, _state| {
            assert_window_at!(world, 2, centred, TEST_MENUBAR_HEIGHT);
        })
        .on_iteration(4, move |world, _state| {
            assert_window_at!(world, 2, centred, TEST_MENUBAR_HEIGHT);
        })
        .run(commands);
}

fn auto_fill_config() -> Config {
    (
        MainOptions {
            auto_fill_width: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into()
}

fn command(harness: &mut TestHarness, operation: Operation) {
    harness
        .app
        .world_mut()
        .write_message::<Event>(Event::Command {
            command: Command::Window(operation),
        });
}

#[test]
fn auto_fill_settles_on_a_window_that_will_not_go_narrower() {
    let mut harness = TestHarness::new()
        .with_config(auto_fill_config())
        .with_windows(0);
    harness.advance(Duration::from_millis(100));
    spawn_runtime_window(&mut harness, 0);
    harness.advance(Duration::from_millis(500));

    // Narrower than half the screen it will not go.
    let minimum = TEST_DISPLAY_WIDTH / 2 + 150;
    harness
        .mock_state
        .update_window(0, |window| window.min_width = Some(minimum));
    spawn_runtime_window(&mut harness, 1);
    harness.advance(Duration::from_millis(1000));
    assert_eq!(auto_fill_window_width(harness.world(), 0), minimum);

    // Settled: no resize is asked of it again.
    let requests = |harness: &TestHarness| {
        let mut count = 0;
        harness
            .mock_state
            .update_window(0, |window| count = window.resize_requests);
        count
    };
    let settled = requests(&harness);
    harness.advance(Duration::from_millis(1000));
    assert_eq!(
        requests(&harness),
        settled,
        "auto-fill keeps asking a window for a width it refuses"
    );
    assert_eq!(auto_fill_window_width(harness.world(), 0), minimum);
}

#[test]
fn auto_fill_keeps_the_width_a_window_was_dragged_to() {
    let mut harness = TestHarness::new()
        .with_config(auto_fill_config())
        .with_windows(0);
    harness.advance(Duration::from_millis(100));
    spawn_runtime_window(&mut harness, 0);
    harness.advance(Duration::from_millis(500));
    spawn_runtime_window(&mut harness, 1);
    harness.advance(Duration::from_millis(500));
    assert_eq!(
        auto_fill_window_width(harness.world(), 0),
        TEST_DISPLAY_WIDTH / 2
    );

    // Its edge dragged, as macOS reports it.
    harness.mock_state.os_resize_window(
        0,
        crate::manager::Size::new(300, TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT),
    );
    harness.advance(Duration::from_millis(1000));
    assert_eq!(
        auto_fill_window_width(harness.world(), 0),
        300,
        "a window dragged to a width springs back to its share"
    );
}

#[test]
fn widening_a_stack_beside_a_clamped_window_keeps_each_height() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(Duration::from_millis(100));
    // Stack window 1 under window 0, and make it the taller of the two.
    harness
        .app
        .world_mut()
        .write_message::<Event>(Event::MenuOpened { window_id: 0 });
    harness.advance(Duration::from_millis(100));
    for operation in [
        Operation::Focus(Direction::First),
        Operation::Focus(Direction::East),
        Operation::Stack(true),
        Operation::StepHeight(ResizeDirection::Grow),
    ] {
        command(&mut harness, operation);
        harness.advance(Duration::from_millis(300));
    }

    let height = |harness: &mut TestHarness, id| {
        let entity = find_window_entity(id, harness.world());
        harness
            .world()
            .get::<crate::manager::Window>(entity)
            .unwrap()
            .frame()
            .height()
    };
    let (height_0, height_1) = (height(&mut harness, 0), height(&mut harness, 1));
    assert_ne!(
        height_0, height_1,
        "the stack's windows have uneven heights"
    );

    // The focused window will not go narrower; the column is narrowed. The
    // other one, narrowed, is widened back to the column.
    let width = auto_fill_window_width(harness.world(), 1);
    harness
        .mock_state
        .update_window(1, |window| window.min_width = Some(width));
    command(&mut harness, Operation::StepWidth(ResizeDirection::Shrink));
    harness.advance(Duration::from_millis(1000));

    assert_eq!(auto_fill_window_width(harness.world(), 0), width);
    assert_eq!(
        height(&mut harness, 0),
        height_0,
        "window 0 kept its height"
    );
    assert_eq!(
        height(&mut harness, 1),
        height_1,
        "window 1 kept its height"
    );
}

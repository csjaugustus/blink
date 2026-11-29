use bevy::ecs::world::World;
use bevy::math::{IRect, IVec2};
use objc2_core_foundation::CGPoint;

use crate::commands::{Command, MouseMove};
use crate::config::Config;
use crate::config::point_mode::PointKeys;
use crate::events::Event;
use crate::manager::Origin;
use crate::platform::Modifiers;
use crate::point_mode::{PointLayer, PointMode, zone_center};

use super::*;

const SPACE: u8 = 0x31;
const ESCAPE: u8 = 0x35;
const LEFT: u8 = 0x7B;
const RIGHT: u8 = 0x7C;
const UP: u8 = 0x7E;

fn start() -> Event {
    Event::Command {
        command: Command::Mouse(MouseMove::Point),
    }
}

fn keys() -> PointKeys {
    Config::default().point_mode_keys()
}

fn press(keycode: u8) -> Event {
    Event::PointKey {
        keycode,
        cmd: false,
    }
}

/// `keycode` typed with ⌘ held.
fn press_cmd(keycode: u8) -> Event {
    Event::PointKey { keycode, cmd: true }
}

fn layer(world: &World) -> Option<PointLayer> {
    world
        .resource::<PointMode>()
        .active
        .as_ref()
        .map(|active| active.layer)
}

fn release(keycode: u8) -> Event {
    Event::PointKeyUp { keycode }
}

/// Presses `keycode` at the very end of an iteration, so that with the next
/// iteration's `release` the key is tapped rather than held.
fn tap_down(world: &mut World, keycode: u8) {
    world.write_message(press(keycode));
}

/// The key for cell `zone`, row by row over `qwertyuiop`, `asdfghjkl;`,
/// `zxcvbnm,./`.
fn zone(zone: usize) -> Event {
    press(keys().cells[zone].1)
}

fn active(world: &World) -> bool {
    world.resource::<PointMode>().active.is_some()
}

fn test_display() -> IRect {
    IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT)
}

#[test]
fn zone_keys_jump_nudges_move_and_space_clicks() {
    let (left, up) = (LEFT, UP);
    let step = Config::default().point_mode_nudge();
    let commands = vec![
        start(),
        start(),  // a second tap: the grid layer
        zone(4),  // t: top row, fifth across
        zone(14), // g: middle row, fifth across
        release(left),
        release(up),
        press(SPACE),
    ];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(0, |world, _state| {
            assert_eq!(layer(world), Some(PointLayer::Movement), "it starts moving");
        })
        .on_iteration(1, |world, _state| {
            assert_eq!(layer(world), Some(PointLayer::Grid));
        })
        .on_iteration(2, |world, state| {
            assert!(active(world));
            let picked = world
                .resource::<PointMode>()
                .active
                .as_ref()
                .unwrap()
                .selected;
            assert_eq!(picked, Some(4), "the cell is marked picked");
            assert_eq!(
                state.cursor_position(),
                zone_center(test_display(), &keys(), 4)
            );
        })
        .on_iteration(3, move |world, state| {
            assert!(active(world), "another zone key just moves again");
            assert_eq!(
                state.cursor_position(),
                zone_center(test_display(), &keys(), 14)
            );
            tap_down(world, left);
        })
        .on_iteration(4, move |world, state| {
            assert_eq!(
                state.cursor_position(),
                zone_center(test_display(), &keys(), 14) - IVec2::new(step, 0),
                "a tap nudges once"
            );
            tap_down(world, up);
        })
        .on_iteration(5, move |_world, state| {
            assert_eq!(
                state.cursor_position(),
                zone_center(test_display(), &keys(), 14) - IVec2::new(step, step)
            );
            assert_eq!(state.clicks(), vec![]);
        })
        .on_iteration(6, move |world, state| {
            let at = zone_center(test_display(), &keys(), 14) - IVec2::new(step, step);
            assert!(!active(world), "space leaves");
            assert_eq!(state.clicks(), vec![at], "after clicking where it points");
        })
        .run(commands);
}

#[test]
fn escape_or_a_mouse_click_leave_without_clicking_but_more_taps_flip_layers() {
    let commands = vec![
        start(),
        press(ESCAPE),
        start(),
        start(),
        start(),
        Event::MouseDown {
            point: CGPoint::new(5.0, 5.0),
            modifiers: Modifiers::empty(),
        },
        zone(0),
    ];

    let before = std::rc::Rc::new(std::cell::Cell::new(Origin::ZERO));
    let after = before.clone();

    TestHarness::new()
        .with_windows(1)
        .on_iteration(1, |world, _state| assert!(!active(world)))
        .on_iteration(2, |world, _state| assert!(active(world)))
        .on_iteration(3, |world, _state| {
            assert_eq!(layer(world), Some(PointLayer::Grid), "a second tap: grid");
        })
        .on_iteration(4, |world, _state| {
            assert_eq!(layer(world), Some(PointLayer::Movement), "a third: back");
        })
        .on_iteration(5, move |world, state| {
            assert!(!active(world));
            before.set(state.cursor_position());
        })
        .on_iteration(6, move |_world, state| {
            assert_eq!(
                state.cursor_position(),
                after.get(),
                "keys do nothing once it is off"
            );
            assert_eq!(state.clicks(), vec![]);
        })
        .run(commands);
}

#[test]
fn zones_are_on_the_display_with_the_cursor() {
    let external = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    let harness = TestHarness::new().with_windows(1).with_display(
        EXT_DISPLAY_ID,
        external,
        vec![EXT_WORKSPACE_ID],
    );
    harness
        .mock_state
        .set_cursor_position(Origin::new(TEST_DISPLAY_WIDTH + 300, 400));
    let right = RIGHT;
    let step = Config::default().point_mode_nudge();

    harness
        .on_iteration(0, move |world, _state| {
            let active = world.resource::<PointMode>().active.clone().unwrap();
            assert_eq!(active.display, EXT_DISPLAY_ID);
            assert_eq!(active.frame, external);
        })
        .on_iteration(2, move |world, state| {
            assert_eq!(state.cursor_position(), zone_center(external, &keys(), 9));
            tap_down(world, right);
        })
        .on_iteration(3, move |world, _state| tap_down(world, right))
        .on_iteration(4, move |_world, state| {
            assert_eq!(
                state.cursor_position(),
                zone_center(external, &keys(), 9) + IVec2::new(2 * step, 0),
                "nudged right twice"
            );
        })
        .run(vec![
            start(),
            start(),
            zone(9),
            release(right),
            release(right),
        ]);
}

#[test]
fn a_held_nudge_glides_faster_and_stops_on_release() {
    // The external display, wide enough to glide across without reaching its
    // edge.
    let external = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    let mut harness = TestHarness::new().with_windows(1).with_display(
        EXT_DISPLAY_ID,
        external,
        vec![EXT_WORKSPACE_ID],
    );
    harness
        .mock_state
        .set_cursor_position(Origin::new(TEST_DISPLAY_WIDTH + 1800, 400));
    let left = LEFT;
    let tick = || Event::Command {
        command: Command::PrintState,
    };
    let commands = vec![
        start(),
        tick(), // no cell picked: the whole display is open to it
        press(left),
        tick(),
        release(left),
        tick(),
    ];
    let start = Origin::new(TEST_DISPLAY_WIDTH + 1800, 400);
    let trail = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));

    // Whatever settled the pointer while the windows came up, it starts the
    // glide from here.
    harness = harness.on_iteration(1, move |_world, state| {
        state.set_cursor_position(start);
    });
    // Half a second a step: held for two, released at the start of the
    // third.
    for iteration in 2..=5 {
        let trail = trail.clone();
        harness = harness.on_iteration(iteration, move |world, state| {
            let mut trail = trail.borrow_mut();
            trail.push(start.x - state.cursor_position().x);
            assert_eq!(state.cursor_position().y, start.y, "straight left");
            if iteration < 5 {
                return;
            }
            assert!(active(world));
            assert!(trail[0] > 10, "the first nudge, then gliding: {trail:?}");
            assert!(trail[1] - trail[0] > trail[0], "speeding up: {trail:?}");
            assert!(trail[1] < 1800, "short of the display's edge: {trail:?}");
            assert_eq!(trail[1], trail[2], "released, it stops: {trail:?}");
            assert_eq!(trail[2], trail[3], "and stays stopped: {trail:?}");
        });
    }
    harness.run(commands);
}

#[test]
fn a_picked_cell_holds_the_pointer_and_escape_backs_out_of_it() {
    let keys = keys();
    let frame = test_display();
    // 'a': first cell of the middle row.
    let cell = crate::point_mode::cell_rect(frame, keys.rows(), keys.cols, 10);
    let commands = vec![
        start(),
        start(),
        zone(10),
        press(LEFT),
        press(ESCAPE),
        press(ESCAPE),
    ];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(3, move |world, state| {
            // Held for a whole iteration, it glides; but only to the cell's
            // edge.
            assert!(active(world));
            assert_eq!(state.cursor_position().x, cell.min.x);
            assert_eq!(state.cursor_position().y, cell.center().y);
            world.write_message(release(LEFT));
        })
        .on_iteration(4, move |world, state| {
            let active = world.resource::<PointMode>().active.clone();
            let active = active.expect("escape backs out of the cell, not of point mode");
            assert_eq!(active.selected, None);
            assert_eq!(state.cursor_position().x, cell.min.x, "the pointer stays");
            assert_eq!(state.clicks(), vec![]);
        })
        .on_iteration(5, |world, _state| {
            assert!(!active(world), "a second escape leaves");
        })
        .run(commands);
}

#[test]
fn the_movement_layer_ignores_letters_but_moves_and_clicks() {
    let step = Config::default().point_mode_nudge();
    let commands = vec![start(), zone(4), release(LEFT), press(SPACE)];
    let before = std::rc::Rc::new(std::cell::Cell::new(Origin::ZERO));
    let (at_start, after_letter, after_nudge) = (before.clone(), before.clone(), before.clone());

    TestHarness::new()
        .with_windows(1)
        .on_iteration(0, move |world, state| {
            assert_eq!(layer(world), Some(PointLayer::Movement));
            at_start.set(state.cursor_position());
        })
        .on_iteration(1, move |world, state| {
            assert_eq!(
                state.cursor_position(),
                after_letter.get(),
                "a letter does not jump"
            );
            assert_eq!(layer(world), Some(PointLayer::Movement));
            tap_down(world, LEFT);
        })
        .on_iteration(2, move |_world, state| {
            assert_eq!(
                state.cursor_position(),
                after_nudge.get() - IVec2::new(step, 0),
                "an arrow nudges"
            );
        })
        .on_iteration(3, move |world, state| {
            assert!(!active(world), "space leaves");
            assert_eq!(state.clicks(), vec![before.get() - IVec2::new(step, 0)]);
            assert_eq!(state.right_clicks(), vec![]);
        })
        .run(commands);
}

#[test]
fn cmd_space_right_clicks_in_either_layer() {
    let commands = vec![
        start(),
        press_cmd(SPACE),
        start(),
        start(),
        press_cmd(SPACE),
    ];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(1, |world, state| {
            assert!(!active(world), "a right click leaves");
            assert_eq!(state.right_clicks().len(), 1);
        })
        .on_iteration(3, |world, _state| {
            assert_eq!(layer(world), Some(PointLayer::Grid));
        })
        .on_iteration(4, |world, state| {
            assert!(!active(world));
            assert_eq!(state.right_clicks().len(), 2);
            assert_eq!(state.clicks(), vec![], "never a left click");
        })
        .run(commands);
}

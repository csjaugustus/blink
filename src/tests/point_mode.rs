use bevy::ecs::world::World;
use bevy::math::{IRect, IVec2};
use objc2_core_foundation::CGPoint;

use crate::commands::{Command, MouseMove};
use crate::config::Config;
use crate::config::point_mode::PointKeys;
use crate::events::Event;
use crate::manager::{Origin, origin_to};
use crate::platform::Modifiers;
use crate::point_mode::{PointMode, cell_rect, sub_cell_rect, zone_center};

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

fn release(keycode: u8) -> Event {
    Event::PointKeyUp { keycode }
}

/// The real mouse moving the pointer to `at`.
fn mouse_to(at: Origin) -> Event {
    Event::MouseMoved {
        point: origin_to(at),
        modifiers: Modifiers::empty(),
    }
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

/// The cell whose letter is lit, if any.
fn lit(world: &World) -> Option<usize> {
    world
        .resource::<PointMode>()
        .active
        .as_ref()
        .and_then(|active| active.lit)
        .map(|lit| lit.zone)
}

/// The focused window's id.
fn focused(world: &mut World) -> Option<crate::platform::WinID> {
    world
        .query_filtered::<&crate::manager::Window, bevy::ecs::query::With<crate::ecs::FocusedMarker>>()
        .iter(world)
        .next()
        .map(|window| window.id())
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
        zone(4),  // t: top row, fifth across
        zone(14), // g: middle row, fifth across
        release(left),
        release(up),
        press(SPACE),
    ];

    // One letter a jump, as with the two-letter grid turned off.
    TestHarness::new()
        .with_config(Config::try_from("[point_mode]\nsubgrid = false\n").unwrap())
        .with_windows(1)
        .on_iteration(0, |world, _state| {
            assert!(active(world), "point mode is on");
            assert_eq!(lit(world), None, "nothing lit yet");
        })
        .on_iteration(1, |world, state| {
            assert_eq!(lit(world), Some(4), "the jumped-to letter lights");
            assert_eq!(
                state.cursor_position(),
                zone_center(test_display(), &keys(), 4)
            );
        })
        .on_iteration(2, move |world, state| {
            assert_eq!(lit(world), Some(14), "another letter jumps again");
            assert_eq!(
                state.cursor_position(),
                zone_center(test_display(), &keys(), 14)
            );
            tap_down(world, left);
        })
        .on_iteration(3, move |world, state| {
            assert_eq!(
                state.cursor_position(),
                zone_center(test_display(), &keys(), 14) - IVec2::new(step, 0),
                "a tap nudges once"
            );
            assert_eq!(lit(world), None, "moving off the spot puts it out");
            tap_down(world, up);
        })
        .on_iteration(4, move |_world, state| {
            assert_eq!(
                state.cursor_position(),
                zone_center(test_display(), &keys(), 14) - IVec2::new(step, step)
            );
            assert_eq!(state.clicks(), vec![]);
        })
        .on_iteration(5, move |world, state| {
            let at = zone_center(test_display(), &keys(), 14) - IVec2::new(step, step);
            assert!(!active(world), "space leaves");
            assert_eq!(state.clicks(), vec![at], "after clicking where it points");
        })
        .run(commands);
}

#[test]
fn escape_or_a_mouse_click_leave_without_clicking_but_a_second_tap_does_not() {
    let commands = vec![
        start(),
        press(ESCAPE),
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
            assert!(active(world), "a second tap keeps it on");
        })
        .on_iteration(4, move |world, state| {
            assert!(!active(world));
            before.set(state.cursor_position());
        })
        .on_iteration(5, move |_world, state| {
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
        .on_iteration(1, move |world, state| {
            assert_eq!(state.cursor_position(), zone_center(external, &keys(), 9));
            tap_down(world, right);
        })
        .on_iteration(2, move |world, _state| tap_down(world, right))
        .on_iteration(3, move |_world, state| {
            assert_eq!(
                state.cursor_position(),
                zone_center(external, &keys(), 9) + IVec2::new(2 * step, 0),
                "nudged right twice"
            );
        })
        .run(vec![start(), zone(9), release(right), release(right)]);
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
fn a_jump_does_not_hold_the_pointer_in_its_cell() {
    let keys = keys();
    // 'h': middle row, sixth across, well clear of the display's edges.
    let cell = cell_rect(test_display(), keys.rows(), keys.cols, 15);
    let commands = vec![start(), zone(15), press(LEFT), press(ESCAPE)];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(2, move |world, state| {
            // Held for a whole iteration, it glides on past the cell's edge.
            assert!(active(world));
            assert!(state.cursor_position().x < cell.min.x);
            assert_eq!(state.cursor_position().y, cell.center().y);
            assert_eq!(lit(world), None);
            world.write_message(release(LEFT));
        })
        .on_iteration(3, |world, state| {
            assert!(!active(world), "escape leaves at once");
            assert_eq!(state.clicks(), vec![]);
        })
        .run(commands);
}

#[test]
fn the_mouse_moving_off_the_spot_puts_the_letter_out() {
    let at = zone_center(test_display(), &keys(), 3);
    let commands = vec![
        start(),
        zone(3),
        mouse_to(at),
        mouse_to(at + IVec2::new(40, 0)),
    ];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(2, |world, _state| {
            assert_eq!(lit(world), Some(3), "still on the spot: still lit");
        })
        .on_iteration(3, |world, _state| {
            assert!(active(world), "moving the mouse does not end it");
            assert_eq!(lit(world), None);
        })
        .run(commands);
}

#[test]
fn cmd_space_right_clicks_and_leaves() {
    let commands = vec![start(), zone(3), press_cmd(SPACE)];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(2, |world, state| {
            assert!(!active(world), "a right click leaves");
            assert_eq!(
                state.right_clicks(),
                vec![zone_center(test_display(), &keys(), 3)]
            );
            assert_eq!(state.clicks(), vec![], "never a left click");
        })
        .run(commands);
}

#[test]
fn a_hotkey_runs_under_point_mode_and_leaves_it_on() {
    let commands = vec![
        start(),
        Event::Command {
            command: Command::Window(crate::commands::Operation::Focus(
                crate::commands::Direction::East,
            )),
        },
    ];

    TestHarness::new()
        .with_windows(2)
        .on_iteration(0, |world, _state| {
            assert!(active(world));
            assert_eq!(focused(world), Some(0));
        })
        .on_iteration(1, |world, _state| {
            assert_eq!(focused(world), Some(1), "the hotkey moved focus");
            assert!(active(world), "and point mode is still on");
        })
        .run(commands);
}

fn picked(world: &World) -> Option<usize> {
    world
        .resource::<PointMode>()
        .active
        .as_ref()
        .and_then(|active| active.picked)
}

/// Two letters make a jump: the first to the middle of its cell, the second
/// to its sub-cell there, which lights up.
#[test]
fn two_letters_jump_into_a_cell_and_then_within_it() {
    let commands = vec![
        start(),
        zone(14),
        zone(3),
        zone(20),
        press(ESCAPE),
        press(ESCAPE),
    ];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(1, |world, state| {
            assert_eq!(picked(world), Some(14), "waiting for the second letter");
            assert_eq!(
                state.cursor_position(),
                zone_center(test_display(), &keys(), 14)
            );
        })
        .on_iteration(2, |world, state| {
            assert_eq!(picked(world), None);
            let cell = sub_cell_rect(test_display(), &keys(), 14, 3);
            assert_eq!(state.cursor_position(), cell.center());
            let big = cell_rect(test_display(), keys().rows(), keys().cols, 14);
            assert!(
                big.contains(cell.min) && big.contains(cell.max - 1),
                "inside the cell"
            );
            let lit = world
                .resource::<PointMode>()
                .active
                .as_ref()
                .unwrap()
                .lit
                .unwrap();
            assert_eq!((lit.zone, lit.sub), (14, Some(3)));
        })
        .on_iteration(3, |world, state| {
            // A third letter starts the next jump.
            assert_eq!(picked(world), Some(20));
            assert_eq!(
                state.cursor_position(),
                zone_center(test_display(), &keys(), 20)
            );
        })
        .on_iteration(4, |world, _state| {
            assert!(active(world), "escape backs out of the first letter");
            assert_eq!(picked(world), None);
        })
        .on_iteration(5, |world, _state| {
            assert!(!active(world), "and a second escape leaves");
        })
        .run(commands);
}

/// An arrow key after a first letter fine-tunes from there instead: the
/// next letter starts a new jump.
#[test]
fn an_arrow_after_a_first_letter_drops_the_second() {
    let step = Config::default().point_mode_nudge();
    let commands = vec![start(), zone(14), release(LEFT), zone(3)];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(1, |world, _state| tap_down(world, LEFT))
        .on_iteration(2, move |world, state| {
            assert_eq!(picked(world), None);
            assert_eq!(
                state.cursor_position(),
                zone_center(test_display(), &keys(), 14) - IVec2::new(step, 0)
            );
        })
        .on_iteration(3, |world, state| {
            assert_eq!(picked(world), Some(3), "a fresh first letter");
            assert_eq!(
                state.cursor_position(),
                zone_center(test_display(), &keys(), 3)
            );
        })
        .run(commands);
}

/// The key that types `letter`.
fn letter(letter: char) -> Event {
    let (_, code) = keys()
        .cells
        .into_iter()
        .find(|(key, _)| *key == letter)
        .expect("a key for it");
    press(code)
}

fn overlay(world: &World) -> Option<crate::point_mode::PointOverlay> {
    world
        .resource::<PointMode>()
        .active
        .as_ref()
        .map(|active| active.overlay)
}

fn typed(world: &World) -> String {
    world
        .resource::<PointMode>()
        .active
        .as_ref()
        .map(|active| active.typed.clone())
        .unwrap_or_default()
}

/// A row of `count` buttons across the top of the display.
fn buttons(count: i32) -> Vec<IRect> {
    (0..count)
        .map(|i| IRect::new(20 + 60 * i, 40, 70 + 60 * i, 60))
        .collect()
}

/// One quiet step first, so the window has focus before point mode starts.
fn settle() -> Event {
    Event::Command {
        command: Command::PrintState,
    }
}

/// With hints, a letter is a label: typing one jumps to its element and
/// lights it, and Space clicks there.
#[test]
fn a_hint_label_jumps_to_its_element() {
    let targets = buttons(3);
    let commands = vec![settle(), start(), letter('s'), press(SPACE)];

    TestHarness::new()
        .with_windows(1)
        .with_hints(targets.clone())
        .on_iteration(1, |world, _state| {
            assert_eq!(overlay(world), Some(crate::point_mode::PointOverlay::Hints));
        })
        .on_iteration(2, move |world, state| {
            // Three hints: one home-row letter each, a, s and d.
            assert_eq!(state.cursor_position(), targets[1].center());
            let lit = world.resource::<PointMode>().active.as_ref().unwrap().lit;
            assert_eq!(lit.map(|lit| lit.zone), Some(1));
        })
        .on_iteration(3, |world, state| {
            assert!(!active(world));
            assert_eq!(state.clicks(), vec![buttons(3)[1].center()]);
        })
        .run(commands);
}

/// More hints than home-row letters: two letters each. What is typed so
/// far can be backed out of with Escape, and a letter no label goes on
/// with is ignored.
#[test]
fn two_letter_hint_labels_narrow_as_they_are_typed() {
    let targets = buttons(12);
    let commands = vec![
        settle(),
        start(),
        letter('s'),
        press(ESCAPE),
        letter('s'),
        letter('q'),
        letter('a'),
    ];
    let before = std::rc::Rc::new(std::cell::Cell::new(Origin::ZERO));
    let after = before.clone();

    TestHarness::new()
        .with_windows(1)
        .with_hints(targets.clone())
        .on_iteration(1, move |_world, state| before.set(state.cursor_position()))
        .on_iteration(2, move |world, state| {
            assert_eq!(typed(world), "s");
            assert_eq!(state.cursor_position(), after.get(), "no jump yet");
        })
        .on_iteration(3, |world, _state| {
            assert!(active(world), "escape backs out of the label");
            assert_eq!(typed(world), "");
        })
        .on_iteration(5, |world, _state| {
            assert_eq!(typed(world), "s", "q starts no label: ignored");
        })
        .on_iteration(6, move |world, state| {
            // "sa": the tenth label (a, s, d, ... in the first place, then
            // the second).
            assert_eq!(state.cursor_position(), targets[9].center());
            assert_eq!(typed(world), "");
        })
        .run(commands);
}

/// A window with nothing to click on shows the grid instead, and Tab
/// switches between the two.
#[test]
fn no_hints_shows_the_grid_and_tab_switches() {
    use crate::point_mode::PointOverlay;
    const TAB: u8 = 0x30;

    TestHarness::new()
        .with_windows(1)
        .on_iteration(1, |world, _state| {
            assert_eq!(overlay(world), Some(PointOverlay::Grid), "nothing to hint");
        })
        .run(vec![settle(), start()]);

    TestHarness::new()
        .with_windows(1)
        .with_hints(buttons(3))
        .on_iteration(2, |world, _state| {
            assert_eq!(overlay(world), Some(PointOverlay::Grid));
        })
        .on_iteration(3, |world, _state| {
            assert_eq!(overlay(world), Some(PointOverlay::Hints), "and back");
        })
        .on_iteration(4, |_world, state| {
            assert_eq!(state.cursor_position(), buttons(3)[0].center());
        })
        .run(vec![settle(), start(), press(TAB), press(TAB), letter('a')]);
}

/// Focus moving to another window with hints showing (a ⌃⌥-arrow) takes the
/// hints with it: the labels are the new window's.
#[test]
fn hints_follow_focus_to_another_window() {
    let on_first = IRect::new(40, 300, 90, 320);
    let on_second = IRect::new(500, 600, 560, 620);
    let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = reads.clone();
    let collector = crate::hints::HintCollector::answering(move |request| {
        counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        vec![if request.window == 0 {
            on_first
        } else {
            on_second
        }]
    });
    let mut harness = TestHarness::new().with_windows(2);
    harness
        .world()
        .insert_resource(crate::hints::Hints::with_collector(collector));
    let tick = || Event::Command {
        command: Command::PrintState,
    };

    harness
        .on_iteration(1, {
            let reads = reads.clone();
            move |world, _state| {
                assert_eq!(overlay(world), Some(crate::point_mode::PointOverlay::Hints));
                let reads = reads.load(std::sync::atomic::Ordering::Relaxed);
                assert_eq!(reads, 1, "read once on starting");
            }
        })
        .on_iteration(4, move |world, state| {
            let reads = reads.load(std::sync::atomic::Ordering::Relaxed);
            assert_eq!(reads, 2, "and once more for the new window");
            assert!(active(world), "still on, after the hotkey");
            assert_eq!(
                state.cursor_position(),
                on_second.center(),
                "the label was the second window's"
            );
        })
        .run(vec![
            settle(),
            start(),
            Event::Command {
                command: Command::Window(crate::commands::Operation::Focus(
                    crate::commands::Direction::East,
                )),
            },
            tick(),
            letter('a'),
        ]);
}

/// Tapping the trigger again while point mode is on switches between hints
/// and the grid.
#[test]
fn another_tap_switches_between_hints_and_the_grid() {
    use crate::point_mode::PointOverlay;
    TestHarness::new()
        .with_windows(1)
        .with_hints(buttons(3))
        .on_iteration(1, |world, _state| {
            assert_eq!(overlay(world), Some(PointOverlay::Hints));
        })
        .on_iteration(2, |world, _state| {
            assert_eq!(overlay(world), Some(PointOverlay::Grid));
        })
        .on_iteration(3, |world, _state| {
            assert_eq!(overlay(world), Some(PointOverlay::Hints));
            assert!(active(world));
        })
        .run(vec![settle(), start(), start(), start()]);
}

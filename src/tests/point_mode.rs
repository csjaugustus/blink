use bevy::ecs::world::World;
use bevy::math::{IRect, IVec2};
use objc2_core_foundation::CGPoint;

use crate::commands::{Command, MouseMove};
use crate::config::Config;
use crate::config::point_mode::PointKeys;
use crate::events::Event;
use crate::manager::{Origin, origin_to};
use crate::platform::Modifiers;
use crate::point_mode::{LetterGrid, PointMode, cell_rect};

/// The grid over `display`, labelled `a` to `z`.
fn grid_over(display: IRect) -> LetterGrid {
    LetterGrid::over(display, ('a'..='z').collect())
}

/// The cell labelled `label` on `display`.
fn cell_of(display: IRect, label: &str) -> IRect {
    let grid = grid_over(display);
    let index = (0..grid.len())
        .find(|index| grid.label(*index) == label)
        .expect("a label on the grid");
    grid.cell(display, index)
}

/// The spot of `cell` under the key `key`, the cell cut like the keyboard.
fn spot_of(cell: IRect, key: char) -> IRect {
    let keys = keys();
    let index = keys
        .cells
        .iter()
        .position(|(k, _)| *k == key)
        .expect("a key");
    cell_rect(cell, keys.rows(), keys.cols, index)
}

use super::*;

const SPACE: u8 = 0x31;
const ESCAPE: u8 = 0x35;
const LEFT: u8 = 0x7B;
const RIGHT: u8 = 0x7C;
const TAB: u8 = 0x30;

/// A config that starts point mode on hints.
fn hints_first() -> Config {
    Config::for_test("[point_mode]\noverlay = \"hints\"\n").expect("a config")
}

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

/// The grid's cell picked by its two letters, if any.
fn picked(world: &World) -> Option<usize> {
    world
        .resource::<PointMode>()
        .active
        .as_ref()
        .and_then(|active| active.cell)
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

/// 1024 × 768: 7 columns of 16 rows, cells of 146 × 48.
#[test]
fn the_test_display_has_a_grid_of_seven_by_sixteen() {
    let grid = grid_over(test_display());
    assert_eq!((grid.cols, grid.rows), (7, 16));
}

/// A row's letter, then a column's, pick a cell and take the pointer to its
/// middle; the arrows nudge it from there, and Space clicks.
#[test]
fn two_letters_pick_a_cell_and_take_the_pointer_along() {
    let step = Config::default().point_mode_nudge();
    let cell = cell_of(test_display(), "cd");
    let commands = vec![
        start(),
        letter('c'), // the third row
        letter('d'), // its fourth column
        release(LEFT),
        press(SPACE),
    ];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(1, move |world, state| {
            assert_eq!(typed(world), "c");
            assert_eq!(picked(world), None, "a row, not yet a cell");
            assert_ne!(state.cursor_position(), cell.center());
        })
        .on_iteration(2, move |world, state| {
            assert_eq!(typed(world), "");
            assert!(picked(world).is_some());
            assert_eq!(state.cursor_position(), cell.center());
            tap_down(world, LEFT);
        })
        .on_iteration(3, move |_world, state| {
            assert_eq!(
                state.cursor_position(),
                cell.center() - IVec2::new(step, 0),
                "a tap nudges once"
            );
            assert_eq!(state.clicks(), vec![]);
        })
        .on_iteration(4, move |world, state| {
            assert!(!active(world), "space leaves");
            assert_eq!(state.clicks(), vec![cell.center() - IVec2::new(step, 0)]);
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
        letter('r'),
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
fn the_grid_covers_the_display_with_the_cursor() {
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
    let cell = cell_of(external, "bc");

    harness
        .on_iteration(0, move |world, _state| {
            let active = world.resource::<PointMode>().active.clone().unwrap();
            assert_eq!(active.display, EXT_DISPLAY_ID);
            assert_eq!(active.frame, external);
            assert_eq!(active.grid, grid_over(external));
        })
        .on_iteration(2, move |world, state| {
            assert_eq!(state.cursor_position(), cell.center());
            tap_down(world, right);
        })
        .on_iteration(3, move |world, _state| tap_down(world, right))
        .on_iteration(4, move |_world, state| {
            assert_eq!(
                state.cursor_position(),
                cell.center() + IVec2::new(2 * step, 0),
                "nudged right twice"
            );
        })
        .run(vec![
            start(),
            letter('b'),
            letter('c'),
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

/// The arrow keys go anywhere, not just within the picked cell. Escape
/// backs out of the cell, and then leaves.
#[test]
fn the_arrows_go_beyond_the_cell() {
    let cell = cell_of(test_display(), "cd");
    let commands = vec![
        start(),
        letter('c'),
        letter('d'),
        press(LEFT),
        press(ESCAPE),
        press(ESCAPE),
    ];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(3, move |world, state| {
            // Held for a whole iteration, it glides on past the cell's edge.
            assert!(active(world));
            assert!(state.cursor_position().x < cell.min.x);
            assert_eq!(state.cursor_position().y, cell.center().y);
            world.write_message(release(LEFT));
        })
        .on_iteration(4, |world, _state| {
            assert!(active(world), "escape backs out of the cell");
            assert_eq!(picked(world), None);
        })
        .on_iteration(5, |world, state| {
            assert!(!active(world), "nothing typed: escape leaves");
            assert_eq!(state.clicks(), vec![]);
        })
        .run(commands);
}

#[test]
fn the_mouse_moving_off_the_spot_puts_the_hint_out() {
    let at = buttons(3)[0].center();
    let commands = vec![
        settle(),
        start(),
        letter('a'),
        mouse_to(at),
        mouse_to(at + IVec2::new(40, 0)),
    ];

    TestHarness::new()
        .with_windows(1)
        .with_config(hints_first())
        .with_hints(buttons(3))
        .on_iteration(3, |world, _state| {
            assert_eq!(lit(world), Some(0), "still on the spot: still lit");
        })
        .on_iteration(4, |world, _state| {
            assert!(active(world), "moving the mouse does not end it");
            assert_eq!(lit(world), None);
        })
        .run(commands);
}

#[test]
fn cmd_space_right_clicks_and_leaves() {
    let commands = vec![start(), letter('c'), letter('d'), press_cmd(SPACE)];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(3, |world, state| {
            assert!(!active(world), "a right click leaves");
            assert_eq!(
                state.right_clicks(),
                vec![cell_of(test_display(), "cd").center()]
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

/// Backspace backs out a step at a time: from the cell to its row, then to
/// nothing typed, and does nothing after that.
#[test]
fn backspace_backs_out_a_step() {
    const BACKSPACE: u8 = 0x33;
    let commands = vec![
        start(),
        letter('c'),
        letter('d'),
        press(BACKSPACE),
        press(BACKSPACE),
        press(BACKSPACE),
    ];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(3, |world, _state| {
            assert_eq!(picked(world), None);
            assert_eq!(typed(world), "c", "the row's letter stays");
        })
        .on_iteration(4, |world, _state| {
            assert_eq!(typed(world), "");
        })
        .on_iteration(5, |world, _state| {
            assert!(active(world), "nothing left to back out of: still on");
        })
        .run(commands);
}

/// Letters past the grid's last row (or, second, its last column) do
/// nothing: 1024 × 768 has 16 rows (`a` to `p`) and 7 columns (`a` to `g`).
#[test]
fn letters_off_the_grid_do_nothing() {
    let commands = vec![start(), letter('z'), letter('c'), letter('z')];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(1, |world, _state| assert_eq!(typed(world), ""))
        .on_iteration(3, |world, _state| {
            assert_eq!(typed(world), "c");
            assert_eq!(picked(world), None);
        })
        .run(commands);
}

/// With a cell picked, a key of the keyboard clicks the spot of the cell
/// where that key sits, and ends point mode.
#[test]
fn the_third_key_clicks_its_spot_of_the_cell() {
    let spot = spot_of(cell_of(test_display(), "cd"), 'p');
    let commands = vec![start(), letter('c'), letter('d'), letter('p')];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(2, |world, state| {
            assert!(active(world));
            assert_eq!(state.clicks(), vec![]);
        })
        .on_iteration(3, move |world, state| {
            assert!(!active(world), "the click ends point mode");
            assert_eq!(state.clicks(), vec![spot.center()]);
        })
        .run(commands);
}

#[test]
fn cmd_with_the_third_key_right_clicks_its_spot() {
    let spot = spot_of(cell_of(test_display(), "cd"), 'p');
    let Event::PointKey { keycode, .. } = letter('p') else {
        unreachable!()
    };
    let commands = vec![start(), letter('c'), letter('d'), press_cmd(keycode)];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(3, move |world, state| {
            assert!(!active(world), "the click ends point mode");
            assert_eq!(state.right_clicks(), vec![spot.center()]);
            assert_eq!(state.clicks(), vec![], "never a left click");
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
        .with_config(hints_first())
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
        .with_config(hints_first())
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

/// Point mode starts on the grid, and Tab does nothing; set to start on
/// hints, a window with nothing to click on gets the grid instead.
#[test]
fn tab_does_not_switch_and_no_hints_shows_the_grid() {
    use crate::point_mode::PointOverlay;

    TestHarness::new()
        .with_windows(1)
        .with_hints(buttons(3))
        .on_iteration(2, |world, _state| {
            assert_eq!(
                overlay(world),
                Some(PointOverlay::Grid),
                "tab: still the grid"
            );
            assert!(active(world));
        })
        .run(vec![settle(), start(), press(TAB)]);

    TestHarness::new()
        .with_windows(1)
        .with_config(hints_first())
        .on_iteration(1, |world, _state| {
            assert_eq!(overlay(world), Some(PointOverlay::Grid), "nothing to hint");
        })
        .run(vec![settle(), start()]);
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
    let mut harness = TestHarness::new()
        .with_windows(2)
        .with_config(hints_first());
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
                assert_eq!(reads, 1, "read once as point mode starts");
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

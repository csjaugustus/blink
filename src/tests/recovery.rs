//! Apps and windows blink lost track of: an app slow to finish launching or
//! to show its windows, and the checks that pick it up again when it comes to
//! the front or the system wakes.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bevy::prelude::*;

use crate::ecs::{
    APP_WINDOWS_TIMEOUT, BProcess, FreshMarker, PROCESS_READY_TIMEOUT, Rechecking, Timeout,
};
use crate::events::Event;
use crate::manager::{Application, Window};
use crate::platform::{Pid, ProcessSerialNumber, WinID};

use super::*;

/// The late app's pid; the harness's own app is [`TEST_PROCESS_ID`].
const LATE_PID: Pid = 7;

/// Long enough for an event to play out.
const SETTLE: Duration = Duration::from_millis(500);

fn send(harness: &mut TestHarness, event: Event) {
    harness.world().write_message(event);
    harness.advance(SETTLE);
}

fn window_exists(world: &mut World, id: WinID) -> bool {
    let mut query = world.query::<&Window>();
    query.iter(world).any(|window| window.id() == id)
}

fn late_app_exists(world: &mut World) -> bool {
    let mut query = world.query::<&Application>();
    query.iter(world).any(|app| app.pid() == LATE_PID)
}

fn late_psn() -> ProcessSerialNumber {
    ProcessSerialNumber {
        high: 0,
        low: LATE_PID.cast_unsigned(),
    }
}

/// Puts a window up for the late app, as the OS would show it, without
/// telling blink: as if its `AXCreated` notification was missed.
fn show_late_window(harness: &TestHarness, id: WinID) {
    let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    harness
        .mock_state
        .spawn_window(LATE_PID, TEST_WORKSPACE_ID, id, frame);
}

/// The late app, just launched: its process being polled, with readiness
/// controlled by the returned flag.
fn launch_late_process(harness: &mut TestHarness) -> Arc<AtomicBool> {
    harness.mock_state.spawn_app(LATE_PID, "late", "Late");
    let ready = Arc::new(AtomicBool::new(false));
    let mut process = harness.mock_state.create_process(LATE_PID);
    process.checkpoint();
    let flag = ready.clone();
    process
        .expect_ready()
        .returning(move || flag.load(Ordering::Relaxed));
    process.expect_name().return_const("Late".to_string());
    process.expect_pid().return_const(LATE_PID);
    process.expect_psn().return_const(late_psn());
    process.expect_force_manage().return_const(());

    let world = harness.world();
    let mut commands = world.commands();
    let timeout = Timeout::for_fresh(PROCESS_READY_TIMEOUT, String::new(), &mut commands);
    commands.spawn((BProcess(Box::new(process)), FreshMarker, timeout));
    world.flush();
    ready
}

/// The late app, ready and observed: its application being polled for
/// windows, of which it has none yet.
fn launch_late_app(harness: &mut TestHarness) {
    harness.mock_state.spawn_app(LATE_PID, "late", "Late");
    let process = harness.mock_state.create_process(LATE_PID);
    let application = harness.mock_state.create_application(LATE_PID);

    let world = harness.world();
    let process = world.spawn(BProcess(Box::new(process))).id();
    let mut commands = world.commands();
    let timeout = Timeout::for_fresh(APP_WINDOWS_TIMEOUT, String::new(), &mut commands);
    commands.spawn((application, FreshMarker, timeout, ChildOf(process)));
    world.flush();
}

/// An app that takes longer than its polling window to show a window is kept,
/// not dropped: dropping it lost the app until blink restarted.
#[test]
fn test_app_slow_to_show_windows_is_kept() {
    let mut harness = TestHarness::new().with_windows(1);
    launch_late_app(&mut harness);

    harness.advance(APP_WINDOWS_TIMEOUT + SETTLE);

    let world = harness.world();
    assert!(late_app_exists(world), "the app outlasts its polling");
    let mut polled = world.query_filtered::<&Application, With<FreshMarker>>();
    assert_eq!(polled.iter(world).count(), 0, "its polling stopped");
}

/// A process slow to finish launching is kept, and polled again when it says
/// it finished: before, it was dropped along with its launch observers.
#[test]
fn test_process_slow_to_launch_is_picked_up_later() {
    let mut harness = TestHarness::new().with_windows(1);
    let ready = launch_late_process(&mut harness);

    harness.advance(PROCESS_READY_TIMEOUT + SETTLE);
    {
        let world = harness.world();
        let mut processes = world.query::<(&BProcess, Has<FreshMarker>)>();
        let late = processes
            .iter(world)
            .find(|(process, _)| process.pid() == LATE_PID);
        assert!(
            late.is_some_and(|(_, fresh)| !fresh),
            "the process is kept, no longer polled"
        );
        assert!(!late_app_exists(world));
    }

    ready.store(true, Ordering::Relaxed);
    show_late_window(&harness, 70);
    // What the process's `finishedLaunching` observer sends. It carries an
    // observer the mock cannot make, so it comes in as a front switch: the
    // other way a late app is noticed.
    send(
        &mut harness,
        Event::ApplicationFrontSwitched { psn: late_psn() },
    );
    harness.advance(SETTLE);

    let world = harness.world();
    assert!(late_app_exists(world), "the app is created");
    assert!(window_exists(world, 70), "and its window managed");
}

/// Waking from sleep looks at every app again and manages any window blink
/// did not know about.
#[test]
fn test_wake_picks_up_missed_windows() {
    let mut harness = TestHarness::new().with_windows(1);
    launch_late_app(&mut harness);
    harness.advance(APP_WINDOWS_TIMEOUT + SETTLE);

    show_late_window(&harness, 70);
    harness.advance(SETTLE);
    assert!(!window_exists(harness.world(), 70), "nothing announced it");

    send(&mut harness, Event::SystemWoke { msg: String::new() });

    assert!(
        window_exists(harness.world(), 70),
        "the wake check found it"
    );

    harness.advance(APP_WINDOWS_TIMEOUT);
    let world = harness.world();
    let mut rechecking = world.query_filtered::<(), Or<(With<Rechecking>, With<FreshMarker>)>>();
    assert_eq!(rechecking.iter(world).count(), 0, "the checks end");
}

/// An app brought to the front with a window blink does not know gets that
/// window managed.
#[test]
fn test_front_switch_to_unknown_window_picks_it_up() {
    let mut harness = TestHarness::new().with_windows(2);
    // Past startup, which takes every window the app lists.
    harness.advance(SETTLE);
    let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 9, frame);
    harness.advance(SETTLE);
    assert!(!window_exists(harness.world(), 9));

    harness.mock_state.focus_window(9);
    harness.advance(SETTLE);

    assert!(window_exists(harness.world(), 9));
}

/// A window that is closed but still in its app's list is not brought back by
/// a recheck.
#[test]
fn test_recheck_skips_windows_not_on_screen() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.mock_state.os_close_window(1);
    harness.advance(SETTLE);
    assert!(!window_exists(harness.world(), 1));

    send(&mut harness, Event::SystemWoke { msg: String::new() });

    assert!(!window_exists(harness.world(), 1));
}

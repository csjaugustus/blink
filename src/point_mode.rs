//! Point mode: drive the pointer from the keyboard. It has two layers:
//!
//! * The **movement layer**, where it starts: the arrow keys move the pointer
//!   anywhere on the display, and nothing else is drawn but a light dim and a
//!   soft glow round the display's edges. Letters do nothing.
//! * The **grid layer**, a second tap of the trigger away (a third goes back):
//!   the display is cut into a grid with one cell per key of the keyboard's
//!   three letter rows (`qwertyuiop`, `asdfghjkl;`, `zxcvbnm,./`). A key jumps
//!   the pointer to its cell's middle, and the arrow keys nudge it within that
//!   cell. Escape un-picks the cell.
//!
//! In both, Space left-clicks and leaves, ⌘-Space (either ⌘) right-clicks and
//! leaves, and Escape (with no cell picked) leaves.
//!
//! The event tap hands point mode every key while it is on
//! ([`crate::platform::input::set_point_capture`]); this module holds the
//! pure model, the system that runs it, and the `AppKit` indicator.

use bevy::ecs::message::MessageReader;
use bevy::ecs::query::Has;
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{NonSendMut, Query, Res, ResMut};
use bevy::math::{DVec2, IRect, IVec2};
use bevy::time::Time;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSBezierPath, NSFont, NSFontWeightSemibold, NSPanel, NSScreenSaverWindowLevel, NSView,
    NSWindowAnimationBehavior, NSWindowCollectionBehavior,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::CGDirectDisplayID;
use objc2_foundation::{NSAttributedString, NSDictionary, NSPoint, NSRect, NSSize, NSString};
use objc2_quartz_core::{CALayer, CATransaction};
use tracing::debug;

use crate::commands::{Command, MouseMove};
use crate::config::Config;
use crate::config::point_mode::PointKeys;
use crate::ecs::ActiveDisplayMarker;
use crate::events::Event;
use crate::manager::{Display, Origin, WindowManager, origin_from};
use crate::minimap::hex;
use crate::platform::input::set_point_capture;

const KEYCODE_SPACE: u8 = 0x31;
const KEYCODE_ESCAPE: u8 = 0x35;
const KEYCODE_LEFT: u8 = 0x7B;
const KEYCODE_RIGHT: u8 = 0x7C;
const KEYCODE_DOWN: u8 = 0x7D;
const KEYCODE_UP: u8 = 0x7E;

// ── Model ───────────────────────────────────────────────────────────────

/// Cell `index` (row by row) of `frame` cut into `rows` × `cols`. Cells tile
/// `frame` exactly, the rounding spread across them.
pub(crate) fn cell_rect(frame: IRect, rows: usize, cols: usize, index: usize) -> IRect {
    let count = |n: usize| i64::try_from(n.max(1)).unwrap_or(i64::MAX);
    let edge = |min: i32, span: i32, at: usize, of: usize| {
        let at = i64::try_from(at).unwrap_or(i64::MAX);
        min + i32::try_from(i64::from(span) * at / count(of)).unwrap_or(span)
    };
    let (row, col) = (index / cols.max(1), index % cols.max(1));
    IRect::new(
        edge(frame.min.x, frame.width(), col, cols),
        edge(frame.min.y, frame.height(), row, rows),
        edge(frame.min.x, frame.width(), col + 1, cols),
        edge(frame.min.y, frame.height(), row + 1, rows),
    )
}

/// The middle of cell `index` of the grid `keys` lays over `frame`.
pub(crate) fn zone_center(frame: IRect, keys: &PointKeys, index: usize) -> Origin {
    cell_rect(frame, keys.rows(), keys.cols, index).center()
}

/// `point` moved by `delta`, kept on `frame`.
pub(crate) fn nudge(point: Origin, delta: IVec2, frame: IRect) -> Origin {
    (point + delta).clamp(frame.min, frame.max - IVec2::ONE)
}

/// Which of point mode's layers is up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PointLayer {
    /// Arrow keys only; no grid drawn, and letters do nothing.
    #[default]
    Movement,
    /// The grid: letters jump to their cells, as well as the arrow keys.
    Grid,
}

/// What a key does in point mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointAction {
    /// Jump to a cell's middle.
    Zone(usize),
    /// Move by one step in a direction (each component -1, 0 or 1).
    Nudge(IVec2),
    /// Click where the pointer is, and leave.
    Click,
    /// Right-click where the pointer is, and leave.
    RightClick,
    /// Back out: un-pick the picked cell, or leave if none is picked.
    Exit,
    /// Not one of point mode's keys; swallowed all the same.
    Ignore,
}

/// What `keycode` (typed with ⌘ held if `cmd`) does in `layer`.
pub(crate) fn action_for(
    keys: &PointKeys,
    layer: PointLayer,
    keycode: u8,
    cmd: bool,
) -> PointAction {
    match keycode {
        KEYCODE_SPACE if cmd => return PointAction::RightClick,
        _ if cmd => return PointAction::Ignore,
        KEYCODE_SPACE => return PointAction::Click,
        KEYCODE_ESCAPE => return PointAction::Exit,
        _ => (),
    }
    if layer == PointLayer::Grid
        && let Some(zone) = keys.cells.iter().position(|(_, code)| *code == keycode)
    {
        return PointAction::Zone(zone);
    }
    match keycode {
        KEYCODE_LEFT => PointAction::Nudge(IVec2::NEG_X),
        KEYCODE_RIGHT => PointAction::Nudge(IVec2::X),
        KEYCODE_UP => PointAction::Nudge(IVec2::NEG_Y),
        KEYCODE_DOWN => PointAction::Nudge(IVec2::Y),
        _ => PointAction::Ignore,
    }
}

/// Point mode while it is on, on one display.
#[derive(Clone, Debug, PartialEq)]
pub struct ActivePoint {
    pub display: CGDirectDisplayID,
    /// The whole display, menu bar included, in screen coordinates.
    pub frame: IRect,
    /// The grid's keys.
    pub keys: PointKeys,
    /// The layer that is up.
    pub layer: PointLayer,
    /// Whether the grid layer draws its grid.
    pub show_grid: bool,
    /// How dark the display goes in the grid layer, from 0 to 1.
    pub dim: f64,
    /// How dark it goes in the movement layer.
    pub movement_dim: f64,
    /// The cell last jumped to. While one is picked, the arrow keys keep the
    /// pointer inside it. Only ever set in the grid layer.
    pub selected: Option<usize>,
}

impl ActivePoint {
    /// How dark the display is in the layer that is up.
    pub fn dim_level(&self) -> f64 {
        match self.layer {
            PointLayer::Movement => self.movement_dim,
            PointLayer::Grid => self.dim,
        }
    }

    /// Switches to the other layer. Back in the movement layer, no cell is
    /// picked.
    fn toggle_layer(&mut self) {
        self.layer = match self.layer {
            PointLayer::Movement => PointLayer::Grid,
            PointLayer::Grid => PointLayer::Movement,
        };
        self.selected = None;
    }

    /// Where the arrow keys may take the pointer: the picked cell, or else
    /// the whole display.
    pub fn bounds(&self) -> IRect {
        self.selected.map_or(self.frame, |index| {
            cell_rect(self.frame, self.keys.rows(), self.keys.cols, index)
        })
    }
}

#[derive(Debug, Default, Resource)]
pub struct PointMode {
    pub active: Option<ActivePoint>,
}

/// A held nudge key does one nudge at once, then, after this long, starts the
/// pointer gliding.
const HOLD_DELAY: f64 = 0.12;
/// Gliding starts at this speed, in points a second...
const GLIDE_START: f64 = 350.0;
/// ... and gathers pace to this one over `GLIDE_RAMP` seconds.
const GLIDE_MAX: f64 = 2400.0;
const GLIDE_RAMP: f64 = 0.8;
/// How the pace gathers: above 1 it starts gently, so short holds stay easy
/// to aim; below 2 it does not dawdle there, so long ones get going.
const GLIDE_CURVE: f64 = 1.6;

/// How fast a nudge key held for `held_for` seconds moves the pointer, in
/// points a second.
pub(crate) fn glide_speed(held_for: f64) -> f64 {
    if held_for < HOLD_DELAY {
        return 0.0;
    }
    let ramp = ((held_for - HOLD_DELAY) / GLIDE_RAMP).clamp(0.0, 1.0);
    GLIDE_START + (GLIDE_MAX - GLIDE_START) * ramp.powf(GLIDE_CURVE)
}

/// A nudge key that is down.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Held {
    keycode: u8,
    direction: IVec2,
    /// When it went down, in seconds of app time.
    since: f64,
}

/// The nudge keys being held, and the fraction of a point the glide still
/// owes the pointer.
#[derive(Debug, Default, Resource)]
pub struct PointGlide {
    held: Vec<Held>,
    carry: DVec2,
}

impl PointGlide {
    /// Whether the pointer is (or is about to start) gliding, so frames have
    /// to keep coming.
    pub fn gliding(&self) -> bool {
        !self.held.is_empty()
    }

    /// The pointer's velocity at `now`, in points a second. A direction held
    /// on both hands counts once, as the longer-held key.
    fn velocity(&self, now: f64) -> DVec2 {
        let mut directions: Vec<(IVec2, f64)> = Vec::new();
        for held in &self.held {
            match directions.iter_mut().find(|(d, _)| *d == held.direction) {
                Some((_, since)) => *since = since.min(held.since),
                None => directions.push((held.direction, held.since)),
            }
        }
        directions
            .into_iter()
            .map(|(direction, since)| direction.as_dvec2() * glide_speed(now - since))
            .sum()
    }

    /// The whole points to move the pointer by over the `dt` seconds up to
    /// `now`; the fraction left over is kept for the next frame.
    fn step(&mut self, now: f64, dt: f64) -> IVec2 {
        let travel = self.velocity(now) * dt + self.carry;
        let whole = travel.trunc();
        self.carry = travel - whole;
        whole.as_ivec2()
    }
}

// ── System ──────────────────────────────────────────────────────────────

/// Turns point mode on and off and follows its keys. One system, so the
/// command that starts it and the keys typed right after are taken in the
/// order they came.
pub(crate) fn drive_point_mode(
    mut messages: MessageReader<Event>,
    mut mode: ResMut<PointMode>,
    mut glide: ResMut<PointGlide>,
    displays: Query<(&Display, Has<ActiveDisplayMarker>)>,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    time: Res<Time>,
) {
    let leave = |mode: &mut PointMode, glide: &mut PointGlide| {
        mode.active = None;
        *glide = PointGlide::default();
        set_point_capture(false);
    };
    for event in messages.read() {
        match event {
            Event::Command {
                command: Command::Mouse(MouseMove::Point),
            } => {
                // Starts it in the movement layer; already on, it flips to
                // the other layer (only Space and Escape end it).
                match mode.active.as_mut() {
                    Some(active) => active.toggle_layer(),
                    None => mode.active = start(&displays, &window_manager, &config),
                }
                // Nowhere to point: give the keyboard straight back.
                set_point_capture(mode.active.is_some());
            }
            Event::PointKey { keycode, cmd } => {
                let Some(active) = mode.active.clone() else {
                    // Point mode is over; whatever still holds the keyboard
                    // has to let go.
                    set_point_capture(false);
                    continue;
                };
                let cursor = window_manager.cursor_position().map(origin_from);
                match action_for(&active.keys, active.layer, *keycode, *cmd) {
                    PointAction::Zone(zone) => {
                        window_manager.warp_mouse(zone_center(active.frame, &active.keys, zone));
                        if let Some(active) = mode.active.as_mut() {
                            active.selected = Some(zone);
                        }
                    }
                    PointAction::Nudge(direction) => {
                        let bounds = active.bounds();
                        let from = cursor.unwrap_or_else(|| bounds.center());
                        let step = direction * config.point_mode_nudge();
                        window_manager.warp_mouse(nudge(from, step, bounds));
                        // Held on, it glides; see `glide_pointer`.
                        if !glide.held.iter().any(|held| held.keycode == *keycode) {
                            glide.held.push(Held {
                                keycode: *keycode,
                                direction,
                                since: time.elapsed_secs_f64(),
                            });
                        }
                    }
                    PointAction::Click => {
                        leave(&mut mode, &mut glide);
                        if let Some(cursor) = cursor {
                            debug!("point mode: click at {cursor}");
                            window_manager.left_click(cursor);
                        }
                    }
                    PointAction::RightClick => {
                        leave(&mut mode, &mut glide);
                        if let Some(cursor) = cursor {
                            debug!("point mode: right click at {cursor}");
                            window_manager.right_click(cursor);
                        }
                    }
                    PointAction::Exit if active.selected.is_some() => {
                        // Back to the whole grid, the pointer where it is.
                        // The tap let go of the keyboard on Escape; take it
                        // back.
                        if let Some(active) = mode.active.as_mut() {
                            active.selected = None;
                        }
                        *glide = PointGlide::default();
                        set_point_capture(true);
                    }
                    PointAction::Exit => leave(&mut mode, &mut glide),
                    PointAction::Ignore => (),
                }
            }
            Event::PointKeyUp { keycode } => {
                glide.held.retain(|held| held.keycode != *keycode);
                if glide.held.is_empty() {
                    glide.carry = DVec2::ZERO;
                }
            }
            // The screen changed under it, or the user went for the mouse.
            Event::MouseDown { .. }
            | Event::SpaceChanged
            | Event::DisplayAdded { .. }
            | Event::DisplayRemoved { .. }
            | Event::DisplayMoved { .. }
            | Event::DisplayResized { .. }
            | Event::DisplayChanged
            | Event::MissionControlShowAllWindows
            | Event::MissionControlShowFrontWindows
            | Event::MissionControlShowDesktop
                if mode.active.is_some() =>
            {
                leave(&mut mode, &mut glide);
            }
            _ => (),
        }
    }
}

/// Glides the pointer while nudge keys are held, faster the longer they are.
pub(crate) fn glide_pointer(
    mode: Res<PointMode>,
    mut glide: ResMut<PointGlide>,
    window_manager: Res<WindowManager>,
    time: Res<Time>,
) {
    let Some(active) = &mode.active else {
        *glide = PointGlide::default();
        return;
    };
    let delta = glide.step(time.elapsed_secs_f64(), time.delta_secs_f64());
    if delta == IVec2::ZERO {
        return;
    }
    let Some(cursor) = window_manager.cursor_position().map(origin_from) else {
        return;
    };
    window_manager.warp_mouse(nudge(cursor, delta, active.bounds()));
}

/// Point mode on the display with the cursor, or failing that the active one.
fn start(
    displays: &Query<(&Display, Has<ActiveDisplayMarker>)>,
    window_manager: &WindowManager,
    config: &Config,
) -> Option<ActivePoint> {
    let cursor = window_manager.cursor_position().map(origin_from);
    let (display, _) = cursor
        .and_then(|cursor| {
            displays
                .iter()
                .find(|(display, _)| display.frame().contains(cursor))
        })
        .or_else(|| displays.iter().find(|(_, active)| *active))?;
    let keys = config.point_mode_keys();
    if keys.is_empty() {
        return None;
    }
    Some(ActivePoint {
        display: display.id(),
        frame: display.frame(),
        keys,
        layer: PointLayer::Movement,
        show_grid: config.point_mode_show_grid(),
        dim: config.point_mode_dim(),
        movement_dim: config.point_mode_movement_dim(),
        selected: None,
    })
}

/// Shows or hides the indicator to match point mode.
pub(crate) fn update_point_indicator(
    mode: Res<PointMode>,
    manager: Option<NonSendMut<PointIndicatorManager>>,
) {
    let Some(mut manager) = manager else {
        return;
    };
    match &mode.active {
        Some(active) => manager.show(active),
        None => manager.hide(),
    }
}

// ── AppKit ──────────────────────────────────────────────────────────────

/// The dim's colour: a deep teal, so the whole overlay reads faintly
/// turquoise.
const DIM_COLOR: u32 = 0x0004_2228;
/// Turquoise: the picked cell, and the movement layer's edge glow.
const ACCENT_COLOR: u32 = 0x0030_D5C8;
/// The movement layer's glow: how far in from the display's edges it fades
/// out, and how bright it is at the edge.
const GLOW_RADIUS: f64 = 22.0;
const GLOW_OPACITY: f32 = 0.85;
/// Matches the rounded corners of a Mac's screen.
const GLOW_CORNER_RADIUS: f64 = 12.0;

fn cg_color(rgb: u32, alpha: f64) -> Retained<objc2_core_graphics::CGColor> {
    crate::minimap::hex(rgb, alpha).CGColor()
}

/// The grid's look: pale aqua hairlines, white letters on deep teal pills so
/// they read over anything, and the picked cell lit turquoise.
const LINE_ALPHA: f64 = 0.12;
const LABEL_SIZE: f64 = 13.0;
const LABEL_ALPHA: f64 = 1.0;
/// Labels other than the picked one, once a cell is picked.
const LABEL_DIM_ALPHA: f64 = 0.45;
const PILL_ALPHA: f64 = 0.78;
/// The letters' pills: a deep teal, with the letters white on top.
const PILL_COLOR: u32 = 0x0007_5E63;
/// Grid lines, a pale aqua.
const LINE_COLOR: u32 = 0x009C_F5EC;
/// The picked cell's letter, dark on its bright turquoise pill.
const PICKED_TEXT_COLOR: u32 = 0x0004_2228;
const PICKED_FILL_ALPHA: f64 = 0.10;
const PICKED_STROKE_ALPHA: f64 = 0.7;

struct Label {
    text: Retained<NSAttributedString>,
    /// The cell, in the view's coordinates.
    cell: NSRect,
    picked: bool,
}

struct GridViewIvars {
    lines: Vec<NSRect>,
    labels: Vec<Label>,
    picked: Option<NSRect>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "BlinkPointGridView"]
    #[ivars = GridViewIvars]
    struct GridView;

    impl GridView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty_rect: NSRect) {
            let ivars = self.ivars();
            if let Some(cell) = ivars.picked {
                hex(ACCENT_COLOR, PICKED_FILL_ALPHA).setFill();
                NSBezierPath::fillRect(cell);
                hex(ACCENT_COLOR, PICKED_STROKE_ALPHA).setStroke();
                let path = NSBezierPath::bezierPathWithRect(cell);
                path.setLineWidth(1.0);
                path.stroke();
            }
            hex(LINE_COLOR, LINE_ALPHA).setFill();
            for line in &ivars.lines {
                NSBezierPath::fillRect(*line);
            }
            for label in &ivars.labels {
                let size: NSSize = unsafe { msg_send![&*label.text, size] };
                let pad = NSSize::new(6.0, 2.0);
                let pill = NSRect::new(
                    NSPoint::new(
                        label.cell.origin.x + (label.cell.size.width - size.width) / 2.0
                            - pad.width,
                        label.cell.origin.y + (label.cell.size.height - size.height) / 2.0
                            - pad.height,
                    ),
                    NSSize::new(size.width + 2.0 * pad.width, size.height + 2.0 * pad.height),
                );
                let radius = pill.size.height / 2.0;
                let fill = if label.picked {
                    hex(ACCENT_COLOR, 1.0)
                } else {
                    hex(PILL_COLOR, PILL_ALPHA)
                };
                fill.setFill();
                NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(pill, radius, radius)
                    .fill();
                let origin = NSPoint::new(pill.origin.x + pad.width, pill.origin.y + pad.height);
                let _: () = unsafe { msg_send![&*label.text, drawAtPoint: origin] };
            }
        }
    }
);

impl GridView {
    fn new(mtm: MainThreadMarker, frame: NSRect, ivars: GridViewIvars) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ivars);
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }
}

fn label(text: &str, rgb: u32, alpha: f64) -> Retained<NSAttributedString> {
    let font =
        NSFont::monospacedSystemFontOfSize_weight(LABEL_SIZE, unsafe { NSFontWeightSemibold });
    let color = hex(rgb, alpha);
    let keys = [
        &*NSString::from_str("NSFont"),
        &*NSString::from_str("NSColor"),
    ];
    let objects = [&*font as &AnyObject, &*color as &AnyObject];
    let attributes = NSDictionary::from_slices(&keys, &objects);
    unsafe {
        msg_send![
            NSAttributedString::alloc(),
            initWithString: &*NSString::from_str(text),
            attributes: &*attributes
        ]
    }
}

/// The grid over `active`'s display, in a view of `size`.
fn grid_view(mtm: MainThreadMarker, active: &ActivePoint, size: NSSize) -> Retained<GridView> {
    let frame = active.frame;
    // From screen coordinates (y down) to the view's (y up).
    let local = |rect: IRect| {
        NSRect::new(
            NSPoint::new(
                f64::from(rect.min.x - frame.min.x),
                f64::from(frame.max.y - rect.max.y),
            ),
            NSSize::new(f64::from(rect.width()), f64::from(rect.height())),
        )
    };
    let (rows, cols) = (active.keys.rows(), active.keys.cols);
    let hairline = 1.0;
    let mut lines = Vec::new();
    for row in 1..rows {
        let y = local(cell_rect(frame, rows, cols, row * cols));
        lines.push(NSRect::new(
            NSPoint::new(0.0, y.origin.y + y.size.height - hairline / 2.0),
            NSSize::new(size.width, hairline),
        ));
    }
    for col in 1..cols {
        let x = local(cell_rect(frame, rows, cols, col)).origin.x;
        lines.push(NSRect::new(
            NSPoint::new(x - hairline / 2.0, 0.0),
            NSSize::new(hairline, size.height),
        ));
    }
    let labels = active
        .keys
        .cells
        .iter()
        .enumerate()
        .map(|(index, (letter, _))| {
            let picked = active.selected == Some(index);
            let alpha = match active.selected {
                Some(_) if !picked => LABEL_DIM_ALPHA,
                _ => LABEL_ALPHA,
            };
            Label {
                text: label(
                    &letter.to_ascii_uppercase().to_string(),
                    if picked {
                        PICKED_TEXT_COLOR
                    } else {
                        0x00FF_FFFF
                    },
                    alpha,
                ),
                cell: local(cell_rect(frame, rows, cols, index)),
                picked,
            }
        })
        .collect();
    let picked = active
        .selected
        .map(|index| local(cell_rect(frame, rows, cols, index)));
    GridView::new(
        mtm,
        NSRect::new(NSPoint::new(0.0, 0.0), size),
        GridViewIvars {
            lines,
            labels,
            picked,
        },
    )
}

/// Owns the panel that draws the dim, and the grid or the glow.
pub struct PointIndicatorManager {
    mtm: MainThreadMarker,
    panel: Option<Retained<NSPanel>>,
    /// The grid drawn now, swapped for a new one when a cell is picked.
    grid: Option<Retained<GridView>>,
    /// What is shown, if anything.
    shown: Option<ActivePoint>,
}

impl PointIndicatorManager {
    pub fn new(mtm: MainThreadMarker) -> Self {
        Self {
            mtm,
            panel: None,
            grid: None,
            shown: None,
        }
    }

    fn show(&mut self, active: &ActivePoint) {
        if self.shown.as_ref() == Some(active) {
            return;
        }
        // On screen at once: no implicit fades as layers and views go in.
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        self.draw(active);
        CATransaction::commit();
    }

    fn draw(&mut self, active: &ActivePoint) {
        let display = active.frame;
        let size = NSSize::new(f64::from(display.width()), f64::from(display.height()));
        let mtm = self.mtm;
        // The backdrop (dim, and glow) changes with the display and the layer.
        let same_backdrop = self
            .shown
            .as_ref()
            .is_some_and(|shown| shown.frame == display && shown.layer == active.layer);
        if !same_backdrop {
            // From screen coordinates (y down) to Cocoa's (y up).
            let screen_height = crate::overlay::primary_screen_height(mtm);
            let frame = NSRect::new(
                NSPoint::new(
                    f64::from(display.min.x),
                    screen_height - f64::from(display.max.y),
                ),
                size,
            );
            let panel = self.panel.get_or_insert_with(|| {
                let panel = crate::minimap::make_panel(mtm, frame);
                // Over the menu bar, the Dock and native fullscreen apps.
                panel.setLevel(NSScreenSaverWindowLevel);
                panel.setCollectionBehavior(
                    NSWindowCollectionBehavior::Transient
                        | NSWindowCollectionBehavior::IgnoresCycle
                        | NSWindowCollectionBehavior::CanJoinAllSpaces
                        | NSWindowCollectionBehavior::Stationary
                        | NSWindowCollectionBehavior::FullScreenAuxiliary,
                );
                panel.setIgnoresMouseEvents(true);
                // No zoom or fade as it comes up.
                panel.setAnimationBehavior(NSWindowAnimationBehavior::None);
                panel
            });
            // A fresh backdrop each time, sized to the display.
            let container = NSView::initWithFrame(
                NSView::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, 0.0), size),
            );
            container.setWantsLayer(true);
            let glow = active.layer == PointLayer::Movement;
            if let Some(backdrop) = backdrop_view(mtm, size, active.dim_level(), glow) {
                container.addSubview(&backdrop);
            }
            panel.setContentView(Some(&container));
            panel.setFrame_display(frame, true);
            panel.orderFrontRegardless();
            self.grid = None;
        }
        // Only the grid changes when a cell is picked.
        if let Some(old) = self.grid.take() {
            old.removeFromSuperview();
        }
        if active.layer == PointLayer::Grid
            && active.show_grid
            && let Some(container) = self.panel.as_ref().and_then(|panel| panel.contentView())
        {
            let grid = grid_view(mtm, active, size);
            container.addSubview(&grid);
            self.grid = Some(grid);
        }
        self.shown = Some(active.clone());
    }

    fn hide(&mut self) {
        if self.shown.take().is_some()
            && let Some(panel) = &self.panel
        {
            panel.orderOut(None::<&AnyObject>);
            // Drop the views.
            panel.setContentView(None);
            self.grid = None;
        }
    }
}

/// The dim over a display of `size`, with a soft glow round its edges if
/// `glow`.
fn backdrop_view(
    mtm: MainThreadMarker,
    size: NSSize,
    dim_level: f64,
    glow: bool,
) -> Option<Retained<NSView>> {
    let bounds = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(size.width, size.height));
    let view = NSView::initWithFrame(NSView::alloc(mtm), bounds);
    view.setWantsLayer(true);
    let root = view.layer()?;
    let dim = CALayer::layer();
    dim.setFrame(bounds);
    dim.setBackgroundColor(Some(&cg_color(DIM_COLOR, dim_level)));
    root.addSublayer(&dim);
    if glow {
        root.addSublayer(&edge_glow(bounds));
    }
    Some(view)
}

/// A glow that fades in from `bounds`' edges: the shadow of a thick ring
/// that sits just outside them, so only the shadow's inner half shows.
fn edge_glow(bounds: CGRect) -> Retained<CALayer> {
    let band = GLOW_RADIUS * 2.0;
    let ring = CALayer::layer();
    ring.setFrame(CGRect::new(
        CGPoint::new(-band, -band),
        CGSize::new(
            bounds.size.width + 2.0 * band,
            bounds.size.height + 2.0 * band,
        ),
    ));
    ring.setBorderWidth(band);
    ring.setCornerRadius(band + GLOW_CORNER_RADIUS);
    ring.setBorderColor(Some(&cg_color(ACCENT_COLOR, 1.0)));
    ring.setShadowColor(Some(&cg_color(ACCENT_COLOR, 1.0)));
    ring.setShadowOpacity(GLOW_OPACITY);
    ring.setShadowRadius(GLOW_RADIUS);
    ring.setShadowOffset(CGSize::new(0.0, 0.0));
    ring
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: IRect = IRect {
        min: Origin::new(0, 0),
        max: Origin::new(1200, 900),
    };

    fn keys() -> PointKeys {
        // Three rows of ten, keycodes standing in as cell numbers.
        PointKeys {
            cols: 10,
            cells: (0..30).map(|code| ('x', code)).collect(),
        }
    }

    #[test]
    fn cells_are_three_rows_of_ten() {
        let keys = keys();
        // 1200 × 900: cells 120 wide, 300 tall.
        assert_eq!(zone_center(FRAME, &keys, 0), Origin::new(60, 150));
        assert_eq!(zone_center(FRAME, &keys, 9), Origin::new(1140, 150));
        assert_eq!(zone_center(FRAME, &keys, 15), Origin::new(660, 450));
        assert_eq!(zone_center(FRAME, &keys, 29), Origin::new(1140, 750));
    }

    #[test]
    fn cells_tile_a_display_away_from_the_origin() {
        let frame = IRect::new(-1920, -1080, 0, 0);
        let keys = keys();
        assert_eq!(cell_rect(frame, 3, 10, 0).min, frame.min);
        assert_eq!(cell_rect(frame, 3, 10, 29).max, frame.max);
        assert_eq!(
            zone_center(frame, &keys, 0),
            Origin::new(-1920 + 96, -1080 + 180)
        );
        for index in 1..10 {
            assert_eq!(
                cell_rect(frame, 3, 10, index - 1).max.x,
                cell_rect(frame, 3, 10, index).min.x
            );
        }
    }

    #[test]
    fn nudges_stay_on_the_display() {
        assert_eq!(
            nudge(Origin::new(10, 10), IVec2::new(-40, 0), FRAME),
            Origin::new(0, 10)
        );
        assert_eq!(
            nudge(Origin::new(1190, 890), IVec2::new(40, 40), FRAME),
            Origin::new(1199, 899)
        );
        assert_eq!(
            nudge(Origin::new(500, 500), IVec2::new(0, -40), FRAME),
            Origin::new(500, 460)
        );
    }

    #[test]
    fn a_held_key_waits_then_eases_up_to_a_cap() {
        assert_eq!(glide_speed(0.0), 0.0);
        assert_eq!(glide_speed(HOLD_DELAY - 0.01), 0.0);
        assert_eq!(glide_speed(HOLD_DELAY), GLIDE_START);
        let mut last = GLIDE_START;
        for tenth in 1..=8 {
            let speed = glide_speed(HOLD_DELAY + f64::from(tenth) / 10.0);
            assert!(speed > last, "keeps speeding up");
            last = speed;
        }
        assert_eq!(glide_speed(HOLD_DELAY + GLIDE_RAMP), GLIDE_MAX);
        assert_eq!(glide_speed(60.0), GLIDE_MAX, "capped");
    }

    #[test]
    fn gliding_keeps_the_fractions_and_counts_a_direction_once() {
        let mut glide = PointGlide::default();
        let left = |keycode| Held {
            keycode,
            direction: IVec2::NEG_X,
            since: 0.0,
        };
        glide.held = vec![left(1), left(2)];
        // At the start speed, this frame owes half a point: nothing yet,
        // then a whole point the frame after.
        let now = HOLD_DELAY;
        assert_eq!(glide.step(now, 0.5 / GLIDE_START), IVec2::ZERO);
        assert_eq!(glide.step(now, 0.5 / GLIDE_START), IVec2::NEG_X);
        // Left and up at once: diagonal.
        glide.held.push(Held {
            keycode: 3,
            direction: IVec2::NEG_Y,
            since: 0.0,
        });
        glide.carry = DVec2::ZERO;
        // A tenth of a second at the start speed, both ways.
        let tenth = DVec2::splat(-GLIDE_START / 10.0).trunc().as_ivec2();
        assert_eq!(glide.step(now, 0.1), tenth);
    }

    #[test]
    fn keys_map_to_their_actions() {
        let keys = keys();
        let action_for =
            |keys: &PointKeys, keycode| action_for(keys, PointLayer::Grid, keycode, false);
        assert_eq!(action_for(&keys, 3), PointAction::Zone(3));
        assert_eq!(action_for(&keys, 29), PointAction::Zone(29));
        assert_eq!(
            action_for(&keys, KEYCODE_LEFT),
            PointAction::Nudge(IVec2::NEG_X)
        );
        assert_eq!(
            action_for(&keys, KEYCODE_RIGHT),
            PointAction::Nudge(IVec2::X)
        );
        assert_eq!(
            action_for(&keys, KEYCODE_UP),
            PointAction::Nudge(IVec2::NEG_Y)
        );
        assert_eq!(
            action_for(&keys, KEYCODE_DOWN),
            PointAction::Nudge(IVec2::Y)
        );
        assert_eq!(action_for(&keys, KEYCODE_SPACE), PointAction::Click);
        assert_eq!(action_for(&keys, KEYCODE_ESCAPE), PointAction::Exit);
        assert_eq!(action_for(&keys, 40), PointAction::Ignore);
    }

    #[test]
    fn letters_only_jump_in_the_grid_layer_and_cmd_space_right_clicks() {
        let keys = keys();
        let movement = |keycode, cmd| action_for(&keys, PointLayer::Movement, keycode, cmd);
        assert_eq!(movement(3, false), PointAction::Ignore);
        assert_eq!(
            movement(KEYCODE_LEFT, false),
            PointAction::Nudge(IVec2::NEG_X)
        );
        assert_eq!(movement(KEYCODE_SPACE, false), PointAction::Click);
        assert_eq!(movement(KEYCODE_ESCAPE, false), PointAction::Exit);
        for layer in [PointLayer::Movement, PointLayer::Grid] {
            assert_eq!(
                action_for(&keys, layer, KEYCODE_SPACE, true),
                PointAction::RightClick
            );
            assert_eq!(action_for(&keys, layer, 3, true), PointAction::Ignore);
        }
    }
}

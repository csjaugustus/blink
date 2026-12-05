//! Overlays coming and going: the strip map, the drop bar and the banners
//! glitch in and out as point mode's grid does, instead of fading. Switching
//! workspace tears a few bands across the screen, and a window dropped on
//! another workspace leaves its outline to break up where it was. Core
//! Animation plays all of it in the window server, so blink draws nothing for
//! it and nothing waits on it. Under Reduce Motion none of it plays.

use std::collections::HashSet;

use bevy::ecs::query::{Added, With};
use bevy::ecs::system::{Local, NonSendMut, Populated, Query};
use bevy::math::IRect;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, class, msg_send, sel};
use objc2_app_kit::{NSPanel, NSView, NSWorkspace};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSPoint, NSRect, NSSize, ns_string};
use objc2_quartz_core::{CACurrentMediaTime, CALayer, CATransaction, kCAFilterNearest};

use crate::ecs::layout::LayoutStrip;
use crate::ecs::params::ActiveDisplay;
use crate::ecs::{ActiveWorkspaceMarker, workspace_switch};
use crate::platform::WorkspaceId;
use crate::point_mode::{
    GLITCH_BLOCK, GLITCH_DURATION, GLITCH_FRAMES, GLITCH_SPOT_BLOCK, MATRIX_GREEN, cg_color,
    keyframes, mask_image, noise, pixel_image, play_glitch, whole_frames,
};

/// Below this, in points, an overlay breaks into the grid's small blocks.
const SMALL: f64 = 60.0;

/// Whether overlays should cut rather than glitch.
pub(crate) fn reduce_motion() -> bool {
    NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
}

/// How many blocks of `block` points cover `span` points.
fn blocks(span: f64, block: i32) -> usize {
    let span = (span / f64::from(block)).ceil().max(1.0);
    // An overlay's size in blocks: the cast cannot truncate.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let span = span as usize;
    span
}

/// Glitches `view` in, ending whole, or out (`out`), ending hidden until it
/// is glitched in or settled again.
pub(crate) fn glitch(view: &NSView, out: bool) {
    view.setWantsLayer(true);
    let Some(layer) = view.layer() else {
        return;
    };
    let size = view.bounds().size;
    let block = if size.width.min(size.height) < SMALL {
        GLITCH_SPOT_BLOCK
    } else {
        GLITCH_BLOCK
    };
    let (cols, rows) = (blocks(size.width, block), blocks(size.height, block));
    let mut frames = whole_frames(cols * rows, block, CACurrentMediaTime().to_bits());
    if !out {
        frames.reverse();
    }
    CATransaction::begin();
    CATransaction::setDisableActions(true);
    layer.removeAllAnimations();
    play_glitch(&layer, &frames, (cols, rows), block);
    // What stays once it has played: hidden, or every block showing.
    layer.setOpacity(if out { 0.0 } else { 1.0 });
    if !out
        && let Some(mask) = layer.mask()
        && let Some(whole) = mask_image(&vec![true; cols * rows], cols, rows)
    {
        unsafe { mask.setContents(Some(&*whole)) };
    }
    CATransaction::commit();
}

/// Shows `view` whole at once, whatever a glitch left it as.
pub(crate) fn settle(view: &NSView) {
    let Some(layer) = view.layer() else {
        return;
    };
    CATransaction::begin();
    CATransaction::setDisableActions(true);
    layer.removeAllAnimations();
    unsafe { layer.setMask(None) };
    layer.setOpacity(1.0);
    CATransaction::commit();
}

/// Brings `view` in: glitching, or at once under Reduce Motion.
pub(crate) fn enter(view: &NSView) {
    if reduce_motion() {
        settle(view);
    } else {
        glitch(view, false);
    }
}

/// Orders `panel` out once whatever it is playing has played, so nothing
/// invisible is left over the screen.
pub(crate) fn order_out_after_glitch(panel: &NSPanel) {
    cancel_order_out(panel);
    unsafe {
        let () = msg_send![
            panel,
            performSelector: sel!(orderOut:),
            withObject: None::<&AnyObject>,
            afterDelay: GLITCH_DURATION + 0.05
        ];
    }
}

/// Keeps `panel` up: drops an [`order_out_after_glitch`] still to come.
pub(crate) fn cancel_order_out(panel: &NSPanel) {
    let _: () =
        unsafe { msg_send![class!(NSObject), cancelPreviousPerformRequestsWithTarget: panel] };
}

/// How many frames of the glitch have bands torn across them: the first two
/// thirds, about a tenth of a second.
const BAND_FRAMES: usize = 6;
/// A band's blocks: mostly black, a few terminal green, both at 0.6 and
/// premultiplied.
const BAND_BLACK: [u8; 4] = [0, 0, 0, 153];
const BAND_GREEN: [u8; 4] = [0, 153, 39, 153];
/// How many bands a frame has, at the least and at the most.
const BANDS_MIN: usize = 3;
const BANDS_MAX: usize = 5;
/// How tall a band is, in blocks, at the most; how far it jumps sideways.
const BAND_HEIGHT_MAX: usize = 4;
const BAND_SHIFT_MAX: f64 = 8.0;
/// The bands' blocks, in points: the grid's small ones, finer than an
/// overlay's, since they cross the whole screen.
const BAND_BLOCK: i32 = GLITCH_SPOT_BLOCK;

/// `n` in `0..1` scaled to a whole number below `count`.
fn pick(n: f64, count: usize) -> usize {
    // A count of blocks: the casts cannot truncate.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let picked = (n * count as f64) as usize;
    picked.min(count.saturating_sub(1))
}

/// The frames of a workspace switch's bands over a screen of `cols` by `rows`
/// blocks: each of the first [`BAND_FRAMES`] tears a few thin bands of blocks
/// across it at random heights, each jumping sideways by whole blocks; the
/// rest are clear. Pixels are premultiplied RGBA, a block each.
pub(crate) fn band_frames(cols: usize, rows: usize, seed: u64) -> Vec<Vec<[u8; 4]>> {
    let blocks = cols * rows;
    // Draws past the blocks' own, so they never share a number.
    let salt = |band: usize, which: usize| blocks * (2 + band) + which;
    (0..GLITCH_FRAMES)
        .map(|frame| {
            let mut pixels = vec![[0; 4]; blocks];
            if frame >= BAND_FRAMES || rows <= BAND_HEIGHT_MAX || cols == 0 {
                return pixels;
            }
            let bands = BANDS_MIN + pick(noise(seed, frame, salt(0, 0)), BANDS_MAX - BANDS_MIN + 1);
            for band in 1..=bands {
                let top = pick(noise(seed, frame, salt(band, 0)), rows - BAND_HEIGHT_MAX);
                let height = 1 + pick(noise(seed, frame, salt(band, 1)), BAND_HEIGHT_MAX);
                let shift = (noise(seed, frame, salt(band, 2)) * 2.0 - 1.0) * BAND_SHIFT_MAX;
                // Whole blocks, no more than a few.
                #[allow(clippy::cast_possible_truncation)]
                let shift = shift.round() as isize;
                for row in top..top + height {
                    for col in 0..cols {
                        let n = noise(seed, frame, salt(band, 3) + row * cols + col);
                        if n < 0.35 {
                            continue;
                        }
                        let Some(to) = col.checked_add_signed(shift).filter(|to| *to < cols) else {
                            continue;
                        };
                        pixels[row * cols + to] = if n > 0.93 { BAND_GREEN } else { BAND_BLACK };
                    }
                }
            }
            pixels
        })
        .collect()
}

/// Where a rectangle in screen coordinates (y down from the top of the main
/// display) sits in `AppKit`'s (y up from its bottom).
fn appkit_rect(mtm: MainThreadMarker, rect: IRect) -> NSRect {
    let screen_height = crate::overlay::primary_screen_height(mtm);
    NSRect::new(
        NSPoint::new(f64::from(rect.min.x), screen_height - f64::from(rect.max.y)),
        NSSize::new(f64::from(rect.width()), f64::from(rect.height())),
    )
}

/// The window's corners, near enough to macOS's own.
const OUTLINE_RADIUS: f64 = 10.0;
const OUTLINE_LINE: f64 = 1.5;
const OUTLINE_ALPHA: f64 = 0.85;
/// The line under the title bar, this far down, fainter.
const TITLE_BAR_HEIGHT: f64 = 24.0;
const TITLE_LINE_ALPHA: f64 = 0.4;

/// Owns the panels the workspace glitches play in: one over the whole
/// display for the bands, one at a dropped window's frame for its outline.
/// Both take no clicks and go once they have played.
pub struct GlitchOverlays {
    mtm: MainThreadMarker,
    bands: Option<Retained<NSPanel>>,
    outline: Option<Retained<NSPanel>>,
    /// The outline's title bar line.
    title: Option<Retained<CALayer>>,
}

impl GlitchOverlays {
    pub fn new(mtm: MainThreadMarker) -> Self {
        Self {
            mtm,
            bands: None,
            outline: None,
            title: None,
        }
    }

    /// A panel at `rect`, in screen coordinates, made if there is none, its
    /// content view layer-backed and in front.
    fn panel(
        mtm: MainThreadMarker,
        slot: &mut Option<Retained<NSPanel>>,
        rect: IRect,
    ) -> Option<(Retained<NSPanel>, Retained<CALayer>)> {
        let frame = appkit_rect(mtm, rect);
        let panel = slot
            .get_or_insert_with(|| {
                let panel = crate::minimap::make_panel(mtm, frame);
                panel.setIgnoresMouseEvents(true);
                panel
            })
            .clone();
        cancel_order_out(&panel);
        panel.setFrame_display(frame, false);
        let view = panel.contentView()?;
        view.setWantsLayer(true);
        let layer = view.layer()?;
        panel.orderFront(None::<&AnyObject>);
        Some((panel, layer))
    }

    /// Tears a few bands across `display`, in screen coordinates.
    pub(crate) fn bands(&mut self, display: IRect) {
        if reduce_motion() {
            return;
        }
        let size = (f64::from(display.width()), f64::from(display.height()));
        let (cols, rows) = (blocks(size.0, BAND_BLOCK), blocks(size.1, BAND_BLOCK));
        let images: Vec<Retained<AnyObject>> =
            band_frames(cols, rows, CACurrentMediaTime().to_bits())
                .iter()
                .filter_map(|pixels| pixel_image(pixels, cols, rows))
                .collect();
        if images.len() != GLITCH_FRAMES {
            return;
        }
        let Some((panel, layer)) = Self::panel(self.mtm, &mut self.bands, display) else {
            return;
        };
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        layer.removeAllAnimations();
        layer.setMagnificationFilter(unsafe { kCAFilterNearest });
        // Clear once the frames have played.
        unsafe { layer.setContents(None) };
        keyframes(&layer, ns_string!("contents"), images);
        CATransaction::commit();
        order_out_after_glitch(&panel);
    }

    /// Breaks up the outline of a window that was at `frame`, in screen
    /// coordinates, and has gone to another workspace.
    pub(crate) fn outline(&mut self, frame: IRect) {
        if reduce_motion() || frame.width() <= 0 || frame.height() <= 0 {
            return;
        }
        let Some((panel, layer)) = Self::panel(self.mtm, &mut self.outline, frame) else {
            return;
        };
        let (width, height) = (f64::from(frame.width()), f64::from(frame.height()));
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        layer.setCornerRadius(OUTLINE_RADIUS);
        layer.setBorderWidth(OUTLINE_LINE);
        layer.setBorderColor(Some(&cg_color(MATRIX_GREEN, OUTLINE_ALPHA)));
        let title = self.title.get_or_insert_with(|| {
            let title = CALayer::new();
            layer.addSublayer(&title);
            title
        });
        title.setFrame(CGRect::new(
            CGPoint::new(OUTLINE_LINE, height - TITLE_BAR_HEIGHT),
            CGSize::new((width - 2.0 * OUTLINE_LINE).max(0.0), 1.0),
        ));
        title.setBackgroundColor(Some(&cg_color(MATRIX_GREEN, TITLE_LINE_ALPHA)));
        CATransaction::commit();
        if let Some(view) = panel.contentView() {
            glitch(&view, true);
        }
        order_out_after_glitch(&panel);
    }
}

/// Tears bands across the display in front when it switches from one
/// workspace with windows to another; a switch to or from an empty one
/// plays nothing.
pub(crate) fn glitch_on_workspace_switch(
    _marked: Populated<(), Added<ActiveWorkspaceMarker>>,
    active: Query<&LayoutStrip, With<ActiveWorkspaceMarker>>,
    strips: Query<&LayoutStrip>,
    active_display: ActiveDisplay,
    overlays: Option<NonSendMut<GlitchOverlays>>,
    mut seen: Local<Option<HashSet<WorkspaceId>>>,
) {
    let Some(switch) = workspace_switch(active.iter().map(LayoutStrip::id), &mut seen) else {
        return;
    };
    // A workspace gone since (an emptied one is cleaned up) counts as empty.
    let occupied = |id: &WorkspaceId| {
        strips
            .iter()
            .any(|strip| strip.id() == *id && strip.len() > 0)
    };
    if !switch.left.iter().any(occupied) || !switch.arrived.iter().any(occupied) {
        return;
    }
    if let Some(mut overlays) = overlays {
        overlays.bands(active_display.display().frame());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bands_tear_for_two_thirds_of_the_glitch_then_clear() {
        let frames = band_frames(40, 30, 7);
        assert_eq!(frames.len(), GLITCH_FRAMES);
        for (at, frame) in frames.iter().enumerate() {
            let drawn = frame.iter().filter(|pixel| pixel[3] > 0).count();
            if at < BAND_FRAMES {
                assert!(drawn > 0, "frame {at} has no bands");
                // A handful of thin bands, never most of the screen.
                assert!(
                    drawn <= BANDS_MAX * BAND_HEIGHT_MAX * 40,
                    "frame {at} too full"
                );
            } else {
                assert_eq!(drawn, 0, "frame {at} should be clear");
            }
            assert!(
                frame
                    .iter()
                    .all(|pixel| [[0; 4], BAND_BLACK, BAND_GREEN].contains(pixel))
            );
        }
    }

    #[test]
    fn only_a_different_workspace_counts_as_a_switch() {
        let mut seen = None;
        let mut switched = |active: &[WorkspaceId]| {
            workspace_switch(active.iter().copied(), &mut seen)
                .map(|switch| (switch.left, switch.arrived))
        };
        // At launch: only noted.
        assert_eq!(switched(&[1]), None);
        // Session restore rebuilding the same workspace.
        assert_eq!(switched(&[1]), None);
        // Down to workspace 2, and back.
        assert_eq!(switched(&[2]), Some((vec![1], vec![2])));
        assert_eq!(switched(&[1]), Some((vec![2], vec![1])));
        // A second display's workspace marked alongside.
        assert_eq!(switched(&[1, 7]), Some((vec![], vec![7])));
        assert_eq!(switched(&[7, 1]), None);
    }

    #[test]
    fn a_screen_too_small_for_bands_stays_clear() {
        assert!(
            band_frames(10, BAND_HEIGHT_MAX, 1)
                .iter()
                .flatten()
                .all(|pixel| pixel[3] == 0)
        );
    }
}

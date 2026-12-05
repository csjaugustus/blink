//! Overlays coming and going: the strip map, the drop bar and the banners
//! glitch in and out as point mode's grid does, instead of fading. Core
//! Animation plays it in the window server, so blink draws nothing for it and
//! nothing waits on it. Under Reduce Motion they cut instead.

use objc2::runtime::AnyObject;
use objc2::{class, msg_send, sel};
use objc2_app_kit::{NSPanel, NSView, NSWorkspace};
use objc2_quartz_core::{CACurrentMediaTime, CATransaction};

use crate::point_mode::{
    GLITCH_BLOCK, GLITCH_DURATION, GLITCH_SPOT_BLOCK, mask_image, play_glitch, whole_frames,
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

/// Stretches the mask a glitch left on `view` over its current bounds, so a
/// view that has grown since is not clipped to its old size.
pub(crate) fn fit_mask(view: &NSView) {
    let Some(mask) = view.layer().and_then(|layer| layer.mask()) else {
        return;
    };
    let bounds = view.bounds();
    let frame = mask.frame();
    if frame.size.width >= bounds.size.width && frame.size.height >= bounds.size.height {
        return;
    }
    CATransaction::begin();
    CATransaction::setDisableActions(true);
    mask.setFrame(bounds);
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

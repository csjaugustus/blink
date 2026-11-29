//! Accessibility hints for point mode: the clickable things in a window
//! (buttons, links, fields, tabs, menu items...), read off its
//! accessibility tree, each given a label to type.
//!
//! The tree belongs to another app and can be slow to read (a browser's runs
//! to thousands of elements, and an app may be slow to answer at all), so it
//! is read on a thread of its own, within a budget, and the result comes back
//! over a channel (see [`HintCollector`]). Nothing here touches the ECS or
//! `AppKit`: what crosses the thread is plain data.

use std::ptr::NonNull;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use accessibility_sys::{
    AXUIElementCreateApplication, AXUIElementGetTypeID, AXUIElementRef,
    AXUIElementSetMessagingTimeout, AXValueGetType, AXValueGetTypeID, AXValueGetValue,
    kAXValueTypeCGPoint, kAXValueTypeCGSize,
};
use bevy::ecs::resource::Resource;
use bevy::math::IRect;
use objc2_core_foundation::{
    CFArray, CFBoolean, CFGetTypeID, CFRetained, CFString, CFType, CGPoint, CGSize, ConcreteType,
};

use crate::manager::{Origin, try_ax_window_id};
use crate::platform::{Pid, WinID};
use crate::util::{AXUIAttributes, AXUIWrapper, round_px};

/// What to read hints off: a window of an app, and the part of the screen
/// they can be on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HintRequest {
    pub pid: Pid,
    pub window: WinID,
    /// The window's frame clipped to its display, in screen coordinates.
    pub visible: IRect,
    /// Tells this request's answer from a stale one.
    pub generation: u64,
}

/// The frames of the clickable things found for `request`.
#[derive(Clone, Debug)]
pub struct HintReply {
    pub generation: u64,
    pub targets: Vec<IRect>,
}

/// Reads hints for a request: on a thread of its own in the app, or (in
/// tests) a stand-in.
#[derive(Clone)]
pub struct HintCollector {
    collect: Arc<dyn Fn(HintRequest) -> Vec<IRect> + Send + Sync>,
    /// Whether `collect` runs on a thread of its own, or right away.
    threaded: bool,
}

impl Default for HintCollector {
    fn default() -> Self {
        Self {
            collect: Arc::new(collect),
            threaded: true,
        }
    }
}

impl HintCollector {
    /// A stand-in that answers every request with `targets`, at once.
    #[cfg(test)]
    pub fn fixed(targets: Vec<IRect>) -> Self {
        Self::answering(move |_| targets.clone())
    }

    /// A stand-in that answers every request with what `answer` makes of
    /// it, at once.
    #[cfg(test)]
    pub fn answering(answer: impl Fn(HintRequest) -> Vec<IRect> + Send + Sync + 'static) -> Self {
        Self {
            collect: Arc::new(answer),
            threaded: false,
        }
    }
}

/// Requests out, replies back.
#[derive(Resource)]
pub struct Hints {
    collector: HintCollector,
    replies_tx: Sender<HintReply>,
    replies: Mutex<Receiver<HintReply>>,
    next_generation: u64,
    /// The request whose reply is still to come.
    pub pending: Option<u64>,
}

impl Default for Hints {
    fn default() -> Self {
        Self::with_collector(HintCollector::default())
    }
}

impl Hints {
    pub fn with_collector(collector: HintCollector) -> Self {
        let (replies_tx, replies) = channel();
        Self {
            collector,
            replies_tx,
            replies: Mutex::new(replies),
            next_generation: 0,
            pending: None,
        }
    }

    /// Starts reading hints for `pid`'s `window`, visible over `visible`.
    /// Returns the request's generation; its reply turns up in
    /// [`Self::reply`].
    pub fn request(&mut self, pid: Pid, window: WinID, visible: IRect) -> u64 {
        self.next_generation += 1;
        let request = HintRequest {
            pid,
            window,
            visible,
            generation: self.next_generation,
        };
        self.pending = Some(request.generation);
        let collect = self.collector.collect.clone();
        let tx = self.replies_tx.clone();
        let answer = move || {
            let targets = collect(request);
            _ = tx.send(HintReply {
                generation: request.generation,
                targets,
            });
        };
        if self.collector.threaded {
            let spawned = std::thread::Builder::new()
                .name("blink-hints".into())
                .spawn(answer);
            if let Err(err) = spawned {
                tracing::warn!("hints: could not start reading them: {err}");
                self.pending = None;
            }
        } else {
            answer();
        }
        request.generation
    }

    /// Forgets the request still out: its reply, when it comes, is dropped.
    pub fn abandon(&mut self) {
        self.pending = None;
    }

    /// The reply to the pending request, once it is in. Replies to older
    /// requests are dropped.
    pub fn reply(&mut self) -> Option<HintReply> {
        let replies = self.replies.lock().ok()?;
        while let Ok(reply) = replies.try_recv() {
            if Some(reply.generation) == self.pending {
                self.pending = None;
                return Some(reply);
            }
        }
        None
    }
}

/// Labels for `count` hints, from `alphabet`: all the same length, so none
/// is the start of another, as short as `alphabet` allows (one letter for
/// up to its length, two for up to its square, ...). Fewer labels than
/// `count` only if the alphabet has under two letters.
pub fn labels(count: usize, alphabet: &[char]) -> Vec<String> {
    if alphabet.is_empty() {
        return Vec::new();
    }
    let mut length = 1;
    let mut capacity = alphabet.len();
    while capacity < count && alphabet.len() > 1 {
        length += 1;
        capacity = capacity.saturating_mul(alphabet.len());
    }
    (0..count.min(capacity))
        .map(|mut index| {
            let mut label = vec![' '; length];
            for slot in label.iter_mut().rev() {
                *slot = alphabet[index % alphabet.len()];
                index /= alphabet.len();
            }
            label.into_iter().collect()
        })
        .collect()
}

/// The roles that make a hint: things that do something when clicked.
/// (After Neru's defaults.)
const CLICKABLE: &[&str] = &[
    "AXButton",
    "AXLink",
    "AXCheckBox",
    "AXRadioButton",
    "AXSwitch",
    "AXPopUpButton",
    "AXMenuButton",
    "AXComboBox",
    "AXTextField",
    "AXTextArea",
    "AXSearchField",
    "AXSlider",
    "AXIncrementor",
    "AXDisclosureTriangle",
    "AXMenuItem",
    "AXColorWell",
    "AXTab",
    "AXCell",
    "AXRow",
    // Chromium's clickable elements without a role of their own.
    "AXGenericElement",
];

/// Clickable roles whose insides are still worth a look: a row's or cell's
/// buttons, links in a text area, anything in a generic element.
const CLICKABLE_CONTAINERS: &[&str] = &["AXTextArea", "AXCell", "AXRow", "AXGenericElement"];

/// Roles never looked into: nothing in them is clickable, or (menus)
/// reading their children opens them on screen.
const OPAQUE: &[&str] = &[
    "AXStaticText",
    "AXImage",
    "AXMenuBar",
    "AXMenuBarItem",
    "AXMenu",
];

/// Roles that clip what is inside them to their own frame.
const CLIPPING: &[&str] = &["AXScrollArea", "AXWebArea"];

/// How often, and how long apart, to look again at a window whose app has
/// only just been asked for its tree (Chromium, Electron and Gecko build it
/// then, a little after).
const TREE_RETRIES: usize = 5;
const TREE_RETRY_DELAY: Duration = Duration::from_millis(100);
/// A window with fewer elements than this has no tree to speak of yet.
const BARE_TREE: usize = 12;

/// The budget for reading one window's tree.
const MAX_ELEMENTS: usize = 5000;
const DEADLINE: Duration = Duration::from_millis(400);
/// Including the waits for a tree still being built.
const OVERALL_DEADLINE: Duration = Duration::from_millis(900);
/// How long one call to the app may take before it counts as unanswered.
const MESSAGING_TIMEOUT_SECS: f32 = 0.2;
/// Hints closer together than this are one.
const SAME_SPOT: i32 = 6;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXUIElementCopyMultipleAttributeValues(
        element: AXUIElementRef,
        attributes: &CFArray<CFString>,
        options: u32,
        values: &mut *mut CFArray<CFType>,
    ) -> i32;
    fn AXUIElementSetAttributeValue(
        element: AXUIElementRef,
        attribute: &CFString,
        value: &CFType,
    ) -> i32;
}

/// One element's role, frame and children, read in a single round trip.
struct Node {
    role: Option<CFRetained<CFString>>,
    frame: Option<IRect>,
    children: Vec<CFRetained<AXUIWrapper>>,
}

fn read_node(element: &CFRetained<AXUIWrapper>, attributes: &CFArray<CFString>) -> Option<Node> {
    let mut values: *mut CFArray<CFType> = std::ptr::null_mut();
    let status = unsafe {
        AXUIElementCopyMultipleAttributeValues(element.as_ptr(), attributes, 0, &mut values)
    };
    if status != 0 {
        return None;
    }
    let values = unsafe { CFRetained::from_raw(NonNull::new(values)?) };
    let value = |index: usize| values.get(index);
    let role = value(0).and_then(|role| role.downcast::<CFString>().ok());
    let point = value(1).and_then(|value| ax_value::<CGPoint>(&value, kAXValueTypeCGPoint));
    let size = value(2).and_then(|value| ax_value::<CGSize>(&value, kAXValueTypeCGSize));
    let frame = point.zip(size).map(|(point, size)| {
        let min = Origin::new(round_px(point.x), round_px(point.y));
        IRect::from_corners(
            min,
            min + Origin::new(round_px(size.width), round_px(size.height)),
        )
    });
    let children = value(3)
        .filter(|value| CFGetTypeID(Some(value)) == <CFArray as ConcreteType>::type_id())
        .map(|value| {
            let array = unsafe {
                &*CFRetained::as_ptr(&value)
                    .as_ptr()
                    .cast::<CFArray<CFType>>()
            };
            array
                .iter()
                .filter(|child| CFGetTypeID(Some(child)) == unsafe { AXUIElementGetTypeID() })
                .filter_map(|child| AXUIWrapper::retain(CFRetained::as_ptr(&child).as_ptr()).ok())
                .collect()
        })
        .unwrap_or_default();
    Some(Node {
        role,
        frame,
        children,
    })
}

/// The `T` in `value`, if it is an `AXValue` of `kind`.
fn ax_value<T: Default>(value: &CFRetained<CFType>, kind: u32) -> Option<T> {
    if CFGetTypeID(Some(value)) != unsafe { AXValueGetTypeID() } {
        return None;
    }
    let raw = CFRetained::as_ptr(value).as_ptr().cast();
    if unsafe { AXValueGetType(raw) } != kind {
        return None;
    }
    let mut out = T::default();
    unsafe { AXValueGetValue(raw, kind, std::ptr::from_mut(&mut out).cast()) }.then_some(out)
}

/// The frames of the clickable things in `request`'s window, on its visible
/// part, read off its accessibility tree within the budget. Empty when the
/// app exposes none, or does not answer.
pub fn collect(request: HintRequest) -> Vec<IRect> {
    let started = Instant::now();
    let app_ptr = unsafe { AXUIElementCreateApplication(request.pid) };
    let Ok(app) = AXUIWrapper::from_retained(app_ptr) else {
        return Vec::new();
    };
    unsafe { AXUIElementSetMessagingTimeout(app.as_ptr(), MESSAGING_TIMEOUT_SECS) };
    // Chromium and Electron apps build their tree only for someone who asks
    // for it. Asking costs any other app nothing (it is just unsupported).
    let manual = CFString::from_static_str("AXManualAccessibility");
    let yes = CFBoolean::new(true);
    unsafe { AXUIElementSetAttributeValue(app.as_ptr(), &manual, yes.as_ref()) };

    let Some(window) = app.windows().ok().and_then(|windows| {
        windows
            .into_iter()
            .find(|window| try_ax_window_id(window.as_ptr()) == Some(request.window))
    }) else {
        return Vec::new();
    };
    let mut tries = 0;
    loop {
        let (targets, visited) = walk(&window, request.visible);
        tries += 1;
        let bare = visited < BARE_TREE && targets.is_empty();
        if !bare || tries > TREE_RETRIES || started.elapsed() > OVERALL_DEADLINE {
            tracing::debug!(
                "hints: {} in window {} of {}, from {visited} elements, {tries} tries, in {:?}",
                targets.len(),
                request.window,
                request.pid,
                started.elapsed()
            );
            return targets;
        }
        std::thread::sleep(TREE_RETRY_DELAY);
    }
}

/// Walks `window`'s tree for clickable things on `visible`, within the
/// budget. Their frames, in reading order, and how many elements it read.
fn walk(window: &CFRetained<AXUIWrapper>, visible: IRect) -> (Vec<IRect>, usize) {
    let started = Instant::now();
    let attributes = CFArray::from_retained_objects(&[
        CFString::from_static_str("AXRole"),
        CFString::from_static_str("AXPosition"),
        CFString::from_static_str("AXSize"),
        CFString::from_static_str("AXChildren"),
    ]);
    let names = |roles: &[&str]| -> Vec<CFRetained<CFString>> {
        roles.iter().map(|role| CFString::from_str(role)).collect()
    };
    let (clickable, containers, opaque, clipping) = (
        names(CLICKABLE),
        names(CLICKABLE_CONTAINERS),
        names(OPAQUE),
        names(CLIPPING),
    );
    let is = |set: &[CFRetained<CFString>], role: Option<&CFRetained<CFString>>| {
        role.is_some_and(|role| set.iter().any(|name| **name == **role))
    };
    let mut targets: Vec<IRect> = Vec::new();
    // Each element with the part of the screen its insides can show on.
    let mut queue = std::collections::VecDeque::from([(window.clone(), visible)]);
    let mut visited = 0;
    while let Some((element, clip)) = queue.pop_front() {
        visited += 1;
        if visited > MAX_ELEMENTS || started.elapsed() > DEADLINE {
            tracing::debug!(
                "hints: stopped after {visited} elements, {:?}",
                started.elapsed()
            );
            break;
        }
        let Some(node) = read_node(&element, &attributes) else {
            continue;
        };
        let role = node.role.as_ref();
        let sized = node
            .frame
            .filter(|frame| frame.width() > 0 && frame.height() > 0);
        let shown = sized.map(|frame| clip.intersect(frame));
        // Something entirely off the visible part has nothing on it to
        // click. (One reporting no size says nothing either way.)
        if shown.is_some_and(|shown| shown.is_empty()) || is(&opaque, role) {
            continue;
        }
        if is(&clickable, role) {
            if let Some(shown) = shown.filter(|shown| shown.width() >= 4 && shown.height() >= 4)
                && !targets.iter().any(|target| {
                    (target.center() - shown.center()).abs().max_element() < SAME_SPOT
                })
            {
                targets.push(shown);
            }
            // What is inside a button is part of the button.
            if !is(&containers, role) {
                continue;
            }
        }
        let inner = match shown {
            Some(shown) if is(&clipping, role) => shown,
            _ => clip,
        };
        queue.extend(node.children.into_iter().map(|child| (child, inner)));
    }
    // Reading order: top to bottom, left to right.
    targets.sort_by_key(|target| (target.min.y / 8, target.min.x));
    (targets, visited)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEYS: [char; 3] = ['a', 's', 'd'];

    #[test]
    fn as_few_letters_as_the_count_needs() {
        assert_eq!(labels(3, &KEYS), ["a", "s", "d"]);
        assert_eq!(
            labels(5, &KEYS),
            ["aa", "as", "ad", "sa", "ss"],
            "two letters each once one is not enough"
        );
        assert_eq!(labels(10, &KEYS).len(), 10);
        assert!(labels(10, &KEYS).iter().all(|label| label.len() == 3));
        assert_eq!(labels(0, &KEYS), Vec::<String>::new());
        assert_eq!(labels(4, &[]), Vec::<String>::new());
    }

    #[test]
    fn no_label_starts_another() {
        let labels = labels(200, &['q', 'w', 'e', 'r', 't', 'y', 'u', 'i', 'o', 'p']);
        assert_eq!(labels.len(), 200);
        for (i, a) in labels.iter().enumerate() {
            for b in &labels[i + 1..] {
                assert!(!b.starts_with(a.as_str()) && !a.starts_with(b.as_str()));
            }
        }
    }

    #[test]
    fn a_stand_in_answers_at_once_and_stale_replies_are_dropped() {
        let target = IRect::new(10, 10, 50, 30);
        let mut hints = Hints::with_collector(HintCollector::fixed(vec![target]));
        let first = hints.request(1, 2, IRect::new(0, 0, 100, 100));
        let second = hints.request(1, 2, IRect::new(0, 0, 100, 100));
        assert_ne!(first, second);
        let reply = hints.reply().expect("the newer reply");
        assert_eq!(reply.generation, second);
        assert_eq!(reply.targets, vec![target]);
        assert!(hints.reply().is_none());
        assert_eq!(hints.pending, None);
    }
}

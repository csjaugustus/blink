//! The settings window opened from the menu bar.
//!
//! It is a view of the configuration file and nothing more: it reads the file
//! when it shows, and each change goes through [`crate::config::settings`],
//! which edits that one key in the file in place. The file watcher picks the
//! write up and reloads it like a hand edit, so there is no second copy of the
//! settings to keep in step, and the file stays fine to edit by hand or have
//! an agent edit while the window is open (it re-reads whenever it comes to
//! the front).
//!
//! This runs from `AppKit` target-action callbacks on the main thread, inside
//! `sendEvent`, not from a Bevy system: nothing in the ECS needs to know the
//! window exists.

use std::cell::{OnceCell, RefCell};
use std::path::{Path, PathBuf};

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSAutoresizingMaskOptions, NSBackingStoreType, NSBezelStyle, NSButton, NSColor,
    NSColorSpace, NSColorWell, NSControl, NSControlStateValueOff, NSControlStateValueOn, NSEvent,
    NSEventModifierFlags, NSFont, NSLineBreakMode, NSPopUpButton, NSResponder, NSScrollView,
    NSSwitch, NSTabView, NSTabViewItem, NSTextAlignment, NSTextField, NSView, NSWindow,
    NSWindowDelegate, NSWindowStyleMask,
};
use objc2_core_foundation::{CGFloat, CGPoint, CGRect, CGSize};
use objc2_foundation::{NSNotification, NSObject, NSObjectProtocol, NSString};
use toml_edit::DocumentMut;
use tracing::{info, warn};

use crate::config::settings::{self, Input, Kind, SETTINGS, Section, Setting, Shown};

const WINDOW_WIDTH: CGFloat = 600.0;
const WINDOW_HEIGHT: CGFloat = 560.0;
const FOOTER_HEIGHT: CGFloat = 52.0;
const LABEL_X: CGFloat = 16.0;
const LABEL_WIDTH: CGFloat = 210.0;
const CONTROL_X: CGFloat = LABEL_X + LABEL_WIDTH + 14.0;
const CONTROL_WIDTH: CGFloat = 290.0;
/// The control column, out to the scroller.
const HELP_WIDTH: CGFloat = WINDOW_WIDTH - 60.0 - CONTROL_X - 24.0;

thread_local! {
    /// The one settings window, made the first time it is asked for and kept
    /// (hidden) when closed.
    static PANEL: OnceCell<Retained<SettingsController>> = const { OnceCell::new() };
}

/// Shows the settings window for the configuration file at `path`, bringing
/// blink to the front so it takes the keyboard.
pub fn show_settings(mtm: MainThreadMarker, path: &Path) {
    PANEL.with(|panel| {
        let controller = panel.get_or_init(|| SettingsController::new(mtm, path.to_path_buf()));
        controller.refresh();
        let window = controller.window();
        if !window.isVisible() {
            window.center();
        }
        window.makeKeyAndOrderFront(None);
    });
    activate(mtm);
}

/// blink is an accessory app with no Dock icon; a window of its own only
/// takes key presses once the app is active.
fn activate(mtm: MainThreadMarker) {
    let app = NSApplication::sharedApplication(mtm);
    // `activate` is macOS 14+; older systems only have the deprecated form.
    if app.respondsToSelector(sel!(activate)) {
        app.activate();
    } else {
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
    }
}

#[derive(Debug)]
struct ControllerIvars {
    path: PathBuf,
    window: OnceCell<Retained<SettingsWindow>>,
    /// Each control, with the index into [`SETTINGS`] it edits.
    controls: RefCell<Vec<(usize, Retained<NSControl>)>>,
    status: OnceCell<Retained<NSTextField>>,
}

define_class!(
    /// Owns the window and is the target of every control in it.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "BlinkSettingsController"]
    #[ivars = ControllerIvars]
    #[derive(Debug)]
    struct SettingsController;

    impl SettingsController {
        #[unsafe(method(changed:))]
        fn changed(&self, sender: &NSControl) {
            let Some(setting) = usize::try_from(sender.tag())
                .ok()
                .and_then(|index| SETTINGS.get(index))
            else {
                return;
            };
            match read_control(setting, sender) {
                Ok(input) => self.write(setting, &input),
                Err(message) => self.fail(&message),
            }
        }

        #[unsafe(method(openConfig:))]
        fn open_config(&self, _sender: &AnyObject) {
            open_in_editor(&self.ivars().path);
        }
    }

    unsafe impl NSObjectProtocol for SettingsController {}

    unsafe impl NSWindowDelegate for SettingsController {
        /// The file may have changed while the window was behind something
        /// else (an editor, an agent): show what it says now.
        #[unsafe(method(windowDidBecomeKey:))]
        fn window_did_become_key(&self, _notification: &NSNotification) {
            self.refresh();
        }
    }
);

impl SettingsController {
    fn new(mtm: MainThreadMarker, path: PathBuf) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ControllerIvars {
            path,
            window: OnceCell::new(),
            controls: RefCell::new(Vec::new()),
            status: OnceCell::new(),
        });
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        this.build(mtm);
        this
    }

    fn window(&self) -> &SettingsWindow {
        self.ivars()
            .window
            .get()
            .expect("the window is built with the controller")
    }

    fn build(&self, mtm: MainThreadMarker) {
        let frame = CGRect::new(CGPoint::ZERO, CGSize::new(WINDOW_WIDTH, WINDOW_HEIGHT));
        let window = SettingsWindow::new(mtm, frame);
        window.setTitle(&NSString::from_str("blink Settings"));
        window.setDelegate(Some(ProtocolObject::from_ref(self)));

        let content = NSView::initWithFrame(NSView::alloc(mtm), frame);
        let tabs = NSTabView::initWithFrame(
            NSTabView::alloc(mtm),
            CGRect::new(
                CGPoint::new(12.0, FOOTER_HEIGHT),
                CGSize::new(WINDOW_WIDTH - 24.0, WINDOW_HEIGHT - FOOTER_HEIGHT - 12.0),
            ),
        );
        for section in Section::ALL {
            let item = NSTabViewItem::new();
            item.setLabel(&NSString::from_str(section.title()));
            item.setView(Some(&self.build_section(mtm, section)));
            tabs.addTabViewItem(&item);
        }
        content.addSubview(&tabs);

        let open = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("Open Config File…"),
                Some(self),
                Some(sel!(openConfig:)),
                mtm,
            )
        };
        open.setBezelStyle(NSBezelStyle::Push);
        open.setFrame(CGRect::new(
            CGPoint::new(14.0, 12.0),
            CGSize::new(150.0, 28.0),
        ));
        open.setToolTip(Some(&NSString::from_str(
            &self.ivars().path.display().to_string(),
        )));
        content.addSubview(&open);

        let status = NSTextField::wrappingLabelWithString(&NSString::from_str(""), mtm);
        status.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        status.setFrame(CGRect::new(
            CGPoint::new(176.0, 8.0),
            CGSize::new(WINDOW_WIDTH - 176.0 - 16.0, 34.0),
        ));
        content.addSubview(&status);
        _ = self.ivars().status.set(status);
        self.say_where();

        window.setContentView(Some(&content));
        _ = self.ivars().window.set(window);
    }

    /// One tab: a scrolling column of rows, a label on the left and its
    /// control on the right, with any help text underneath.
    fn build_section(&self, mtm: MainThreadMarker, section: Section) -> Retained<NSView> {
        // Each row with its help text, sized first so the document's height
        // is known before anything is placed.
        let rows = SETTINGS
            .iter()
            .enumerate()
            .filter(|(_, setting)| setting.section == section)
            .map(|(index, setting)| {
                let help = (!setting.help.is_empty()).then(|| help_label(mtm, setting.help));
                let height = help.as_ref().map_or(ROW_HEIGHT, |help| {
                    ROW_HEIGHT + help.frame().size.height + 2.0
                });
                (index, setting, help, height)
            })
            .collect::<Vec<_>>();
        let height = rows.iter().map(|row| row.3).sum::<CGFloat>() + 24.0;
        let width = WINDOW_WIDTH - 60.0;

        let document = FlippedView::new(mtm, CGSize::new(width, height));
        let mut y = 12.0;
        for (index, setting, help, row_height) in rows {
            let label = NSTextField::labelWithString(&NSString::from_str(setting.label), mtm);
            label.setAlignment(NSTextAlignment::Right);
            label.setFrame(CGRect::new(
                CGPoint::new(LABEL_X, y + 3.0),
                CGSize::new(LABEL_WIDTH, 18.0),
            ));
            document.addSubview(&label);

            let control = make_control(mtm, setting, y);
            unsafe {
                control.setTarget(Some(self));
                control.setAction(Some(sel!(changed:)));
            }
            control.setTag(isize::try_from(index).unwrap_or(isize::MAX));
            document.addSubview(&control);
            self.ivars().controls.borrow_mut().push((index, control));

            if let Some(help) = help {
                help.setFrameOrigin(CGPoint::new(CONTROL_X, y + ROW_HEIGHT - 6.0));
                document.addSubview(&help);
            }
            y += row_height;
        }

        let scroll = NSScrollView::initWithFrame(
            NSScrollView::alloc(mtm),
            CGRect::new(CGPoint::ZERO, CGSize::new(width, height)),
        );
        scroll.setHasVerticalScroller(true);
        scroll.setAutohidesScrollers(true);
        scroll.setDrawsBackground(false);
        scroll.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        scroll.setDocumentView(Some(&document));
        Retained::into_super(scroll)
    }

    /// Sets every control to what the file says now.
    fn refresh(&self) {
        let doc = match read_document(&self.ivars().path) {
            Ok(doc) => doc,
            Err(message) => {
                self.fail(&message);
                return;
            }
        };
        for (index, control) in self.ivars().controls.borrow().iter() {
            show_value(
                &SETTINGS[*index],
                control,
                &settings::shown(&doc, &SETTINGS[*index]),
            );
        }
    }

    /// Writes one setting to the file, or says why not and puts the control
    /// back to what the file holds.
    fn write(&self, setting: &Setting, input: &Input) {
        let path = writable_path(&self.ivars().path);
        let result = std::fs::read_to_string(&path)
            .map_err(|err| format!("unable to read {}: {err}", path.display()))
            .and_then(|source| {
                let updated = settings::apply(&source, setting.path, input)?;
                if updated == source {
                    return Ok(false);
                }
                settings::validate(&updated)?;
                crate::util::write_atomic(&path, &updated)
                    .map_err(|err| format!("unable to write {}: {err}", path.display()))?;
                Ok(true)
            });
        match result {
            Ok(written) => {
                if written {
                    info!(
                        key = setting.path.join("."),
                        "settings panel changed the configuration"
                    );
                }
                self.say_where();
                // Shows the value as written (e.g. a colour in capitals).
                self.refresh();
            }
            Err(message) => {
                self.refresh();
                self.fail(&message);
            }
        }
    }

    fn say_where(&self) {
        if let Some(status) = self.ivars().status.get() {
            status.setTextColor(Some(&NSColor::secondaryLabelColor()));
            status.setStringValue(&NSString::from_str(&format!(
                "Changes are saved to {} and apply at once. The file can still be edited by hand.",
                tilde(&self.ivars().path)
            )));
        }
    }

    fn fail(&self, message: &str) {
        warn!(message, "settings panel");
        if let Some(status) = self.ivars().status.get() {
            status.setTextColor(Some(&NSColor::systemRedColor()));
            status.setStringValue(&NSString::from_str(message));
        }
    }
}

/// A row without help text.
const ROW_HEIGHT: CGFloat = 34.0;

/// The small grey explanation under a control, wrapped to the control column
/// and already sized to fit.
fn help_label(mtm: MainThreadMarker, text: &str) -> Retained<NSTextField> {
    let help = NSTextField::wrappingLabelWithString(&NSString::from_str(text), mtm);
    help.setFont(Some(&NSFont::systemFontOfSize(11.0)));
    help.setTextColor(Some(&NSColor::secondaryLabelColor()));
    help.setPreferredMaxLayoutWidth(HELP_WIDTH);
    let fitting = help.fittingSize();
    help.setFrameSize(CGSize::new(HELP_WIDTH, fitting.height));
    help
}

/// The control for one setting, placed on the row at `y`.
fn make_control(mtm: MainThreadMarker, setting: &Setting, y: CGFloat) -> Retained<NSControl> {
    let frame = |width: CGFloat, height: CGFloat, dy: CGFloat| {
        CGRect::new(CGPoint::new(CONTROL_X, y + dy), CGSize::new(width, height))
    };
    match setting.kind {
        Kind::Toggle { .. } => {
            let switch = NSSwitch::initWithFrame(NSSwitch::alloc(mtm), frame(40.0, 22.0, 1.0));
            Retained::into_super(switch)
        }
        Kind::Choice { options, .. } => {
            let popup = NSPopUpButton::initWithFrame_pullsDown(
                NSPopUpButton::alloc(mtm),
                frame(160.0, 25.0, 0.0),
                false,
            );
            for (label, _) in options {
                popup.addItemWithTitle(&NSString::from_str(label));
            }
            Retained::into_super(Retained::into_super(popup))
        }
        Kind::Color { .. } => {
            let well = NSColorWell::initWithFrame(NSColorWell::alloc(mtm), frame(44.0, 24.0, 0.0));
            // Only once a colour is picked, not for every step of a drag in
            // the colour panel: each action is a write to the file.
            well.setContinuous(false);
            Retained::into_super(well)
        }
        Kind::Integer { .. }
        | Kind::Number { .. }
        | Kind::Numbers { .. }
        | Kind::Modifiers
        | Kind::Shortcut => {
            let width = match setting.kind {
                Kind::Integer { .. } | Kind::Number { .. } => 90.0,
                _ => CONTROL_WIDTH,
            };
            let field = NSTextField::textFieldWithString(&NSString::from_str(""), mtm);
            field.setFrame(frame(width, 22.0, 1.0));
            field.setPlaceholderString(Some(&NSString::from_str(setting.placeholder)));
            field.setUsesSingleLineMode(true);
            field.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
            // Commit when the field loses focus too, not only on Return.
            if let Some(cell) = field.cell() {
                cell.setSendsActionOnEndEditing(true);
            }
            Retained::into_super(field)
        }
    }
}

/// What a control holds now, as an [`Input`] for its setting.
fn read_control(setting: &Setting, control: &NSControl) -> Result<Input, String> {
    match setting.kind {
        Kind::Toggle { .. } => {
            let switch = control
                .downcast_ref::<NSSwitch>()
                .ok_or("expected a switch")?;
            Ok(Input::Bool(switch.state() == NSControlStateValueOn))
        }
        Kind::Choice { .. } => {
            let popup = control
                .downcast_ref::<NSPopUpButton>()
                .ok_or("expected a pop-up button")?;
            let index = usize::try_from(popup.indexOfSelectedItem()).map_err(|_| "no choice")?;
            settings::choice_input(setting, index).ok_or_else(|| "no such choice".to_string())
        }
        Kind::Color { .. } => {
            let well = control
                .downcast_ref::<NSColorWell>()
                .ok_or("expected a colour well")?;
            let color = well
                .color()
                .colorUsingColorSpace(&NSColorSpace::sRGBColorSpace())
                .ok_or("the colour has no RGB value")?;
            Ok(Input::Text(settings::hex_color(
                color.redComponent(),
                color.greenComponent(),
                color.blueComponent(),
            )))
        }
        Kind::Integer { .. }
        | Kind::Number { .. }
        | Kind::Numbers { .. }
        | Kind::Modifiers
        | Kind::Shortcut => {
            let text = control.stringValue().to_string();
            let input = settings::parse_text(setting, &text)?;
            if let Input::Chords(chords) = &input {
                settings::check_chords(setting.label, chords, &settings::keymap())?;
            }
            Ok(input)
        }
    }
}

fn show_value(setting: &Setting, control: &NSControl, shown: &Shown) {
    match (setting.kind, shown) {
        (Kind::Toggle { .. }, Shown::Bool(on)) => {
            if let Some(switch) = control.downcast_ref::<NSSwitch>() {
                switch.setState(if *on {
                    NSControlStateValueOn
                } else {
                    NSControlStateValueOff
                });
            }
        }
        (Kind::Choice { .. }, Shown::Index(index)) => {
            if let Some(popup) = control.downcast_ref::<NSPopUpButton>() {
                popup.selectItemAtIndex(isize::try_from(*index).unwrap_or(0));
            }
        }
        (Kind::Color { .. }, Shown::Text(hex)) => {
            if let Some(well) = control.downcast_ref::<NSColorWell>() {
                let (red, green, blue) = settings::color_components(hex);
                well.setColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    red, green, blue, 1.0,
                ));
            }
        }
        (_, Shown::Text(text)) => {
            // Leave a field being typed in alone: a refresh from the window
            // coming to the front must not eat what is half typed.
            let editing = control
                .downcast_ref::<NSTextField>()
                .and_then(|field| field.currentEditor())
                .is_some();
            if !editing {
                control.setStringValue(&NSString::from_str(text));
            }
        }
        _ => {}
    }
}

fn read_document(path: &Path) -> Result<DocumentMut, String> {
    std::fs::read_to_string(path)
        .map_err(|err| format!("unable to read {}: {err}", path.display()))?
        .parse()
        .map_err(|err| format!("{} does not parse: {err}", path.display()))
}

/// Where to write: through a symlink (dotfiles often link the config in) to
/// the file itself, so an atomic replace does not swap the link for a copy.
fn writable_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// `path` with the home directory written as `~`.
fn tilde(path: &Path) -> String {
    if let Some(home) = std::env::var_os("HOME")
        && let Ok(rest) = path.strip_prefix(&home)
    {
        return format!("~/{}", rest.display());
    }
    path.display().to_string()
}

/// Opens the file in the default text editor: `.toml` often has no app of
/// its own.
pub fn open_in_editor(path: &Path) {
    if let Err(error) = std::process::Command::new("/usr/bin/open")
        .arg("-t")
        .arg(path)
        .spawn()
    {
        warn!(%error, path = %path.display(), "unable to open the configuration file");
    }
}

define_class!(
    /// A view laid out top-down, so rows can be placed from the top of a
    /// scroll view's document.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "BlinkSettingsFlippedView"]
    struct FlippedView;

    impl FlippedView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }
    }
);

impl FlippedView {
    fn new(mtm: MainThreadMarker, size: CGSize) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), initWithFrame: CGRect::new(CGPoint::ZERO, size)] }
    }
}

define_class!(
    /// The settings window. blink has no main menu, which is what normally
    /// turns ⌘C, ⌘V and friends into actions, so the window does it itself.
    #[unsafe(super(NSWindow, NSResponder))]
    #[thread_kind = MainThreadOnly]
    #[name = "BlinkSettingsWindow"]
    #[derive(Debug)]
    struct SettingsWindow;

    impl SettingsWindow {
        #[unsafe(method(performKeyEquivalent:))]
        fn perform_key_equivalent(&self, event: &NSEvent) -> bool {
            let handled = self.edit_shortcut(event);
            handled || unsafe { msg_send![super(self), performKeyEquivalent: event] }
        }
    }
);

impl SettingsWindow {
    fn new(mtm: MainThreadMarker, frame: CGRect) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        let this: Retained<Self> = unsafe {
            msg_send![
                super(this),
                initWithContentRect: frame,
                styleMask: NSWindowStyleMask::Titled
                    | NSWindowStyleMask::Closable
                    | NSWindowStyleMask::Miniaturizable,
                backing: NSBackingStoreType::Buffered,
                defer: false
            ]
        };
        // Closing hides it; the controller keeps it for next time.
        unsafe { this.setReleasedWhenClosed(false) };
        this
    }

    /// Handles the standard editing and window shortcuts, saying whether the
    /// key press was one of them.
    fn edit_shortcut(&self, event: &NSEvent) -> bool {
        let flags = event.modifierFlags() & NSEventModifierFlags::DeviceIndependentFlagsMask;
        let shift = flags.contains(NSEventModifierFlags::Shift);
        if !flags.contains(NSEventModifierFlags::Command)
            || flags.intersects(NSEventModifierFlags::Control | NSEventModifierFlags::Option)
        {
            return false;
        }
        let Some(key) = event.charactersIgnoringModifiers() else {
            return false;
        };
        let action: Sel = match (key.to_string().to_lowercase().as_str(), shift) {
            ("w", false) => {
                self.performClose(None);
                return true;
            }
            ("x", false) => sel!(cut:),
            ("c", false) => sel!(copy:),
            ("v", false) => sel!(paste:),
            ("a", false) => sel!(selectAll:),
            ("z", false) => sel!(undo:),
            ("z", true) => sel!(redo:),
            _ => return false,
        };
        let app = NSApplication::sharedApplication(self.mtm());
        unsafe { app.sendAction_to_from(action, None, Some(self)) }
    }
}

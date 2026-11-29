use bevy::{ecs::component::Component, math::IRect};
use core::ptr::NonNull;
use objc2_core_foundation::{CFRetained, CFString, CFUUID};
use objc2_core_graphics::CGDirectDisplayID;
use stdext::function_name;
use tracing::{Level, instrument};

use super::skylight::{CGDisplayCreateUUIDFromDisplayID, CGDisplayGetDisplayIDFromUUID};
use crate::{
    config::Config,
    ecs::DockPosition,
    errors::{Error, Result},
};

/// `Display` represents a physical monitor and manages its associated workspaces and window panes.
/// Each display has a unique ID, bounds, and a collection of `LayoutStrip`s for different spaces.
#[derive(Component, Debug)]
pub struct Display {
    /// The unique identifier for this display provided by Core Graphics.
    id: CGDirectDisplayID,
    /// The physical bounds (origin and size) of the display.
    bounds: IRect,
    /// The height of the menubar on this display (from the system).
    menubar_height: i32,
    /// Optional config override for the menubar height.
    menubar_height_override: Option<i32>,
    notch_height: i32,
    /// Width reserved at the right (`true`) or left edge for the active
    /// strip's pinned window, kept in sync by the layout.
    pin_inset: Option<i32>,
    /// The Mac's own screen, rather than an external monitor.
    builtin: bool,
    /// A stable identity for the screen, kept across reboots and replugging.
    uuid: String,
    /// The screen's name as macOS shows it, e.g. "Built-in Retina Display".
    name: String,
}

/// Which screen a workspace is on, as column choices are kept by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Screen {
    pub uuid: String,
    pub builtin: bool,
}

impl Display {
    /// Creates a new `Display` instance.
    ///
    /// # Arguments
    ///
    /// * `id` - The `CGDirectDisplayID` of the display.
    /// * `spaces` - A vector of space IDs associated with this display.
    /// * `bounds` - The `CGRect` representing the bounds of the display.
    /// * `menubar_height` - The height of the menubar on this display.
    ///
    /// # Returns
    ///
    /// A new `Display` instance.
    pub fn new(id: CGDirectDisplayID, bounds: IRect, menubar_height: i32) -> Self {
        Self {
            id,
            bounds,
            menubar_height,
            menubar_height_override: None,
            notch_height: 0,
            pin_inset: None,
            builtin: false,
            uuid: id.to_string(),
            name: String::new(),
        }
    }

    /// Gives the display its stable identity and name.
    #[must_use]
    pub fn with_identity(mut self, uuid: String, name: String) -> Self {
        self.uuid = uuid;
        self.name = name;
        self
    }

    /// The screen's name as macOS shows it, or a generic one.
    pub fn name(&self) -> &str {
        if !self.name.is_empty() {
            &self.name
        } else if self.builtin {
            "Built-in Display"
        } else {
            "External Display"
        }
    }

    /// Which screen this is, as column choices are kept by.
    pub fn screen(&self) -> Screen {
        Screen {
            uuid: self.uuid.clone(),
            builtin: self.builtin,
        }
    }

    /// Whether this is the Mac's own screen, rather than an external monitor.
    pub fn builtin(&self) -> bool {
        self.builtin
    }

    /// Marks the display as the Mac's own screen (or not).
    #[must_use]
    pub fn with_builtin(mut self, builtin: bool) -> Self {
        self.builtin = builtin;
        self
    }

    /// Converts a `CGDirectDisplayID` to a `CFUUID` string.
    ///
    /// # Arguments
    ///
    /// * `id` - The `CGDirectDisplayID` to convert.
    ///
    /// # Returns
    ///
    /// `Ok(CFRetained<CFString>)` with the UUID string if successful, otherwise `Err(Error)`.
    pub fn uuid_from_id(id: CGDirectDisplayID) -> Result<CFRetained<CFString>> {
        unsafe {
            let uuid = NonNull::new(CGDisplayCreateUUIDFromDisplayID(id))
                .map(|ptr| CFRetained::from_raw(ptr))
                .ok_or(Error::InvalidInput(format!(
                    "{}: can not create uuid from {id}.",
                    function_name!()
                )))?;
            CFUUID::new_string(None, Some(&uuid)).ok_or(Error::InvalidInput(format!(
                "{}: can not create string from {uuid:?}.",
                function_name!()
            )))
        }
    }

    /// Converts a `CFUUID` string to a `CGDirectDisplayID`.
    ///
    /// # Arguments
    ///
    /// * `uuid` - The `CFRetained<CFString>` representing the UUID.
    ///
    /// # Returns
    ///
    /// `Ok(u32)` with the `CGDirectDisplayID` if successful, otherwise `Err(Error)`.
    pub fn id_from_uuid(uuid: &CFRetained<CFString>) -> Result<u32> {
        unsafe {
            let id = CFUUID::from_string(None, Some(uuid)).ok_or(Error::NotFound(format!(
                "{}: can not convert from {uuid}.",
                function_name!()
            )))?;
            Ok(CGDisplayGetDisplayIDFromUUID(&id))
        }
    }

    /// Returns the `CGDirectDisplayID` of the display.
    ///
    /// # Returns
    ///
    /// The `CGDirectDisplayID` of the display.
    pub fn id(&self) -> CGDirectDisplayID {
        self.id
    }

    pub fn locate_dock(&self, visible_frame: &IRect) -> DockPosition {
        if self.bounds.min.x < visible_frame.min.x {
            DockPosition::Left(visible_frame.min.x - self.bounds.min.x)
        } else if visible_frame.width() < self.bounds.width() {
            DockPosition::Right(self.bounds.max.x - visible_frame.max.x)
        } else if visible_frame.height() < self.bounds.height() - self.menubar_height() {
            DockPosition::Bottom(
                self.bounds.height() - visible_frame.height() - self.menubar_height(),
            )
        } else {
            DockPosition::Hidden
        }
    }

    /// The whole display, menu bar included.
    pub fn frame(&self) -> IRect {
        self.bounds
    }

    pub fn bounds(&self) -> IRect {
        let mut bounds = self.bounds;
        bounds.min.y += self.menubar_height();
        bounds
    }

    pub fn width(&self) -> i32 {
        self.bounds().width()
    }

    pub fn menubar_height(&self) -> i32 {
        self.menubar_height_override
            .unwrap_or(self.menubar_height)
            .max(self.notch_height)
    }

    pub fn set_menubar_height_override(&mut self, height: Option<i32>) {
        self.menubar_height_override = height;
    }

    pub fn set_notch_height(&mut self, height: i32) {
        self.notch_height = height;
    }

    pub fn pin_inset(&self) -> Option<i32> {
        self.pin_inset
    }

    pub fn set_pin_inset(&mut self, inset: Option<i32>) {
        self.pin_inset = inset;
    }

    /// The viewport the strip's columns scroll in: [`Self::edge_bounds`] less
    /// the slice reserved for a pinned window.
    #[instrument(level = Level::TRACE, skip_all, ret)]
    pub fn actual_display_bounds(&self, dock: Option<&DockPosition>, config: &Config) -> IRect {
        let mut viewport = self.edge_bounds(dock, config);
        viewport.min.x += self.pin_inset.unwrap_or(0);
        viewport
    }

    /// The display bounds less the menubar, configured padding and Dock.
    pub fn edge_bounds(&self, dock: Option<&DockPosition>, config: &Config) -> IRect {
        let (pad_top, pad_right, pad_bottom, pad_left) = config.edge_padding();
        let mut viewport = self.bounds();
        viewport.min.x += pad_left;
        viewport.min.y += pad_top;
        viewport.max.x -= pad_right;
        viewport.max.y -= pad_bottom;

        match dock {
            Some(DockPosition::Bottom(size)) => viewport.max.y -= size,
            Some(DockPosition::Left(size)) => {
                viewport.min.x += size;
            }
            Some(DockPosition::Right(size)) => viewport.max.x -= size,
            _ => (),
        }
        viewport
    }
}

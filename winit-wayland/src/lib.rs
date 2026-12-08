//! # Winit's Wayland backend.
//!
//! **Note:** Windows don't appear on Wayland until you draw/present to them.
//!
//! By default, Winit loads system libraries using `dlopen`. This can be
//! disabled by disabling the `"wayland-dlopen"` cargo feature.
//!
//! ## Client-side decorations
//!
//! Winit provides client-side decorations by default, but the behaviour can
//! be controlled with the following feature flags:
//!
//! * `wayland-csd-adwaita` (default).
//! * `wayland-csd-adwaita-crossfont`.
//! * `wayland-csd-adwaita-notitle`.
//! * `wayland-csd-adwaita-notitlebar`.

#![allow(clippy::mutable_key_type)]
#![warn(clippy::exhaustive_enums)]

use std::ffi::c_void;
use std::hash::BuildHasher;
use std::ptr::NonNull;

use dpi::{LogicalSize, PhysicalSize};
use sctk::reexports::client::Proxy;
use sctk::reexports::client::backend::ObjectId;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::shm::slot::{Buffer, CreateBufferError, SlotPool};
use wayland_client::protocol::wl_shm::Format;
use winit_core::data_transfer::DataTransferId;
use winit_core::error::{NotSupportedError, RequestError};
use winit_core::event_loop::ActiveEventLoop as CoreActiveEventLoop;
use winit_core::monitor::MonitorHandleProvider;
use winit_core::window::{
    ActivationToken, PlatformWindowAttributes, Window as CoreWindow, WindowAnchor, WindowId,
};

macro_rules! os_error {
    ($error:expr) => {{ winit_core::error::OsError::new(line!(), file!(), $error) }};
}

mod data_transfer;
mod dialog;
mod event_loop;
mod output;
mod overlay;
mod popup;
mod seat;
mod state;
mod types;
mod window;

pub use self::data_transfer::{DataOffer, DragSource, MimeData, MimeType};
pub use self::event_loop::{ActiveEventLoop, EventLoop};
pub use self::overlay::Overlay;
pub use self::popup::Popup;
pub use self::window::Window;
use crate::dialog::Dialog;

/// Additional methods on [`ActiveEventLoop`] that are specific to Wayland.
pub trait ActiveEventLoopExtWayland {
    /// True if the [`ActiveEventLoop`] uses Wayland.
    fn is_wayland(&self) -> bool;
}

impl ActiveEventLoopExtWayland for dyn CoreActiveEventLoop + '_ {
    #[inline]
    fn is_wayland(&self) -> bool {
        self.cast_ref::<ActiveEventLoop>().is_some()
    }
}

/// Additional methods on [`EventLoop`] that are specific to Wayland.
pub trait EventLoopExtWayland {
    /// True if the [`EventLoop`] uses Wayland.
    fn is_wayland(&self) -> bool;
}

/// Additional methods when building event loop that are specific to Wayland.
pub trait EventLoopBuilderExtWayland {
    /// Force using Wayland.
    fn with_wayland(&mut self) -> &mut Self;

    /// Whether to allow the event loop to be created off of the main thread.
    ///
    /// By default, the window is only allowed to be created on the main
    /// thread, to make platform compatibility easier.
    fn with_any_thread(&mut self, any_thread: bool) -> &mut Self;

    /// Whether to connect to the compositor again when the connection to it is lost, such as
    /// when it crashed and a new instance took over its socket.
    ///
    /// Every window and surface belongs to the lost connection. The application receives
    /// [`destroy_surfaces`], where it drops its windows and everything it made for them, and
    /// [`can_create_surfaces`] once connected again, where it creates them anew. Without this,
    /// or when the compositor doesn't come back, the event loop exits with an error.
    ///
    /// [`destroy_surfaces`]: winit_core::application::ApplicationHandler::destroy_surfaces
    /// [`can_create_surfaces`]: winit_core::application::ApplicationHandler::can_create_surfaces
    fn with_reconnect(&mut self, reconnect: bool) -> &mut Self;
}

/// Additional methods on [`MonitorHandle`] that are specific to Wayland.
///
/// [`MonitorHandle`]: winit_core::monitor::MonitorHandle
pub trait MonitorHandleExtWayland {
    /// The size of the output in logical pixels, as the compositor lays it out, which
    /// accounts for fractional scaling where [`MonitorHandleProvider::scale_factor`] can't.
    fn logical_size(&self) -> Option<LogicalSize<u32>>;
}

impl MonitorHandleExtWayland for dyn MonitorHandleProvider + '_ {
    fn logical_size(&self) -> Option<LogicalSize<u32>> {
        self.cast_ref::<output::MonitorHandle>()?.logical_size()
    }
}

/// Additional methods on [`Window`] that are specific to Wayland.
///
/// [`Window`]: crate::window::Window
pub trait WindowExtWayland {
    /// Returns `xdg_toplevel` of the window or [`None`] if the window is X11 window.
    fn xdg_toplevel(&self) -> Option<NonNull<c_void>>;

    /// Activates the window with an activation token from another client, such as a
    /// notification server or a launcher.
    fn activate(&self, token: ActivationToken) -> Result<(), RequestError>;

    /// Whether the compositor tiled the window against any of its edges, as told by the
    /// `xdg_toplevel` tiled states.
    fn is_tiled(&self) -> bool;
}

impl WindowExtWayland for dyn CoreWindow + '_ {
    #[inline]
    fn xdg_toplevel(&self) -> Option<NonNull<c_void>> {
        if let Some(window) = self.cast_ref::<Window>() {
            return window.xdg_toplevel();
        }
        self.cast_ref::<Dialog>()?.xdg_toplevel()
    }

    fn activate(&self, token: ActivationToken) -> Result<(), RequestError> {
        self.cast_ref::<Window>()
            .ok_or_else(|| NotSupportedError::new("not a Wayland window"))?
            .activate(token)
    }

    fn is_tiled(&self) -> bool {
        if let Some(window) = self.cast_ref::<Window>() {
            return window.is_tiled();
        }
        self.cast_ref::<Dialog>().is_some_and(Dialog::is_tiled)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApplicationName {
    pub(crate) general: String,
    pub(crate) instance: String,
}

/// Window attributes methods specific to Wayland.
#[derive(Debug, Default, Clone)]
pub struct WindowAttributesWayland {
    pub(crate) name: Option<ApplicationName>,
    pub(crate) activation_token: Option<ActivationToken>,
    pub(crate) prefer_csd: bool,
    pub(crate) tag: Option<String>,
    pub(crate) overlay: Option<OverlayPlacement>,
}

/// Where an overlay window sits on its output, set with
/// [`WindowAttributesWayland::with_overlay`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlayPlacement {
    /// The edge or corner of the output the overlay keeps to; [`WindowAnchor::Center`] centers
    /// it.
    pub anchor: WindowAnchor,
    /// The distance from the edges it keeps to, in logical pixels.
    pub margin: u32,
}

impl WindowAttributesWayland {
    /// Build window with the given name.
    ///
    /// The `general` name sets an application ID, which should match the `.desktop`
    /// file distributed with your program. The `instance` is a `no-op`.
    ///
    /// For details about application ID conventions, see the
    /// [Desktop Entry Spec](https://specifications.freedesktop.org/desktop-entry-spec/desktop-entry-spec-latest.html#desktop-file-id)
    #[inline]
    pub fn with_name(mut self, general: impl Into<String>, instance: impl Into<String>) -> Self {
        self.name = Some(ApplicationName { general: general.into(), instance: instance.into() });
        self
    }

    /// Sets an activation token to use when creating the window.
    ///
    /// The activation token allows the compositor to grant focus to the new window,
    /// overriding focus-stealing prevention. Obtain a token via
    /// [`Window::request_activation_token`].
    #[inline]
    pub fn with_activation_token(mut self, token: ActivationToken) -> Self {
        self.activation_token = Some(token);
        self
    }

    /// Builds the window with a given preference for client-side decorations.
    ///
    /// When set to `true`, the window will tell the compositor that it prefers
    /// client-side decorations, even if server-side decorations are available.
    /// When set to `false` (the default), the window will indicate a preference
    /// for server-side decorations.
    #[inline]
    pub fn with_prefer_csd(mut self, prefer_csd: bool) -> Self {
        self.prefer_csd = prefer_csd;
        self
    }

    /// Tags the window through `xdg_toplevel_tag_v1`, where the compositor has it, before the
    /// window first reaches the compositor.
    ///
    /// The tag tells the window apart from the app's other windows and stays the same for the
    /// same window across launches, so the compositor can recognize a window it saw before, for
    /// example to put it back where it was.
    #[inline]
    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        self.tag = Some(tag.into());
        self
    }

    /// Shows the window on the overlay layer of `wlr-layer-shell` instead of as an
    /// `xdg_toplevel`: above every other window, full-screen ones included, never taking
    /// keyboard focus, and with an empty input region, so the pointer reaches what is below.
    ///
    /// The window keeps the size it is created with and sits at `placement` on the compositor's
    /// chosen output. Creating it fails when the compositor offers no `zwlr_layer_shell_v1`,
    /// which some compositors offer only to clients they trust.
    #[inline]
    pub fn with_overlay(mut self, placement: OverlayPlacement) -> Self {
        self.overlay = Some(placement);
        self
    }
}

impl PlatformWindowAttributes for WindowAttributesWayland {
    fn box_clone(&self) -> Box<dyn PlatformWindowAttributes> {
        Box::from(self.clone())
    }
}

/// Get the WindowId out of the surface.
#[inline]
fn make_wid(surface: &WlSurface) -> WindowId {
    WindowId::from_raw(surface.id().as_ptr() as usize)
}

/// Create a `DataTransferId` for the given data device and serial.
///
/// It's currently unclear if this will result in the same ID when transferring to the same
/// application.
#[inline]
fn make_data_transfer_id(data_device_id: ObjectId, serial: u32) -> DataTransferId {
    const BUILD_HASHER: foldhash::fast::FixedState = foldhash::fast::FixedState::with_seed(0);

    DataTransferId::from_raw(BUILD_HASHER.hash_one((data_device_id, serial)) as i64)
}

/// The default routine does floor, but we need round on Wayland.
fn logical_to_physical_rounded(size: LogicalSize<u32>, scale_factor: f64) -> PhysicalSize<u32> {
    let width = size.width as f64 * scale_factor;
    let height = size.height as f64 * scale_factor;
    (width.round(), height.round()).into()
}

/// Converts an image buffer to a Wayland buffer (`wl_buffer`)
fn image_to_buffer(
    width: i32,
    height: i32,
    data: &[u8],
    format: Format,
    pool: &mut SlotPool,
) -> Result<Buffer, CreateBufferError> {
    let (buffer, canvas) = pool.create_buffer(width, height, 4 * width, format)?;

    let data_chunks = data.as_chunks::<4>();
    let canvas_chunks = canvas.as_chunks_mut::<4>();
    for (canvas_chunk, rgba) in canvas_chunks.0.iter_mut().zip(data_chunks.0.iter()) {
        // Alpha in buffer is premultiplied.
        let alpha = rgba[3] as f32 / 255.;
        let r = (rgba[0] as f32 * alpha) as u32;
        let g = (rgba[1] as f32 * alpha) as u32;
        let b = (rgba[2] as f32 * alpha) as u32;
        let color = ((rgba[3] as u32) << 24) + (r << 16) + (g << 8) + b;
        *canvas_chunk = color.to_le_bytes();
    }

    Ok(buffer)
}

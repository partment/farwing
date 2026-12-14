//! macOS desktop backends. Reuse the portable winit/wgpu and CPU codec paths.
pub(crate) mod capture;
pub(crate) mod cursor_shape;
pub(crate) mod device_profile;
pub(crate) mod display;
pub(crate) mod display_hdr;
pub(crate) mod drag_drop;
pub(crate) mod encoder;
pub(crate) mod input;
pub(crate) mod loopback;
pub(crate) mod notifications;
pub(crate) mod permissions;
pub(crate) mod power_request;
pub(crate) mod privacy;
mod stream;
pub(crate) mod system_power;
pub(crate) mod terminal;
#[cfg(test)]
mod tests;
pub(crate) mod videotoolbox;
pub(crate) mod virtual_display;
#[path = "../linux/wol.rs"]
pub(crate) mod wol;

#[path = "../linux/audio_thread.rs"]
pub(crate) mod audio_thread;
#[path = "../linux/deadline.rs"]
pub(crate) mod deadline;
#[path = "../linux/decoder/mod.rs"]
pub(crate) mod decoder;
#[path = "../linux/file_locations.rs"]
pub(crate) mod file_locations;
#[path = "../linux/gamepad.rs"]
pub(crate) mod gamepad;
#[path = "../linux/graphics.rs"]
pub(crate) mod graphics;
#[path = "../linux/host_service.rs"]
pub(crate) mod host_service;
#[path = "../linux/software_encoder.rs"]
mod software_encoder;
#[path = "../linux/surface.rs"]
pub(crate) mod surface;
#[path = "../linux/transfer.rs"]
pub(crate) mod transfer;
#[path = "../linux/video_layer.rs"]
mod video_layer;
#[path = "../linux/virtual_audio.rs"]
pub(crate) mod virtual_audio;

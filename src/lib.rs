pub mod app;
pub mod clipboard;
pub mod cli;
pub mod corpus;
pub mod geometry;
pub mod image;
pub mod config;
mod niri;
mod niri_appearance;
pub mod stitch;
#[macro_use]
mod trace;

pub mod wayland {
    pub mod screencopy;
    pub mod selection;
    #[cfg(any(test, not(feature = "window-ipc-capture")))]
    pub(crate) mod window_capture;
}

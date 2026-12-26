//! The host agent as a library.

mod bottleneck;
pub mod clipboard;
mod codec;
pub mod console;
mod cursor;
#[cfg(target_os = "linux")]
pub mod display_mode;
mod files;
pub mod footprint;
mod input;
#[cfg(target_os = "linux")]
pub mod linux;
pub mod logging;
mod media;
pub mod options;
pub mod panics;
mod platform;
pub mod sas;
mod scale;
pub mod serve;
pub mod service;
#[cfg(target_os = "linux")]
mod session_helper;
mod sound_share;
pub mod split;
mod stream_log;
mod tunnel;
pub mod update;
mod uploads;
pub mod wake;

/// For test hosts: game audio becomes a beep every second and the browser mic plays into a level
/// meter (`ws_audio::synthetic`).
#[cfg(not(windows))]
pub fn use_synthetic_audio() {
    platform::use_synthetic_audio();
}

pub use platform::audio_devices;

/// The web client this host was built with, as (path, contents).
pub mod web {
    include!(concat!(env!("OUT_DIR"), "/web_files.rs"));
}

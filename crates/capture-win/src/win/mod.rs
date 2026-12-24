//! Windows implementation: WASAPI capture, process and session enumeration, OS services.

mod clock;
mod com;
mod devices;
mod platform;
mod power;
mod process;
pub mod render;
mod sessions;
mod source;

pub use platform::WindowsAudioPlatform;
pub use process::process_start_time_ms;

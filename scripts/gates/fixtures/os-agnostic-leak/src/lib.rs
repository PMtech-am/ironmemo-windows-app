// positive control for check-os-agnostic.mjs: must be rejected
use windows::Win32::Media::Audio::IAudioClient;
pub fn f(_c: &IAudioClient) {}

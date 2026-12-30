//! Implementations of the frozen traits in `crate` (owned by the audio-pipeline leaf after the freeze).
//!
//! Constructors are listed in `docs/06.5-contract-freeze.md` §3.

pub mod engine;
pub mod export;
pub mod ironmemo;
pub mod mixdown;
pub mod oggopus;
pub mod opus;
pub mod outbox;
pub mod resample;
pub mod segment;
pub mod synthetic;
pub mod uploader;
pub mod util;
pub mod vad;

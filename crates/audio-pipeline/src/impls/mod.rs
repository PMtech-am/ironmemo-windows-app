//! Implementations of the frozen traits in `crate` (owned by the audio-pipeline leaf after the freeze).
//!
//! Present at the freeze: [`opus`] (Opus encoder/decoder on `unsafe-libopus`) and [`vad`] (speech map on
//! `earshot`). The engine (`Recorder`), Ogg segment writer, SQLite outbox, resampler, uploaders and local
//! export are added here by the implementation leaf; their constructors are listed in
//! `docs/06.5-contract-freeze.md`.

pub mod opus;
pub mod vad;

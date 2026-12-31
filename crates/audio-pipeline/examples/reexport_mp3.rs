//! D156 re-export tool: open a copy of the outbox, find a recording by a title substring, print the listening-mix
//! plan (D156: microphone / system speech level and seconds, balance gain in dB) and run the MP3 export through
//! [`audio_pipeline::impls::export::export_recording`]. The plan line matches Mac's `mp3_export` output so a
//! sample-for-sample paired review of Windows and Mac is possible from one command.

use std::path::PathBuf;

use audio_pipeline::impls::export::{export_recording, mp3_listening_mix_plan};
use audio_pipeline::impls::outbox::SqliteOutbox;
use audio_pipeline::ipc::ExportFormat;
use audio_pipeline::{Outbox, OUTPUT_CHANNELS, PIPELINE_SAMPLE_RATE};

fn format_speech(speech: Option<(f64, f64)>) -> String {
    speech.map_or_else(|| "none".to_string(), |(level, secs)| format!("{level:.2} LUFS over {secs:.1} s"))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 {
        eprintln!("usage: reexport_mp3 <outbox.sqlite3> <title substring> <out dir>");
        std::process::exit(2);
    }
    let outbox_path = PathBuf::from(&args[1]);
    let needle = args[2].to_lowercase();
    let out_dir = PathBuf::from(&args[3]);
    std::fs::create_dir_all(&out_dir)?;

    let outbox = SqliteOutbox::open(&outbox_path)?;
    let recordings = outbox.list_recordings()?;
    let found = recordings
        .iter()
        .find(|r| r.title.to_lowercase().contains(&needle))
        .ok_or_else(|| format!("no recording whose title contains {:?}", needle))?;
    eprintln!(
        "Recording: id={} title={:?} duration_ms={} segments={}",
        found.id, found.title, found.duration_ms, found.segment_count
    );

    // D156 plan: speech level of each side + balance gain. Matches Mac's `mp3_export` log line one-to-one so paired
    // measurements of Windows and Mac read the same.
    let plan = mp3_listening_mix_plan(PIPELINE_SAMPLE_RATE, OUTPUT_CHANNELS, |handler| {
        audio_pipeline::impls::export::decode_recording_with(&outbox, &found.id, handler)?;
        Ok(())
    })?;
    eprintln!(
        "D156 plan: microphone {}, system {}; microphone balance {:+.2} dB; mix loudness {}",
        format_speech(plan.mic_speech),
        format_speech(plan.sys_speech),
        plan.mic_gain_db,
        plan.loudness.map_or_else(|| "none".to_string(), |l| format!("{l:.2} LUFS")),
    );

    let result = export_recording(&outbox, &found.id, ExportFormat::Mp3, &out_dir)?;
    println!("{}", result.path);
    eprintln!("bytes={} format={:?}", result.bytes, result.format);
    Ok(())
}

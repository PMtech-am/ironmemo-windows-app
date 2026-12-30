//! D155 re-export tool: open a copy of the outbox, find a recording by a title substring, and run the MP3 export
//! through [`audio_pipeline::impls::export::export_recording`]. Prints the output path and size so a measurement
//! tool (ffprobe + the loudness filter) can verify the integrated LUFS and the true peak match the Rev 5 contract.

use std::path::PathBuf;

use audio_pipeline::impls::export::export_recording;
use audio_pipeline::impls::outbox::SqliteOutbox;
use audio_pipeline::ipc::ExportFormat;
use audio_pipeline::Outbox;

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
    eprintln!("Recording: id={} title={:?} duration_ms={} segments={}", found.id, found.title, found.duration_ms, found.segment_count);

    let result = export_recording(&outbox, &found.id, ExportFormat::Mp3, &out_dir)?;
    println!("{}", result.path);
    eprintln!("bytes={} format={:?}", result.bytes, result.format);
    Ok(())
}

//! Recording engine behaviour on the scripted platform (unpaced and gated: deterministic, faster than
//! real time).

mod common;

use std::time::Duration;

use audio_pipeline::impls::engine::Engine;
use audio_pipeline::impls::export::decode_recording;
use audio_pipeline::impls::oggopus::{self, OpusHead, OpusTags};
use audio_pipeline::impls::outbox::SqliteOutbox;
use audio_pipeline::impls::segment::{tags, SegmentWriter};
use audio_pipeline::impls::synthetic::{Signal, SourceScript, SyntheticPlatform, SYNTHETIC_MIC_ID};
use audio_pipeline::impls::util::samples_to_ms;
use audio_pipeline::ipc::Phase;
use audio_pipeline::{
    AppEvent, NewRecording, OpusEncoder, Outbox, PipelineError, Recorder, RecordingState, SegmentMeta, SourceKind, SourceSpec, WarningCode,
};
use common::*;

fn secs(s: f32) -> Duration {
    Duration::from_secs_f32(s)
}

#[test]
fn engine_records_stereo_segments() {
    // 64 kbit/s: at the 48 kbit/s default, Opus joint stereo itself leaks about -15 dB between L and R,
    // which would hide a routing mistake of the pipeline; at 64 kbit/s the codec keeps them > 40 dB apart.
    let mut rig = Rig::with_config(default_platform(), "stereo", |c| c.opus_bitrate = 64_000);
    let info = rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    assert_eq!(info.state, RecordingState::Recording);
    assert_eq!(rig.engine.status().phase, Phase::Recording);
    assert!(rig.platform.keep_awake_active());
    rig.run_to(secs(25.0));
    let done = rig.engine.stop().expect("stop");
    assert_eq!(done.id, info.id);
    assert_eq!(done.state, RecordingState::SavedLocal);
    assert_eq!(done.duration_ms, 25_000);
    assert_eq!(done.segment_count, 3);
    assert!(!rig.platform.keep_awake_active(), "keep-awake released after stop");
    assert_eq!(rig.engine.status().phase, Phase::Idle);

    let outbox = rig.outbox();
    let segs = outbox.segments(&info.id).expect("segments");
    let starts: Vec<u64> = segs.iter().map(|s| s.start_sample).collect();
    let durations: Vec<u64> = segs.iter().map(|s| s.duration_samples).collect();
    assert_eq!(starts, vec![0, 480_000, 960_000]);
    assert_eq!(durations, vec![480_000, 480_000, 240_000]);
    let mut total_bytes = 0;
    for (i, seg) in segs.iter().enumerate() {
        assert!(seg.sealed && seg.sha256_hex.is_some());
        assert_eq!((seg.mic_sample_rate, seg.remote_sample_rate, seg.output_sample_rate, seg.channels), (16_000, 48_000, 48_000, 2));
        let data = std::fs::read(&seg.path).expect("segment file");
        assert_eq!(data.len() as u64, seg.bytes);
        total_bytes += seg.bytes;
        let scan = oggopus::scan(&data);
        assert!(scan.stop_reason.is_none() && scan.has_eos(), "segment {i} is a complete stream");
        let head = OpusHead::parse(&scan.packets[0]).expect("OpusHead");
        assert_eq!(head.channels, 2);
        assert_eq!(head.input_sample_rate, 48_000);
        assert_eq!(head.pre_skip, if i == 0 { 312 } else { 3_840 }, "pre-skip of segment {i}");
        let t = OpusTags::parse(&scan.packets[1]).expect("OpusTags");
        assert!(t.vendor.starts_with("IronMemo Recorder ") && t.vendor.ends_with(" / unsafe-libopus 1.3.1"), "{}", t.vendor);
        assert_eq!(t.get(tags::RECORDING_ID), Some(info.id.as_str()));
        assert_eq!(t.get(tags::SEGMENT_INDEX), Some(i.to_string().as_str()));
        assert_eq!(t.get(tags::START_SAMPLE), Some(seg.start_sample.to_string().as_str()));
        assert_eq!(t.get(tags::MIC_RATE), Some("16000"));
        assert_eq!(t.get(tags::REMOTE_RATE), Some("48000"));
        assert_eq!(t.get(tags::CHANNELS), Some("L:mic,R:remote"));
    }
    assert_eq!(done.bytes, total_bytes);

    let pcm = decode_recording(&outbox, &info.id).expect("decode");
    assert_eq!(pcm.len(), 25 * 48_000 * 2);
    let (l, r) = (channel(&pcm, 0), channel(&pcm, 1));
    for at in [2.0f32, 12.0, 22.0] {
        let lw = window(&l, at, at + 1.0);
        let rw = window(&r, at, at + 1.0);
        let (l440, l1k, r1k, r440) =
            (tone(lw, 440.0, 48_000.0), tone(lw, 1_000.0, 48_000.0), tone(rw, 1_000.0, 48_000.0), tone(rw, 440.0, 48_000.0));
        assert!(l440 > 0.3 && r1k > 0.3, "tones at {at} s: L 440 = {l440}, R 1000 = {r1k}");
        assert!(l1k < 0.02 && r440 < 0.02, "crosstalk at {at} s: L 1000 = {l1k}, R 440 = {r440}");
    }
    // levels and status events were delivered
    assert!(rig.events.count(|e| matches!(e, AppEvent::Levels(_))) > 300);
    assert!(rig.events.count(|e| matches!(e, AppEvent::RecordingsChanged)) >= 2);
}

/// Level of the 440 Hz microphone tone in the recording (left channel, 3-7 s) when the microphone delivers one channel
/// per entry of `gains`, scaled by it (an empty list: a mono microphone).
fn microphone_tone_level(gains: Vec<f32>, prefix: &str) -> f32 {
    let channels = gains.len().max(1) as u16;
    let mic = SourceScript::new(sine(440.0), 48_000, channels).channel_gains(gains);
    let builder = SyntheticPlatform::builder().unpaced().gated().microphone(mic).app(SourceScript::new(sine(1_000.0), 48_000, 2));
    let mut rig = Rig::with_config(builder, prefix, |c| c.opus_bitrate = 64_000);
    let id = record_for(&mut rig, secs(8.0));
    let pcm = decode_recording(&rig.outbox(), &id).expect("decode");
    tone(window(&channel(&pcm, 0), 3.0, 7.0), 440.0, 48_000.0)
}

#[test]
fn engine_records_a_microphone_array_with_an_inverted_or_empty_channel_at_full_level() {
    // D52: averaging all channels cancelled an array whose second microphone is wired in opposite phase, and halved a
    // mono microphone exposed as stereo with one empty channel.
    let mono = microphone_tone_level(Vec::new(), "mic-mono");
    assert!(mono > 0.3, "mono reference level {mono}");
    let cases = [
        (vec![1.0, -1.0], "inverted pair"),
        (vec![0.0, 1.0], "empty left channel"),
        (vec![1.0, 1.0], "identical pair"),
        (vec![1.0, -1.0, 1.0, -1.0], "four channels, two inverted"),
    ];
    for (gains, case) in cases {
        let level = microphone_tone_level(gains, "mic-array");
        assert!((level / mono - 1.0).abs() < 0.1, "{case}: level {level} vs mono {mono}");
    }
}

#[test]
fn engine_pause_excludes_time() {
    let mic = Signal::Sequence(vec![(secs(3.0), sine(440.0)), (secs(5.0), sine(880.0)), (secs(1.0), sine(440.0))]);
    let builder = SyntheticPlatform::builder().unpaced().gated().microphone(SourceScript::new(mic, 16_000, 1)).app(SourceScript::new(
        sine(1_000.0),
        48_000,
        2,
    ));
    let mut rig = Rig::new(builder, "pause");
    let info = rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    rig.run_to(secs(3.0));
    rig.pause();
    assert_eq!(rig.engine.status().phase, Phase::Paused);
    assert_eq!(rig.outbox().get_recording(&info.id).expect("row").expect("exists").state, RecordingState::Paused);
    rig.run_to(secs(8.0));
    assert!(rig.engine.status().elapsed_ms <= 3_000, "the timer does not run while paused");
    rig.resume();
    rig.run_to(secs(11.0));
    let done = rig.engine.stop().expect("stop");
    assert_eq!(done.duration_ms, 6_000);
    let pcm = decode_recording(&rig.outbox(), &info.id).expect("decode");
    assert_eq!(pcm.len(), 6 * 48_000 * 2);
    let l = channel(&pcm, 0);
    for at in [0.5f32, 2.0, 3.5, 5.0] {
        let w = window(&l, at, at + 0.5);
        assert!(tone(w, 440.0, 48_000.0) > 0.3, "440 Hz at {at} s");
        assert!(tone(w, 880.0, 48_000.0) < 0.02, "paused part (880 Hz) left out at {at} s");
    }
}

#[test]
fn engine_bookmark_positions_exclude_pauses() {
    let mut rig = Rig::new(default_platform(), "bookmarks");
    let info = rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    rig.run_to(secs(2.0));
    let a = rig.engine.add_bookmark(Some("first".into())).expect("bookmark");
    rig.run_to(secs(3.0));
    rig.pause();
    rig.run_to(secs(4.0));
    rig.resume();
    rig.run_to(secs(5.0));
    let b = rig.engine.add_bookmark(None).expect("bookmark");
    rig.run_to(secs(7.0));
    let c = rig.engine.add_bookmark(Some("  ".into())).expect("bookmark");
    assert_eq!(rig.engine.status().bookmark_count, 3);
    rig.run_to(secs(8.0));
    let done = rig.engine.stop().expect("stop");
    assert_eq!((a.at_ms, b.at_ms, c.at_ms), (2_000, 4_000, 6_000));
    assert_eq!(a.label.as_deref(), Some("first"));
    assert_eq!(c.label, None, "blank labels are dropped");
    assert_eq!(done.duration_ms, 7_000);
    let stored: Vec<u64> = done.bookmarks.iter().map(|b| b.at_ms).collect();
    assert_eq!(stored, vec![2_000, 4_000, 6_000]);
    assert_eq!(rig.outbox().get_recording(&info.id).expect("row").expect("exists").bookmarks.len(), 3);
}

#[test]
fn engine_silence_watchdog_fires_after_20s() {
    let speech = Signal::Speech { clip: speech_clip(), gain: 1.0 };
    let builder = SyntheticPlatform::builder().unpaced().gated().microphone(SourceScript::new(speech, 16_000, 1)).app(SourceScript::new(
        Signal::Silence,
        48_000,
        2,
    ));
    let mut rig = Rig::new(builder, "silence");
    rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    rig.run_to(secs(19.0));
    assert!(rig.events.raised(WarningCode::SilenceFromSource).is_empty(), "not before 20 s");
    rig.run_to(secs(25.0));
    // The analysis thread consumes the mixed frames asynchronously (bounded queue), so it may lag behind
    // the mixer's elapsed time; the audio position of the warning (`at_ms`) is what is checked.
    let seen = wait_until(Duration::from_secs(30), || !rig.events.raised(WarningCode::SilenceFromSource).is_empty());
    assert!(seen, "the watchdog fired");
    let raised = rig.events.raised(WarningCode::SilenceFromSource);
    assert_eq!(raised.len(), 1, "raised once");
    assert!((20_000..=20_200).contains(&raised[0].at_ms), "raised at {} ms", raised[0].at_ms);
    assert!(rig.engine.status().warnings.iter().any(|w| w.code == WarningCode::SilenceFromSource));
    let done = rig.engine.stop().expect("stop");
    assert!(done.speech_ms.unwrap_or(0) > 5_000, "speech map built: {:?}", done.speech_ms);
    assert!(rig.events.raised(WarningCode::MicrophoneSilent).is_empty());

    // Control: the same speech with sound from the source never raises it.
    let builder = SyntheticPlatform::builder()
        .unpaced()
        .gated()
        .microphone(SourceScript::new(Signal::Speech { clip: speech_clip(), gain: 1.0 }, 16_000, 1))
        .app(SourceScript::new(Signal::Noise { amplitude: 0.05, seed: 3 }, 48_000, 2));
    let mut control = Rig::new(builder, "silence-control");
    control.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    control.run_to(secs(25.0));
    control.engine.stop().expect("stop");
    assert!(control.events.raised(WarningCode::SilenceFromSource).is_empty());
}

/// The remote speech, `delay` later at `gain`, plus room noise: what the microphone hears.
fn heard(delay: Duration, gain: f32) -> Signal {
    Signal::Mix(vec![
        Signal::Delayed { delay, gain, signal: Box::new(Signal::Speech { clip: speech_clip(), gain: 1.0 }) },
        Signal::Noise { amplitude: 0.01, seed: 7 },
    ])
}

#[test]
fn engine_warns_when_the_microphone_hears_the_speakers() {
    // D60: speakers without a headset - the microphone carries the remote voice 120 ms late at -10 dB.
    let builder = SyntheticPlatform::builder()
        .unpaced()
        .gated()
        .microphone(SourceScript::new(heard(Duration::from_millis(120), 0.3), 48_000, 1))
        .app(SourceScript::new(Signal::Speech { clip: speech_clip(), gain: 1.0 }, 48_000, 2));
    let mut rig = Rig::new(builder, "echo");
    rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    rig.run_to(secs(15.0));
    let seen = wait_until(Duration::from_secs(30), || !rig.events.raised(WarningCode::SpeakerEcho).is_empty());
    assert!(seen, "the echo warning was raised");
    let raised = rig.events.raised(WarningCode::SpeakerEcho);
    assert_eq!(raised.len(), 1, "raised once");
    assert!((6_500..=11_000).contains(&raised[0].at_ms), "raised at {} ms", raised[0].at_ms);
    assert!(rig.engine.status().warnings.iter().any(|w| w.code == WarningCode::SpeakerEcho));
    rig.engine.stop().expect("stop");

    // Control: the other side and the microphone carry the speech 3 s apart (two independent voices).
    let builder = SyntheticPlatform::builder()
        .unpaced()
        .gated()
        .microphone(SourceScript::new(heard(secs(3.0), 1.0), 48_000, 1))
        .app(SourceScript::new(Signal::Speech { clip: speech_clip(), gain: 1.0 }, 48_000, 2));
    let mut control = Rig::new(builder, "echo-control");
    control.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    control.run_to(secs(20.0));
    control.engine.stop().expect("stop");
    assert!(control.events.raised(WarningCode::SpeakerEcho).is_empty());
}

#[test]
fn engine_target_exit_raises_warning_and_keeps_mic() {
    let builder = SyntheticPlatform::builder()
        .unpaced()
        .gated()
        .microphone(SourceScript::new(sine(440.0), 16_000, 1))
        .app(SourceScript::new(sine(1_000.0), 48_000, 2).exit_at(secs(4.0)));
    let mut rig = Rig::new(builder, "exit");
    let info = rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    rig.run_to(secs(8.0));
    let raised = rig.events.raised(WarningCode::SourceExited);
    assert_eq!(raised.len(), 1);
    assert!((4_000..=5_100).contains(&raised[0].at_ms), "raised at {} ms", raised[0].at_ms);
    assert_eq!(rig.engine.status().phase, Phase::Recording, "still recording");
    let done = rig.engine.stop().expect("stop");
    assert_eq!(done.duration_ms, 8_000);
    let pcm = decode_recording(&rig.outbox(), &info.id).expect("decode");
    let (l, r) = (channel(&pcm, 0), channel(&pcm, 1));
    assert!(tone(window(&r, 1.0, 3.0), 1_000.0, 48_000.0) > 0.3);
    assert!(tone(window(&r, 4.5, 7.5), 1_000.0, 48_000.0) < 0.01, "the exited app is silent");
    assert!(tone(window(&l, 5.0, 7.5), 440.0, 48_000.0) > 0.3, "the microphone keeps recording");
}

#[test]
fn engine_device_loss_reopens_with_discontinuity() {
    let builder = SyntheticPlatform::builder()
        .unpaced()
        .gated()
        .microphone(SourceScript::new(sine(440.0), 16_000, 1).device_lost_at(secs(3.0), Duration::from_millis(200)))
        .app(SourceScript::new(sine(1_000.0), 48_000, 2));
    let mut rig = Rig::new(builder, "device-loss");
    let info = rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    rig.run_to(secs(6.0));
    let mic_opens: Vec<_> = rig.platform.opens().into_iter().filter(|s| s.kind() == SourceKind::Microphone).collect();
    assert_eq!(mic_opens.len(), 2, "reopened once");
    assert_eq!(mic_opens[0], mic_opens[1], "with the same spec");
    assert_eq!(rig.events.raised(WarningCode::DeviceChanged).len(), 1);
    let done = rig.engine.stop().expect("stop");
    assert_eq!(done.duration_ms, 6_000);
    let pcm = decode_recording(&rig.outbox(), &info.id).expect("decode");
    let (l, r) = (channel(&pcm, 0), channel(&pcm, 1));
    assert!(tone(window(&l, 1.0, 2.9), 440.0, 48_000.0) > 0.3);
    assert!(tone(window(&l, 3.03, 3.17), 440.0, 48_000.0) < 0.02, "the 200 ms gap is silence, not shifted audio");
    assert!(tone(window(&l, 3.4, 5.9), 440.0, 48_000.0) > 0.3, "the reopened microphone lines up again");
    assert!(tone(window(&r, 2.5, 3.5), 1_000.0, 48_000.0) > 0.3, "the other channel is untouched");
}

#[test]
fn engine_lost_microphone_is_retried_until_it_returns() {
    // Lost at 2 s and not back before 5 s: longer than the quick reopen (about 3 s), so the engine keeps
    // retrying instead of giving the microphone up for the rest of the recording.
    let builder = SyntheticPlatform::builder()
        .unpaced()
        .gated()
        .microphone(
            SourceScript::new(sine(440.0), 16_000, 1).device_lost_at(secs(2.0), secs(3.0)).unavailable_between(secs(2.0), secs(5.0)),
        )
        .app(SourceScript::new(sine(1_000.0), 48_000, 2));
    let mut rig = Rig::new(builder, "mic-retry");
    let info = rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    rig.run_to(secs(4.0));
    let lost = rig.events.raised(WarningCode::MicrophoneLost);
    assert_eq!(lost.len(), 1, "one outage, one warning");
    assert!((1_900..=2_100).contains(&lost[0].at_ms), "raised at {} ms", lost[0].at_ms);
    assert!(rig.engine.status().warnings.iter().any(|w| w.code == WarningCode::MicrophoneLost), "active while gone");
    assert_eq!(rig.engine.status().phase, Phase::Recording, "the remote side keeps the recording going");
    rig.run_to(secs(6.0));
    assert!(wait_until(Duration::from_secs(10), || rig.platform.running_sources() == 2), "the microphone came back");
    rig.run_to(secs(9.0));
    let status = rig.engine.status();
    assert!(!status.warnings.iter().any(|w| w.code == WarningCode::MicrophoneLost), "cleared when it is back: {:?}", status.warnings);
    assert_eq!(rig.events.raised(WarningCode::MicrophoneLost).len(), 1);
    assert_eq!(rig.events.raised(WarningCode::DeviceChanged).len(), 1, "the return is reported once");
    let done = rig.engine.stop().expect("stop");
    assert_eq!(done.duration_ms, 9_000);
    let pcm = decode_recording(&rig.outbox(), &info.id).expect("decode");
    let (l, r) = (channel(&pcm, 0), channel(&pcm, 1));
    assert!(tone(window(&l, 0.5, 1.9), 440.0, 48_000.0) > 0.3, "before the loss");
    assert!(tone(window(&l, 2.1, 4.9), 440.0, 48_000.0) < 0.02, "the outage is silence");
    assert!(tone(window(&l, 7.0, 8.9), 440.0, 48_000.0) > 0.3, "recorded again after the return");
    assert!(tone(window(&r, 0.5, 8.9), 1_000.0, 48_000.0) > 0.3, "the remote side never stopped");
}

#[test]
fn engine_names_exclusive_mode_when_another_app_takes_the_microphone() {
    // D58: a device taken exclusively during the recording showed only "the microphone disappeared" (with the
    // privacy help); now the exclusive-mode hint comes once per outage and goes when the device is back.
    let builder = SyntheticPlatform::builder()
        .unpaced()
        .gated()
        .microphone(SourceScript::new(sine(440.0), 16_000, 1).exclusive_between(secs(2.0), secs(5.0)))
        .app(SourceScript::new(sine(1_000.0), 48_000, 2));
    let mut rig = Rig::new(builder, "mic-exclusive");
    rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    rig.run_to(secs(4.0));
    let exclusive = rig.events.raised(WarningCode::ExclusiveMode);
    assert_eq!(exclusive.len(), 1, "named once per outage");
    assert!((1_900..=2_100).contains(&exclusive[0].at_ms), "raised at {} ms", exclusive[0].at_ms);
    assert!(rig.engine.status().warnings.iter().any(|w| w.code == WarningCode::ExclusiveMode), "active while held");
    rig.run_to(secs(6.0));
    assert!(wait_until(Duration::from_secs(10), || rig.platform.running_sources() == 2), "the microphone came back");
    rig.run_to(secs(9.0));
    let status = rig.engine.status();
    assert!(!status.warnings.iter().any(|w| w.code == WarningCode::ExclusiveMode), "cleared when it is back: {:?}", status.warnings);
    assert_eq!(rig.events.raised(WarningCode::ExclusiveMode).len(), 1);
    rig.engine.stop().expect("stop");
}

#[test]
fn engine_keeps_an_application_while_the_audio_service_restarts() {
    // D61: an audio-service restart (some antivirus products restart it when their microphone protection starts)
    // gave the application up after the quick reopen and told the person it had closed. Now the capture is retried
    // while the failures come from the audio side and comes back by itself.
    let builder = SyntheticPlatform::builder()
        .unpaced()
        .gated()
        .microphone(SourceScript::new(sine(440.0), 16_000, 1))
        .app(SourceScript::new(sine(1_000.0), 48_000, 2).service_down_between(secs(2.0), secs(7.0)));
    let mut rig = Rig::new(builder, "app-service-restart");
    let info = rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    rig.run_to(secs(6.0));
    // 2 opens at the start, 7 in the quick reopen, then the slow retries.
    assert!(wait_until(Duration::from_secs(15), || rig.platform.opens().len() >= 10), "the application is still being retried");
    assert!(rig.events.raised(WarningCode::SourceExited).is_empty(), "no 'application closed' while its process runs");
    assert_eq!(rig.engine.status().phase, Phase::Recording);
    rig.run_to(secs(8.0));
    assert!(wait_until(Duration::from_secs(10), || rig.platform.running_sources() == 2), "the application came back");
    rig.run_to(secs(11.0));
    assert!(rig.events.raised(WarningCode::SourceExited).is_empty());
    assert_eq!(rig.events.raised(WarningCode::DeviceChanged).len(), 1, "the return is reported once");
    let done = rig.engine.stop().expect("stop");
    assert_eq!(done.duration_ms, 11_000);
    let pcm = decode_recording(&rig.outbox(), &info.id).expect("decode");
    let (l, r) = (channel(&pcm, 0), channel(&pcm, 1));
    assert!(tone(window(&r, 0.5, 1.9), 1_000.0, 48_000.0) > 0.3, "before the restart");
    assert!(tone(window(&r, 2.1, 6.9), 1_000.0, 48_000.0) < 0.02, "the outage is silence");
    assert!(tone(window(&r, 8.0, 10.9), 1_000.0, 48_000.0) > 0.3, "recorded again after the restart");
    assert!(tone(window(&l, 0.5, 10.9), 440.0, 48_000.0) > 0.3, "the microphone never stopped");

    // Control: the process is gone by the time the service is back - given up, "application closed" as before.
    let builder = SyntheticPlatform::builder().unpaced().gated().microphone(SourceScript::new(sine(440.0), 16_000, 1)).app(
        SourceScript::new(sine(1_000.0), 48_000, 2).service_down_between(secs(2.0), secs(30.0)).unavailable_between(secs(4.0), secs(60.0)),
    );
    let mut gone = Rig::new(builder, "app-service-restart-gone");
    gone.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    gone.run_to(secs(3.0));
    assert!(wait_until(Duration::from_secs(15), || gone.platform.opens().len() >= 10), "retried while the service is down");
    assert!(gone.events.raised(WarningCode::SourceExited).is_empty());
    gone.run_to(secs(6.0));
    assert!(
        wait_until(Duration::from_secs(15), || !gone.events.raised(WarningCode::SourceExited).is_empty()),
        "given up once the process is gone"
    );
    assert_eq!(gone.events.raised(WarningCode::SourceExited).len(), 1);
    gone.engine.stop().expect("stop");
}

#[test]
fn engine_returns_to_the_chosen_microphone_after_the_default_stood_in() {
    // D59: the chosen headset failed at 2 s and was back at 8 s; the recording stayed on the default microphone
    // until the end. Now it tries the headset again while the default keeps recording and moves back.
    let builder = SyntheticPlatform::builder()
        .unpaced()
        .gated()
        .microphone(SourceScript::new(sine(440.0), 16_000, 1).chosen_device_gone_between(secs(2.0), secs(8.0)))
        .app(SourceScript::new(sine(1_000.0), 48_000, 2));
    let mut rig = Rig::new(builder, "mic-return");
    let mut req = request(SyntheticPlatform::app_spec());
    req.microphone_id = Some("usb-headset".to_string());
    let info = rig.engine.start(&req).expect("start");
    rig.step_to(secs(30.0), secs(1.0));
    let mics: Vec<Option<String>> = rig
        .platform
        .opens()
        .into_iter()
        .filter_map(|s| match s {
            SourceSpec::Microphone { device_id, .. } => Some(device_id),
            _ => None,
        })
        .collect();
    // D77: the default microphone stands in opened by its id (the device checked is the device opened).
    let stand_in = mics.iter().position(|d| d.as_deref() == Some(SYNTHETIC_MIC_ID)).expect("the default microphone stood in");
    assert!(mics[stand_in..].iter().any(|d| d.as_deref() == Some("usb-headset")), "back on the headset: {mics:?}");
    assert!(rig.events.raised(WarningCode::DeviceChanged).len() >= 2, "both moves are reported");
    let done = rig.engine.stop().expect("stop");
    assert_eq!(done.duration_ms, 30_000);
    let pcm = decode_recording(&rig.outbox(), &info.id).expect("decode");
    let l = channel(&pcm, 0);
    assert!(tone(window(&l, 25.0, 29.0), 440.0, 48_000.0) > 0.3, "the microphone records after the return");
}

#[test]
fn engine_starts_without_a_microphone_and_adds_it_when_it_appears() {
    let builder = SyntheticPlatform::builder()
        .unpaced()
        .gated()
        .microphone(SourceScript::new(sine(440.0), 16_000, 1).unavailable_between(Duration::ZERO, secs(3.0)))
        .app(SourceScript::new(sine(1_000.0), 48_000, 2));
    let mut rig = Rig::new(builder, "no-mic-yet");
    let info = rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start without a microphone");
    let lost = rig.events.raised(WarningCode::MicrophoneLost);
    assert_eq!(lost.len(), 1);
    assert_eq!(lost[0].at_ms, 0);
    assert_eq!(rig.engine.status().phase, Phase::Recording);
    rig.run_to(secs(2.0));
    rig.run_to(secs(4.0));
    assert!(wait_until(Duration::from_secs(10), || rig.platform.running_sources() == 2), "the microphone joined");
    rig.run_to(secs(7.0));
    assert!(!rig.engine.status().warnings.iter().any(|w| w.code == WarningCode::MicrophoneLost), "cleared");
    let done = rig.engine.stop().expect("stop");
    assert_eq!(done.duration_ms, 7_000);
    let pcm = decode_recording(&rig.outbox(), &info.id).expect("decode");
    let (l, r) = (channel(&pcm, 0), channel(&pcm, 1));
    assert!(tone(window(&r, 0.5, 6.9), 1_000.0, 48_000.0) > 0.3, "the remote side from the start");
    assert!(tone(window(&l, 0.5, 1.9), 440.0, 48_000.0) < 0.02, "no microphone yet");
    assert!(tone(window(&l, 5.0, 6.9), 440.0, 48_000.0) > 0.3, "the microphone after it appeared");
}

#[test]
fn engine_records_the_remote_side_on_a_pc_without_a_microphone() {
    let builder = SyntheticPlatform::builder()
        .unpaced()
        .gated()
        .microphone(SourceScript::new(sine(440.0), 16_000, 1).open_error("no capture endpoint"))
        .app(SourceScript::new(sine(1_000.0), 48_000, 2));
    let mut rig = Rig::new(builder, "no-mic");
    let info = rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    assert_eq!(rig.events.raised(WarningCode::MicrophoneLost).len(), 1);
    rig.run_to(secs(6.0));
    let started = std::time::Instant::now();
    let done = rig.engine.stop().expect("stop");
    assert!(started.elapsed() < Duration::from_secs(3), "the waiting microphone thread stops at once");
    assert_eq!(done.duration_ms, 6_000);
    assert_eq!(done.state, RecordingState::SavedLocal);
    let pcm = decode_recording(&rig.outbox(), &info.id).expect("decode");
    assert!(tone(window(&channel(&pcm, 1), 0.5, 5.9), 1_000.0, 48_000.0) > 0.3);
    assert!(rms(window(&channel(&pcm, 0), 0.5, 5.9)) < 1e-3, "the microphone channel is silence");
}

#[test]
fn engine_stop_does_not_wait_for_a_hung_capture_driver() {
    let builder = SyntheticPlatform::builder()
        .unpaced()
        .gated()
        .microphone(SourceScript::new(sine(440.0), 16_000, 1).hang_on_stop(Duration::from_secs(30)))
        .app(SourceScript::new(sine(1_000.0), 48_000, 2));
    let mut rig = Rig::new(builder, "hung-stop");
    let info = rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    rig.run_to(secs(6.0));
    let started = std::time::Instant::now();
    let done = rig.engine.stop().expect("stop");
    assert!(started.elapsed() < Duration::from_secs(8), "stopped after {:?}", started.elapsed());
    assert_eq!(done.id, info.id);
    assert_eq!(done.state, RecordingState::SavedLocal);
    assert_eq!(done.duration_ms, 6_000);
    assert_eq!(rig.engine.status().phase, Phase::Idle);
}

#[test]
fn engine_low_disk_stops_cleanly() {
    let mib = 1024 * 1024;
    let builder =
        default_platform().free_disk_schedule(vec![(Duration::ZERO, 100 * 1024 * mib), (secs(4.0), 400 * mib), (secs(7.0), 50 * mib)]);
    let mut rig = Rig::new(builder, "low-disk");
    let info = rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    rig.step_to(secs(15.0), Duration::from_millis(500));
    assert!(wait_until(Duration::from_secs(10), || rig.engine.status().phase == Phase::Idle), "stopped by itself");
    let low = rig.events.raised(WarningCode::LowDisk);
    assert!(low.len() >= 2, "warned, then stopped: {low:?}");
    assert!((4_000..=5_100).contains(&low[0].at_ms), "low-disk warning at {} ms", low[0].at_ms);
    let done = rig.engine.stop().expect("outcome of the automatic stop");
    assert_eq!(done.id, info.id);
    assert_eq!(done.state, RecordingState::SavedLocal);
    assert!((7_000..=8_100).contains(&done.duration_ms), "stopped at {} ms", done.duration_ms);
    let segs = rig.outbox().segments(&info.id).expect("segments");
    assert!(segs.iter().all(|s| s.sealed), "segments sealed");
    assert_eq!(samples_to_ms(segs.iter().map(|s| s.duration_samples).sum::<u64>()), done.duration_ms);
    assert!(!rig.platform.keep_awake_active());
    assert!(matches!(rig.engine.stop(), Err(PipelineError::InvalidState(_))), "nothing left to stop");
}

#[test]
fn engine_duration_cap_stops() {
    let builder = SyntheticPlatform::builder()
        .unpaced()
        .microphone(SourceScript::new(Signal::Noise { amplitude: 0.01, seed: 1 }, 48_000, 1))
        .app(SourceScript::new(Signal::Noise { amplitude: 0.01, seed: 2 }, 48_000, 2));
    let mut rig = Rig::with_config(builder, "duration-cap", |c| c.max_duration_minutes = 6);
    let info = rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    assert!(wait_until(Duration::from_secs(120), || rig.engine.status().phase == Phase::Idle), "stopped at the cap");
    let soon = rig.events.raised(WarningCode::DurationLimitSoon);
    let reached = rig.events.raised(WarningCode::DurationLimitReached);
    assert_eq!(soon.len(), 1);
    assert_eq!(soon[0].at_ms, 60_000, "warned 300 s before the cap");
    assert_eq!(reached.len(), 1);
    assert_eq!(reached[0].at_ms, 360_000);
    let done = rig.engine.stop().expect("outcome");
    assert_eq!(done.id, info.id);
    assert_eq!(done.duration_ms, 360_000);
    assert_eq!(done.state, RecordingState::SavedLocal);
    assert_eq!(done.segment_count, 36);
}

#[test]
fn engine_switch_source_continues_timeline() {
    let builder = default_platform().system_output(SourceScript::new(sine(2_000.0), 44_100, 2));
    let mut rig = Rig::new(builder, "switch");
    let info = rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    rig.run_to(secs(4.0));
    let status = rig.engine.switch_source(&SyntheticPlatform::system_output_spec()).expect("switch");
    assert_eq!(status.source_kind, Some(SourceKind::SystemOutput));
    assert_eq!(status.recording_id.as_deref(), Some(info.id.as_str()));
    rig.run_to(secs(8.0));
    let done = rig.engine.stop().expect("stop");
    assert_eq!(done.id, info.id);
    assert_eq!(done.duration_ms, 8_000);
    assert_eq!(rig.outbox().list_recordings().expect("list").len(), 1, "one recording");
    let pcm = decode_recording(&rig.outbox(), &info.id).expect("decode");
    let (l, r) = (channel(&pcm, 0), channel(&pcm, 1));
    assert!(tone(window(&r, 1.0, 3.9), 1_000.0, 48_000.0) > 0.3, "application before the switch");
    assert!(tone(window(&r, 1.0, 3.9), 2_000.0, 48_000.0) < 0.02);
    assert!(tone(window(&r, 4.2, 7.9), 2_000.0, 48_000.0) > 0.3, "system output after the switch");
    assert!(tone(window(&r, 4.2, 7.9), 1_000.0, 48_000.0) < 0.02);
    assert!(tone(window(&l, 0.5, 7.5), 440.0, 48_000.0) > 0.3, "microphone continuous");
    let segs = rig.outbox().segments(&info.id).expect("segments");
    assert_eq!(segs[0].remote_sample_rate, 48_000);
}

#[test]
fn engine_requires_consent() {
    let mut rig = Rig::new(default_platform(), "consent");
    let mut req = request(SyntheticPlatform::app_spec());
    req.consent_confirmed = false;
    assert!(matches!(rig.engine.start(&req), Err(PipelineError::ConsentRequired)));
    assert!(rig.platform.opens().is_empty(), "no source opened");
    assert!(rig.outbox().list_recordings().expect("list").is_empty(), "no recording created");
    assert_eq!(rig.engine.status().phase, Phase::Idle);
    let mut mic_as_remote = request(audio_pipeline::SourceSpec::Microphone { device_id: None, label: "m".into() });
    mic_as_remote.consent_confirmed = true;
    assert!(matches!(rig.engine.start(&mic_as_remote), Err(PipelineError::InvalidArgument(_))));
    assert!(matches!(rig.engine.pause(), Err(PipelineError::InvalidState(_))));
}

#[test]
fn engine_opens_with_an_unreachable_recordings_folder_and_fails_only_at_start() {
    // A recordings folder on an unplugged drive or an offline share (D32): the engine still opens, so history,
    // uploads and export keep working, and only a start reports the storage error.
    let mut rig = Rig::with_config(default_platform(), "unreachable", |cfg| {
        let blocker = cfg.database_path.parent().expect("temp dir").join("not-a-folder");
        std::fs::write(&blocker, b"a file where the folder should be").expect("blocker file");
        cfg.recordings_dir = blocker.join("recordings");
    });
    assert!(rig.outbox().list_recordings().expect("history opens").is_empty());
    let result = rig.engine.start(&request(SyntheticPlatform::app_spec()));
    assert!(matches!(result, Err(PipelineError::Storage(_))), "{:?}", result.err());
    assert!(rig.platform.opens().is_empty(), "no source opened");
    assert!(rig.outbox().list_recordings().expect("list").is_empty(), "no recording created");
    assert_eq!(rig.engine.status().phase, Phase::Idle);
}

#[test]
fn engine_deletes_recordings_shorter_than_5s() {
    let mut rig = Rig::new(default_platform(), "short");
    let info = rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    let dir_entries = |rig: &Rig| std::fs::read_dir(rig.recordings_dir()).expect("dir").count();
    rig.run_to(secs(3.0));
    let done = rig.engine.stop().expect("stop");
    assert_eq!(done.id, info.id);
    assert_eq!(done.duration_ms, 3_000);
    assert!(done.last_error.as_deref().unwrap_or("").contains("shorter than 5 s"));
    assert!(rig.outbox().get_recording(&info.id).expect("query").is_none(), "row deleted");
    assert_eq!(dir_entries(&rig), 0, "segment files and folder removed");
    assert!(rig.events.count(|e| matches!(e, AppEvent::RecordingsChanged)) >= 2);
}

#[test]
fn recover_truncates_torn_page_and_marks_interrupted() {
    let dir = temp_dir("recover");
    let db = dir.path().join("outbox.sqlite3");
    let rec_dir = dir.path().join("recordings").join("2026-12-23_120000_deadbeef");
    let mut outbox = SqliteOutbox::open(&db).expect("outbox");
    let id = "deadbeef-0000-4000-8000-000000000001";
    outbox
        .create_recording(&NewRecording {
            id: id.into(),
            created_at_ms: 1_798_000_000_000,
            title: "Crashed call".into(),
            source_label: "Synthetic App".into(),
            source_kind: SourceKind::ProcessTree,
            dir: rec_dir.clone(),
            consent_confirmed: true,
            notice_copied: false,
        })
        .expect("recording");
    let meta = SegmentMeta {
        recording_id: id.into(),
        index: 0,
        path: rec_dir.join("seg-00000.opus"),
        start_sample: 0,
        duration_samples: 0,
        mic_sample_rate: 16_000,
        remote_sample_rate: 48_000,
        output_sample_rate: 48_000,
        channels: 2,
        bytes: 0,
        sha256_hex: None,
        sealed: false,
    };
    // 3 s of audio written as pages of 1 s, then a torn half page (the process died mid-write).
    let mut enc = audio_pipeline::impls::opus::LibopusEncoder::new(2, 48_000).expect("encoder");
    let mut writer = SegmentWriter::create(&meta, enc.pre_skip(), &[]).expect("segment");
    outbox.add_segment(&meta).expect("row");
    let mut packet = Vec::new();
    for i in 0..150u32 {
        let pcm: Vec<f32> = (0..960)
            .flat_map(|n| {
                let t = (i * 960 + n) as f32 / 48_000.0;
                let v = 0.4 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                [v, v]
            })
            .collect();
        enc.encode_frame(&pcm, &mut packet).expect("encode");
        writer.write_packet(&packet, 960).expect("write");
    }
    assert_eq!(writer.pending_packets(), 0, "three full pages on disk");
    drop(writer);
    let clean_len = std::fs::metadata(&meta.path).expect("file").len();
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&meta.path).expect("append");
        let torn = oggopus::build_page(7, 3, 0, 999, &[&packet[..], &packet[..]]).expect("page");
        f.write_all(&torn[..torn.len() / 2]).expect("torn tail");
    }
    drop(outbox);

    let events = std::sync::Arc::new(Collector::default());
    let platform = std::sync::Arc::new(default_platform().build());
    let mut engine = Engine::new(
        platform,
        Box::new(SqliteOutbox::open(&db).expect("outbox")),
        events.clone(),
        audio_pipeline::EngineConfig { recordings_dir: dir.path().join("recordings"), ..Default::default() },
    )
    .expect("engine");
    let repaired = engine.recover().expect("recover");
    assert_eq!(repaired.len(), 1);
    let rec = &repaired[0];
    assert_eq!(rec.id, id);
    assert_eq!(rec.state, RecordingState::Interrupted);
    assert_eq!(rec.duration_ms, 3_000);
    assert!(rec.last_error.is_some());
    assert_eq!(std::fs::metadata(&meta.path).expect("file").len(), clean_len, "torn tail cut at the last valid page");
    let data = std::fs::read(&meta.path).expect("file");
    let scan = oggopus::scan(&data);
    assert!(scan.stop_reason.is_none() && scan.has_eos(), "complete stream with EOS");
    let check = SqliteOutbox::open(&db).expect("outbox");
    let seg = &check.segments(id).expect("segments")[0];
    assert!(seg.sealed);
    assert_eq!(seg.duration_samples, 144_000);
    assert_eq!(seg.bytes, clean_len);
    let pcm = decode_recording(&check, id).expect("decodes");
    assert_eq!(pcm.len(), 144_000 * 2);
    assert!(tone(window(&channel(&pcm, 0), 1.0, 2.0), 440.0, 48_000.0) > 0.3);
    assert!(engine.recover().expect("second run").is_empty(), "nothing left to repair");
    assert!(events.count(|e| matches!(e, AppEvent::RecordingsChanged)) >= 1);
}

/// docs/11 notes (D65): a microphone that delivers digital silence for 120 s raises `microphoneSilent` (until now a
/// test only checked that it stays quiet otherwise); a microphone with a faint noise floor never does.
#[test]
fn engine_warns_when_the_microphone_delivers_digital_silence() {
    let builder = SyntheticPlatform::builder()
        .unpaced()
        .gated()
        .microphone(SourceScript::new(Signal::Silence, 48_000, 1))
        .app(SourceScript::new(Signal::Noise { amplitude: 0.05, seed: 7 }, 48_000, 2));
    let mut rig = Rig::new(builder, "mic-silent");
    rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    rig.run_to(secs(115.0));
    assert!(rig.events.raised(WarningCode::MicrophoneSilent).is_empty(), "not before 120 s");
    rig.run_to(secs(125.0));
    let seen = wait_until(Duration::from_secs(30), || !rig.events.raised(WarningCode::MicrophoneSilent).is_empty());
    assert!(seen, "raised after 120 s of digital silence");
    let raised = rig.events.raised(WarningCode::MicrophoneSilent);
    assert_eq!(raised.len(), 1, "raised once");
    assert!((120_000..=120_300).contains(&raised[0].at_ms), "raised at {} ms", raised[0].at_ms);
    rig.engine.stop().expect("stop");

    // Control: a faint noise floor (an open microphone in a quiet room, about -85 dBFS) is not silence.
    let builder = SyntheticPlatform::builder()
        .unpaced()
        .gated()
        .microphone(SourceScript::new(Signal::Noise { amplitude: 1e-4, seed: 8 }, 48_000, 1))
        .app(SourceScript::new(Signal::Noise { amplitude: 0.05, seed: 9 }, 48_000, 2));
    let mut control = Rig::new(builder, "mic-silent-control");
    control.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    control.run_to(secs(125.0));
    control.engine.stop().expect("stop");
    assert!(control.events.raised(WarningCode::MicrophoneSilent).is_empty(), "a noise floor is not silence");
}

/// Microphone device ids the platform was asked to open, in order (`None`: the default microphone).
fn microphone_opens(platform: &SyntheticPlatform) -> Vec<Option<String>> {
    platform
        .opens()
        .into_iter()
        .filter_map(|s| match s {
            SourceSpec::Microphone { device_id, .. } => Some(device_id),
            _ => None,
        })
        .collect()
}

#[test]
fn engine_never_puts_a_bluetooth_headset_in_place_of_the_chosen_microphone() {
    // D66: the chosen USB microphone is gone from 2 s to 8 s and the default microphone is a Bluetooth headset.
    // Opening it would switch the headset to hands-free mode in the middle of the call (docs/03), so it does not
    // stand in: the left channel is marked lost until the chosen microphone is back.
    let builder = SyntheticPlatform::builder()
        .unpaced()
        .gated()
        .default_microphone_bluetooth_from(Duration::ZERO)
        .microphone(SourceScript::new(sine(440.0), 16_000, 1).chosen_device_gone_between(secs(2.0), secs(8.0)))
        .app(SourceScript::new(sine(1_000.0), 48_000, 2));
    let mut rig = Rig::new(builder, "mic-bt-no-stand-in");
    let mut req = request(SyntheticPlatform::app_spec());
    req.microphone_id = Some("usb-headset".to_string());
    let info = rig.engine.start(&req).expect("start");
    // The lost microphone is retried every 2 s of real time; the recording runs on meanwhile.
    rig.step_to(secs(9.0), secs(1.0));
    assert!(wait_until(Duration::from_secs(15), || rig.platform.running_sources() == 2), "the chosen microphone is back");
    rig.step_to(secs(30.0), secs(1.0));
    let mics = microphone_opens(&rig.platform);
    assert!(mics.iter().all(|d| d.as_deref() == Some("usb-headset")), "the Bluetooth default was never opened: {mics:?}");
    assert!(!rig.events.raised(WarningCode::MicrophoneLost).is_empty(), "the gap is reported");
    assert!(rig.events.raised(WarningCode::BluetoothMic).is_empty(), "no Bluetooth microphone was used");
    let done = rig.engine.stop().expect("stop");
    assert_eq!(done.duration_ms, 30_000);
    let pcm = decode_recording(&rig.outbox(), &info.id).expect("decode");
    let l = channel(&pcm, 0);
    assert!(tone(window(&l, 4.0, 6.0), 440.0, 48_000.0) < 0.02, "no microphone while the chosen one is gone");
    assert!(tone(window(&l, 25.0, 29.0), 440.0, 48_000.0) > 0.3, "the chosen microphone records after its return");
}

#[test]
fn engine_warns_when_the_default_microphone_becomes_a_bluetooth_headset() {
    // D66: the recording follows the system default microphone; at 5 s Windows makes a Bluetooth headset the
    // default (the stream ends and the default is opened again). The person is told once that the headset is in use;
    // an LE Audio headset (Bluetooth, not hands-free: 32 kHz, the headphones keep their quality) is no reason (D77).
    let run = |default: &str, prefix: &str| {
        let mut builder = SyntheticPlatform::builder()
            .unpaced()
            .gated()
            .microphone(SourceScript::new(sine(440.0), 16_000, 1).device_lost_at(secs(5.0), Duration::from_millis(200)))
            .app(SourceScript::new(sine(1_000.0), 48_000, 2));
        builder = match default {
            "hands-free" => builder.default_microphone_bluetooth_from(secs(5.0)),
            "le-audio" => builder.default_microphone_le_audio_from(secs(5.0)),
            _ => builder,
        };
        let mut rig = Rig::new(builder, prefix);
        rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
        rig.step_to(secs(12.0), secs(1.0));
        let reopened = wait_until(Duration::from_secs(10), || microphone_opens(&rig.platform).len() >= 2);
        assert!(reopened, "the default microphone was opened again after the switch");
        // Every message of the reopened stream is handled once the recording has stopped.
        rig.engine.stop().expect("stop");
        rig.events.raised(WarningCode::BluetoothMic)
    };
    let raised = run("hands-free", "mic-bt-follow");
    assert_eq!(raised.len(), 1, "raised once");
    assert!(raised[0].at_ms >= 5_000, "raised at {} ms, after the switch", raised[0].at_ms);
    assert!(run("le-audio", "mic-bt-follow-le").is_empty(), "no warning for an LE Audio headset");
    // Control: the same switch to a microphone that is not Bluetooth raises nothing.
    assert!(run("none", "mic-bt-follow-control").is_empty(), "no warning for an ordinary microphone");
}

#[test]
fn engine_warns_at_the_start_only_for_a_headset_in_hands_free_mode() {
    // D77: the recording starts on the default microphone while that is a Bluetooth headset. Hands-free mode
    // (narrowband) is warned at once, LE Audio (32 kHz, the headphones keep their quality) is not.
    let run = |hands_free: bool, prefix: &str| {
        let builder = SyntheticPlatform::builder()
            .unpaced()
            .gated()
            .microphone(SourceScript::new(sine(440.0), 16_000, 1))
            .app(SourceScript::new(sine(1_000.0), 48_000, 2));
        let builder = if hands_free {
            builder.default_microphone_bluetooth_from(Duration::ZERO)
        } else {
            builder.default_microphone_le_audio_from(Duration::ZERO)
        };
        let mut rig = Rig::new(builder, prefix);
        rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
        rig.step_to(secs(3.0), secs(1.0));
        rig.engine.stop().expect("stop");
        rig.events.raised(WarningCode::BluetoothMic)
    };
    let raised = run(true, "mic-bt-start");
    assert_eq!(raised.len(), 1, "warned once: {raised:?}");
    assert_eq!(raised[0].at_ms, 0, "warned at the start");
    assert!(run(false, "mic-le-start").is_empty(), "no warning for an LE Audio headset");
}

#[test]
fn engine_puts_nothing_in_place_of_the_chosen_microphone_when_the_list_cannot_be_read() {
    // D77: the chosen USB microphone is gone from 2 s to 8 s and the microphones cannot be listed, so nobody can tell
    // whether the default is a Bluetooth headset: nothing stands in (fail closed), and the chosen one comes back.
    let builder = SyntheticPlatform::builder()
        .unpaced()
        .gated()
        .microphone_list_fails()
        .microphone(SourceScript::new(sine(440.0), 16_000, 1).chosen_device_gone_between(secs(2.0), secs(8.0)))
        .app(SourceScript::new(sine(1_000.0), 48_000, 2));
    let mut rig = Rig::new(builder, "mic-list-fails");
    let mut req = request(SyntheticPlatform::app_spec());
    req.microphone_id = Some("usb-headset".to_string());
    rig.engine.start(&req).expect("start");
    rig.step_to(secs(9.0), secs(1.0));
    assert!(wait_until(Duration::from_secs(15), || rig.platform.running_sources() == 2), "the chosen microphone is back");
    rig.step_to(secs(14.0), secs(1.0));
    rig.engine.stop().expect("stop");
    let mics = microphone_opens(&rig.platform);
    assert!(mics.len() >= 2, "the chosen microphone was opened again: {mics:?}");
    assert!(mics.iter().all(|d| d.as_deref() == Some("usb-headset")), "nothing stood in: {mics:?}");
    assert!(!rig.events.raised(WarningCode::MicrophoneLost).is_empty(), "the gap is reported");
}

#[test]
fn engine_clears_the_bluetooth_warning_while_another_microphone_stands_in() {
    // D77: the recording starts on a Bluetooth headset in hands-free mode (warned at once). The headset is gone from
    // 2 s to 8 s and the built-in default stands in: the warning clears, and it comes back with the headset.
    let builder = SyntheticPlatform::builder()
        .unpaced()
        .gated()
        .bluetooth_microphone("bt-headset")
        .microphone(SourceScript::new(sine(440.0), 16_000, 1).chosen_device_gone_between(secs(2.0), secs(8.0)))
        .app(SourceScript::new(sine(1_000.0), 48_000, 2));
    let mut rig = Rig::new(builder, "mic-bt-clear");
    let mut req = request(SyntheticPlatform::app_spec());
    req.microphone_id = Some("bt-headset".to_string());
    rig.engine.start(&req).expect("start");
    rig.step_to(secs(30.0), secs(1.0));
    rig.engine.stop().expect("stop");
    let mics = microphone_opens(&rig.platform);
    let stand_in = mics.iter().position(|d| d.as_deref() == Some(SYNTHETIC_MIC_ID)).expect("the built-in default stood in");
    assert!(mics[stand_in..].iter().any(|d| d.as_deref() == Some("bt-headset")), "back on the headset: {mics:?}");
    let states: Vec<bool> = rig
        .events
        .events()
        .into_iter()
        .filter_map(|e| match e {
            AppEvent::Warning(w) if w.code == WarningCode::BluetoothMic => Some(w.active),
            _ => None,
        })
        .collect();
    assert_eq!(states, [true, false, true], "warned at the start, cleared during the stand-in, warned again");
}

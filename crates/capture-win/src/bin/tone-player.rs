//! Test helper for the WASAPI hardware tests (`crates/capture-win/tests/wasapi.rs`).
//!
//! ```text
//! tone-player play --freq 1000 --amp 0.1 --secs N   sine through the default output (shared mode)
//! tone-player idle --secs N                         a render stream of digital silence: the process has an
//!                                                   active audio session but makes no sound
//! tone-player exclusive --secs N                    holds the default output in exclusive mode (plays silence)
//! ```
//!
//! `play` and `idle` take `--device <endpoint id>` to render on that active output instead of the default one,
//! or `--role communications` to render on the Windows communications default the way a meeting app does
//! (`--role console`, the default, is the default output).
//!
//! stdout, one line each: `PLAYING pid=<pid>` / `IDLE pid=<pid>` / `EXCLUSIVE-OK pid=<pid> ...` once the
//! stream runs, then `DONE`. When the device refuses exclusive mode the helper prints a line starting with
//! `EXCLUSIVE-REFUSED` and exits with code 3. Usage errors exit with 2, other failures with 1.

#[cfg(windows)]
fn main() {
    // The first argument is the program path.
    let arguments: Vec<String> = std::env::args().collect();
    std::process::exit(helper::run(arguments.get(1..).unwrap_or_default().to_vec()));
}

#[cfg(not(windows))]
fn main() {
    eprintln!("tone-player needs Windows (WASAPI)");
    std::process::exit(2);
}

#[cfg(windows)]
mod helper {
    use std::io::Write;
    use std::time::{Duration, Instant};

    use capture_win::hresult::{hresult_hex, AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED};
    use capture_win::render::{render_tone_on, ToneSpec, MAX_TONE};
    use wasapi::{
        calculate_period_100ns, initialize_mta, Device, DeviceEnumerator, Direction, Role, SampleType, StreamMode, WasapiError, WaveFormat,
    };
    use windows::Win32::Media::Audio::AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED;

    const EXIT_OK: i32 = 0;
    const EXIT_FAILED: i32 = 1;
    const EXIT_USAGE: i32 = 2;
    const EXIT_REFUSED: i32 = 3;

    const USAGE: &str = "usage: tone-player play [--freq HZ] [--amp 0..1] [--secs S] [--device ID | --role console|communications] \
                         | idle [--secs S] [--device ID | --role console|communications] | exclusive [--secs S]";

    struct Args {
        mode: String,
        frequency_hz: f32,
        amplitude: f32,
        duration: Duration,
        /// Output endpoint to render on (`None` = the Windows default output for `role`).
        device_id: Option<String>,
        role: Role,
    }

    fn parse(args: Vec<String>) -> Result<Args, String> {
        let mut iter = args.into_iter();
        let mode = iter.next().ok_or_else(|| USAGE.to_string())?;
        let mut parsed =
            Args { mode, frequency_hz: 1_000.0, amplitude: 0.1, duration: Duration::from_secs(10), device_id: None, role: Role::Console };
        while let Some(flag) = iter.next() {
            let value = iter.next().ok_or_else(|| format!("{flag} needs a value"))?;
            if matches!(flag.as_str(), "--device" | "--role") && parsed.mode == "exclusive" {
                return Err(format!("{flag} is for play and idle\n{USAGE}"));
            }
            match (flag.as_str(), value.as_str()) {
                ("--device", _) => {
                    parsed.device_id = Some(value);
                    continue;
                }
                ("--role", "console") => {
                    parsed.role = Role::Console;
                    continue;
                }
                ("--role", "communications") => {
                    parsed.role = Role::Communications;
                    continue;
                }
                ("--role", other) => return Err(format!("--role: '{other}' is neither console nor communications")),
                _ => {}
            }
            let number: f64 = value.parse().map_err(|_| format!("{flag}: '{value}' is not a number"))?;
            match flag.as_str() {
                "--freq" => parsed.frequency_hz = number as f32,
                "--amp" => parsed.amplitude = number as f32,
                "--secs" => {
                    if !(number > 0.0 && number <= MAX_TONE.as_secs_f64()) {
                        return Err(format!("--secs must be in (0, {}]", MAX_TONE.as_secs()));
                    }
                    parsed.duration = Duration::from_secs_f64(number);
                }
                other => return Err(format!("unknown option {other}\n{USAGE}")),
            }
        }
        Ok(parsed)
    }

    fn say(line: &str) {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }

    pub(crate) fn run(raw: Vec<String>) -> i32 {
        let args = match parse(raw) {
            Ok(args) => args,
            Err(message) => {
                eprintln!("{message}");
                return EXIT_USAGE;
            }
        };
        let hr = initialize_mta();
        if hr.is_err() {
            eprintln!("COM initialisation failed: {}", hresult_hex(hr.0));
            return EXIT_FAILED;
        }
        let pid = std::process::id();
        let output = (args.device_id.as_deref(), args.role);
        match args.mode.as_str() {
            "play" => tone(
                output,
                &ToneSpec { frequency_hz: args.frequency_hz, amplitude: args.amplitude, duration: args.duration },
                &format!("PLAYING pid={pid}"),
            ),
            "idle" => tone(output, &ToneSpec { frequency_hz: 0.0, amplitude: 0.0, duration: args.duration }, &format!("IDLE pid={pid}")),
            "exclusive" => exclusive(args.duration),
            other => {
                eprintln!("unknown mode {other}\n{USAGE}");
                EXIT_USAGE
            }
        }
    }

    fn tone((device_id, role): (Option<&str>, Role), spec: &ToneSpec, ready_line: &str) -> i32 {
        match render_tone_on(device_id, role, spec, &mut || say(ready_line)) {
            Ok(()) => {
                say("DONE");
                EXIT_OK
            }
            Err(error) => {
                eprintln!("render failed: {error}");
                EXIT_FAILED
            }
        }
    }

    fn hresult_of(error: &WasapiError) -> Option<i32> {
        match error {
            WasapiError::Windows(e) => Some(e.code().0),
            _ => None,
        }
    }

    fn is_refusal(error: &WasapiError) -> bool {
        matches!(hresult_of(error), Some(AUDCLNT_E_DEVICE_IN_USE | AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED))
    }

    fn describe(error: &WasapiError) -> String {
        match hresult_of(error) {
            Some(hr) => format!("{error} (HRESULT {})", hresult_hex(hr)),
            None => error.to_string(),
        }
    }

    /// Formats worth asking for, the engine's own device format first.
    fn candidates(device: &Device) -> Vec<WaveFormat> {
        let mut out = Vec::new();
        if let Ok(format) = device.get_device_format() {
            out.push(format);
        }
        for rate in [48_000, 44_100, 96_000] {
            for (bits, valid, sample_type) in [
                (24, 24, SampleType::Int),
                (32, 24, SampleType::Int),
                (16, 16, SampleType::Int),
                (32, 32, SampleType::Int),
                (32, 32, SampleType::Float),
            ] {
                out.push(WaveFormat::new(bits, valid, sample_type, rate, 2, None));
            }
        }
        out
    }

    enum Outcome {
        Refused(String),
        Failed(String),
    }

    fn exclusive(duration: Duration) -> i32 {
        match hold_exclusive(duration) {
            Ok(()) => {
                say("DONE");
                EXIT_OK
            }
            Err(Outcome::Refused(reason)) => {
                say(&format!("EXCLUSIVE-REFUSED: {reason}"));
                EXIT_REFUSED
            }
            Err(Outcome::Failed(reason)) => {
                say(&format!("EXCLUSIVE-ERROR: {reason}"));
                EXIT_FAILED
            }
        }
    }

    fn hold_exclusive(duration: Duration) -> Result<(), Outcome> {
        let failed = |what: &str, e: &WasapiError| Outcome::Failed(format!("{what}: {}", describe(e)));
        let enumerator = DeviceEnumerator::new().map_err(|e| failed("device enumerator", &e))?;
        let device = enumerator.get_default_device(Direction::Render).map_err(|e| failed("default output", &e))?;
        let mut client = device.get_iaudioclient().map_err(|e| failed("audio client", &e))?;

        let mut last_refusal = None;
        let mut format = None;
        for candidate in candidates(&device) {
            match client.is_supported_exclusive_with_quirks(&candidate) {
                Ok(accepted) => {
                    format = Some(accepted);
                    break;
                }
                Err(error) => last_refusal = Some(describe(&error)),
            }
        }
        let Some(format) = format else {
            return Err(Outcome::Refused(format!(
                "the default output accepts no exclusive-mode format (last answer: {})",
                last_refusal.unwrap_or_else(|| "none".into())
            )));
        };

        let (default_period, _min_period) = client.get_device_period().map_err(|e| failed("device period", &e))?;
        let period =
            client.calculate_aligned_period_near(default_period, Some(128), &format).map_err(|e| failed("period alignment", &e))?;
        let mut mode = StreamMode::EventsExclusive { period_hns: period };
        match client.initialize_client(&format, Direction::Render, mode, None) {
            Ok(()) => {}
            Err(error) if hresult_of(&error) == Some(AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED.0) => {
                // Documented recovery: the failed client reports the next aligned buffer size; a new client is
                // initialised with the matching period.
                let frames = client.get_buffer_size().map_err(|e| failed("aligned buffer size", &e))?;
                mode = StreamMode::EventsExclusive {
                    period_hns: calculate_period_100ns(i64::from(frames), i64::from(format.get_samplespersec())),
                };
                client = device.get_iaudioclient().map_err(|e| failed("audio client", &e))?;
                client.initialize_client(&format, Direction::Render, mode, None).map_err(|e| {
                    if is_refusal(&e) {
                        Outcome::Refused(describe(&e))
                    } else {
                        failed("exclusive initialise (aligned)", &e)
                    }
                })?;
            }
            Err(error) if is_refusal(&error) => return Err(Outcome::Refused(describe(&error))),
            Err(error) => return Err(failed("exclusive initialise", &error)),
        }

        let event = client.set_get_eventhandle().map_err(|e| failed("event handle", &e))?;
        let render = client.get_audiorenderclient().map_err(|e| failed("render client", &e))?;
        let frames = client.get_buffer_size().map_err(|e| failed("buffer size", &e))?;
        let silence = vec![0_u8; frames as usize * format.get_blockalign() as usize];
        render.write_to_device(&silence, None).map_err(|e| failed("first buffer", &e))?;
        client.start_stream().map_err(|e| failed("start", &e))?;
        say(&format!(
            "EXCLUSIVE-OK pid={} rate={} bits={} channels={} buffer_frames={frames}",
            std::process::id(),
            format.get_samplespersec(),
            format.get_bitspersample(),
            format.get_nchannels()
        ));
        let deadline = Instant::now() + duration;
        let result = (|| {
            while Instant::now() < deadline {
                event.wait_for_event(1_000).map_err(|_| Outcome::Failed("the device stopped requesting audio (event timeout)".into()))?;
                render.write_to_device(&silence, None).map_err(|e| failed("write", &e))?;
            }
            Ok(())
        })();
        let _ = client.stop_stream();
        result
    }
}

//! Hardware test commands: `devices`, `capture` and `dji`.

use std::error::Error;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::capture::{self, CaptureConfig, Peaks};
use crate::dji::{self, DjiControl, DjiEvent};
use crate::ltc::{LtcEvent, LtcInput};

/// `wildtrack devices`: list audio inputs and DJI receivers.
pub fn devices() -> Result<(), Box<dyn Error>> {
    println!("Audio inputs ({}):", cpal_host_name());
    for d in capture::list_inputs()? {
        let mark = if d.is_default { " (default)" } else { "" };
        println!("  {}{mark}", d.name);
        if !d.id.is_empty() {
            println!("      id: {}", d.id);
        }
        if let Some(c) = &d.default_config {
            println!("      default: {c}");
        }
        for c in &d.configs {
            println!("      {c}");
        }
    }

    println!("\nDJI receivers:");
    let mut ctl = DjiControl::usb();
    let (events, statuses) = ctl.poll(Instant::now());
    if events.contains(&DjiEvent::PermissionDenied) {
        print_udev_help();
    }
    if statuses.is_empty() {
        println!("  none found");
    }
    for (id, st) in statuses {
        println!("  {id}  ({})", st.model_id);
    }
    Ok(())
}

fn cpal_host_name() -> &'static str {
    cpal::default_host().id().name()
}

pub struct CaptureArgs {
    pub config: CaptureConfig,
    pub seconds: Option<u64>,
    pub ltc_channel: Option<u8>,
}

/// `wildtrack capture`: open an input, report once a second.
/// Returns whether the run was clean (no drops, gaps or errors).
pub fn capture(args: CaptureArgs) -> Result<bool, Box<dyn Error>> {
    let mut cap = capture::open(&args.config)?;
    let ch = cap.channels;
    println!(
        "Capturing {} ({}) | {} Hz, {} ch, {:?}, buffer {:?}",
        cap.device_name, cap.device_id, cap.sample_rate, ch, cap.format, cap.buffer
    );
    let mut ltc = match args.ltc_channel {
        Some(c) if u16::from(c) > ch || c == 0 => {
            return Err(format!("LTC channel {c} not in a {ch}-channel stream").into());
        }
        Some(c) => Some(LtcInput::new(cap.sample_rate, ch, c)),
        None => None,
    };
    let mut peaks = Peaks::new(ch);
    let mut last_tc = String::new();

    let start = Instant::now();
    let mut next_report = start + Duration::from_secs(1);
    let mut last_frames = 0u64;
    let mut last_report = start;
    let mut frames_read = 0u64;

    loop {
        // Drain whatever arrived; the ring always holds whole frames.
        let available = cap.consumer.slots();
        if available > 0 {
            let chunk = cap.consumer.read_chunk(available)?;
            let (a, b) = chunk.as_slices();
            for part in [a, b] {
                if part.is_empty() {
                    continue;
                }
                peaks.update(part);
                if let Some(ltc) = ltc.as_mut() {
                    for e in ltc.push(part)? {
                        match e {
                            LtcEvent::Locked => println!("        LTC LOCK"),
                            LtcEvent::Lost => println!("        LTC LOST"),
                            LtcEvent::Jump(f) => println!("        LTC JUMP to {}", f.timecode),
                            LtcEvent::Frame(f) => {
                                let sure = if f.rate_confirmed { "" } else { "?" };
                                last_tc = format!("{} {}{sure} fps", f.timecode, f.rate.label());
                            }
                        }
                    }
                }
            }
            frames_read += (available / ch as usize) as u64;
            chunk.commit_all();
        }

        let now = Instant::now();
        if now >= next_report {
            let s = &cap.stats;
            let frames = s.frames.load(Ordering::Relaxed);
            let rate = (frames - last_frames) as f64 / now.duration_since(last_report).as_secs_f64();
            let levels: Vec<String> = peaks
                .take_dbfs()
                .iter()
                .enumerate()
                .map(|(i, db)| if *db <= -100.0 { format!("ch{} -inf", i + 1) } else { format!("ch{} {db:.1}", i + 1) })
                .collect();
            let tc = match &ltc {
                Some(l) if l.locked() => format!(" | LTC {last_tc}"),
                Some(_) => " | LTC --".to_string(),
                None => String::new(),
            };
            println!(
                "{:>6} s  {:>9} frames  {:>8.1} Hz  peak {}  dropped {} gaps {} errors {}{tc}",
                now.duration_since(start).as_secs(),
                frames,
                rate,
                levels.join(" "),
                s.dropped.load(Ordering::Relaxed),
                s.gaps.load(Ordering::Relaxed),
                s.errors.load(Ordering::Relaxed),
            );
            while let Some(err) = cap.take_error() {
                println!("        stream error: {err}");
            }
            last_frames = frames;
            last_report = now;
            next_report += Duration::from_secs(1);

            if args.seconds.is_some_and(|secs| now.duration_since(start).as_secs() >= secs) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    let s = &cap.stats;
    let (dropped, gaps, errors) =
        (s.dropped.load(Ordering::Relaxed), s.gaps.load(Ordering::Relaxed), s.errors.load(Ordering::Relaxed));
    let clean = dropped == 0 && gaps == 0 && errors == 0;
    println!(
        "\n{}: {} frames captured, {} read, {dropped} dropped, {gaps} gaps, {errors} errors",
        if clean { "CLEAN" } else { "PROBLEMS" },
        s.frames.load(Ordering::Relaxed),
        frames_read,
    );
    Ok(clean)
}

/// `wildtrack dji`: ensure Stereo mode and show receiver status.
/// With `watch`, keeps running and handles unplug/replug.
pub fn dji(watch: bool) -> Result<bool, Box<dyn Error>> {
    let mut ctl = DjiControl::usb();
    let start = Instant::now();
    let mut last_print = String::new();

    loop {
        let now = Instant::now();
        let (events, statuses) = ctl.poll(now);
        for e in &events {
            match e {
                DjiEvent::Attached(id) => println!("ATTACHED {id}"),
                DjiEvent::Detached(id) => println!("DETACHED {id}"),
                DjiEvent::StereoRequested(id) => println!("STEREO   {id}: mono, asked to switch to stereo"),
                DjiEvent::StereoConfirmed(id) => println!("STEREO   {id}: now in stereo"),
                DjiEvent::StereoIgnored(id) => println!("FAILED   {id}: still mono after several requests"),
                DjiEvent::StereoFailed { id, error } => {
                    println!("FAILED   {id}: stereo not applied: {error}")
                }
                DjiEvent::Set(what) => println!("SET      {what}"),
                DjiEvent::NotSet { what, error } => println!("FAILED   {what}: {error}"),
                DjiEvent::PermissionDenied => print_udev_help(),
            }
        }

        let ready: Vec<_> = statuses.iter().filter(|(_, s)| s.connected).collect();
        let text: String = ready.iter().map(|(id, s)| status_text(id, s)).collect();
        if !text.is_empty() && text != last_print {
            print!("{text}");
            last_print = text;
        }

        if !watch {
            // One-shot: done once every receiver streams and is in stereo.
            let settled =
                !ready.is_empty() && ready.iter().all(|(_, s)| s.settings.get("stereo").is_some_and(|v| v == "stereo"));
            if settled {
                return Ok(true);
            }
            if now.duration_since(start) > Duration::from_secs(5) {
                if statuses.is_empty() {
                    println!("No DJI receiver found.");
                } else {
                    println!("Receiver found but not ready in stereo after 5 s.");
                }
                return Ok(false);
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn status_text(id: &str, s: &dji_device::DeviceStatus) -> String {
    let ui = dji::to_ui(s);
    let gain = ui.gain_db.map_or("?".into(), |g| format!("{g:+} dB"));
    let proto = s.protocol_version.map_or("?".into(), |v| format!("v{v}"));
    let mut out = format!("RX {id}  {}  gain {gain}  protocol {proto}\n", if ui.stereo { "Stereo" } else { "MONO" });
    for (i, (tx, raw)) in ui.tx.iter().zip(&s.tx).enumerate() {
        match raw {
            Some(t) => {
                let battery = tx.battery_pct.map_or("?".into(), |p| format!("~{p}%"));
                let charging = if t.charging == Some(true) { " charging" } else { "" };
                out += &format!("   TX{} {:<14} battery {battery}{charging}\n", i + 1, tx.name);
            }
            None => out += &format!("   TX{} off\n", i + 1),
        }
    }
    out
}

fn print_udev_help() {
    println!("A DJI receiver is present but cannot be opened (permissions).");
    for step in dji_device::udev_instructions() {
        println!("  - {step}");
    }
    print!("{}", dji_device::udev_rule());
}

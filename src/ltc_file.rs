//! `wildtrack ltc <file.wav>`: decode LTC from a WAV file and report what was
//! found. Meant for checking a recording of the TC-1 made with `arecord`.

use std::error::Error;
use std::path::Path;

use crate::ltc::{LtcEvent, LtcFrame, LtcInput};
use crate::timecode::Timecode;

/// Samples per channel fed to the decoder at a time, like a capture block.
const BLOCK_FRAMES: usize = 1024;

#[derive(Debug)]
pub struct Report {
    pub sample_rate: u32,
    pub channels: u16,
    pub format: String,
    pub total_samples: u64,
    pub channel: u8,
    /// Peak of the decoded channel over the whole file, dBFS.
    pub peak_dbfs: f32,
    pub frames: Vec<LtcFrame>,
    /// (sample, event) for lock, loss and jumps, in order.
    pub events: Vec<(u64, LtcEvent)>,
    /// Timecode at the first sample of the file, as fractional frames since
    /// midnight, extrapolated from the fit (what a BWF would be stamped with).
    pub frames_at_start: Option<f64>,
}

impl Report {
    pub fn duration_secs(&self) -> f64 {
        self.total_samples as f64 / f64::from(self.sample_rate)
    }

    pub fn jumps(&self) -> usize {
        self.events.iter().filter(|(_, e)| matches!(e, LtcEvent::Jump(_))).count()
    }

    pub fn losses(&self) -> usize {
        self.events.iter().filter(|(_, e)| matches!(e, LtcEvent::Lost)).count()
    }
}

/// Decodes `channel` (one-based) of the WAV at `path`.
pub fn analyze(path: &Path, channel: u8) -> Result<Report, Box<dyn Error>> {
    let mut reader = hound::WavReader::open(path)?;
    let spec = reader.spec();
    if channel == 0 || u16::from(channel) > spec.channels {
        return Err(format!("channel {channel} not in file (it has {} channel(s))", spec.channels).into());
    }
    let format = match spec.sample_format {
        hound::SampleFormat::Int => format!("{}-bit int", spec.bits_per_sample),
        hound::SampleFormat::Float => format!("{}-bit float", spec.bits_per_sample),
    };

    // Normalize everything to f32 in -1..1.
    let samples: Box<dyn Iterator<Item = Result<f32, hound::Error>>> = match spec.sample_format {
        hound::SampleFormat::Float => Box::new(reader.samples::<f32>()),
        hound::SampleFormat::Int => {
            let scale = 1.0 / (1u64 << (spec.bits_per_sample - 1)) as f32;
            Box::new(reader.samples::<i32>().map(move |s| s.map(|v| v as f32 * scale)))
        }
    };

    let channels = usize::from(spec.channels);
    let pick = usize::from(channel) - 1;
    let mut input = LtcInput::new(spec.sample_rate, spec.channels, channel);
    let mut block = Vec::with_capacity(BLOCK_FRAMES * channels);
    let mut report = Report {
        sample_rate: spec.sample_rate,
        channels: spec.channels,
        format,
        total_samples: 0,
        channel,
        peak_dbfs: f32::NEG_INFINITY,
        frames: Vec::new(),
        events: Vec::new(),
        frames_at_start: None,
    };
    let mut peak = 0.0f32;

    let feed = |block: &mut Vec<f32>, report: &mut Report, input: &mut LtcInput| {
        let start = report.total_samples;
        for e in input.push(block)? {
            match e {
                LtcEvent::Frame(f) => report.frames.push(f),
                LtcEvent::Jump(f) => {
                    report.events.push((f.end_sample, e));
                    report.frames.push(f);
                }
                // Lock and loss are known per block; stamp them with its start.
                LtcEvent::Locked | LtcEvent::Lost => report.events.push((start, e)),
            }
        }
        report.total_samples += (block.len() / channels) as u64;
        block.clear();
        Ok::<_, Box<dyn Error>>(())
    };

    for (i, s) in samples.enumerate() {
        let s = s?;
        if i % channels == pick {
            peak = peak.max(s.abs());
        }
        block.push(s);
        if block.len() == BLOCK_FRAMES * channels {
            feed(&mut block, &mut report, &mut input)?;
        }
    }
    // A trailing partial frame (truncated file) is dropped.
    block.truncate(block.len() / channels * channels);
    if !block.is_empty() {
        feed(&mut block, &mut report, &mut input)?;
    }

    report.peak_dbfs = 20.0 * peak.max(1e-6).log10();
    report.frames_at_start = input.frames_at_sample(0);
    Ok(report)
}

/// Prints the report; returns whether LTC was found.
pub fn print(report: &Report, path: &Path, all_frames: bool) -> bool {
    let secs = |sample: u64| sample as f64 / f64::from(report.sample_rate);
    println!("File      {}", path.display());
    println!(
        "Format    {} Hz, {} ch, {}, {:.1} s",
        report.sample_rate,
        report.channels,
        report.format,
        report.duration_secs()
    );
    println!("Channel   {} (peak {:.1} dBFS)", report.channel, report.peak_dbfs);

    if all_frames {
        println!();
        for f in &report.frames {
            println!("  {:>10.3} s  {}  {}", secs(f.end_sample), f.timecode, rate_text(f));
        }
    }

    if !report.events.is_empty() {
        println!();
    }
    for (sample, e) in &report.events {
        let what = match e {
            LtcEvent::Locked => "LOCK".to_string(),
            LtcEvent::Lost => "LOST".to_string(),
            LtcEvent::Jump(f) => format!("JUMP to {}", f.timecode),
            LtcEvent::Frame(_) => continue,
        };
        println!("  {:>10.3} s  {what}", secs(*sample));
    }

    let (Some(first), Some(last)) = (report.frames.first(), report.frames.last()) else {
        println!("\nNo LTC found. Check the cable, the channel (--channel) and the input level.");
        if report.peak_dbfs < -50.0 {
            println!("The channel is nearly silent ({:.1} dBFS).", report.peak_dbfs);
        }
        return false;
    };

    println!();
    println!("Frames    {} decoded, {} loss(es), {} jump(s)", report.frames.len(), report.losses(), report.jumps());
    println!("First     {} at {:.3} s", first.timecode, secs(first.end_sample));
    println!("Last      {} at {:.3} s", last.timecode, secs(last.end_sample));
    println!("Rate      {}", rate_text(last));

    if let Some(at) = report.frames_at_start {
        let fps = last.rate;
        let whole = at.floor() as u64;
        let tc = Timecode::from_frames(whole, fps.nominal());
        // bext time_reference = samples since midnight at the file's rate.
        let time_reference = (at * f64::from(report.sample_rate) * f64::from(fps.den) / f64::from(fps.num)).round();
        println!(
            "Start     {}.{:02} at sample 0 (bext time_reference {})",
            tc,
            ((at - whole as f64) * 100.0) as u32,
            time_reference as u64
        );
    }
    true
}

fn rate_text(f: &LtcFrame) -> String {
    let drop = if f.drop_frame { " drop-frame" } else { "" };
    let sure = if f.rate_confirmed { "" } else { " (not yet confirmed)" };
    format!("{} fps{drop}{sure}", f.rate.label())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use timecode_tools::synth::{SynthConfig, generate};

    /// Writes a WAV with LTC on `ltc_channel` of `channels`. Returns its path
    /// and when the first frame starts (the generator adds a short preamble).
    fn write_wav(name: &str, channels: u16, ltc_channel: u16, bits: u16, cfg: SynthConfig) -> (PathBuf, f64) {
        let path = std::env::temp_dir().join(format!("wildtrack-test-{}-{name}.wav", std::process::id()));
        let spec = hound::WavSpec {
            channels,
            sample_rate: cfg.sample_rate,
            bits_per_sample: bits,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(&path, spec).unwrap();
        let shift = bits - 16;
        let signal = generate(cfg);
        for &s in &signal.pcm {
            for c in 1..=channels {
                let v = if c == ltc_channel { i32::from(s) << shift } else { 0 };
                w.write_sample(v).unwrap();
            }
        }
        w.finalize().unwrap();
        (path, signal.frame_start_seconds)
    }

    fn cfg(frames: usize) -> SynthConfig {
        SynthConfig {
            start_index: (10 * 3600 + 7 * 60 + 12) * 25,
            frame_count: frames,
            ..Default::default()
        }
    }

    #[test]
    fn reads_stereo_24bit_ltc_on_channel_2() {
        let (path, first_frame_secs) = write_wav("stereo24", 2, 2, 24, cfg(125));
        let r = analyze(&path, 2).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!((r.sample_rate, r.channels, r.format.as_str()), (48_000, 2, "24-bit int"));
        assert!((r.duration_secs() - 5.0).abs() < 0.1);
        assert!(r.frames.len() > 115);
        assert_eq!(r.jumps() + r.losses(), 0);
        assert!(matches!(r.events.first(), Some((_, LtcEvent::Locked))));
        let last = r.frames.last().unwrap();
        assert!(last.rate_confirmed);
        assert_eq!(last.rate.label(), "25");
        // 10:07:12:00 (frame 910_800) starts just after sample 0.
        let expected = 910_800.0 - first_frame_secs * 25.0;
        let at = r.frames_at_start.unwrap();
        assert!((at - expected).abs() < 0.01, "{at} vs {expected}");
    }

    #[test]
    fn silent_channel_finds_nothing() {
        let (path, _) = write_wav("silent", 2, 2, 16, cfg(50));
        let r = analyze(&path, 1).unwrap();
        std::fs::remove_file(&path).ok();
        assert!(r.frames.is_empty());
        assert!(r.peak_dbfs < -100.0);
    }

    #[test]
    fn rejects_missing_channel() {
        let (path, _) = write_wav("mono", 1, 1, 16, cfg(10));
        let err = analyze(&path, 2).unwrap_err().to_string();
        std::fs::remove_file(&path).ok();
        assert!(err.contains("channel 2"), "{err}");
    }
}

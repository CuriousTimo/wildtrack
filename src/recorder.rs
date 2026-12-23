//! Broadcast WAV recorder.
//!
//! Each take is a polyphonic BWF, 24-bit integer or 32-bit float (RF64 when
//! it grows past 4 GiB), with
//! a `bext` chunk (`time_reference` = samples since midnight) and an `iXML`
//! chunk (frame rate, timecode, track names), which DaVinci Resolve uses to
//! place the clip on the timeline. A writer thread does the disk I/O and
//! fsyncs every second; chunk sizes are updated on every write, so a power
//! cut leaves a playable file up to the last sync.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bwavfile::{Bext, WAVE_TAG_FLOAT, WAVE_UUID_FLOAT, WaveFmt, WaveWriter};
use chrono::{DateTime, Local};

use crate::timecode::FrameRate;

/// The largest sample that fits in 24 bits (+1.0 does not).
const INT24_MAX: f32 = 8_388_607.0 / 8_388_608.0;

/// Sample format on disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum SampleFormat {
    /// 24-bit integer PCM: what most interfaces deliver. Peaks above 0 dBFS
    /// are clipped.
    #[default]
    Int24,
    /// 32-bit IEEE float PCM: keeps peaks above 0 dBFS from inputs that
    /// deliver float (32-bit float mics and receivers).
    Float32,
}

impl SampleFormat {
    pub fn bits(self) -> u16 {
        match self {
            Self::Int24 => 24,
            Self::Float32 => 32,
        }
    }

    pub fn bytes(self) -> u64 {
        u64::from(self.bits() / 8)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Int24 => "24-bit",
            Self::Float32 => "32-bit float",
        }
    }
}

const SYNC_EVERY: Duration = Duration::from_secs(1);
/// Blocks queued for the writer before new ones are dropped (~10 s at 25 Hz).
const QUEUE_BLOCKS: usize = 256;
/// A writer that accepts nothing for this long has failed (a hung card
/// blocks in the kernel and never returns an error).
const STUCK_AFTER: Duration = Duration::from_secs(2);
/// How long to wait for a take to be finalised before giving up on it.
const FINISH_WITHIN: Duration = Duration::from_secs(5);

/// Everything needed to open a take.
#[derive(Clone, Debug)]
pub struct TakeInfo {
    pub take: u32,
    pub sample_rate: u32,
    pub channels: u16,
    pub format: SampleFormat,
    /// Samples since midnight of the first sample.
    pub time_reference: u64,
    /// Timecode rate, `None` when the take was stamped from the system clock.
    pub rate: Option<(FrameRate, bool)>,
    pub track_names: Vec<String>,
    pub started: DateTime<Local>,
}

#[derive(Debug)]
pub struct TakeSummary {
    pub path: PathBuf,
    pub frames: u64,
}

pub struct Recorder {
    pub path: PathBuf,
    /// Dropping it tells the writer to finish the file.
    tx: Option<SyncSender<Vec<f32>>>,
    handle: Option<JoinHandle<io::Result<TakeSummary>>>,
    /// Samples dropped because the writer could not keep up.
    pub dropped: u64,
    /// Since when the queue has been full.
    full_since: Option<Instant>,
}

/// `<rec_dir>/<YYYY-MM-DD>/T<take>_<YYYYMMDD>_<HHMMSS>.wav`
pub fn take_path(rec_dir: &Path, take: u32, at: DateTime<Local>) -> PathBuf {
    rec_dir.join(at.format("%Y-%m-%d").to_string()).join(format!("T{take:03}_{}.wav", at.format("%Y%m%d_%H%M%S")))
}

/// The next take number over several destinations, so a take has the same
/// number (and file name) everywhere.
pub fn next_take_all(rec_dirs: &[PathBuf], today: DateTime<Local>) -> u32 {
    rec_dirs.iter().map(|d| next_take(d, today)).max().unwrap_or(1)
}

/// The next take number for today's folder (1 when empty).
pub fn next_take(rec_dir: &Path, today: DateTime<Local>) -> u32 {
    let dir = rec_dir.join(today.format("%Y-%m-%d").to_string());
    let Ok(entries) = fs::read_dir(dir) else {
        return 1;
    };
    entries
        .filter_map(|e| {
            let name = e.ok()?.file_name().into_string().ok()?;
            name.strip_prefix('T')?.split('_').next()?.parse::<u32>().ok()
        })
        .max()
        .map_or(1, |n| n + 1)
}

impl Recorder {
    /// Creates the file and writes its metadata now, so errors show up at
    /// REC rather than later; audio then goes through [`Recorder::write`].
    pub fn start(rec_dir: &Path, info: TakeInfo) -> io::Result<Self> {
        let path = take_path(rec_dir, info.take, info.started);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let file = File::create_new(&path)?;
        let sync_handle = file.try_clone()?;

        let mut writer = WaveWriter::new(file, wave_fmt(&info)).map_err(to_io)?;
        writer.write_broadcast_metadata(&bext(&info)).map_err(to_io)?;
        writer.write_ixml(ixml(&info).as_bytes()).map_err(to_io)?;
        let frames_writer = writer.audio_frame_writer().map_err(to_io)?;

        let (tx, rx) = mpsc::sync_channel(QUEUE_BLOCKS);
        let channels = usize::from(info.channels);
        let thread_path = path.clone();
        let handle = std::thread::Builder::new()
            .name("bwf-writer".into())
            .spawn(move || write_loop(rx, frames_writer, sync_handle, channels, info.format, thread_path))?;
        Ok(Self { path, tx: Some(tx), handle: Some(handle), dropped: 0, full_since: None })
    }

    /// Queues interleaved samples (whole frames). Never blocks; if the
    /// writer is behind, the block is dropped and counted.
    pub fn write(&mut self, samples: &[f32]) {
        let Some(tx) = &self.tx else { return };
        match tx.try_send(samples.to_vec()) {
            Ok(()) => self.full_since = None,
            Err(TrySendError::Full(_)) => {
                self.dropped += samples.len() as u64;
                self.full_since.get_or_insert_with(Instant::now);
            }
            Err(TrySendError::Disconnected(_)) => self.dropped += samples.len() as u64,
        }
    }

    /// The writer's error if its thread has stopped on its own (disk full,
    /// card pulled, …) or is stuck. After that, further writes are ignored.
    pub fn failure(&mut self) -> Option<io::Error> {
        if self.full_since.is_some_and(|t| t.elapsed() >= STUCK_AFTER) {
            // Let go of the thread: joining it would block as long as it does.
            self.tx = None;
            self.handle = None;
            self.full_since = None;
            return Some(io::Error::new(io::ErrorKind::TimedOut, "not accepting data"));
        }
        if !self.handle.as_ref().is_some_and(|h| h.is_finished()) {
            return None;
        }
        self.tx = None;
        let h = self.handle.take()?;
        Some(match h.join() {
            Ok(Ok(_)) => io::Error::other("writer stopped unexpectedly"),
            Ok(Err(e)) => e,
            Err(_) => io::Error::other("writer thread panicked"),
        })
    }

    /// Finishes the take and waits for the writer.
    pub fn stop(mut self) -> io::Result<TakeSummary> {
        self.finish()
    }

    fn finish(&mut self) -> io::Result<TakeSummary> {
        self.tx = None;
        let Some(h) = self.handle.take() else {
            return Err(io::Error::other("take already finished"));
        };
        // Never join a thread that may hang: this runs on the UI thread. If
        // it is only slow, it still finishes the file in the background.
        let deadline = Instant::now() + FINISH_WITHIN;
        while !h.is_finished() {
            if Instant::now() >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "disk not responding, file may be incomplete"));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        h.join().map_err(|_| io::Error::other("writer thread panicked"))?
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if self.handle.is_some() {
            let _ = self.finish();
        }
    }
}

fn write_loop(
    rx: Receiver<Vec<f32>>,
    mut frames_writer: bwavfile::AudioFrameWriter<File>,
    sync_handle: File,
    channels: usize,
    format: SampleFormat,
    path: PathBuf,
) -> io::Result<TakeSummary> {
    let mut frames = 0u64;
    let mut last_sync = Instant::now();
    loop {
        match rx.recv_timeout(SYNC_EVERY) {
            Ok(mut block) => {
                if format == SampleFormat::Int24 {
                    // Clip rather than wrap around: float input can exceed full
                    // scale, and even +1.0 is one step past the largest 24-bit value.
                    block.iter_mut().for_each(|s| *s = s.clamp(-1.0, INT24_MAX));
                }
                frames_writer.write_frames(&block).map_err(to_io)?;
                frames += (block.len() / channels) as u64;
            }
            // Everything queued has been written by now.
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if last_sync.elapsed() >= SYNC_EVERY {
            sync_handle.sync_data()?;
            last_sync = Instant::now();
        }
    }
    frames_writer.end().map_err(to_io)?;
    sync_handle.sync_all()?;
    Ok(TakeSummary { path, frames })
}

/// The `fmt` chunk: integer PCM from bwavfile, or the same layout retagged
/// as IEEE float (plain tag for mono/stereo, extensible GUID above that).
fn wave_fmt(info: &TakeInfo) -> WaveFmt {
    let bits = info.format.bits();
    let mut fmt = match info.channels {
        1 => WaveFmt::new_pcm_mono(info.sample_rate, bits),
        2 => WaveFmt::new_pcm_stereo(info.sample_rate, bits),
        n => WaveFmt::new_pcm_multichannel(info.sample_rate, bits, ((1u64 << n.min(32)) - 1) as u32),
    };
    if info.format == SampleFormat::Float32 {
        match fmt.extended_format.as_mut() {
            Some(ext) => ext.type_guid = WAVE_UUID_FLOAT,
            None => fmt.tag = WAVE_TAG_FLOAT,
        }
    }
    fmt
}

fn to_io(e: bwavfile::Error) -> io::Error {
    io::Error::other(format!("{e:?}"))
}

fn bext(info: &TakeInfo) -> Bext {
    Bext {
        description: format!("Wildtrack take {}", info.take),
        originator: "Wildtrack".into(),
        originator_reference: format!("WT{}{:03}", info.started.format("%Y%m%d%H%M%S"), info.take),
        origination_date: info.started.format("%Y-%m-%d").to_string(),
        origination_time: info.started.format("%H:%M:%S").to_string(),
        time_reference: info.time_reference,
        version: 0,
        umid: None,
        loudness_value: None,
        loudness_range: None,
        max_true_peak_level: None,
        max_momentary_loudness: None,
        max_short_term_loudness: None,
        coding_history: format!(
            "A=PCM,F={},W={},M={},T=Wildtrack\r\n",
            info.sample_rate,
            info.format.bits(),
            mode(info.channels)
        ),
    }
}

fn mode(channels: u16) -> &'static str {
    match channels {
        1 => "mono",
        2 => "stereo",
        _ => "multitrack",
    }
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn ixml(info: &TakeInfo) -> String {
    let (rate, flag) = match info.rate {
        Some((r, drop)) => (format!("{}/{}", r.num, r.den), if drop { "DF" } else { "NDF" }),
        None => ("25/1".to_string(), "NDF"),
    };
    let hi = info.time_reference >> 32;
    let lo = info.time_reference & 0xFFFF_FFFF;
    let tracks: String = info
        .track_names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            format!(
                "<TRACK><CHANNEL_INDEX>{n}</CHANNEL_INDEX><INTERLEAVE_INDEX>{n}</INTERLEAVE_INDEX><NAME>{}</NAME></TRACK>",
                escape(name),
                n = i + 1
            )
        })
        .collect();
    format!(
        concat!(
            r#"<?xml version="1.0" encoding="UTF-8"?>"#,
            "<BWFXML><IXML_VERSION>1.61</IXML_VERSION>",
            "<PROJECT>Wildtrack</PROJECT><TAPE>{tape}</TAPE><TAKE>{take}</TAKE>",
            "<SPEED><MASTER_SPEED>{rate}</MASTER_SPEED><CURRENT_SPEED>{rate}</CURRENT_SPEED>",
            "<TIMECODE_RATE>{rate}</TIMECODE_RATE><TIMECODE_FLAG>{flag}</TIMECODE_FLAG>",
            "<FILE_SAMPLE_RATE>{sr}</FILE_SAMPLE_RATE><AUDIO_BIT_DEPTH>{bits}</AUDIO_BIT_DEPTH>",
            "<DIGITIZER_SAMPLE_RATE>{sr}</DIGITIZER_SAMPLE_RATE><TIMESTAMP_SAMPLE_RATE>{sr}</TIMESTAMP_SAMPLE_RATE>",
            "<TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_HI>{hi}</TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_HI>",
            "<TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_LO>{lo}</TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_LO></SPEED>",
            "<TRACK_LIST><TRACK_COUNT>{count}</TRACK_COUNT>{tracks}</TRACK_LIST></BWFXML>"
        ),
        tape = info.started.format("%Y%m%d"),
        take = info.take,
        rate = rate,
        flag = flag,
        sr = info.sample_rate,
        bits = info.format.bits(),
        hi = hi,
        lo = lo,
        count = info.track_names.len(),
        tracks = tracks,
    )
}

/// `time_reference` for a position in frames since midnight at `rate`.
pub fn time_reference(frames: f64, rate: FrameRate, sample_rate: u32) -> u64 {
    (frames * f64::from(sample_rate) * f64::from(rate.den) / f64::from(rate.num)).round() as u64
}

/// `time_reference` from the system clock (no timecode available).
pub fn time_reference_from_clock(at: DateTime<Local>, sample_rate: u32) -> u64 {
    use chrono::Timelike;
    let t = at.time();
    let secs = f64::from(t.num_seconds_from_midnight()) + f64::from(t.nanosecond().min(999_999_999)) / 1e9;
    (secs * f64::from(sample_rate)).round() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use bwavfile::WaveReader;
    use chrono::TimeZone;

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wildtrack-rec-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    fn info(take: u32) -> TakeInfo {
        TakeInfo {
            take,
            sample_rate: 48_000,
            channels: 2,
            format: SampleFormat::Int24,
            time_reference: time_reference(910_814.0, FrameRate::FPS_25, 48_000),
            rate: Some((FrameRate::FPS_25, false)),
            track_names: vec!["DJI Mic 2".into(), "DJI Mic Mini & co".into()],
            started: Local.with_ymd_and_hms(2026, 12, 23, 10, 7, 12).unwrap(),
        }
    }

    #[test]
    fn names_and_numbers_takes() {
        let dir = temp_dir("names");
        let at = info(7).started;
        assert_eq!(
            take_path(&dir, 7, at).strip_prefix(&dir).unwrap(),
            Path::new("2026-12-23/T007_20261223_100712.wav")
        );
        assert_eq!(next_take(&dir, at), 1);
        fs::create_dir_all(dir.join("2026-12-23")).unwrap();
        fs::write(dir.join("2026-12-23/T004_20261223_090000.wav"), b"").unwrap();
        fs::write(dir.join("2026-12-23/notes.txt"), b"").unwrap();
        assert_eq!(next_take(&dir, at), 5);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn writes_a_readable_bwf_with_metadata() {
        let dir = temp_dir("bwf");
        let mut rec = Recorder::start(&dir, info(1)).unwrap();
        // 1 s of a ramp on ch1 and silence on ch2, in 10 ms blocks.
        let block: Vec<f32> = (0..480).flat_map(|i| [i as f32 / 960.0, 0.0]).collect();
        for _ in 0..100 {
            rec.write(&block);
        }
        let summary = rec.stop().unwrap();
        assert_eq!(summary.frames, 48_000);

        let mut r = WaveReader::open(&summary.path).unwrap();
        r.validate_broadcast_wave().unwrap();
        assert_eq!(r.frame_length().unwrap(), 48_000);
        let fmt = r.format().unwrap();
        assert_eq!((fmt.sample_rate, fmt.channel_count, fmt.bits_per_sample), (48_000, 2, 24));
        let bext = r.broadcast_extension().unwrap().unwrap();
        // 10:07:12:14 at 25 fps = 36432.56 s since midnight.
        assert_eq!(bext.time_reference, 1_748_762_880);
        assert_eq!(bext.origination_date, "2026-12-23");
        let mut xml = Vec::new();
        r.read_ixml(&mut xml).unwrap();
        let xml = String::from_utf8(xml).unwrap();
        assert!(xml.contains("<TIMECODE_RATE>25/1</TIMECODE_RATE>"));
        assert!(xml.contains("<NAME>DJI Mic Mini &amp; co</NAME>"));
        assert!(xml.contains("<TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_LO>1748762880<"));

        let mut frames = r.audio_frame_reader().unwrap();
        let mut buf = vec![0i32; 4];
        frames.read_frames(&mut buf).unwrap();
        assert_eq!(buf[0], 0);
        assert_eq!(buf[1], 0);
        assert!(buf[2] > 0);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn float_keeps_overs_and_int_clips_them() {
        for (format, channels) in [(SampleFormat::Float32, 2), (SampleFormat::Float32, 4), (SampleFormat::Int24, 4)] {
            let dir = temp_dir(&format!("{format:?}-{channels}"));
            let take = TakeInfo { format, channels, track_names: vec!["x".into(); channels.into()], ..info(1) };
            let mut rec = Recorder::start(&dir, take).unwrap();
            // A +6 dBFS peak, a quiet sample, and their negatives.
            let frame: Vec<f32> =
                [2.0, 0.25, -2.0, -0.25].iter().cycle().take(usize::from(channels)).copied().collect();
            for _ in 0..100 {
                rec.write(&frame);
            }
            let path = rec.stop().unwrap().path;

            let mut r = WaveReader::open(&path).unwrap();
            r.validate_broadcast_wave().unwrap();
            let fmt = r.format().unwrap();
            assert_eq!((fmt.bits_per_sample, fmt.channel_count), (format.bits(), channels));
            let mut frames = r.audio_frame_reader().unwrap();
            match format {
                SampleFormat::Float32 => {
                    assert_eq!(fmt.common_format(), bwavfile::CommonFormat::IeeeFloatPCM);
                    let mut buf = vec![0f32; usize::from(channels)];
                    frames.read_frames(&mut buf).unwrap();
                    assert_eq!(buf, frame);
                }
                SampleFormat::Int24 => {
                    assert_eq!(fmt.common_format(), bwavfile::CommonFormat::IntegerPCM);
                    let mut buf = vec![0i32; usize::from(channels)];
                    frames.read_frames(&mut buf).unwrap();
                    // The reader scales to 32 bits: full scale, not wrapped to negative.
                    assert_eq!(buf[0] >> 8, 8_388_607, "+2.0 clipped to full scale");
                    assert_eq!(buf[2] >> 8, -8_388_608, "-2.0 clipped to full scale");
                }
            }
            fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn take_numbers_agree_across_destinations() {
        let a = temp_dir("multi-a");
        let b = temp_dir("multi-b");
        let at = info(1).started;
        fs::create_dir_all(b.join("2026-12-23")).unwrap();
        fs::write(b.join("2026-12-23/T009_20261223_090000.wav"), b"").unwrap();
        assert_eq!(next_take_all(&[a.clone(), b.clone()], at), 10);
        assert_eq!(next_take_all(&[], at), 1);
        fs::remove_dir_all(&b).ok();
    }

    #[test]
    fn healthy_writer_reports_no_failure() {
        let dir = temp_dir("healthy");
        let mut rec = Recorder::start(&dir, info(2)).unwrap();
        rec.write(&[0.0; 960]);
        assert!(rec.failure().is_none());
        rec.stop().unwrap();
        fs::remove_dir_all(&dir).ok();
    }

    /// A writer whose thread hangs, as on a card that stops responding.
    #[test]
    fn a_stuck_writer_is_reported_and_never_blocks() {
        let (tx, rx) = mpsc::sync_channel(1);
        let (release, hang) = mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let _ = hang.recv();
            drop(rx);
            Err(io::Error::other("released"))
        });
        let mut rec = Recorder { path: "x".into(), tx: Some(tx), handle: Some(handle), dropped: 0, full_since: None };
        rec.write(&[0.0; 4]);
        rec.write(&[0.0; 4]);
        assert_eq!(rec.dropped, 4);
        assert!(rec.failure().is_none(), "a short hiccup is not a failure");
        rec.full_since = Instant::now().checked_sub(STUCK_AFTER);
        assert_eq!(rec.failure().unwrap().kind(), io::ErrorKind::TimedOut);
        let t = Instant::now();
        drop(rec);
        assert!(t.elapsed() < Duration::from_secs(1));
        drop(release);
    }

    #[test]
    fn refuses_to_overwrite() {
        let dir = temp_dir("overwrite");
        let a = Recorder::start(&dir, info(3)).unwrap();
        a.stop().unwrap();
        assert!(Recorder::start(&dir, info(3)).is_err());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn time_reference_handles_ntsc_rates() {
        // 01:00:00:00 at 23.976 is 3600 * 1.001 s of real time.
        let frames = (3600 * 24) as f64;
        let ntsc = FrameRate { num: 24_000, den: 1001 };
        assert_eq!(time_reference(frames, ntsc, 48_000), 172_972_800);
    }
}

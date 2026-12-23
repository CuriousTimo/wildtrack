//! Broadcast WAV recorder.
//!
//! Each take is a polyphonic BWF, 24-bit integer or 32-bit float (RF64 when
//! it grows past 4 GiB), with a `bext` chunk (`time_reference` = samples since midnight) and an `iXML`
//! chunk (frame rate, timecode, track names), which DaVinci Resolve uses to
//! place the clip on the timeline. A writer thread does the disk I/O and
//! fsyncs every second; chunk sizes are updated on every write, so a power
//! cut leaves a playable file up to the last sync.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bwavfile::{Bext, WAVE_TAG_EXTENDED, WAVE_UUID_FLOAT, WAVE_UUID_PCM, WaveFmt, WaveFmtExtended, WaveWriter};
use chrono::{DateTime, Local};

use crate::storage;
use crate::timecode::FrameRate;

/// The largest sample that fits in 24 bits (+1.0 does not).
const INT24_MAX: f32 = 8_388_607.0 / 8_388_608.0;

/// Sample format on disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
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
/// Blocks queued for the writer before new ones are dropped. The engine
/// writes one or two blocks per 20 ms tick, so this is 5 to 10 s.
const QUEUE_BLOCKS: usize = 512;
/// A writer that accepts nothing for this long has failed (a hung card
/// blocks in the kernel and never returns an error).
const STUCK_AFTER: Duration = Duration::from_secs(2);
/// How long a take may need to be finalised before giving up on it.
const FINISH_WITHIN: Duration = Duration::from_secs(10);
const MAX_CHANNELS: u16 = 32;
/// A healthy writer comes round at least every [`SYNC_EVERY`]; one that has
/// been busy for this long is shown as stalled.
pub const STALLED_AFTER: Duration = Duration::from_millis(2500);
/// Silence is written in pieces of this many frames.
const SILENCE_FRAMES: usize = 4096;

/// What goes to the writer thread.
enum Msg {
    /// Interleaved samples, whole frames.
    Block(Vec<f32>),
    /// This many samples were lost before they got here: write silence
    /// instead, so that everything after it stays at its place in time.
    Silence(u64),
}

/// Everything needed to open a take.
#[derive(Clone, Debug)]
pub struct TakeInfo {
    pub take: u32,
    /// Scene, e.g. "12A"; in the file name and the iXML.
    pub scene: Option<String>,
    /// For the iXML: the project, and the tape or roll (the date if unset).
    pub project: Option<String>,
    pub tape: Option<String>,
    pub sample_rate: u32,
    pub channels: u16,
    pub format: SampleFormat,
    /// Samples since midnight of the first sample.
    pub time_reference: u64,
    /// Timecode rate, `None` when the take was stamped from the system clock.
    pub rate: Option<(FrameRate, bool)>,
    /// Where the stamp came from, e.g. "LTC locked"; kept in the file.
    pub stamped_by: String,
    pub track_names: Vec<String>,
    pub started: DateTime<Local>,
}

#[derive(Debug)]
pub struct TakeSummary {
    #[cfg_attr(not(test), allow(dead_code))]
    pub path: PathBuf,
    pub frames: u64,
}

pub struct Recorder {
    pub path: PathBuf,
    /// Dropping it tells the writer to finish the file.
    tx: Option<SyncSender<Msg>>,
    handle: Option<JoinHandle<io::Result<TakeSummary>>>,
    /// Samples dropped because the writer could not keep up. The file gets
    /// silence in their place.
    pub dropped: u64,
    /// Samples of silence still to be sent to the writer.
    owed: u64,
    /// Since when the queue has been full.
    full_since: Option<Instant>,
    /// Gets a message once the file is open; dropped when that failed.
    opened: Receiver<()>,
    is_open: bool,
    /// When the take started, and the writer's last sign of life in ms
    /// after that.
    born: Instant,
    beat_ms: Arc<AtomicU64>,
    /// Set by [`Recorder::begin_stop`].
    stopping_since: Option<Instant>,
}

/// A take's scene (none, or e.g. "12A") and number.
pub type TakeId = (Option<String>, u32);

/// "12A T003", or "T003" without a scene.
pub fn take_label(scene: Option<&str>, take: u32) -> String {
    match scene {
        Some(s) => format!("{s} T{take:03}"),
        None => format!("T{take:03}"),
    }
}

/// `<rec_dir>/<YYYY-MM-DD>/[<scene>_]T<take>_<YYYYMMDD>_<HHMMSS>.wav`
pub fn take_path(rec_dir: &Path, scene: Option<&str>, take: u32, at: DateTime<Local>) -> PathBuf {
    let scene = scene.map_or_else(String::new, |s| format!("{s}_"));
    rec_dir
        .join(at.format("%Y-%m-%d").to_string())
        .join(format!("{scene}T{take:03}_{}.wav", at.format("%Y%m%d_%H%M%S")))
}

/// Scene and number of a take, from its file name as [`take_path`] makes it.
pub fn parse_take_name(name: &str) -> Option<TakeId> {
    let parts: Vec<&str> = name.strip_suffix(".wav")?.split('_').collect();
    let (scene, take) = match parts.as_slice() {
        [take, _, _] => (None, take),
        [scene, take, _, _] => (Some(scene.to_string()), take),
        _ => return None,
    };
    Some((scene, take.strip_prefix('T')?.parse().ok()?))
}

/// The takes in today's folder.
pub fn takes_today(rec_dir: &Path, today: DateTime<Local>) -> Vec<TakeId> {
    let dir = rec_dir.join(today.format("%Y-%m-%d").to_string());
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries.filter_map(|e| parse_take_name(&e.ok()?.file_name().into_string().ok()?)).collect()
}

impl Recorder {
    /// Starts a writer thread that creates the file and then records. Opening
    /// happens on that thread because a hung card can block it for good.
    /// Samples can be queued at once; [`Recorder::opened`] and
    /// [`Recorder::failure`] tell how it went.
    pub fn start(rec_dir: &Path, info: TakeInfo) -> io::Result<Self> {
        if !(1..=MAX_CHANNELS).contains(&info.channels) {
            let text = format!("cannot record {} channels (1 to {MAX_CHANNELS})", info.channels);
            return Err(io::Error::new(io::ErrorKind::InvalidInput, text));
        }
        let path = take_path(rec_dir, info.scene.as_deref(), info.take, info.started);
        let (tx, rx) = mpsc::sync_channel(QUEUE_BLOCKS);
        let (report_open, opened) = mpsc::channel();
        let (dir, thread_path) = (rec_dir.to_path_buf(), path.clone());
        let born = Instant::now();
        let beat_ms = Arc::new(AtomicU64::new(0));
        let beat = Beat { born, ms: beat_ms.clone() };
        let handle = std::thread::Builder::new().name("bwf-writer".into()).spawn(move || {
            let (frames_writer, sync_handle) = open_file(&dir, &thread_path, &info)?;
            if report_open.send(()).is_err() {
                // Given up on in the meantime: leave no empty take behind.
                drop(frames_writer);
                fs::remove_file(&thread_path)?;
                return Err(io::Error::new(io::ErrorKind::TimedOut, "opened too late"));
            }
            beat.now();
            write_loop(rx, frames_writer, sync_handle, usize::from(info.channels), info.format, thread_path, &beat)
        })?;
        Ok(Self {
            path,
            tx: Some(tx),
            handle: Some(handle),
            dropped: 0,
            owed: 0,
            full_since: None,
            opened,
            is_open: false,
            born,
            beat_ms,
            stopping_since: None,
        })
    }

    /// Whether the file has been created. Never blocks.
    pub fn opened(&mut self) -> bool {
        self.is_open = self.is_open || self.opened.try_recv().is_ok();
        self.is_open
    }

    /// How long ago the writer last got something done, opening included. A
    /// healthy one comes round every second, with or without audio.
    pub fn quiet_for(&self) -> Duration {
        self.born.elapsed().saturating_sub(Duration::from_millis(self.beat_ms.load(Ordering::Relaxed)))
    }

    /// Waits until the file is open, at most until `deadline`. Gives the
    /// recorder back only if it is.
    #[cfg(test)]
    pub fn wait_open(mut self, deadline: Instant) -> io::Result<Self> {
        match self.opened.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(()) => {
                self.is_open = true;
                Ok(self)
            }
            Err(RecvTimeoutError::Timeout) => {
                self.abandon();
                Err(io::Error::new(io::ErrorKind::TimedOut, "not responding"))
            }
            // The thread is on its way out with the error.
            Err(RecvTimeoutError::Disconnected) => Err(match self.finish() {
                Err(e) => e,
                Ok(_) => io::Error::other("writer stopped unexpectedly"),
            }),
        }
    }

    /// Lets go of the thread: joining it would block for as long as it does.
    fn abandon(&mut self) {
        self.tx = None;
        self.handle = None;
        self.full_since = None;
    }

    /// Queues interleaved samples (whole frames). Never blocks; if the
    /// writer is behind, the block is dropped and counted, and the file gets
    /// as much silence once the writer accepts data again.
    pub fn write(&mut self, samples: &[f32]) {
        if self.settle() {
            match self.tx.as_ref().map(|tx| tx.try_send(Msg::Block(samples.to_vec()))) {
                Some(Ok(())) => return self.full_since = None,
                Some(Err(TrySendError::Full(_))) => {
                    self.full_since.get_or_insert_with(Instant::now);
                }
                Some(Err(TrySendError::Disconnected(_))) | None => {}
            }
        }
        self.dropped += samples.len() as u64;
        self.owed += samples.len() as u64;
    }

    /// Has the file hold silence for samples that were lost before they
    /// reached the recorder (the capture buffer overflowed).
    pub fn silence(&mut self, samples: u64) {
        self.owed += samples;
        self.settle();
    }

    /// Sends the silence that is still owed; whether nothing is left.
    fn settle(&mut self) -> bool {
        if self.owed == 0 {
            return true;
        }
        match self.tx.as_ref().map(|tx| tx.try_send(Msg::Silence(self.owed))) {
            Some(Ok(())) => self.owed = 0,
            Some(Err(TrySendError::Full(_))) => {
                self.full_since.get_or_insert_with(Instant::now);
            }
            Some(Err(TrySendError::Disconnected(_))) | None => {}
        }
        self.owed == 0
    }

    /// The writer's error if its thread has stopped on its own (disk full,
    /// card pulled, …) or is stuck. After that, further writes are ignored.
    pub fn failure(&mut self) -> Option<io::Error> {
        if self.full_since.is_some_and(|t| t.elapsed() >= STUCK_AFTER) {
            self.abandon();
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

    /// Ends the take; the writer finishes the file in the background.
    pub fn begin_stop(&mut self) {
        self.tx = None;
        self.stopping_since = Some(Instant::now());
    }

    /// The result after [`Recorder::begin_stop`], once there is one. Never blocks.
    pub fn stopped(&mut self) -> Option<io::Result<TakeSummary>> {
        match &self.handle {
            Some(h) if !h.is_finished() => {
                if self.stopping_since.is_none_or(|t| t.elapsed() < FINISH_WITHIN) {
                    return None;
                }
                self.abandon();
                Some(Err(io::Error::new(io::ErrorKind::TimedOut, "disk not responding, file may be incomplete")))
            }
            Some(_) => {
                let h = self.handle.take()?;
                Some(h.join().unwrap_or_else(|_| Err(io::Error::other("writer thread panicked"))))
            }
            None => Some(Err(io::Error::other("take already finished"))),
        }
    }

    /// Ends the take and waits for the file, for a limited time.
    fn finish(&mut self) -> io::Result<TakeSummary> {
        if self.stopping_since.is_none() {
            self.begin_stop();
        }
        loop {
            if let Some(result) = self.stopped() {
                return result;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if self.handle.is_some() {
            let _ = self.finish();
        }
    }
}

/// Creates the file and writes its metadata.
fn open_file(rec_dir: &Path, path: &Path, info: &TakeInfo) -> io::Result<(bwavfile::AudioFrameWriter<File>, File)> {
    // The card may have gone since the last check.
    storage::ensure_mounted(rec_dir).map_err(io::Error::other)?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let file = File::create_new(path)?;
    let headers = || {
        let sync_handle = file.try_clone()?;
        let mut writer = WaveWriter::new(file, wave_fmt(info)).map_err(to_io)?;
        writer.write_broadcast_metadata(&bext(info)).map_err(to_io)?;
        writer.write_ixml(ixml(info).as_bytes()).map_err(to_io)?;
        Ok((writer.audio_frame_writer().map_err(to_io)?, sync_handle))
    };
    headers().inspect_err(|_| {
        // Leave no stub of a take behind (it would also use up the number).
        // On a dead card this fails too; the first error is the one to report.
        let _ = fs::remove_file(path);
    })
}

/// The writer thread's sign of life.
struct Beat {
    born: Instant,
    ms: Arc<AtomicU64>,
}

impl Beat {
    fn now(&self) {
        self.ms.store(self.born.elapsed().as_millis() as u64, Ordering::Relaxed);
    }
}

fn write_loop(
    rx: Receiver<Msg>,
    mut frames_writer: bwavfile::AudioFrameWriter<File>,
    sync_handle: File,
    channels: usize,
    format: SampleFormat,
    path: PathBuf,
    beat: &Beat,
) -> io::Result<TakeSummary> {
    let mut frames = 0u64;
    let mut last_sync = Instant::now();
    let mut zeros = Vec::new();
    loop {
        match rx.recv_timeout(SYNC_EVERY) {
            Ok(Msg::Silence(samples)) => {
                zeros.resize(SILENCE_FRAMES * channels, 0.0f32);
                let mut left = samples as usize / channels;
                while left > 0 {
                    let n = left.min(SILENCE_FRAMES);
                    frames_writer.write_frames(&zeros[..n * channels]).map_err(to_io)?;
                    frames += n as u64;
                    left -= n;
                    beat.now();
                }
            }
            Ok(Msg::Block(mut block)) => {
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
            note_rf64_frames(&sync_handle, frames)?;
            sync_handle.sync_data()?;
            last_sync = Instant::now();
        }
        beat.now();
    }
    frames_writer.end().map_err(to_io)?;
    note_rf64_frames(&sync_handle, frames)?;
    sync_handle.sync_all()?;
    Ok(TakeSummary { path, frames })
}

/// Past 4 GiB the file is RF64, whose `ds64` chunk also holds the number of
/// frames. bwavfile leaves that at zero, so it is filled in here.
#[cfg(unix)]
fn note_rf64_frames(file: &File, frames: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    /// "RF64", size, "WAVE", "ds64", size, riff size and data size come first.
    const SAMPLE_COUNT_AT: u64 = 36;
    let mut magic = [0u8; 4];
    // Positional I/O: the writer shares this file's cursor.
    file.read_exact_at(&mut magic, 0)?;
    if &magic == b"RF64" {
        file.write_all_at(&frames.to_le_bytes(), SAMPLE_COUNT_AT)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn note_rf64_frames(_file: &File, _frames: u64) -> io::Result<()> {
    Ok(())
}

/// The `fmt` chunk. Float is always written as WAVE_FORMAT_EXTENSIBLE: a
/// plain float tag needs extra fields that bwavfile does not write.
///
/// Three or more channels are separate microphones, not a surround bed, so
/// they get no speaker positions (mask 0). bwavfile's own constructor counts
/// the channels by that mask, hence the chunk is filled in by hand.
fn wave_fmt(info: &TakeInfo) -> WaveFmt {
    let (bits, n) = (info.format.bits(), info.channels);
    let float = info.format == SampleFormat::Float32;
    let mask = match n {
        1 => 0x4, // front centre
        2 => 0x3, // front left and right
        _ => 0,
    };
    if !float && n <= 2 {
        return WaveFmt::new_pcm_multichannel(info.sample_rate, bits, mask);
    }
    let bytes = bits / 8;
    WaveFmt {
        tag: WAVE_TAG_EXTENDED,
        channel_count: n,
        sample_rate: info.sample_rate,
        bytes_per_second: u32::from(bytes) * info.sample_rate * u32::from(n),
        block_alignment: bytes * n,
        bits_per_sample: bits,
        extended_format: Some(WaveFmtExtended {
            valid_bits_per_sample: bits,
            channel_mask: mask,
            type_guid: if float { WAVE_UUID_FLOAT } else { WAVE_UUID_PCM },
        }),
    }
}

/// Keeps an I/O error as it is ("No space left on device"), with its kind.
fn to_io(e: bwavfile::Error) -> io::Error {
    match e {
        bwavfile::Error::IOError(e) => e,
        other => io::Error::other(format!("{other:?}")),
    }
}

fn bext(info: &TakeInfo) -> Bext {
    Bext {
        description: match &info.scene {
            Some(scene) => format!("Scene {scene} take {}, timecode: {}", info.take, info.stamped_by),
            None => format!("Take {}, timecode: {}", info.take, info.stamped_by),
        },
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
    // Without a timecode source there is no frame rate to claim.
    let rate = info.rate.map_or_else(String::new, |(r, drop)| {
        let (rate, flag) = (format!("{}/{}", r.num, r.den), if drop { "DF" } else { "NDF" });
        format!(
            concat!(
                "<MASTER_SPEED>{rate}</MASTER_SPEED><CURRENT_SPEED>{rate}</CURRENT_SPEED>",
                "<TIMECODE_RATE>{rate}</TIMECODE_RATE><TIMECODE_FLAG>{flag}</TIMECODE_FLAG>"
            ),
            rate = rate,
            flag = flag,
        )
    });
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
            "{project}{scene}<TAPE>{tape}</TAPE><TAKE>{take}</TAKE>",
            "<NOTE>Timecode: {note}</NOTE>",
            "<SPEED>{rate}",
            "<FILE_SAMPLE_RATE>{sr}</FILE_SAMPLE_RATE><AUDIO_BIT_DEPTH>{bits}</AUDIO_BIT_DEPTH>",
            "<DIGITIZER_SAMPLE_RATE>{sr}</DIGITIZER_SAMPLE_RATE><TIMESTAMP_SAMPLE_RATE>{sr}</TIMESTAMP_SAMPLE_RATE>",
            "<TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_HI>{hi}</TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_HI>",
            "<TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_LO>{lo}</TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_LO></SPEED>",
            "<TRACK_LIST><TRACK_COUNT>{count}</TRACK_COUNT>{tracks}</TRACK_LIST></BWFXML>"
        ),
        project = info.project.as_ref().map_or_else(String::new, |p| format!("<PROJECT>{}</PROJECT>", escape(p))),
        scene = info.scene.as_ref().map_or_else(String::new, |s| format!("<SCENE>{}</SCENE>", escape(s))),
        tape = info.tape.as_ref().map_or_else(|| info.started.format("%Y%m%d").to_string(), |t| escape(t)),
        take = info.take,
        note = escape(&info.stamped_by),
        rate = rate,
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

    fn start(dir: &Path, info: TakeInfo) -> io::Result<Recorder> {
        Recorder::start(dir, info)?.wait_open(Instant::now() + Duration::from_secs(5))
    }

    /// A recorder without a thread or a file, for tests that supply their own.
    fn bare(tx: Option<SyncSender<Msg>>, handle: Option<JoinHandle<io::Result<TakeSummary>>>) -> Recorder {
        Recorder {
            path: "x".into(),
            tx,
            handle,
            dropped: 0,
            owed: 0,
            full_since: None,
            opened: mpsc::channel().1,
            is_open: false,
            born: Instant::now(),
            beat_ms: Arc::default(),
            stopping_since: None,
        }
    }

    fn info(take: u32) -> TakeInfo {
        TakeInfo {
            take,
            scene: None,
            project: None,
            tape: None,
            sample_rate: 48_000,
            channels: 2,
            format: SampleFormat::Int24,
            time_reference: time_reference(910_814.0, FrameRate::FPS_25, 48_000),
            rate: Some((FrameRate::FPS_25, false)),
            stamped_by: "LTC locked".into(),
            track_names: vec!["DJI Mic 2".into(), "DJI Mic Mini & co".into()],
            started: Local.with_ymd_and_hms(2026, 12, 23, 10, 7, 12).unwrap(),
        }
    }

    #[test]
    fn names_and_numbers_takes() {
        let dir = temp_dir("names");
        let at = info(7).started;
        assert_eq!(
            take_path(&dir, None, 7, at).strip_prefix(&dir).unwrap(),
            Path::new("2026-12-23/T007_20261223_100712.wav")
        );
        assert_eq!(
            take_path(&dir, Some("12A"), 7, at).strip_prefix(&dir).unwrap(),
            Path::new("2026-12-23/12A_T007_20261223_100712.wav")
        );
        assert!(takes_today(&dir, at).is_empty());
        fs::create_dir_all(dir.join("2026-12-23")).unwrap();
        fs::write(dir.join("2026-12-23/T004_20261223_090000.wav"), b"").unwrap();
        fs::write(dir.join("2026-12-23/T1_T002_20261223_090000.wav"), b"").unwrap();
        fs::write(dir.join("2026-12-23/notes.txt"), b"").unwrap();
        let mut takes = takes_today(&dir, at);
        takes.sort();
        assert_eq!(takes, vec![(None, 4), (Some("T1".into()), 2)], "a scene that starts with T is still a scene");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn writes_a_readable_bwf_with_metadata() {
        let dir = temp_dir("bwf");
        let mut rec = start(&dir, info(1)).unwrap();
        // 1 s of a ramp on ch1 and silence on ch2, in 10 ms blocks.
        let block: Vec<f32> = (0..480).flat_map(|i| [i as f32 / 960.0, 0.0]).collect();
        for _ in 0..100 {
            rec.write(&block);
        }
        let summary = rec.finish().unwrap();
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
            let mut rec = start(&dir, take).unwrap();
            // A +6 dBFS peak, a quiet sample, and their negatives.
            let frame: Vec<f32> =
                [2.0, 0.25, -2.0, -0.25].iter().cycle().take(usize::from(channels)).copied().collect();
            for _ in 0..100 {
                rec.write(&frame);
            }
            let path = rec.finish().unwrap().path;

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
    fn more_than_two_channels_get_no_speaker_positions() {
        for format in [SampleFormat::Int24, SampleFormat::Float32] {
            let fmt = wave_fmt(&TakeInfo { format, channels: 4, ..info(1) });
            assert_eq!(fmt.extended_format.unwrap().channel_mask, 0);
            assert_eq!((fmt.channel_count, fmt.block_alignment), (4, 4 * format.bits() / 8));
        }
        let stereo = wave_fmt(&info(1));
        assert_eq!((stereo.tag, stereo.channel_count), (1, 2));
    }

    /// What the writer could not take is replaced by silence of the same
    /// length, so the audio after it keeps its place against the timecode.
    #[test]
    fn dropped_blocks_are_owed_as_silence() {
        let (tx, rx) = mpsc::sync_channel(1);
        let mut rec = bare(Some(tx), None);
        rec.write(&[0.5; 100]); // queued
        rec.write(&[0.5; 30]); // dropped: the queue is full
        rec.silence(20); // lost before the recorder
        assert_eq!((rec.dropped, rec.owed), (30, 50));
        assert!(matches!(rx.recv().unwrap(), Msg::Block(b) if b.len() == 100));
        // The silence goes first, as soon as there is room.
        rec.silence(0);
        assert_eq!(rec.owed, 0);
        assert!(matches!(rx.recv().unwrap(), Msg::Silence(50)));
        rec.write(&[0.25; 10]);
        assert!(matches!(rx.recv().unwrap(), Msg::Block(b) if b.len() == 10));
        assert_eq!(rec.dropped, 30);
    }

    #[test]
    fn silence_takes_its_place_in_the_file() {
        let dir = temp_dir("silence");
        let path = dir.join("t.wav");
        fs::create_dir_all(&dir).unwrap();
        let take = TakeInfo { channels: 1, track_names: vec!["x".into()], ..info(1) };
        let (frames_writer, sync_handle) = open_file(&dir, &path, &take).unwrap();
        let (tx, rx) = mpsc::sync_channel(8);
        tx.send(Msg::Block(vec![0.5; 100])).unwrap();
        tx.send(Msg::Silence(5000)).unwrap();
        tx.send(Msg::Block(vec![0.25; 10])).unwrap();
        drop(tx);
        let beat = Beat { born: Instant::now(), ms: Arc::default() };
        let summary = write_loop(rx, frames_writer, sync_handle, 1, SampleFormat::Int24, path.clone(), &beat).unwrap();
        assert_eq!(summary.frames, 5110);

        let r = WaveReader::open(&path).unwrap();
        let mut frames = r.audio_frame_reader().unwrap();
        let mut buf = vec![0i32; 5110];
        frames.read_frames(&mut buf).unwrap();
        assert!(buf[..100].iter().all(|&s| s > 0));
        assert!(buf[100..5100].iter().all(|&s| s == 0), "silence where audio was lost");
        assert!(buf[5100..].iter().all(|&s| s > 0));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn healthy_writer_reports_no_failure() {
        let dir = temp_dir("healthy");
        let mut rec = start(&dir, info(2)).unwrap();
        rec.write(&[0.0; 960]);
        assert!(rec.failure().is_none());
        rec.finish().unwrap();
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
        let mut rec = bare(Some(tx), Some(handle));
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
    fn stopping_does_not_wait() {
        let (release, hang) = mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let _ = hang.recv();
            Ok(TakeSummary { path: "x".into(), frames: 7 })
        });
        let mut rec = bare(None, Some(handle));
        rec.begin_stop();
        assert!(rec.stopped().is_none());
        drop(release);
        assert_eq!(rec.finish().unwrap().frames, 7);
    }

    #[test]
    fn a_card_that_opens_too_late_gets_no_file() {
        let dir = temp_dir("late");
        let rec = Recorder::start(&dir, info(4)).unwrap();
        let path = rec.path.clone();
        // Given up on before the thread could answer: whichever way the race
        // goes, there is no half-open recorder and no empty take.
        drop(rec.wait_open(Instant::now()));
        std::thread::sleep(Duration::from_millis(300));
        if let Ok(m) = fs::metadata(&path) {
            assert!(m.len() > 0x4000, "a finished, valid file");
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_slate_goes_into_the_ixml() {
        let plain = ixml(&info(3));
        assert!(!plain.contains("<PROJECT>") && !plain.contains("<SCENE>"));
        assert!(plain.contains("<TAPE>20261223</TAPE><TAKE>3</TAKE>"));
        let take = TakeInfo {
            scene: Some("12A".into()),
            project: Some("Bos & Hei".into()),
            tape: Some("R2".into()),
            ..info(3)
        };
        let xml = ixml(&take);
        assert!(xml.contains("<PROJECT>Bos &amp; Hei</PROJECT><SCENE>12A</SCENE><TAPE>R2</TAPE><TAKE>3</TAKE>"));
        assert!(bext(&take).description.starts_with("Scene 12A take 3"));
        assert_eq!(take_label(Some("12A"), 3), "12A T003");
    }

    #[test]
    fn clock_stamped_takes_claim_no_frame_rate() {
        let xml = ixml(&TakeInfo { rate: None, stamped_by: "system clock".into(), ..info(1) });
        assert!(!xml.contains("TIMECODE_RATE") && !xml.contains("25/1"));
        assert!(xml.contains("<NOTE>Timecode: system clock</NOTE>"));
        assert!(xml.contains("<TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_LO>1748762880<"));
        assert!(Recorder::start(Path::new("x"), TakeInfo { channels: 33, ..info(1) }).is_err());
    }

    /// Writes 4.5 GB to the temp folder: run with `--ignored`.
    #[test]
    #[ignore]
    fn grows_past_4_gib_as_rf64() {
        for format in [SampleFormat::Int24, SampleFormat::Float32] {
            let dir = temp_dir(&format!("rf64-{format:?}"));
            let mut rec = start(&dir, TakeInfo { format, ..info(1) }).unwrap();
            let tx = rec.tx.clone().unwrap();
            let block: Vec<f32> = (0..480_000).flat_map(|i| [(i % 960) as f32 / 1920.0, -0.25]).collect();
            let blocks = 4_500_000_000 / (block.len() as u64 * format.bytes());
            for _ in 0..blocks {
                tx.send(Msg::Block(block.clone())).unwrap();
            }
            drop(tx);
            let done = loop {
                rec.tx = None;
                if rec.handle.as_ref().unwrap().is_finished() {
                    break rec.stopped().unwrap().unwrap();
                }
                std::thread::sleep(Duration::from_millis(50));
            };
            assert_eq!(done.frames, blocks * 480_000);
            let mut head = [0u8; 4];
            io::Read::read_exact(&mut File::open(&done.path).unwrap(), &mut head).unwrap();
            assert_eq!(&head, b"RF64");
            let mut ds64 = [0u8; 44];
            io::Read::read_exact(&mut File::open(&done.path).unwrap(), &mut ds64).unwrap();
            assert_eq!(&ds64[12..16], b"ds64");
            assert_eq!(u64::from_le_bytes(ds64[36..44].try_into().unwrap()), done.frames);
            let mut r = WaveReader::open(&done.path).unwrap();
            assert_eq!(r.frame_length().unwrap(), done.frames);
            assert_eq!(r.broadcast_extension().unwrap().unwrap().time_reference, 1_748_762_880);
            if cfg!(target_os = "macos") {
                let out = std::process::Command::new("afinfo").arg(&done.path).output().unwrap();
                println!("{}", String::from_utf8_lossy(&out.stdout));
            }
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn refuses_to_overwrite() {
        let dir = temp_dir("overwrite");
        let mut a = start(&dir, info(3)).unwrap();
        a.finish().unwrap();
        assert!(start(&dir, info(3)).is_err());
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

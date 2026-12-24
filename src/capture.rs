//! Audio capture through `cpal` into a lock-free ring buffer.
//!
//! The data callback runs on the audio thread. It only converts samples to
//! `f32`, writes them into an `rtrb` SPSC ring buffer and bumps atomic
//! counters: no allocation, no locks, no I/O, no logging. Everything else
//! happens on the reader side.
//!
//! On Linux the callback's first run asks for real-time scheduling
//! (SCHED_FIFO) itself: cpal's `realtime` feature does nothing there. Core
//! Audio's thread is real-time already.

use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    BufferSize, FromSample, I24, Sample, SampleFormat, SizedSample, StreamConfig, StreamInstant, SupportedBufferSize,
};

#[derive(Clone, Debug)]
pub struct CaptureConfig {
    /// Part of the device name; `None` for the default input.
    pub device: Option<String>,
    pub sample_rate: u32,
    /// Channel count; `None` for the device's default.
    pub channels: Option<u16>,
    /// Fixed buffer size in frames; `None` lets the backend choose.
    pub buffer_frames: Option<u32>,
    /// Ring buffer length in seconds.
    pub ring_secs: f32,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self { device: None, sample_rate: 48_000, channels: None, buffer_frames: None, ring_secs: 10.0 }
    }
}

/// Counters written by the audio thread, read anywhere.
#[derive(Default, Debug)]
pub struct Stats {
    /// Frames (samples per channel) delivered by the device.
    pub frames: AtomicU64,
    /// Samples lost because the ring buffer was full (reader too slow).
    pub dropped: AtomicU64,
    /// Callbacks whose capture time jumped past the expected time: the
    /// device or backend lost audio (an xrun) before it reached us.
    pub gaps: AtomicU64,
    /// Stream errors reported by the backend.
    pub errors: AtomicU64,
    pub callbacks: AtomicU64,
    /// Whether the audio thread runs with real-time priority: [`RT_PENDING`]
    /// before its first callback, then 0 for yes or the OS error number.
    pub realtime: AtomicI32,
    /// When the last block arrived, in ns after [`Capture::epoch`].
    last_block_ns: AtomicU64,
    /// Odd while a block is going into the ring buffer, so a reader can tell
    /// that the buffer's fill and `last_block_ns` belong together.
    writing: AtomicU64,
}

pub const RT_PENDING: i32 = -1;
/// SCHED_FIFO priority of the audio thread: above everything ordinary, below
/// the kernel's own real-time threads. `pi-setup.sh` allows up to 95.
#[cfg(target_os = "linux")]
const RT_PRIORITY: i32 = 70;

/// Asks for real-time scheduling for the calling thread. Returns 0 or the
/// OS error number. One system call, made once per stream.
#[cfg(target_os = "linux")]
fn make_realtime() -> i32 {
    // SAFETY: `sched_param` is plain data, and the call only reads it and
    // changes the scheduling of the calling thread.
    unsafe {
        let mut param: libc::sched_param = std::mem::zeroed();
        param.sched_priority = RT_PRIORITY;
        libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_FIFO, &param)
    }
}

#[cfg(not(target_os = "linux"))]
fn make_realtime() -> i32 {
    0
}

pub struct Capture {
    pub device_name: String,
    /// The backend's own id of the device, e.g. `hw:CARD=Device,DEV=0`.
    pub device_id: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub format: SampleFormat,
    pub buffer: BufferSize,
    /// Interleaved `f32` samples; always whole frames.
    pub consumer: rtrb::Consumer<f32>,
    pub stats: Arc<Stats>,
    /// Backend errors, moved here without allocating or locking: ALSA reports
    /// them from the real-time thread.
    errors: rtrb::Consumer<cpal::Error>,
    epoch: Instant,
    _stream: cpal::Stream,
}

impl Capture {
    /// The next backend error, if any.
    pub fn take_error(&mut self) -> Option<cpal::Error> {
        self.errors.pop().ok()
    }

    /// When the last block of audio arrived; `None` before the first.
    pub fn last_block(&self) -> Option<Instant> {
        let ns = self.stats.last_block_ns.load(Ordering::Acquire);
        (ns > 0).then(|| self.epoch + Duration::from_nanos(ns))
    }

    /// Samples ready to read, and when the last of them arrived. Two streams
    /// read in the same tick differ by up to a block; this tells how much.
    pub fn available(&self) -> (usize, Instant) {
        loop {
            let before = self.stats.writing.load(Ordering::Acquire);
            if before.is_multiple_of(2) {
                let slots = self.consumer.slots();
                let at = self.stats.last_block_ns.load(Ordering::Acquire);
                // Unchanged: no block came in between the two reads.
                if self.stats.writing.load(Ordering::Acquire) == before {
                    return (slots, self.epoch + Duration::from_nanos(at));
                }
            }
            // A block takes microseconds to go in.
            std::thread::yield_now();
        }
    }
}

/// One input device as `wildtrack devices` lists it.
pub struct InputInfo {
    pub name: String,
    /// What `--audio-device` can name exactly, e.g. `hw:CARD=Device,DEV=0`.
    pub id: String,
    pub is_default: bool,
    pub default_config: Option<String>,
    pub configs: Vec<String>,
}

/// Names of the audio inputs, each once, without probing their formats: for
/// a list to choose from. A name picks the card's first PCM, its `hw:` one
/// (see `pick_device`). ALSA's `null` device is no input. Empty when the
/// audio system cannot be asked.
pub fn input_names() -> Vec<String> {
    let host = cpal::default_host();
    host.input_devices().map(unique_names).unwrap_or_default()
}

/// Names of the audio outputs, the same way as [`input_names`]: so they
/// can be given a description.
pub fn output_names() -> Vec<String> {
    let host = cpal::default_host();
    host.output_devices().map(unique_names).unwrap_or_default()
}

fn unique_names(devices: impl Iterator<Item = cpal::Device>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for d in devices.filter(|d| device_id(d) != "null") {
        let name = d.to_string();
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

pub fn list_inputs() -> Result<Vec<InputInfo>, Box<dyn Error>> {
    let host = cpal::default_host();
    let default_name = host.default_input_device().map(|d| d.to_string());
    let mut out = Vec::new();
    for device in host.input_devices()? {
        let name = device.to_string();
        let default_config = device
            .default_input_config()
            .ok()
            .map(|c| format!("{} ch, {} Hz, {:?}", c.channels(), c.sample_rate(), c.sample_format()));
        let configs = device
            .supported_input_configs()
            .map(|cs| {
                cs.map(|c| {
                    format!(
                        "{} ch, {}–{} Hz, {:?}, buffer {}",
                        c.channels(),
                        c.min_sample_rate(),
                        c.max_sample_rate(),
                        c.sample_format(),
                        buffer_text(c.buffer_size())
                    )
                })
                .collect()
            })
            .unwrap_or_default();
        let (is_default, id) = (default_name.as_deref() == Some(&name), device_id(&device));
        out.push(InputInfo { is_default, name, id, default_config, configs });
    }
    Ok(out)
}

fn buffer_text(b: &SupportedBufferSize) -> String {
    match b {
        SupportedBufferSize::Range { min, max } => format!("{min}–{max}"),
        SupportedBufferSize::Unknown => "?".into(),
    }
}

/// Preferred sample formats, best first.
fn format_rank(f: SampleFormat) -> u8 {
    match f {
        SampleFormat::F32 => 4,
        SampleFormat::I32 => 3,
        SampleFormat::I24 => 2,
        SampleFormat::I16 => 1,
        _ => 0,
    }
}

fn device_id(device: &cpal::Device) -> String {
    device.id().map(|id| id.id().to_string()).unwrap_or_default()
}

/// Which of `devices` (name, id) the user means by `wanted`: the device
/// with exactly that id, else the first whose id starts with it, else the
/// first whose name contains it. On ALSA every PCM of a card (`hw:`,
/// `plughw:`, `sysdefault:`, …) has the same name; only the id tells them
/// apart.
fn pick_device(devices: &[(String, String)], wanted: &str) -> Option<usize> {
    let by = |f: &dyn Fn(&(String, String)) -> bool| devices.iter().position(f);
    by(&|(_, id)| id == wanted)
        .or_else(|| by(&|(_, id)| id.starts_with(wanted)))
        .or_else(|| by(&|(name, _)| name.contains(wanted)))
}

/// The `plughw:` twin of a bare `hw:` device: the same card, but ALSA
/// converts the sample format.
fn converting_twin(devices: &[(String, String)], id: &str) -> Option<usize> {
    let twin = format!("plughw:{}", id.strip_prefix("hw:")?);
    devices.iter().position(|(_, id)| *id == twin)
}

/// Whether cpal can open the device in at least one sample format. An error
/// (busy, unplugged) says nothing about formats, so that counts as yes.
fn has_usable_format(device: &cpal::Device) -> bool {
    device.supported_input_configs().map_or(true, |mut cs| cs.any(|c| format_rank(c.sample_format()) > 0))
}

pub fn open(cfg: &CaptureConfig) -> Result<Capture, Box<dyn Error>> {
    let host = cpal::default_host();
    let device = match &cfg.device {
        None => host.default_input_device().ok_or("no default input device")?,
        Some(wanted) => {
            let mut devices: Vec<cpal::Device> = host.input_devices()?.collect();
            let names: Vec<_> = devices.iter().map(|d| (d.to_string(), device_id(d))).collect();
            let mut i = pick_device(&names, wanted)
                .ok_or_else(|| format!("no input device matching \"{wanted}\" (see `wildtrack devices`)"))?;
            // cpal cannot read packed 24-bit (S24_3LE), the only format of
            // the DJI receiver: its `hw:` device then has no format at all.
            if let Some(twin) = converting_twin(&names, &names[i].1)
                && !has_usable_format(&devices[i])
            {
                i = twin;
            }
            devices.swap_remove(i)
        }
    };
    let device_name = device.to_string();
    let device_id = device_id(&device);
    let channels = match cfg.channels {
        Some(c) => c,
        None => device.default_input_config()?.channels(),
    };

    let rate = cfg.sample_rate;
    let supported = device
        .supported_input_configs()?
        .filter(|c| {
            c.channels() == channels
                && (c.min_sample_rate()..=c.max_sample_rate()).contains(&rate)
                && format_rank(c.sample_format()) > 0
        })
        .max_by_key(|c| format_rank(c.sample_format()))
        .ok_or_else(|| format!("{device_name}: no {channels}-channel config at {rate} Hz"))?
        .with_sample_rate(rate);

    let buffer = match (cfg.buffer_frames, supported.buffer_size()) {
        (None, _) => BufferSize::Default,
        (Some(n), SupportedBufferSize::Range { min, max }) if !(*min..=*max).contains(&n) => {
            return Err(format!("buffer {n} outside the device range {min}–{max}").into());
        }
        (Some(n), _) => BufferSize::Fixed(n),
    };
    let config = StreamConfig { channels, sample_rate: rate, buffer_size: buffer };

    // Capacity in whole frames, so reads and writes never split a frame.
    let ring_frames = ((rate as f32 * cfg.ring_secs) as usize).max(1024);
    let (producer, consumer) = rtrb::RingBuffer::new(ring_frames * channels as usize);
    let stats = Arc::new(Stats::default());
    let (error_tx, errors) = rtrb::RingBuffer::new(16);
    let epoch = Instant::now();
    let writer = Writer::new(producer, stats.clone(), channels, rate, epoch);

    let format = supported.sample_format();
    let stream = match format {
        SampleFormat::F32 => build::<f32>(&device, config, writer, &stats, error_tx),
        SampleFormat::I32 => build::<i32>(&device, config, writer, &stats, error_tx),
        SampleFormat::I24 => build::<I24>(&device, config, writer, &stats, error_tx),
        SampleFormat::I16 => build::<i16>(&device, config, writer, &stats, error_tx),
        other => return Err(format!("unsupported sample format {other:?}").into()),
    }?;
    stream.play()?;

    Ok(Capture {
        device_name,
        device_id,
        sample_rate: rate,
        channels,
        format,
        buffer,
        consumer,
        stats,
        errors,
        epoch,
        _stream: stream,
    })
}

fn build<T>(
    device: &cpal::Device,
    config: StreamConfig,
    mut writer: Writer,
    stats: &Arc<Stats>,
    mut errors: rtrb::Producer<cpal::Error>,
) -> Result<cpal::Stream, cpal::Error>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let stats = stats.clone();
    device.build_input_stream::<T, _, _>(
        config,
        move |data: &[T], info| writer.write(data, info.timestamp().capture),
        move |err| {
            stats.errors.fetch_add(1, Ordering::Relaxed);
            let _ = errors.push(err); // full: `stats.errors` still counts it
        },
        None,
    )
}

/// The audio-thread side. Everything in `write` is allocation- and lock-free.
struct Writer {
    producer: rtrb::Producer<f32>,
    stats: Arc<Stats>,
    channels: usize,
    sample_rate: u32,
    expected_next: Option<StreamInstant>,
    epoch: Instant,
    asked_realtime: bool,
}

impl Writer {
    fn new(producer: rtrb::Producer<f32>, stats: Arc<Stats>, channels: u16, sample_rate: u32, epoch: Instant) -> Self {
        stats.realtime.store(RT_PENDING, Ordering::Relaxed);
        Self {
            producer,
            stats,
            channels: channels as usize,
            sample_rate,
            expected_next: None,
            epoch,
            asked_realtime: false,
        }
    }

    fn write<T>(&mut self, data: &[T], capture: StreamInstant)
    where
        T: Sample,
        f32: FromSample<T>,
    {
        if !self.asked_realtime {
            self.asked_realtime = true;
            self.stats.realtime.store(make_realtime(), Ordering::Relaxed);
        }
        let frames = data.len() / self.channels;
        let block = Duration::from_nanos(frames as u64 * 1_000_000_000 / u64::from(self.sample_rate));

        // A capture time well past where this block should start means audio
        // went missing upstream. Allow half a block (min 3 ms) of jitter.
        if let Some(expected) = self.expected_next {
            let tolerance = (block / 2).max(Duration::from_millis(3));
            if capture.checked_duration_since(expected).is_some_and(|late| late > tolerance) {
                self.stats.gaps.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.expected_next = capture.checked_add(block);

        // Write whole frames only; whatever does not fit is counted as dropped.
        let fit = self.producer.slots().min(frames * self.channels) / self.channels * self.channels;
        self.stats.writing.fetch_add(1, Ordering::AcqRel);
        if let Ok(chunk) = self.producer.write_chunk_uninit(fit) {
            chunk.fill_from_iter(data[..fit].iter().map(|&s| f32::from_sample(s)));
        }
        let dropped = frames * self.channels - fit;
        if dropped > 0 {
            self.stats.dropped.fetch_add(dropped as u64, Ordering::Relaxed);
        }
        self.stats.last_block_ns.store(self.epoch.elapsed().as_nanos() as u64, Ordering::Release);
        self.stats.writing.fetch_add(1, Ordering::AcqRel);
        self.stats.frames.fetch_add(frames as u64, Ordering::Relaxed);
        self.stats.callbacks.fetch_add(1, Ordering::Relaxed);
    }
}

/// Per-channel peak tracker for the reader side.
pub struct Peaks {
    peaks: Vec<f32>,
}

impl Peaks {
    pub fn new(channels: u16) -> Self {
        Self { peaks: vec![0.0; channels as usize] }
    }

    pub fn update(&mut self, interleaved: &[f32]) {
        let ch = self.peaks.len();
        for (i, s) in interleaved.iter().enumerate() {
            let p = &mut self.peaks[i % ch];
            *p = p.max(s.abs());
        }
    }

    /// Peaks in dBFS since the last call, then resets.
    pub fn take_dbfs(&mut self) -> Vec<f32> {
        let out = self.peaks.iter().map(|p| 20.0 * p.max(1e-6).log10()).collect();
        self.peaks.iter_mut().for_each(|p| *p = 0.0);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn writer(capacity_frames: usize, channels: u16) -> (Writer, rtrb::Consumer<f32>, Arc<Stats>) {
        let (p, c) = rtrb::RingBuffer::new(capacity_frames * channels as usize);
        let stats = Arc::new(Stats::default());
        (Writer::new(p, stats.clone(), channels, 48_000, Instant::now()), c, stats)
    }

    fn at_ms(ms: u64) -> StreamInstant {
        StreamInstant::new(ms / 1000, ((ms % 1000) * 1_000_000) as u32)
    }

    #[test]
    fn converts_and_passes_whole_frames() {
        let (mut w, mut c, stats) = writer(1024, 2);
        w.write(&[i16::MAX, 0, i16::MIN, 16384], at_ms(0));
        let mut out = [0.0f32; 4];
        c.pop_entire_slice(&mut out).unwrap();
        assert!((out[0] - 1.0).abs() < 1e-3 && out[1] == 0.0);
        assert!((out[2] + 1.0).abs() < 1e-6 && (out[3] - 0.5).abs() < 1e-6);
        assert_eq!(stats.frames.load(Ordering::Relaxed), 2);
        assert_eq!(stats.dropped.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn full_ring_drops_whole_frames() {
        let (mut w, c, stats) = writer(3, 2); // room for 3 frames
        w.write(&[0.1f32; 10], at_ms(0)); // 5 frames
        assert_eq!(c.slots(), 6);
        assert_eq!(stats.dropped.load(Ordering::Relaxed), 4);
        assert_eq!(stats.frames.load(Ordering::Relaxed), 5);
    }

    #[test]
    fn detects_capture_gaps() {
        let (mut w, _c, stats) = writer(48_000, 1);
        let block = [0.0f32; 480]; // 10 ms
        w.write(&block, at_ms(0));
        w.write(&block, at_ms(10));
        w.write(&block, at_ms(21)); // 1 ms jitter: fine
        assert_eq!(stats.gaps.load(Ordering::Relaxed), 0);
        w.write(&block, at_ms(60)); // 29 ms missing
        assert_eq!(stats.gaps.load(Ordering::Relaxed), 1);
        w.write(&block, at_ms(70));
        assert_eq!(stats.gaps.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn device_is_picked_by_id_before_name() {
        let d = |name: &str, id: &str| (name.to_string(), id.to_string());
        let devices = [
            d("Wireless Mic Rx, USB Audio", "sysdefault:CARD=Rx"),
            d("Wireless Mic Rx, USB Audio", "plughw:CARD=Rx,DEV=0"),
            d("Wireless Mic Rx, USB Audio", "hw:CARD=Rx,DEV=0"),
            d("rockchip-rk809", "hw:CARD=rockchiprk809,DEV=0"),
        ];
        assert_eq!(pick_device(&devices, "hw:CARD=Rx,DEV=0"), Some(2));
        assert_eq!(pick_device(&devices, "hw:CARD=Rx"), Some(2));
        assert_eq!(pick_device(&devices, "plughw:CARD=Rx"), Some(1));
        assert_eq!(pick_device(&devices, "Wireless"), Some(0));
        assert_eq!(pick_device(&devices, "rk809"), Some(3));
        assert_eq!(pick_device(&devices, "nothing"), None);
    }

    #[test]
    fn only_a_bare_hw_device_has_a_converting_twin() {
        let d = |id: &str| ("Wireless Mic Rx, USB Audio".to_string(), id.to_string());
        let devices = [d("hw:CARD=Rx,DEV=0"), d("plughw:CARD=Rx,DEV=0"), d("hw:CARD=2,DEV=0")];
        assert_eq!(converting_twin(&devices, "hw:CARD=Rx,DEV=0"), Some(1));
        assert_eq!(converting_twin(&devices, "hw:CARD=2,DEV=0"), None);
        assert_eq!(converting_twin(&devices, "plughw:CARD=Rx,DEV=0"), None);
        assert_eq!(converting_twin(&devices, "BuiltInMicrophoneDevice"), None);
    }

    #[test]
    fn arrival_time_belongs_to_the_reported_fill() {
        let (mut w, c, stats) = writer(1024, 1);
        w.write(&[0.0f32; 16], at_ms(0));
        assert_eq!(stats.writing.load(Ordering::Relaxed) % 2, 0);
        assert_eq!(c.slots(), 16);
        assert!(stats.last_block_ns.load(Ordering::Relaxed) > 0);
    }

    #[test]
    fn peaks_per_channel() {
        let mut p = Peaks::new(2);
        p.update(&[0.5, -0.1, -1.0, 0.0]);
        let db = p.take_dbfs();
        assert!((db[0] - 0.0).abs() < 0.01);
        assert!((db[1] + 20.0).abs() < 0.01);
        assert!(p.take_dbfs()[0] < -100.0);
    }
}

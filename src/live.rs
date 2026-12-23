//! Live source: real devices behind the TUI.
//!
//! The UI tick drains the capture ring buffers (lock-free, so the audio
//! thread is never blocked), updates meters and feeds the LTC decoder.
//! DJI USB polling runs on its own thread because bus scans can be slow.
//! A stream that stops delivering audio is reopened every 2 s.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use chrono::Local;

use crate::ble_explore::hex;
use crate::ble_tc::{self, BleClock, BleConfig, BleUpdate, Jam, Layout};
use crate::capture::{self, Capture, CaptureConfig};
use crate::dji::{self, DjiControl, DjiEvent};
use crate::ltc::{self, LtcEvent, LtcFrame, LtcInput};
use crate::meters::{Meter, Reading};
use crate::recorder::{self, Recorder, SampleFormat, TakeInfo};
use crate::state::{
    BleLink, ChannelMeter, Command, DestState, DestStatus, DjiStatus, Level, MicInStatus, Recording, Snapshot, Source,
    TcLock, TcSource, TxStatus,
};
use crate::timecode::{FrameRate, Timecode};

const STALL_AFTER: Duration = Duration::from_secs(1);
const RETRY_EVERY: Duration = Duration::from_secs(2);
const DJI_POLL: Duration = Duration::from_millis(500);
const STORAGE_POLL: Duration = Duration::from_secs(2);
/// A destination that has not answered for this long is not used.
const STORAGE_SILENT: Duration = Duration::from_secs(10);
const LOSS_REPORT_EVERY: Duration = Duration::from_secs(2);

/// One DJI poll result: events plus the status of every receiver.
type DjiUpdate = (Vec<DjiEvent>, Vec<(String, dji_device::DeviceStatus)>);

#[derive(Clone, Debug)]
pub struct LiveConfig {
    /// Main audio input (the DJI receiver).
    pub audio: CaptureConfig,
    /// Separate input carrying LTC (the RK809 mic in); `None` to take LTC
    /// from `ltc_channel` of the main input.
    pub ltc_device: Option<String>,
    /// One-based LTC channel; `None` disables LTC.
    pub ltc_channel: Option<u8>,
    /// Where takes are written (`<dir>/<date>/T001_….wav`). Every take
    /// goes to all of them at once; one failing does not stop the others.
    pub rec_dirs: Vec<PathBuf>,
    pub format: SampleFormat,
    /// BLE timecode; `None` disables it.
    pub ble: Option<BleConfig>,
}

/// A take being written to one or more destinations.
struct Take {
    /// Writers still running, with their index into `rec_dirs`.
    writers: Vec<(usize, Recorder)>,
    /// Destinations that failed during this take.
    failed: Vec<usize>,
    /// The input's running totals when the take started.
    losses_before: Losses,
}

/// Audio lost before it reached the recorder, since the program started.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Losses {
    /// Samples that did not fit in the ring buffer.
    dropped: u64,
    /// Interruptions reported by the device timing (xruns).
    gaps: u64,
}

/// What the watcher thread of one destination last reported.
struct Dest {
    rx: mpsc::Receiver<Option<u64>>,
    free_bytes: Option<u64>,
    reported: bool,
    last_report: Instant,
}

impl Dest {
    /// Watches free space on its own thread: a hung card blocks these calls,
    /// and that must not stall the audio path.
    fn watch(dir: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel();
        // If this fails, the destination counts as silent and is not used.
        let _ = std::thread::Builder::new().name("storage".into()).spawn(move || {
            // Created up front, so "not writable" means just that.
            let _ = std::fs::create_dir_all(&dir);
            while tx.send(fs4::available_space(&dir).ok()).is_ok() {
                std::thread::sleep(STORAGE_POLL);
            }
        });
        Self::new(rx)
    }

    fn new(rx: mpsc::Receiver<Option<u64>>) -> Self {
        Self { rx, free_bytes: None, reported: false, last_report: Instant::now() }
    }

    fn poll(&mut self, now: Instant) {
        while let Ok(free) = self.rx.try_recv() {
            self.free_bytes = free;
            self.reported = true;
            self.last_report = now;
        }
    }

    /// Safe to touch from this thread: it answered recently and exists.
    fn usable(&self, now: Instant) -> bool {
        (!self.reported || self.free_bytes.is_some())
            && now.saturating_duration_since(self.last_report) < STORAGE_SILENT
    }
}

pub struct Live {
    snap: Snapshot,
    audio: Slot,
    ltc_slot: Option<Slot>,
    meters: Vec<Meter>,
    ltc_meter: Meter,
    ltc: Option<LtcState>,
    ble: Option<BleState>,
    dji_rx: mpsc::Receiver<DjiUpdate>,
    last_tick: Instant,
    rec_dirs: Vec<PathBuf>,
    format: SampleFormat,
    take: Option<Take>,
    /// Day `snap.next_take` counts for; numbering restarts each day.
    take_day: chrono::NaiveDate,
    /// One per entry in `rec_dirs`.
    dests: Vec<Dest>,
}

impl Live {
    pub fn new(cfg: LiveConfig) -> Self {
        let ltc_slot = cfg.ltc_device.as_ref().map(|dev| {
            Slot::new("LTC input", CaptureConfig { device: Some(dev.clone()), channels: None, ..cfg.audio.clone() })
        });
        let ltc = cfg.ltc_channel.map(|channel| LtcState::new(channel, cfg.ltc_device.is_none()));

        let (tx, dji_rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("dji".into())
            .spawn(move || {
                let mut ctl = DjiControl::usb();
                loop {
                    if tx.send(ctl.poll(Instant::now())).is_err() {
                        break;
                    }
                    std::thread::sleep(DJI_POLL);
                }
            })
            .expect("spawn dji thread");

        let mut snap = empty_snapshot();
        snap.push_event(Level::Info, "Live mode");
        if ltc.is_none() {
            snap.push_event(Level::Info, "LTC disabled (use --ltc-channel)");
        }
        if cfg.ble.is_none() {
            snap.push_event(Level::Info, "BLE timecode disabled (use --ble)");
        }
        snap.rec_format = cfg.format.label();
        snap.rec_dir = match cfg.rec_dirs.as_slice() {
            [one] => one.display().to_string(),
            dirs => format!("{} destinations", dirs.len()),
        };
        snap.next_take = recorder::next_take_all(&cfg.rec_dirs, Local::now());
        if cfg.rec_dirs.is_empty() {
            snap.push_event(Level::Error, "No recording destination (use --rec-dir)");
        }

        Self {
            snap,
            audio: Slot::new("Audio input", cfg.audio),
            ltc_slot,
            meters: (0..2).map(|_| Meter::default()).collect(),
            ltc_meter: Meter::default(),
            ltc,
            ble: cfg.ble.map(BleState::new),
            dji_rx,
            last_tick: Instant::now(),
            dests: cfg.rec_dirs.iter().cloned().map(Dest::watch).collect(),
            rec_dirs: cfg.rec_dirs,
            format: cfg.format,
            take: None,
            take_day: Local::now().date_naive(),
        }
    }

    fn tick(&mut self) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick);
        self.last_tick = now;
        let Self { snap, audio, ltc_slot, meters, ltc_meter, ltc, ble, dji_rx, take, rec_dirs, dests, .. } = self;
        dests.iter_mut().for_each(|d| d.poll(now));

        // (Re)open streams; reset what depends on their format.
        if let Some((rate, ch)) = audio.service(now, snap) {
            *meters = (0..ch).map(|_| Meter::default()).collect();
            if let Some(l) = ltc.as_mut().filter(|l| l.from_audio) {
                l.reset(rate, ch, snap);
            }
        }
        if let Some(slot) = ltc_slot.as_mut()
            && let Some((rate, ch)) = slot.service(now, snap)
            && let Some(l) = ltc.as_mut()
        {
            l.reset(rate, ch, snap);
        }

        // The take ends if its input went away (it may come back in another format).
        if audio.cap.is_none()
            && let Some(t) = take.take()
        {
            snap.recording = None;
            snap.push_event(Level::Error, "Recording stopped: audio input lost");
            finish_take(t, rec_dirs, audio.losses, snap);
            snap.next_take += 1;
        }

        // Drain audio into the take, meters (and LTC when it rides on the main input).
        audio.drain(|part, ch| {
            if let Some(t) = take.as_mut() {
                t.writers.iter_mut().for_each(|(_, w)| w.write(part));
            }
            for (i, &s) in part.iter().enumerate() {
                meters[i % ch].add(s);
            }
            if let Some(l) = ltc.as_mut().filter(|l| l.from_audio) {
                l.feed(part, snap);
            }
        });
        if let Some(slot) = ltc_slot.as_mut() {
            slot.drain(|part, ch| {
                if let Some(l) = ltc.as_mut() {
                    let pick = usize::from(l.channel) - 1;
                    part.iter().skip(pick).step_by(ch).for_each(|&s| ltc_meter.add(s));
                    l.feed(part, snap);
                }
            });
        }

        // A destination that fails (card pulled, disk full) drops out; the
        // take goes on as long as one is left.
        if let Some(t) = take.as_mut() {
            let before = t.writers.len();
            t.writers.retain_mut(|(d, w)| match w.failure() {
                None => true,
                Some(e) => {
                    t.failed.push(*d);
                    snap.push_event(Level::Error, format!("Destination {} failed: {e}", rec_dirs[*d].display()));
                    false
                }
            });
            if t.writers.is_empty() {
                *take = None;
                snap.recording = None;
                snap.push_event(Level::Error, "Recording stopped: every destination failed");
                snap.next_take += 1;
            } else if t.writers.len() < before {
                let n = t.writers.len();
                snap.push_event(
                    Level::Warn,
                    format!("Take continues on {n} destination{}", if n == 1 { "" } else { "s" }),
                );
            }
        }

        // DJI updates from the poller thread; keep the latest status.
        let mut dji_status = None;
        while let Ok((events, statuses)) = dji_rx.try_recv() {
            for e in events {
                let (level, text) = match e {
                    DjiEvent::Attached(id) => (Level::Info, format!("DJI receiver attached ({id})")),
                    DjiEvent::Detached(id) => (Level::Error, format!("DJI receiver detached ({id})")),
                    DjiEvent::StereoApplied(_) => (Level::Info, "DJI receiver switched to Stereo".into()),
                    DjiEvent::StereoFailed { error, .. } => (Level::Error, format!("DJI Stereo failed: {error}")),
                    DjiEvent::PermissionDenied => {
                        (Level::Error, "DJI receiver: no USB permission (run `wildtrack dji` for the udev rule)".into())
                    }
                };
                snap.push_event(level, text);
            }
            dji_status = Some(statuses.first().map(|(_, s)| dji::to_ui(s)).unwrap_or_else(disconnected_dji));
        }
        if let Some(d) = dji_status {
            snap.dji = d;
        }

        // Meter rows: one per audio channel, plus the LTC input if separate.
        let readings: Vec<Reading> = meters.iter_mut().map(|m| m.finish(dt)).collect();
        snap.channels = readings
            .into_iter()
            .enumerate()
            .map(|(i, r)| {
                let tx = snap.dji.tx.get(i).filter(|t| snap.dji.connected && t.link);
                let name = match tx {
                    Some(t) => format!("CH{} {}", i + 1, t.name),
                    None => format!("CH{}", i + 1),
                };
                row(name, r)
            })
            .collect();
        if ltc_slot.is_some() {
            snap.channels.push(row("LTC in".into(), ltc_meter.finish(dt)));
        }

        // Timecode sources.
        if let Some(l) = ltc.as_mut() {
            let (lock, timecode, rate) = l.now(now);
            snap.ltc.lock = lock;
            snap.ltc.timecode = timecode;
            snap.ltc.rate = rate;
        }
        if let Some(b) = ble.as_mut() {
            b.drain(snap);
            if let Some(clock) = &b.clock {
                (snap.ble.lock, snap.ble.timecode) = clock.now(now);
                snap.ble.rate = clock.rate();
            }
        }
        // Only between two live sources; a freewheeling one says nothing about sync.
        snap.ltc_ble_offset_ms = if snap.ltc.lock == TcLock::Locked && snap.ble.lock == TcLock::Locked {
            let a = ltc.as_mut().and_then(|l| l.frames_now(now)).map(|(f, rate, _)| f / rate.fps());
            let b = ble.as_ref().and_then(|b| b.frames_now(now)).map(|(f, rate, _)| f / rate.fps());
            a.zip(b).map(|(a, b)| offset_ms(a, b))
        } else {
            None
        };

        let (rate, ch) = audio.cap.as_ref().map_or((48_000, 2), |c| (c.sample_rate, c.channels));
        let bytes_per_sec = u64::from(rate) * u64::from(ch) * self.format.bytes();
        let failed = |i: &usize| take.as_ref().is_some_and(|t| t.failed.contains(i));
        snap.destinations = rec_dirs
            .iter()
            .enumerate()
            .map(|(i, dir)| DestStatus {
                path: dir.display().to_string(),
                free_secs: dests[i].free_bytes.map(|b| b / bytes_per_sec),
                state: if take.as_ref().is_some_and(|t| t.writers.iter().any(|(d, _)| *d == i)) {
                    DestState::Recording
                } else if failed(&i) {
                    DestState::Failed
                } else if !dests[i].reported || !dests[i].usable(now) {
                    DestState::Unavailable
                } else {
                    DestState::Ready
                },
            })
            .collect();
        // The header shows the tightest destination still in use.
        snap.storage_left_secs = snap
            .destinations
            .iter()
            .filter(|d| matches!(d.state, DestState::Ready | DestState::Recording))
            .filter_map(|d| d.free_secs)
            .min();

        let (mic_slot, mic_open) = match ltc_slot.as_ref() {
            Some(s) => (s, s.cap.is_some()),
            None => (&*audio, audio.cap.is_some()),
        };
        snap.mic_in = MicInStatus {
            device: mic_slot.cap.as_ref().map_or_else(|| "not open".into(), |c| c.device_name.clone()),
            sample_rate: mic_slot.cap.as_ref().map_or(0, |c| c.sample_rate),
            open: mic_open,
        };
    }
}

impl Live {
    fn start_take(&mut self) {
        let Some(cap) = self.audio.cap.as_ref() else {
            self.snap.push_event(Level::Warn, "REC: no audio input open");
            return;
        };
        let (sample_rate, channels) = (cap.sample_rate, cap.channels);
        let started = Local::now();
        let now = Instant::now();
        let usable: Vec<bool> = self.dests.iter().map(|d| d.usable(now)).collect();
        // Never lower than the UI shows; an unusable destination is not asked.
        let reachable: Vec<PathBuf> =
            self.rec_dirs.iter().zip(&usable).filter(|(_, ok)| **ok).map(|(d, _)| d.clone()).collect();
        let take = recorder::next_take_all(&reachable, started);
        let take = if started.date_naive() == self.take_day { take.max(self.snap.next_take) } else { take };
        self.take_day = started.date_naive();

        // Stamp in the order of the UI's master: a locked source (LTC first),
        // then a freewheeling one, else the system clock.
        // The take's first sample is the next one drained, so the stamp is
        // for the moment of the last drain.
        let now = self.last_tick;
        let ltc = self.ltc.as_mut().and_then(|l| l.frames_now(now));
        let ble = self.ble.as_ref().and_then(|b| b.frames_now(now));
        let ble_first = self.snap.ltc.lock != TcLock::Locked && self.snap.ble.lock == TcLock::Locked;
        let stamp = if ble_first { ble.or(ltc) } else { ltc.or(ble) };
        let (time_reference, rate, tc_text) = match stamp {
            Some((frames, rate, drop)) => (
                recorder::time_reference(ltc::wrap_day(frames, rate, drop), rate, sample_rate),
                Some((rate, drop)),
                format!("{} ({} fps)", ltc::timecode_at(frames, rate, drop), rate.label()),
            ),
            None => {
                self.snap.push_event(Level::Warn, "REC without timecode: stamped from the system clock");
                (
                    recorder::time_reference_from_clock(started, sample_rate),
                    None,
                    started.format("%H:%M:%S").to_string(),
                )
            }
        };
        if stamp.is_some() && self.snap.ltc.lock != TcLock::Locked && self.snap.ble.lock != TcLock::Locked {
            self.snap.push_event(Level::Warn, "REC on freewheeling timecode: no source is locked");
        }
        let assumed = self.ltc.as_ref().and_then(|l| l.last_frame).filter(|f| f.rate_assumed && !ble_first);
        if let Some(f) = assumed {
            let ntsc = if f.rate.nominal() == 24 { "23.976" } else { "29.97" };
            self.snap.push_event(
                Level::Error,
                format!("REC stamped as {} fps before the rate was measured: wrong if LTC is {ntsc}", f.rate.label()),
            );
        }
        let dji = &self.snap.dji;
        let track_names = (0..usize::from(channels))
            .map(|i| match dji.tx.get(i).filter(|t| dji.connected && t.link) {
                Some(t) => t.name.clone(),
                None => format!("CH{}", i + 1),
            })
            .collect();

        let format = self.format;
        let info = TakeInfo { take, sample_rate, channels, format, time_reference, rate, track_names, started };
        let mut writers = Vec::new();
        let mut failed = Vec::new();
        for (d, dir) in self.rec_dirs.iter().enumerate() {
            if !usable[d] {
                self.snap.push_event(Level::Error, format!("REC on {} skipped: not writable", dir.display()));
                failed.push(d);
                continue;
            }
            match Recorder::start(dir, info.clone()) {
                Ok(rec) => {
                    self.snap.push_event(Level::Info, format!("  → {}", rec.path.display()));
                    writers.push((d, rec));
                }
                Err(e) => {
                    self.snap.push_event(Level::Error, format!("REC on {} failed: {e}", dir.display()));
                    failed.push(d);
                }
            }
        }
        if writers.is_empty() {
            self.snap.push_event(Level::Error, "REC failed: no destination could be opened");
            return;
        }
        let (n, total) = (writers.len(), self.rec_dirs.len());
        self.snap.push_event(
            Level::Info,
            format!(
                "REC T{take:03} {} at {tc_text}, time_reference {time_reference}, on {n}/{total} destinations",
                format.label()
            ),
        );
        self.snap.recording = Some(Recording { take, started: Instant::now() });
        self.snap.next_take = take;
        self.take = Some(Take { writers, failed, losses_before: self.audio.losses });
    }
}

/// Closes a take on every destination still writing and reports each.
fn finish_take(take: Take, rec_dirs: &[PathBuf], losses: Losses, snap: &mut Snapshot) {
    let dropped = losses.dropped - take.losses_before.dropped;
    let gaps = losses.gaps - take.losses_before.gaps;
    if dropped > 0 || gaps > 0 {
        snap.push_event(Level::Error, format!("Take has holes: {dropped} samples dropped, {gaps} input gaps"));
    }
    for (d, rec) in take.writers {
        let dir = rec_dirs[d].display().to_string();
        let dropped = rec.dropped;
        match rec.stop() {
            Ok(sum) => {
                let file = sum.path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                snap.push_event(Level::Info, format!("STOP {file}: {} frames on {dir}", sum.frames));
            }
            Err(e) => snap.push_event(Level::Error, format!("STOP on {dir} failed: {e}")),
        }
        if dropped > 0 {
            snap.push_event(Level::Error, format!("Take on {dir} lost {dropped} samples (disk too slow)"));
        }
    }
    for d in take.failed {
        snap.push_event(Level::Warn, format!("Take incomplete on {} (destination failed)", rec_dirs[d].display()));
    }
}

impl Source for Live {
    fn snapshot(&mut self) -> &Snapshot {
        self.tick();
        &self.snap
    }

    fn command(&mut self, cmd: Command) {
        match cmd {
            Command::ToggleRecord => match self.take.take() {
                Some(t) => {
                    self.snap.recording = None;
                    finish_take(t, &self.rec_dirs, self.audio.losses, &mut self.snap);
                    self.snap.next_take += 1;
                }
                None => self.start_take(),
            },
            Command::Mark => {
                let at = self.snap.master().and_then(|m| m.timecode).map_or("no timecode".into(), |t| t.to_string());
                self.snap.push_event(Level::Info, format!("MARK at {at}"));
            }
            Command::SimulateFault(_) => {}
        }
    }
}

fn row(name: String, r: Reading) -> ChannelMeter {
    ChannelMeter { name, rms_db: r.rms_db, peak_db: r.peak_db, peak_hold_db: r.peak_hold_db, clipped: r.clipped }
}

fn disconnected_dji() -> DjiStatus {
    DjiStatus {
        connected: false,
        stereo: false,
        gain_db: None,
        tx: std::array::from_fn(|_| TxStatus { name: String::new(), battery_pct: None, link: false }),
    }
}

fn empty_snapshot() -> Snapshot {
    let tc = |name, device| TcSource { name, device, lock: TcLock::NoSignal, timecode: None, rate: FrameRate::FPS_25 };
    Snapshot {
        recording: None,
        next_take: 1,
        storage_left_secs: None,
        rec_dir: String::new(),
        rec_format: "24-bit",
        channels: Vec::new(),
        ltc: tc("LTC", "Deity TC-1"),
        ble: tc("BLE", "UltraSync BLUE"),
        ltc_ble_offset_ms: None,
        dji: disconnected_dji(),
        mic_in: MicInStatus { device: "not open".into(), sample_rate: 0, open: false },
        ble_link: BleLink { connected: false, rssi_dbm: None },
        destinations: Vec::new(),
        events: Default::default(),
        demo: false,
    }
}

/// One capture stream with stall detection and reopen.
struct Slot {
    label: &'static str,
    cfg: CaptureConfig,
    cap: Option<Capture>,
    last_frames: u64,
    last_progress: Instant,
    next_retry: Instant,
    last_open_error: Option<String>,
    /// Running totals over all streams this slot has had open.
    losses: Losses,
    /// Counters of the current stream already added to `losses`.
    stream_losses: Losses,
    /// Totals at the last event about them.
    reported: Losses,
    next_loss_report: Instant,
}

impl Slot {
    fn new(label: &'static str, cfg: CaptureConfig) -> Self {
        let now = Instant::now();
        Self {
            label,
            cfg,
            cap: None,
            last_frames: 0,
            last_progress: now,
            next_retry: now,
            last_open_error: None,
            losses: Losses::default(),
            stream_losses: Losses::default(),
            reported: Losses::default(),
            next_loss_report: now,
        }
    }

    /// Checks the stream; returns `(rate, channels)` when it was just opened.
    fn service(&mut self, now: Instant, snap: &mut Snapshot) -> Option<(u32, usize)> {
        if let Some(cap) = &self.cap {
            if let Some(err) = cap.last_error.lock().ok().and_then(|mut e| e.take()) {
                snap.push_event(Level::Warn, format!("{}: {err}", self.label));
            }
            let current = Losses {
                dropped: cap.stats.dropped.load(Ordering::Relaxed),
                gaps: cap.stats.gaps.load(Ordering::Relaxed),
            };
            self.losses.dropped += current.dropped - self.stream_losses.dropped;
            self.losses.gaps += current.gaps - self.stream_losses.gaps;
            self.stream_losses = current;
            if self.losses != self.reported && now >= self.next_loss_report {
                let dropped = self.losses.dropped - self.reported.dropped;
                let gaps = self.losses.gaps - self.reported.gaps;
                snap.push_event(
                    Level::Error,
                    format!("{}: audio lost ({dropped} samples dropped, {gaps} gaps)", self.label),
                );
                self.reported = self.losses;
                self.next_loss_report = now + LOSS_REPORT_EVERY;
            }
            let frames = cap.stats.frames.load(Ordering::Relaxed);
            if frames != self.last_frames {
                self.last_frames = frames;
                self.last_progress = now;
            } else if now.duration_since(self.last_progress) > STALL_AFTER {
                snap.push_event(Level::Error, format!("{} stopped ({}), reopening", self.label, cap.device_name));
                self.cap = None;
                self.next_retry = now + RETRY_EVERY;
            }
            return None;
        }
        if now < self.next_retry {
            return None;
        }
        match capture::open(&self.cfg) {
            Ok(cap) => {
                snap.push_event(
                    Level::Info,
                    format!(
                        "{}: {}, {} Hz, {} ch, buffer {:?}",
                        self.label, cap.device_name, cap.sample_rate, cap.channels, cap.buffer
                    ),
                );
                let fmt = (cap.sample_rate, usize::from(cap.channels));
                self.last_frames = 0;
                self.stream_losses = Losses::default();
                self.last_progress = now;
                self.last_open_error = None;
                self.cap = Some(cap);
                Some(fmt)
            }
            Err(e) => {
                let msg = e.to_string();
                if self.last_open_error.as_deref() != Some(msg.as_str()) {
                    snap.push_event(Level::Error, format!("{}: {msg}", self.label));
                    self.last_open_error = Some(msg);
                }
                self.next_retry = now + RETRY_EVERY;
                None
            }
        }
    }

    /// Hands every available block of interleaved samples to `f`.
    fn drain(&mut self, mut f: impl FnMut(&[f32], usize)) {
        let Some(cap) = self.cap.as_mut() else { return };
        let available = cap.consumer.slots();
        if available == 0 {
            return;
        }
        let ch = usize::from(cap.channels);
        if let Ok(chunk) = cap.consumer.read_chunk(available) {
            let (a, b) = chunk.as_slices();
            for part in [a, b] {
                if !part.is_empty() {
                    f(part, ch);
                }
            }
            chunk.commit_all();
        }
    }
}

/// LTC decoding plus a wall-clock freewheel after loss.
struct LtcState {
    channel: u8,
    from_audio: bool,
    input: Option<LtcInput>,
    last_frame: Option<LtcFrame>,
    /// Last known position while locked: (when, frames since midnight).
    anchor: Option<(Instant, f64)>,
    rate_reported: bool,
}

impl LtcState {
    fn new(channel: u8, from_audio: bool) -> Self {
        Self { channel, from_audio, input: None, last_frame: None, anchor: None, rate_reported: false }
    }

    fn reset(&mut self, rate: u32, channels: usize, snap: &mut Snapshot) {
        if usize::from(self.channel) > channels {
            snap.push_event(Level::Error, format!("LTC channel {} not in a {channels}-channel input", self.channel));
            self.input = None;
            return;
        }
        self.input = Some(LtcInput::new(rate, channels as u16, self.channel));
        self.rate_reported = false;
    }

    fn feed(&mut self, part: &[f32], snap: &mut Snapshot) {
        let Some(input) = self.input.as_mut() else {
            return;
        };
        let events = match input.push(part) {
            Ok(e) => e,
            Err(e) => {
                snap.push_event(Level::Error, format!("LTC decoder: {e}"));
                return;
            }
        };
        for e in events {
            match e {
                LtcEvent::Locked => snap.push_event(Level::Info, "LTC locked"),
                LtcEvent::Lost => {
                    self.rate_reported = false;
                    snap.push_event(Level::Warn, "LTC lost, freewheeling");
                }
                LtcEvent::Jump(f) => {
                    self.last_frame = Some(f);
                    snap.push_event(Level::Warn, format!("LTC jumped to {}", f.timecode));
                }
                LtcEvent::Frame(f) => {
                    if f.rate_confirmed && !self.rate_reported {
                        self.rate_reported = true;
                        let drop = if f.drop_frame { " drop-frame" } else { "" };
                        snap.push_event(Level::Info, format!("LTC rate {} fps{drop}", f.rate.label()));
                    }
                    self.last_frame = Some(f);
                }
            }
        }
    }

    /// Current position as (frames since midnight, rate, drop-frame), if any.
    fn frames_now(&mut self, now: Instant) -> Option<(f64, FrameRate, bool)> {
        let rate = self.last_frame.map_or(FrameRate::FPS_25, |f| f.rate);
        let drop = self.last_frame.is_some_and(|f| f.drop_frame);
        if let Some(input) = self.input.as_ref().filter(|i| i.locked())
            && let Some(frames) = input.frames_at_sample(input.samples_decoded())
        {
            self.anchor = Some((now, frames));
            return Some((frames, rate, drop));
        }
        let (at, frames) = self.anchor?;
        let fps = f64::from(rate.num) / f64::from(rate.den);
        Some((frames + now.duration_since(at).as_secs_f64() * fps, rate, drop))
    }

    fn now(&mut self, now: Instant) -> (TcLock, Option<Timecode>, FrameRate) {
        let rate = self.last_frame.map_or(FrameRate::FPS_25, |f| f.rate);
        let drop = self.last_frame.is_some_and(|f| f.drop_frame);
        if let Some(input) = self.input.as_ref().filter(|i| i.locked()) {
            match input.frames_at_sample(input.samples_decoded()) {
                Some(frames) => {
                    self.anchor = Some((now, frames));
                    return (TcLock::Locked, Some(ltc::timecode_at(frames, rate, drop)), rate);
                }
                None => return (TcLock::Locked, self.last_frame.map(|f| f.timecode), rate),
            }
        }
        match self.anchor {
            Some((at, frames)) => {
                let elapsed = now.duration_since(at).as_secs_f64();
                let fps = f64::from(rate.num) / f64::from(rate.den);
                (TcLock::Freewheel, Some(ltc::timecode_at(frames + elapsed * fps, rate, drop)), rate)
            }
            None => (TcLock::NoSignal, None, rate),
        }
    }
}

/// LTC minus BLE in ms, both in seconds since midnight, across midnight too.
fn offset_ms(ltc: f64, ble: f64) -> f32 {
    const DAY: f64 = 86_400.0;
    (((ltc - ble + DAY / 2.0).rem_euclid(DAY) - DAY / 2.0) * 1000.0) as f32
}

/// BLE timecode: the client thread's messages and the clock they jam.
struct BleState {
    rx: mpsc::Receiver<BleUpdate>,
    layout: Option<Layout>,
    clock: Option<BleClock>,
    packets: u64,
    undecodable: u64,
}

impl BleState {
    fn new(cfg: BleConfig) -> Self {
        Self::with_receiver(ble_tc::spawn(cfg.target), cfg.layout)
    }

    fn with_receiver(rx: mpsc::Receiver<BleUpdate>, layout: Option<Layout>) -> Self {
        Self { rx, clock: layout.as_ref().map(BleClock::new), layout, packets: 0, undecodable: 0 }
    }

    fn drain(&mut self, snap: &mut Snapshot) {
        while let Ok(update) = self.rx.try_recv() {
            match update {
                BleUpdate::Event(level, text) => snap.push_event(level, text),
                BleUpdate::Link { connected, rssi_dbm } => {
                    snap.ble_link = BleLink { connected, rssi_dbm };
                    if let Some(c) = self.clock.as_mut() {
                        c.set_connected(connected);
                    }
                }
                BleUpdate::Packet { at, data } => self.packet(at, &data, snap),
            }
        }
    }

    fn packet(&mut self, at: Instant, data: &[u8], snap: &mut Snapshot) {
        self.packets += 1;
        let (Some(layout), Some(clock)) = (&self.layout, self.clock.as_mut()) else {
            // Show the first few raw; `wildtrack ble dump` is for real captures.
            if self.packets <= 3 {
                snap.push_event(Level::Info, format!("BLE packet: {}", hex(data)));
            }
            if self.packets == 3 {
                snap.push_event(Level::Warn, "BLE layout unknown: capture with `ble dump`, then set --ble-layout");
            }
            return;
        };
        match layout.decode(data) {
            Some(tc) => match clock.jam(at, tc) {
                Jam::First => snap.push_event(Level::Info, format!("BLE timecode {tc}")),
                Jam::Jumped(frames) => {
                    snap.push_event(Level::Warn, format!("BLE re-jammed to {tc} ({frames:+.1} frames)"));
                }
                Jam::Slewed => {}
            },
            None => {
                self.undecodable += 1;
                if self.undecodable == 1 {
                    snap.push_event(Level::Warn, format!("BLE packet does not fit --ble-layout: {}", hex(data)));
                }
            }
        }
    }

    fn frames_now(&self, now: Instant) -> Option<(f64, FrameRate, bool)> {
        let c = self.clock.as_ref()?;
        Some((c.frames_at(now)?, c.rate(), c.drop_frame()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_or_missing_destinations_are_not_used() {
        let (tx, rx) = mpsc::channel();
        let mut d = Dest::new(rx);
        let t0 = d.last_report;
        assert!(d.usable(t0), "not reported yet: give it a chance");
        assert!(!d.usable(t0 + STORAGE_SILENT), "hung from the start");
        tx.send(Some(1_000)).unwrap();
        d.poll(t0);
        assert!(d.usable(t0) && !d.usable(t0 + STORAGE_SILENT));
        tx.send(None).unwrap();
        d.poll(t0);
        assert!(!d.usable(t0));
    }

    #[test]
    fn offset_is_signed_and_wraps_at_midnight() {
        assert!((offset_ms(10.0, 9.98) - 20.0).abs() < 0.01);
        assert!((offset_ms(0.01, 86_399.99) - 20.0).abs() < 0.01);
    }

    #[test]
    fn ble_packets_drive_the_clock_and_link() {
        let (tx, rx) = mpsc::channel();
        let mut ble = BleState::with_receiver(rx, Some(Layout::parse("h=0,m=1,s=2,f=3").unwrap()));
        let mut snap = empty_snapshot();
        let t0 = Instant::now();
        tx.send(BleUpdate::Link { connected: true, rssi_dbm: Some(-60) }).unwrap();
        tx.send(BleUpdate::Packet { at: t0, data: vec![99, 0, 0, 0] }).unwrap();
        tx.send(BleUpdate::Packet { at: t0, data: vec![10, 7, 12, 14] }).unwrap();
        ble.drain(&mut snap);
        assert!(snap.ble_link.connected);
        assert_eq!(ble.undecodable, 1);
        assert_eq!(ble.clock.as_ref().unwrap().now(t0).0, TcLock::Locked);
        assert_eq!(ble.frames_now(t0).unwrap().0, 910_814.0);
        tx.send(BleUpdate::Link { connected: false, rssi_dbm: None }).unwrap();
        ble.drain(&mut snap);
        assert_eq!(ble.clock.as_ref().unwrap().now(t0).0, TcLock::Freewheel);
    }

    #[test]
    fn ltc_freewheels_from_last_anchor() {
        let mut l = LtcState::new(1, true);
        let t0 = Instant::now();
        assert_eq!(l.now(t0).0, TcLock::NoSignal);
        // As if locked at 10:00:00:00 (25 fps), then lost.
        l.anchor = Some((t0, (10 * 3600 * 25) as f64));
        let (lock, tc, _) = l.now(t0 + Duration::from_millis(2_040));
        assert_eq!(lock, TcLock::Freewheel);
        assert_eq!(tc.unwrap().to_string(), "10:00:02:01");
    }

    /// Records a 2 s take from a real input: set WILDTRACK_AUDIO and run
    /// with `--ignored`. The take goes to the system temp folder.
    #[test]
    #[ignore]
    fn records_a_live_take() {
        let dir = std::env::temp_dir().join(format!("wildtrack-live-{}", std::process::id()));
        let mut live = Live::new(LiveConfig {
            audio: crate::capture::CaptureConfig {
                device: std::env::var("WILDTRACK_AUDIO").ok(),
                ..Default::default()
            },
            ltc_device: None,
            ltc_channel: None,
            rec_dirs: vec![dir.join("a"), dir.join("b")],
            format: SampleFormat::Float32,
            ble: None,
        });
        let run = |live: &mut Live, ms: u64| {
            let end = Instant::now() + Duration::from_millis(ms);
            while Instant::now() < end {
                live.snapshot();
                std::thread::sleep(Duration::from_millis(40));
            }
        };
        run(&mut live, 1000);
        live.command(Command::ToggleRecord);
        assert!(live.snapshot().recording.is_some());
        run(&mut live, 2000);
        live.command(Command::ToggleRecord);
        let events: Vec<String> = live.snapshot().events.iter().map(|e| e.text.clone()).collect();
        for e in &events {
            println!("{e}");
        }
        let stop = events.iter().find(|e| e.starts_with("STOP T001")).expect("no STOP event");
        let frames: u64 = stop.split(": ").nth(1).unwrap().split(' ').next().unwrap().parse().unwrap();
        assert!((90_000..=100_000).contains(&frames), "{frames} frames for 2 s");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_snapshot_has_no_master() {
        let s = empty_snapshot();
        assert!(s.master().is_none());
        assert!(!s.demo);
        assert_eq!(s.ltc.lock, TcLock::NoSignal);
    }
}

//! Live source: real devices behind the TUI.
//!
//! Each tick drains the capture ring buffers (lock-free, so the audio
//! thread is never blocked), updates meters and feeds the LTC decoder. The
//! ticks come from the engine thread (`engine.rs`), not from a UI.
//! DJI USB polling runs on its own thread because bus scans can be slow.
//! A stream that stops delivering audio is reopened every 2 s.
//!
//! Nothing here may block for long: the ring buffers hold 10 s of audio.
//! Storage checks and file I/O run on their own threads; this thread only
//! reads their latest reports and waits a bounded time when a take opens.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use chrono::{Local, NaiveDate};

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
use crate::storage::{self, Dest};
use crate::timecode::{FrameRate, Timecode};

const STALL_AFTER: Duration = Duration::from_secs(1);
const RETRY_EVERY: Duration = Duration::from_secs(2);
const DJI_POLL: Duration = Duration::from_millis(500);
const LOSS_REPORT_EVERY: Duration = Duration::from_secs(2);
/// How long REC waits for the files to open; far below the ring buffer length.
const OPEN_WITHIN: Duration = Duration::from_millis(1500);
/// How long the start waits for the drives' first reports (take numbers).
const FIRST_REPORT_WITHIN: Duration = Duration::from_millis(500);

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
    /// Writers still running.
    writers: Vec<Writer>,
    /// Destinations (indices into `dests`) that failed during this take.
    failed: Vec<usize>,
    /// The input's running totals when the take started.
    losses_before: Losses,
    next_drop_report: Instant,
}

struct Writer {
    /// Index into `dests`.
    dest: usize,
    rec: Recorder,
    /// `rec.dropped` at the last event about it.
    reported_dropped: u64,
}

/// Audio lost before it reached the recorder, since the program started.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Losses {
    /// Samples that did not fit in the ring buffer.
    dropped: u64,
    /// Interruptions reported by the device timing (xruns).
    gaps: u64,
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
    format: SampleFormat,
    take: Option<Take>,
    /// Stopped takes whose files are still being finished.
    closing: Vec<Writer>,
    /// The input went away during a take: record again when it is back.
    resume: bool,
    /// The last take started in this run.
    last_take: Option<(NaiveDate, u32)>,
    /// One per `--rec-dir`.
    dests: Vec<Dest>,
    /// Destinations whose failure has been reported.
    dest_bad: Vec<bool>,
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
        // The drives' first reports carry the take numbers already on them.
        let mut dests: Vec<Dest> = cfg.rec_dirs.iter().cloned().map(Dest::watch).collect();
        let deadline = Instant::now() + FIRST_REPORT_WITHIN;
        dests.iter_mut().for_each(|d| d.wait_first(deadline));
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
            dest_bad: vec![false; dests.len()],
            dests,
            format: cfg.format,
            take: None,
            closing: Vec::new(),
            resume: false,
            last_take: None,
        }
    }

    fn tick(&mut self) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick);
        self.last_tick = now;
        let mut resume_now = false;
        let Self {
            snap,
            audio,
            ltc_slot,
            meters,
            ltc_meter,
            ltc,
            ble,
            dji_rx,
            take,
            closing,
            resume,
            last_take,
            dests,
            dest_bad,
            ..
        } = self;

        // Destinations: report when one goes away or comes back.
        for (d, bad) in dests.iter_mut().zip(dest_bad.iter_mut()) {
            d.poll(now);
            match d.status(now) {
                Ok(_) if *bad => {
                    *bad = false;
                    snap.push_event(Level::Info, format!("Destination {} is back", d.dir.display()));
                }
                Err(why) if !*bad && why != "checking" => {
                    *bad = true;
                    snap.push_event(Level::Error, format!("Destination {}: {why}", d.dir.display()));
                }
                _ => {}
            }
        }

        // (Re)open streams; reset what depends on their format.
        if let Some((rate, ch)) = audio.service(now, snap) {
            *meters = (0..ch).map(|_| Meter::default()).collect();
            if let Some(l) = ltc.as_mut().filter(|l| l.from_audio) {
                l.reset(rate, ch, snap);
            }
            resume_now = *resume;
        }
        if let Some(slot) = ltc_slot.as_mut()
            && let Some((rate, ch)) = slot.service(now, snap)
            && let Some(l) = ltc.as_mut()
        {
            l.reset(rate, ch, snap);
        }

        // The take ends if its input went away: it may come back in another
        // format, so recording resumes in a new take.
        if audio.cap.is_none()
            && let Some(t) = take.take()
        {
            snap.recording = None;
            snap.push_event(Level::Error, "Recording stopped: audio input lost. It resumes when the input is back");
            stop_take(t, audio.losses, closing, dests, snap);
            *resume = true;
        }
        snap.rec_waiting = *resume;

        // Drain audio into the take, meters (and LTC when it rides on the main input).
        audio.drain(|part, ch| {
            if let Some(t) = take.as_mut() {
                t.writers.iter_mut().for_each(|w| w.rec.write(part));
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
            t.writers.retain_mut(|w| match w.rec.failure() {
                None => true,
                Some(e) => {
                    t.failed.push(w.dest);
                    let dir = dests[w.dest].dir.display();
                    snap.push_event(Level::Error, format!("Destination {dir} failed: {e}"));
                    false
                }
            });
            if now >= t.next_drop_report {
                for w in t.writers.iter_mut().filter(|w| w.rec.dropped > w.reported_dropped) {
                    let lost = w.rec.dropped - w.reported_dropped;
                    let dir = dests[w.dest].dir.display();
                    snap.push_event(Level::Error, format!("Destination {dir} is too slow: {lost} samples lost"));
                    w.reported_dropped = w.rec.dropped;
                    t.next_drop_report = now + LOSS_REPORT_EVERY;
                }
            }
            if let Some(rec) = snap.recording.as_mut() {
                rec.holes = audio.losses != t.losses_before || t.writers.iter().any(|w| w.rec.dropped > 0);
            }
            if t.writers.is_empty() {
                *take = None;
                snap.recording = None;
                snap.push_event(Level::Error, "Recording stopped: every destination failed");
            } else if t.writers.len() < before {
                let n = t.writers.len();
                snap.push_event(
                    Level::Warn,
                    format!("Take continues on {n} destination{}", if n == 1 { "" } else { "s" }),
                );
            }
        }

        // Stopped takes report once their files are finished.
        closing.retain_mut(|w| {
            let Some(result) = w.rec.stopped() else { return true };
            let dir = dests[w.dest].dir.display();
            match result {
                Ok(sum) => {
                    let file = w.rec.path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                    snap.push_event(Level::Info, format!("STOP {file}: {} frames on {dir}", sum.frames));
                }
                Err(e) => snap.push_event(Level::Error, format!("STOP on {dir} failed: {e}")),
            }
            if w.rec.dropped > w.reported_dropped {
                let lost = w.rec.dropped - w.reported_dropped;
                snap.push_event(Level::Error, format!("Take on {dir} lost {lost} samples (disk too slow)"));
            }
            false
        });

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

        // Timecode sources. The LTC position belongs to the moment its last
        // sample arrived, which is not this tick's `now`.
        if let Some(l) = ltc.as_mut() {
            let stream = ltc_slot.as_ref().map_or(audio.drained_at, |s| s.drained_at);
            l.update(stream.unwrap_or(now), now);
            let (lock, timecode, rate) = l.now(now);
            snap.ltc.lock = lock;
            snap.ltc.timecode = timecode;
            snap.ltc.rate = rate;
            snap.ltc.rate_assumed = l.last_frame.is_some_and(|f| f.rate_assumed);
            snap.ltc.free_secs = l.lost_since.filter(|_| lock == TcLock::Freewheel).map(|t| (now - t).as_secs());
        }
        if let Some(b) = ble.as_mut() {
            b.drain(snap);
            if let Some(clock) = &b.clock {
                (snap.ble.lock, snap.ble.timecode) = clock.now(now);
                snap.ble.rate = clock.rate();
                let free = snap.ble.lock == TcLock::Freewheel;
                snap.ble.free_secs = clock.since_jam(now).filter(|_| free).map(|d| d.as_secs());
            }
        }
        // Only between two live sources; a freewheeling one says nothing about sync.
        snap.ltc_ble_offset_ms = if snap.ltc.lock == TcLock::Locked && snap.ble.lock == TcLock::Locked {
            let a = ltc.as_ref().and_then(|l| l.frames_at(now)).map(|(f, rate, _)| f / rate.fps());
            let b = ble.as_ref().and_then(|b| b.frames_now(now)).map(|(f, rate, _)| f / rate.fps());
            a.zip(b).map(|(a, b)| offset_ms(a, b))
        } else {
            None
        };

        let (rate, ch) = audio.cap.as_ref().map_or((48_000, 2), |c| (c.sample_rate, c.channels));
        let bytes_per_sec = u64::from(rate) * u64::from(ch) * self.format.bytes();
        snap.destinations = dests
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let status = d.status(now);
                DestStatus {
                    path: d.dir.display().to_string(),
                    free_secs: status.ok().map(|r| r.free_bytes / bytes_per_sec),
                    state: if take.as_ref().is_some_and(|t| t.writers.iter().any(|w| w.dest == i)) {
                        DestState::Recording
                    } else if take.as_ref().is_some_and(|t| t.failed.contains(&i)) {
                        DestState::Failed
                    } else if status.is_err() {
                        DestState::Unavailable
                    } else {
                        DestState::Ready
                    },
                    note: status.err().unwrap_or_default().to_string(),
                }
            })
            .collect();
        // The header shows the tightest destination still in use.
        snap.storage_left_secs = snap
            .destinations
            .iter()
            .filter(|d| matches!(d.state, DestState::Ready | DestState::Recording))
            .filter_map(|d| d.free_secs)
            .min();
        if take.is_none() {
            snap.next_take = storage::next_take(dests, *last_take, Local::now().date_naive(), now);
        }

        let (mic_slot, mic_open) = match ltc_slot.as_ref() {
            Some(s) => (s, s.cap.is_some()),
            None => (&*audio, audio.cap.is_some()),
        };
        snap.mic_in = MicInStatus {
            device: mic_slot.cap.as_ref().map_or_else(|| "not open".into(), |c| c.device_name.clone()),
            sample_rate: mic_slot.cap.as_ref().map_or(0, |c| c.sample_rate),
            open: mic_open,
        };

        if resume_now {
            self.resume = false;
            self.snap.rec_waiting = false;
            self.snap.push_event(Level::Info, "Audio input is back: resuming in a new take");
            self.start_take();
        }
    }
}

impl Live {
    fn start_take(&mut self) {
        let Some(cap) = self.audio.cap.as_ref() else {
            self.snap.push_event(Level::Warn, "REC: no audio input open");
            return;
        };
        let (sample_rate, channels) = (cap.sample_rate, cap.channels);
        // The take's first sample is the one after the last sample drained,
        // so everything is stamped for the moment that one arrived.
        let now = Instant::now();
        let t0 = self.audio.drained_at.unwrap_or(self.last_tick);
        let since = chrono::Duration::from_std(now.saturating_duration_since(t0)).unwrap_or_default();
        let started = Local::now() - since;
        let take = storage::next_take(&self.dests, self.last_take, started.date_naive(), now);

        // Stamp in the order of the UI's master: a locked source (LTC first),
        // then a freewheeling one, else the system clock.
        let ltc = self.ltc.as_ref().and_then(|l| l.frames_at(t0)).map(|s| (&self.snap.ltc, s));
        let ble = self.ble.as_ref().and_then(|b| b.frames_now(t0)).map(|s| (&self.snap.ble, s));
        let ble_first = self.snap.ltc.lock != TcLock::Locked && self.snap.ble.lock == TcLock::Locked;
        let stamp = if ble_first { ble.or(ltc) } else { ltc.or(ble) };
        let mut warnings = Vec::new();
        let (time_reference, rate, tc_text, stamped_by) = match stamp {
            Some((source, (frames, rate, drop))) => {
                let mut by = match source.lock {
                    TcLock::Locked => format!("{} locked", source.name),
                    _ => {
                        let age = source.free_secs.unwrap_or(0);
                        let text = format!("{} freewheeling, {age} s without signal", source.name);
                        warnings.push((Level::Warn, format!("REC on freewheeling timecode ({text})")));
                        text
                    }
                };
                if source.rate_assumed {
                    let ntsc = if rate.nominal() == 24 { "23.976" } else { "29.97" };
                    by.push_str(", frame rate not measured yet");
                    warnings.push((
                        Level::Error,
                        format!(
                            "REC stamped as {} fps before the rate was measured: wrong if it is {ntsc}",
                            rate.label()
                        ),
                    ));
                }
                (
                    recorder::time_reference(ltc::wrap_day(frames, rate, drop), rate, sample_rate),
                    Some((rate, drop)),
                    format!("{} ({} fps)", ltc::timecode_at(frames, rate, drop), rate.label()),
                    by,
                )
            }
            None => {
                warnings.push((Level::Warn, "REC without timecode: stamped from the system clock".into()));
                (
                    recorder::time_reference_from_clock(started, sample_rate),
                    None,
                    started.format("%H:%M:%S").to_string(),
                    "none, system clock".to_string(),
                )
            }
        };
        for (level, text) in warnings {
            self.snap.push_event(level, text);
        }
        let dji = &self.snap.dji;
        let track_names = (0..usize::from(channels))
            .map(|i| match dji.tx.get(i).filter(|t| dji.connected && t.link) {
                Some(t) => t.name.clone(),
                None => format!("CH{}", i + 1),
            })
            .collect();

        let format = self.format;
        let info =
            TakeInfo { take, sample_rate, channels, format, time_reference, rate, stamped_by, track_names, started };
        // Open on all destinations at once; none may hold up the others.
        let mut opening = Vec::new();
        let mut failed = Vec::new();
        for (d, dest) in self.dests.iter().enumerate() {
            let dir = dest.dir.display();
            if let Err(why) = dest.status(now) {
                self.snap.push_event(Level::Error, format!("REC on {dir} skipped: {why}"));
                failed.push(d);
                continue;
            }
            match Recorder::start(&dest.dir, info.clone()) {
                Ok(rec) => opening.push((d, rec)),
                Err(e) => {
                    self.snap.push_event(Level::Error, format!("REC on {dir} failed: {e}"));
                    failed.push(d);
                }
            }
        }
        let deadline = now + OPEN_WITHIN;
        let mut writers = Vec::new();
        for (d, rec) in opening {
            match rec.wait_open(deadline) {
                Ok(rec) => {
                    self.snap.push_event(Level::Info, format!("  → {}", rec.path.display()));
                    writers.push(Writer { dest: d, rec, reported_dropped: 0 });
                }
                Err(e) => {
                    let dir = self.dests[d].dir.display();
                    self.snap.push_event(Level::Error, format!("REC on {dir} failed: {e}"));
                    failed.push(d);
                }
            }
        }
        if writers.is_empty() {
            self.snap.push_event(Level::Error, "REC failed: no destination could be opened");
            return;
        }
        let (n, total) = (writers.len(), self.dests.len());
        self.snap.push_event(
            Level::Info,
            format!(
                "REC T{take:03} {} at {tc_text}, time_reference {time_reference}, on {n}/{total} destinations",
                format.label()
            ),
        );
        self.snap.recording = Some(Recording { take, started: Instant::now(), holes: false });
        self.snap.next_take = take;
        self.last_take = Some((started.date_naive(), take));
        self.take = Some(Take { writers, failed, losses_before: self.audio.losses, next_drop_report: now });
    }
}

/// Ends a take. The files are finished in the background; `tick` reports
/// each one when it is done.
fn stop_take(take: Take, losses: Losses, closing: &mut Vec<Writer>, dests: &[Dest], snap: &mut Snapshot) {
    let dropped = losses.dropped - take.losses_before.dropped;
    let gaps = losses.gaps - take.losses_before.gaps;
    if dropped > 0 || gaps > 0 {
        snap.push_event(Level::Error, format!("Take has holes: {dropped} samples dropped, {gaps} input gaps"));
    }
    for mut w in take.writers {
        w.rec.begin_stop();
        closing.push(w);
    }
    for d in take.failed {
        snap.push_event(Level::Warn, format!("Take incomplete on {} (destination failed)", dests[d].dir.display()));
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
                    stop_take(t, self.audio.losses, &mut self.closing, &self.dests, &mut self.snap);
                }
                None if self.resume => {
                    self.resume = false;
                    self.snap.rec_waiting = false;
                    self.snap.push_event(Level::Info, "Resume cancelled");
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
    let tc = |name, device| TcSource {
        name,
        device,
        lock: TcLock::NoSignal,
        timecode: None,
        rate: FrameRate::FPS_25,
        rate_assumed: false,
        free_secs: None,
    };
    Snapshot {
        recording: None,
        rec_waiting: false,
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
        stalled: false,
    }
}

/// What a UI shows until the recorder's first tick.
pub fn starting_snapshot() -> Snapshot {
    let mut snap = empty_snapshot();
    snap.push_event(Level::Info, "Starting");
    snap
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
    /// When the last sample handed out by `drain` arrived.
    drained_at: Option<Instant>,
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
            drained_at: None,
        }
    }

    /// Checks the stream; returns `(rate, channels)` when it was just opened.
    fn service(&mut self, now: Instant, snap: &mut Snapshot) -> Option<(u32, usize)> {
        if let Some(cap) = &mut self.cap {
            while let Some(err) = cap.take_error() {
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
                self.drained_at = None;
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
        let (available, arrived) = cap.available();
        if available == 0 {
            return;
        }
        self.drained_at = Some(arrived);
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
    /// Last known position: (when, frames since midnight). While locked it
    /// is renewed every tick; after a loss the clock runs on from it.
    anchor: Option<(Instant, f64)>,
    /// Since when the signal has been gone.
    lost_since: Option<Instant>,
    rate_reported: bool,
}

impl LtcState {
    fn new(channel: u8, from_audio: bool) -> Self {
        Self {
            channel,
            from_audio,
            input: None,
            last_frame: None,
            anchor: None,
            lost_since: None,
            rate_reported: false,
        }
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

    fn locked(&self) -> bool {
        self.input.as_ref().is_some_and(LtcInput::locked)
    }

    fn rate(&self) -> (FrameRate, bool) {
        (self.last_frame.map_or(FrameRate::FPS_25, |f| f.rate), self.last_frame.is_some_and(|f| f.drop_frame))
    }

    /// Once per tick, after feeding: ties the decoder's position to
    /// `stream_at`, the moment the last sample fed to it arrived.
    fn update(&mut self, stream_at: Instant, now: Instant) {
        let input = self.input.as_ref().filter(|i| i.locked());
        match input {
            Some(input) => {
                self.lost_since = None;
                if let Some(frames) = input.frames_at_sample(input.samples_decoded()) {
                    self.anchor = Some((stream_at, frames));
                }
            }
            None if self.anchor.is_some() => {
                self.lost_since.get_or_insert(now);
            }
            None => {}
        }
    }

    /// Position at the moment `at` as (frames since midnight, rate,
    /// drop-frame), locked or freewheeling.
    fn frames_at(&self, at: Instant) -> Option<(f64, FrameRate, bool)> {
        let (anchored, frames) = self.anchor?;
        let (rate, drop) = self.rate();
        // `at` may be just before the anchor (another stream's last sample).
        let elapsed = match at.checked_duration_since(anchored) {
            Some(d) => d.as_secs_f64(),
            None => -anchored.duration_since(at).as_secs_f64(),
        };
        Some((frames + elapsed * rate.fps(), rate, drop))
    }

    fn now(&self, now: Instant) -> (TcLock, Option<Timecode>, FrameRate) {
        let (rate, drop) = self.rate();
        let timecode = self.frames_at(now).map(|(frames, ..)| ltc::timecode_at(frames, rate, drop));
        match (self.locked(), timecode) {
            (true, tc) => (TcLock::Locked, tc.or(self.last_frame.map(|f| f.timecode)), rate),
            (false, Some(tc)) => (TcLock::Freewheel, Some(tc), rate),
            (false, None) => (TcLock::NoSignal, None, rate),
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
        l.update(t0, t0 + Duration::from_secs(1));
        assert_eq!(l.lost_since, Some(t0 + Duration::from_secs(1)));
        let (lock, tc, _) = l.now(t0 + Duration::from_millis(2_040));
        assert_eq!(lock, TcLock::Freewheel);
        assert_eq!(tc.unwrap().to_string(), "10:00:02:01");
    }

    #[test]
    fn ltc_position_is_tied_to_when_its_samples_arrived() {
        let mut l = LtcState::new(1, false);
        let t0 = Instant::now() + Duration::from_secs(1);
        l.anchor = Some((t0, 1000.0));
        // The audio stream's last sample arrived 10 ms before the LTC one.
        let (frames, ..) = l.frames_at(t0 - Duration::from_millis(10)).unwrap();
        assert!((frames - 999.75).abs() < 1e-9);
        let (frames, ..) = l.frames_at(t0 + Duration::from_millis(20)).unwrap();
        assert!((frames - 1000.5).abs() < 1e-9);
    }

    /// Records a 2 s take from a real input while no UI is looking: set
    /// WILDTRACK_AUDIO and run with `--ignored`. The take goes to the
    /// system temp folder.
    #[test]
    #[ignore]
    fn records_a_live_take_without_a_ui() {
        let dir = std::env::temp_dir().join(format!("wildtrack-live-{}", std::process::id()));
        let config = LiveConfig {
            audio: crate::capture::CaptureConfig {
                device: std::env::var("WILDTRACK_AUDIO").ok(),
                ..Default::default()
            },
            ltc_device: None,
            ltc_channel: None,
            rec_dirs: vec![dir.join("a"), dir.join("b")],
            format: SampleFormat::Float32,
            ble: None,
        };
        let mut engine = crate::engine::Engine::spawn(move || Live::new(config), starting_snapshot()).unwrap();
        let sleep = |ms| std::thread::sleep(Duration::from_millis(ms));
        sleep(1500);
        engine.command(Command::ToggleRecord);
        // As if the terminal hangs: nobody asks for the state for 2 s.
        sleep(2000);
        engine.command(Command::ToggleRecord);
        sleep(500);
        let events: Vec<String> = engine.snapshot().events.iter().map(|e| e.text.clone()).collect();
        for e in &events {
            println!("{e}");
        }
        let stops: Vec<u64> = events
            .iter()
            .filter(|e| e.starts_with("STOP T001"))
            .map(|e| e.split(": ").nth(1).unwrap().split(' ').next().unwrap().parse().unwrap())
            .collect();
        assert_eq!(stops.len(), 2, "one file per destination");
        assert!(stops.iter().all(|f| (90_000..=100_000).contains(f) && *f == stops[0]), "{stops:?} frames for 2 s");
        assert!(!events.iter().any(|e| e.contains("lost") || e.contains("holes")), "no audio lost");
        drop(engine);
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

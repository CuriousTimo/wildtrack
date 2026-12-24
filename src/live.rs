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
use crate::recorder::{self, Recorder, SampleFormat, TakeFiles, TakeId, TakeInfo, take_label};
use crate::settings::{self, ProjectRate, Settings};
use crate::state::{
    BleLink, ChannelMeter, Command, DestState, DestStatus, DjiStatus, EndWhy, Level, MicInStatus, Recording, Reply,
    Snapshot, Source, TakeEnd, TcLock, TcSource, TxStatus,
};
use crate::storage::{self, Dest};
use crate::timecode::{FrameRate, Timecode};

const STALL_AFTER: Duration = Duration::from_secs(1);
const RETRY_EVERY: Duration = Duration::from_secs(2);
const DJI_POLL: Duration = Duration::from_millis(500);
const LOSS_REPORT_EVERY: Duration = Duration::from_secs(2);
/// A resume that found a destination but could not start is tried again
/// after this long.
const RESUME_RETRY: Duration = Duration::from_secs(10);
/// How long quitting waits for the files of the last take.
const FINISH_WITHIN: Duration = Duration::from_secs(12);
/// A second REC/STOP key within this time is a bounce, not a decision.
const TOGGLE_GUARD: Duration = Duration::from_millis(400);
/// How long the start waits for the drives' first reports (take numbers).
const FIRST_REPORT_WITHIN: Duration = Duration::from_millis(500);

/// One DJI poll result: events plus the status of every receiver.
type DjiUpdate = (Vec<DjiEvent>, Vec<(String, dji_device::DeviceStatus)>);

#[derive(Clone, Debug)]
pub struct LiveConfig {
    /// Inputs, timecode and destinations. Takes are written to every
    /// recording folder at once (`<dir>/<date>/T001_….wav`); one failing
    /// does not stop the others.
    pub settings: Settings,
    /// Where changed settings are written; `None` keeps them for this run.
    pub save_to: Option<PathBuf>,
    /// Shown as the first events (what happened before the recorder started).
    pub notes: Vec<(Level, String)>,
}

/// A take being written to one or more destinations.
struct Take {
    /// Writers still running.
    writers: Vec<Writer>,
    /// Destinations (indices into `dests`) that failed during this take.
    failed: Vec<usize>,
    /// Destinations that could not be used when the take started.
    skipped: Vec<usize>,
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
    /// The file's name has been reported (it exists).
    open_reported: bool,
    /// The drive has not taken data for a while, and that has been reported.
    stalled: bool,
}

/// What a stream hands out when it is drained.
enum Chunk<'a> {
    /// Interleaved samples, whole frames.
    Audio(&'a [f32]),
    /// This many samples were lost at this point (the ring buffer was full).
    Lost(u64),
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
    /// Settings to change, for the thread that talks to the receiver.
    dji_tx: mpsc::Sender<dji::Ask>,
    last_tick: Instant,
    format: SampleFormat,
    take: Option<Take>,
    /// Stopped takes whose files are still being finished.
    closing: Vec<Writer>,
    /// The input went away during a take: record again when it is back.
    resume: bool,
    /// Not before this moment.
    resume_retry: Instant,
    /// "No destination to resume on" has been reported.
    resume_blocked: bool,
    last_toggle: Option<Instant>,
    /// The last take started in this run.
    last_take: Option<(NaiveDate, TakeId)>,
    /// The next take's number as set by hand; counted when `None`.
    take_override: Option<u32>,
    /// One per `--rec-dir`.
    dests: Vec<Dest>,
    /// Destinations whose failure has been reported.
    dest_bad: Vec<bool>,
    settings: Settings,
    save_to: Option<PathBuf>,
    /// The frame rate the project runs at (`settings.fps`).
    project: ProjectRate,
    /// Names of the audio inputs, while a look for them runs.
    inputs_rx: Option<mpsc::Receiver<(Vec<String>, Vec<String>)>>,
    /// Channels of the main input (from 0) that are shown and recorded.
    picked: Vec<usize>,
    /// Those channels of a block, when not all are picked.
    scratch: Vec<f32>,
}

impl Live {
    pub fn new(cfg: LiveConfig) -> Self {
        let (tx, dji_rx) = mpsc::channel();
        let (dji_tx, asks) = mpsc::channel();
        std::thread::Builder::new()
            .name("dji".into())
            .spawn(move || {
                let mut ctl = DjiControl::usb();
                let mut before = Vec::new();
                loop {
                    let (events, statuses) = ctl.poll(Instant::now());
                    before.extend(events);
                    if tx.send((std::mem::take(&mut before), statuses)).is_err() {
                        break;
                    }
                    let next = Instant::now() + DJI_POLL;
                    loop {
                        match asks.recv_timeout(next.saturating_duration_since(Instant::now())) {
                            Ok(ask) => before.extend(ctl.ask(ask, Instant::now())),
                            Err(mpsc::RecvTimeoutError::Timeout) => break,
                            Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        }
                    }
                }
            })
            .expect("spawn dji thread");

        let mut snap = empty_snapshot();
        snap.push_event(Level::Info, "Live mode");
        for (level, text) in cfg.notes {
            snap.push_event(level, text);
        }
        let settings = cfg.settings;
        let mut live = Self {
            snap,
            audio: Slot::new("Audio input", settings.audio()),
            ltc_slot: None,
            meters: Vec::new(),
            ltc_meter: Meter::default(),
            ltc: None,
            ble: None,
            dji_rx,
            dji_tx,
            last_tick: Instant::now(),
            dest_bad: Vec::new(),
            dests: Vec::new(),
            format: settings.format,
            take: None,
            closing: Vec::new(),
            resume: false,
            resume_retry: Instant::now(),
            resume_blocked: false,
            last_toggle: None,
            last_take: None,
            take_override: None,
            project: settings.rate().unwrap_or(ProjectRate { rate: FrameRate::FPS_25, drop_frame: false }),
            settings,
            save_to: cfg.save_to,
            inputs_rx: None,
            picked: vec![0, 1],
            scratch: Vec::new(),
        };
        live.open_inputs();
        live.open_ble();
        live.open_dests();
        live.snap.settings = Some(live.settings.clone());
        live.list_inputs();
        live
    }

    /// (Re)opens the audio input and the LTC from the settings. A stream
    /// opens at the next tick, after the old one has been closed.
    fn open_inputs(&mut self) {
        let s = &self.settings;
        self.audio = Slot::new("Audio input", s.audio());
        self.ltc_slot = s.ltc_device.as_ref().map(|dev| {
            Slot::new("LTC input", CaptureConfig { device: Some(dev.clone()), channels: None, ..s.audio() })
        });
        self.ltc = s.ltc_channel().map(|channel| LtcState::new(channel, s.ltc_device.is_none()));
        self.picked = s.picked(2);
        self.meters = self.picked.iter().map(|_| Meter::default()).collect();
        self.ltc_meter = Meter::default();
        self.snap.ltc = empty_snapshot().ltc;
        self.snap.ltc.device = s.ltc_source();
        self.snap.fps_mismatch = None;
        if self.ltc.is_none() {
            self.snap.push_event(Level::Info, "LTC disabled (no LTC channel set)");
        }
    }

    /// (Re)starts the BLE timecode from the settings.
    fn open_ble(&mut self) {
        // The old connection ends first: its thread stops when this is dropped.
        self.ble = None;
        self.ble = self.settings.ble_config().map(BleState::new);
        self.snap.ble = empty_snapshot().ble;
        self.snap.ble_link = BleLink::new(false, None);
        if self.ble.is_none() {
            self.snap.push_event(Level::Info, "BLE timecode disabled");
        }
    }

    /// (Re)opens the recording destinations from the settings.
    fn open_dests(&mut self) {
        let dirs = &self.settings.rec_dirs;
        self.format = self.settings.format;
        self.snap.rec_format = self.format.label();
        self.snap.rec_dir = match dirs.as_slice() {
            [one] => one.display().to_string(),
            dirs => format!("{} destinations", dirs.len()),
        };
        // The drives' first reports carry the take numbers already on them.
        let mut dests: Vec<Dest> = dirs.iter().cloned().map(Dest::watch).collect();
        let deadline = Instant::now() + FIRST_REPORT_WITHIN;
        dests.iter_mut().for_each(|d| d.wait_first(deadline));
        if dirs.is_empty() {
            self.snap.push_event(Level::Error, "No recording destination");
        }
        self.dest_bad = vec![false; dests.len()];
        self.dests = dests;
    }

    /// Looks for audio inputs on a thread of its own: it may take a while.
    fn list_inputs(&mut self) {
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new().name("devices".into()).spawn(move || {
            let _ = tx.send((capture::input_names(), capture::output_names()));
        });
        self.inputs_rx = spawned.is_ok().then_some(rx);
    }

    /// Applies new settings: only what changed is reopened.
    fn configure(&mut self, new: Settings) -> Reply {
        if self.take.is_some() || self.resume {
            return Err("Stop recording first.".into());
        }
        if !self.closing.is_empty() {
            return Err("The last take is still being written. Try again in a moment.".into());
        }
        let new = new.tidy();
        new.check_from_screen()?;
        if new == self.settings {
            return Ok(Some("No change".into()));
        }
        let old = std::mem::replace(&mut self.settings, new);
        let s = &self.settings;
        let mut changed = Vec::new();
        let inputs = (&s.audio_device, &s.ltc_device, s.ltc_channel, s.buffer)
            != (&old.audio_device, &old.ltc_device, old.ltc_channel, old.buffer);
        let ble_link = (s.ble, &s.ble_device) != (old.ble, &old.ble_device);
        let ble_clock = (&s.ble_layout, &s.fps) != (&old.ble_layout, &old.fps);
        let fps = s.fps != old.fps;
        let dests = (&s.rec_dirs, s.format) != (&old.rec_dirs, old.format);
        let files = s.files != old.files;
        let channels = s.channels != old.channels && !inputs;
        let labels = s.labels != old.labels;
        let slate = (&s.scene, &s.project, &s.tape) != (&old.scene, &old.project, &old.tape);
        if s.scene != old.scene {
            self.take_override = None;
        }
        if fps {
            self.project = self.settings.rate()?;
            changed.push(format!("{} fps", self.project.label()));
        }
        if inputs {
            changed.push("audio input".to_string());
            self.open_inputs();
        }
        if channels {
            changed.push("channels".to_string());
            let count = self.audio.cap.as_ref().map_or(2, |c| usize::from(c.channels));
            self.picked = self.settings.picked(count);
            self.meters = self.picked.iter().map(|_| Meter::default()).collect();
        }
        if ble_link {
            changed.push("BLE".to_string());
            self.open_ble();
        } else if ble_clock && let (Some(b), Some(cfg)) = (self.ble.as_mut(), self.settings.ble_config()) {
            // Same connection, new clock: it jams again at the next packet.
            b.set_layout(cfg.layout, self.snap.ble_link.connected);
        }
        if dests {
            changed.push("recording".to_string());
            self.open_dests();
        }
        if files {
            changed.push(
                match self.settings.files {
                    TakeFiles::Mono => "a mono file per channel",
                    TakeFiles::Poly => "one file per take",
                }
                .to_string(),
            );
        }
        if slate {
            changed.push("scene/project/tape".to_string());
        }
        if labels {
            changed.push("descriptions".to_string());
            self.snap.ltc.device = self.settings.ltc_source();
        }
        self.snap.settings = Some(self.settings.clone());
        let what = match changed.is_empty() {
            true => "BLE layout".to_string(),
            false => changed.join(", "),
        };
        self.snap.push_event(Level::Info, format!("Settings changed: {what}"));
        if let Some(path) = &self.save_to
            && let Err(e) = self.settings.save(path)
        {
            self.snap.push_event(Level::Warn, format!("Settings not saved ({}: {e})", path.display()));
        }
        Ok(Some(format!("Applied: {what}")))
    }

    fn tick(&mut self) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick);
        self.last_tick = now;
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
            resume_blocked,
            last_take,
            take_override,
            dests,
            dest_bad,
            settings,
            picked,
            scratch,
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
            *picked = settings.picked(ch);
            *meters = picked.iter().map(|_| Meter::default()).collect();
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

        // The take ends if its input went away: it may come back in another
        // format, so recording resumes in a new take.
        if audio.cap.is_none()
            && let Some(t) = take.take()
        {
            snap.push_event(Level::Error, "Recording stopped: audio input lost. It resumes when the input is back");
            stop_take(t, EndWhy::InputLost, audio.losses, closing, dests, snap);
            *resume = true;
            *resume_blocked = false;
        }

        // Drain audio into the take, meters (and LTC when it rides on the
        // main input). Where audio was lost, the take and the decoder get
        // silence of the same length, so what follows keeps its place in time.
        audio.drain(|chunk, ch| match chunk {
            Chunk::Audio(part) => {
                let kept = match picked.len() == ch {
                    true => part,
                    false => {
                        scratch.clear();
                        for frame in part.chunks_exact(ch) {
                            scratch.extend(picked.iter().map(|&i| frame[i]));
                        }
                        &scratch[..]
                    }
                };
                if let Some(t) = take.as_mut() {
                    t.writers.iter_mut().for_each(|w| w.rec.write(kept));
                }
                for (i, &s) in kept.iter().enumerate() {
                    meters[i % picked.len()].add(s);
                }
                if let Some(l) = ltc.as_mut().filter(|l| l.from_audio) {
                    l.feed(part, snap);
                }
            }
            Chunk::Lost(samples) => {
                let kept = samples / ch as u64 * picked.len() as u64;
                if let Some(t) = take.as_mut() {
                    t.writers.iter_mut().for_each(|w| w.rec.silence(kept));
                }
                if let Some(l) = ltc.as_mut().filter(|l| l.from_audio) {
                    l.lost(samples, snap);
                }
            }
        });
        if let Some(slot) = ltc_slot.as_mut() {
            slot.drain(|chunk, ch| {
                let Some(l) = ltc.as_mut() else { return };
                match chunk {
                    Chunk::Audio(part) => {
                        let pick = usize::from(l.channel) - 1;
                        part.iter().skip(pick).step_by(ch).for_each(|&s| ltc_meter.add(s));
                        l.feed(part, snap);
                    }
                    Chunk::Lost(samples) => l.lost(samples, snap),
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
                    // Not offered again until a test write has succeeded.
                    dests[w.dest].distrust();
                    let dir = dests[w.dest].dir.display();
                    snap.push_event(Level::Error, format!("Destination {dir} failed: {e}"));
                    false
                }
            });
            for w in t.writers.iter_mut() {
                let dir = dests[w.dest].dir.display();
                if !w.open_reported && w.rec.opened() {
                    w.open_reported = true;
                    let folder = w.rec.paths.first().and_then(|p| p.parent()).unwrap_or(&dests[w.dest].dir);
                    snap.push_event(Level::Info, format!("  → {}/{}", folder.display(), w.rec.names()));
                }
                // A card can stall for seconds and recover without loss (the
                // queue holds the audio), so this is shown, not acted on.
                let stalled = w.rec.quiet_for() >= recorder::STALLED_AFTER;
                if stalled != w.stalled {
                    w.stalled = stalled;
                    let (level, text) = match stalled {
                        true => (Level::Warn, format!("Destination {dir} is not taking data; audio is queued")),
                        false => (Level::Info, format!("Destination {dir} is writing again")),
                    };
                    snap.push_event(level, text);
                }
            }
            if now >= t.next_drop_report {
                for w in t.writers.iter_mut().filter(|w| w.rec.dropped > w.reported_dropped) {
                    let lost = w.rec.dropped - w.reported_dropped;
                    let dir = dests[w.dest].dir.display();
                    snap.push_event(
                        Level::Error,
                        format!("Destination {dir} is too slow: {lost} samples lost (silence in the file)"),
                    );
                    w.reported_dropped = w.rec.dropped;
                    t.next_drop_report = now + LOSS_REPORT_EVERY;
                }
            }
            if let Some(rec) = snap.recording.as_mut() {
                rec.holes = audio.losses != t.losses_before || t.writers.iter().any(|w| w.rec.dropped > 0);
            }
            if t.writers.is_empty() {
                snap.push_event(Level::Error, "Recording stopped: every destination failed");
                if let Some(t) = take.take() {
                    stop_take(t, EndWhy::NoDestination, audio.losses, closing, dests, snap);
                }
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
                    snap.push_event(Level::Info, format!("STOP {}: {} frames on {dir}", w.rec.names(), sum.frames));
                }
                Err(e) => {
                    dests[w.dest].distrust();
                    snap.push_event(Level::Error, format!("STOP on {dir} failed: {e}"));
                }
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
                    DjiEvent::StereoRequested(_) => (Level::Info, "DJI receiver is in Mono: Stereo requested".into()),
                    DjiEvent::StereoConfirmed(_) => (Level::Info, "DJI receiver is now in Stereo".into()),
                    DjiEvent::StereoFailed { error, .. } => (Level::Error, format!("DJI Stereo failed: {error}")),
                    DjiEvent::StereoIgnored(_) => {
                        (Level::Error, "DJI receiver stays in Mono: set Stereo on the receiver itself".into())
                    }
                    DjiEvent::Set(what) => (Level::Info, format!("DJI {what}")),
                    DjiEvent::NotSet { what, error } => (Level::Error, format!("DJI {what} failed: {error}")),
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
            .zip(picked.iter())
            .map(|(r, &i)| {
                let tx = snap.dji.tx.get(i).filter(|t| snap.dji.connected && t.link);
                let name = channel_name(settings, audio.cap.as_ref(), i);
                let short = tx.map_or(name.clone(), |t| short_name(i, &t.name));
                ChannelMeter { short, ..row(tx.map_or(name.clone(), |t| format!("{name} {}", t.name)), r) }
            })
            .collect();
        if let Some(slot) = ltc_slot.as_ref() {
            let label = slot.cap.as_ref().and_then(|c| settings.labels.inputs.get(&c.device_name));
            let name = label.cloned().unwrap_or_else(|| "LTC in".into());
            snap.channels.push(ChannelMeter { ltc: true, ..row(name, ltc_meter.finish(dt)) });
        }

        // Timecode sources. The LTC position belongs to the moment its last
        // sample arrived, which is not this tick's `now`.
        if let Some(l) = ltc.as_mut() {
            let slot = ltc_slot.as_ref().unwrap_or(&*audio);
            l.update(slot.drained_at, slot.cap.is_some(), now, snap);
            let (lock, timecode, rate) = l.now(now);
            snap.ltc.lock = lock;
            snap.ltc.timecode = timecode;
            snap.ltc.rate = rate;
            snap.ltc.rate_assumed = l.last_frame.is_some_and(|f| f.rate_assumed);
            snap.ltc.free_secs = l.lost_since.filter(|_| lock == TcLock::Freewheel).map(|t| (now - t).as_secs());
            snap.ltc.position = l.frames_at(now).map(|(frames, ..)| (now, frames));
            snap.ltc.drop_frame = l.rate().1;
        }
        if let Some(b) = ble.as_mut() {
            b.drain(snap);
            if let Some(clock) = &b.clock {
                (snap.ble.lock, snap.ble.timecode) = clock.now(now);
                snap.ble.rate = clock.rate();
                let free = snap.ble.lock == TcLock::Freewheel;
                snap.ble.free_secs = clock.since_jam(now).filter(|_| free).map(|d| d.as_secs());
                snap.ble.position = clock.frames_at(now).map(|frames| (now, frames));
                snap.ble.drop_frame = clock.drop_frame();
            }
        }
        // LTC at another rate than the project's is pointed out. A rate
        // that is only assumed (24 or 23.976?) counts by its whole frames.
        snap.fps_mismatch = match &*ltc {
            Some(l) if snap.ltc.lock == TcLock::Locked => {
                let seen = ProjectRate { rate: snap.ltc.rate, drop_frame: l.rate().1 };
                let differs = match snap.ltc.rate_assumed {
                    true => seen.rate.nominal() != self.project.rate.nominal(),
                    false => seen != self.project,
                };
                differs.then(|| seen.key())
            }
            _ => None,
        };
        if let Some(rx) = &self.inputs_rx
            && let Ok((inputs, outputs)) = rx.try_recv()
        {
            snap.audio_inputs = inputs;
            snap.audio_outputs = outputs;
            self.inputs_rx = None;
        }

        // Only between two live sources; a freewheeling one says nothing about sync.
        snap.ltc_ble_offset_ms = if snap.ltc.lock == TcLock::Locked && snap.ble.lock == TcLock::Locked {
            let a = ltc.as_ref().and_then(|l| l.frames_at(now)).map(|(f, rate, _)| f / rate.fps());
            let b = ble.as_ref().and_then(|b| b.frames_now(now)).map(|(f, rate, _)| f / rate.fps());
            a.zip(b).map(|(a, b)| offset_ms(a, b))
        } else {
            None
        };

        let (rate, ch) = audio.cap.as_ref().map_or((48_000, 2), |c| (c.sample_rate, picked.len()));
        let one_channel = u64::from(rate) * self.format.bytes();
        let bytes_per_sec = one_channel * ch as u64;
        let file_bytes_per_sec = one_channel * u64::from(settings.files.channels_per_file(ch as u16));
        snap.destinations = dests
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let status = d.status(now);
                let writer = take.as_ref().and_then(|t| t.writers.iter().find(|w| w.dest == i));
                // On FAT32 a file ends at 4 GiB, however much room is left.
                let limit = status.ok().and_then(|r| r.max_file_bytes);
                DestStatus {
                    path: d.dir.display().to_string(),
                    free_secs: status.ok().map(|r| {
                        (r.free_bytes / bytes_per_sec).min(limit.map_or(u64::MAX, |l| l / file_bytes_per_sec))
                    }),
                    state: match writer {
                        Some(w) if w.stalled => DestState::Stalled,
                        Some(_) => DestState::Recording,
                        None if take.as_ref().is_some_and(|t| t.failed.contains(&i)) => DestState::Failed,
                        None if status.is_err() => DestState::Unavailable,
                        None => DestState::Ready,
                    },
                    note: match status {
                        Err(why) => why.to_string(),
                        Ok(_) if limit.is_some() => "FAT32".to_string(),
                        Ok(_) => String::new(),
                    },
                }
            })
            .collect();
        // The header shows the tightest destination still in use.
        snap.storage_left_secs = snap
            .destinations
            .iter()
            .filter(|d| matches!(d.state, DestState::Ready | DestState::Recording | DestState::Stalled))
            .filter_map(|d| d.free_secs)
            .min();
        if take.is_none() {
            let (next, set) = next_take(dests, last_take.as_ref(), take_override, settings.scene.as_deref(), now);
            (snap.next_take, snap.take_set) = (next, set);
        }

        let (mic_slot, mic_open) = match ltc_slot.as_ref() {
            Some(s) => (s, s.cap.is_some()),
            None => (&*audio, audio.cap.is_some()),
        };
        let receiving = |slot: &Slot| {
            slot.cap
                .as_ref()
                .and_then(Capture::last_block)
                .is_some_and(|at| now.saturating_duration_since(at) < STALL_AFTER)
        };
        snap.mic_in = MicInStatus {
            device: mic_slot.cap.as_ref().map_or_else(|| "not open".into(), |c| c.device_name.clone()),
            sample_rate: mic_slot.cap.as_ref().map_or(0, |c| c.sample_rate),
            open: mic_open,
            receiving: receiving(mic_slot),
        };

        snap.audio_in = MicInStatus {
            device: audio.cap.as_ref().map_or_else(|| "not open".into(), |c| c.device_name.clone()),
            sample_rate: audio.cap.as_ref().map_or(0, |c| c.sample_rate),
            open: audio.cap.is_some(),
            receiving: receiving(audio),
        };

        // Resume once the input delivers audio again (an open stream is not
        // enough: the take is stamped for the arrival of real samples) and
        // there is somewhere to record to.
        if self.resume && self.take.is_none() && self.audio.drained_at.is_some() && now >= self.resume_retry {
            if self.dests.iter().any(|d| d.status(now).is_ok()) {
                self.snap.push_event(Level::Info, "Audio input is back: resuming in a new take");
                self.resume = self.start_take().is_err();
                self.resume_retry = now + RESUME_RETRY;
                self.resume_blocked = false;
            } else if !self.resume_blocked {
                self.resume_blocked = true;
                self.snap.push_event(
                    Level::Error,
                    "Audio input is back, but no destination is usable: recording resumes when one is",
                );
            }
        }
        self.snap.rec_waiting = self.resume;
    }
}

impl Live {
    /// Starts a take, or says why not (also as an event).
    fn start_take(&mut self) -> Reply {
        let Some(cap) = self.audio.cap.as_ref() else {
            self.snap.push_event(Level::Warn, "REC: no audio input open");
            return Err("No audio input is open.".into());
        };
        let (sample_rate, channels) = (cap.sample_rate, self.picked.len() as u16);
        // The take's first sample is the one after the last sample drained,
        // so everything is stamped for the moment that one arrived.
        let now = Instant::now();
        let Some(t0) = self.audio.drained_at else {
            self.snap.push_event(Level::Warn, "REC: the audio input has not delivered audio yet, try again");
            return Err("The audio input has not delivered audio yet. Try again.".into());
        };
        let since = chrono::Duration::from_std(now.saturating_duration_since(t0)).unwrap_or_default();
        let started = Local::now() - since;
        let scene = self.settings.scene.clone();
        let (take, _) = next_take(&self.dests, self.last_take.as_ref(), &mut self.take_override, scene.as_deref(), now);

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
                let remembered = std::ptr::eq(source, &self.snap.ltc)
                    && self.ltc.as_ref().and_then(|l| l.last_frame).is_some_and(|f| f.rate_remembered);
                if remembered {
                    by.push_str(", frame rate from before the last loss of signal");
                    warnings.push((
                        Level::Warn,
                        format!("REC stamped as {} fps, measured before the last LTC loss or jump", rate.label()),
                    ));
                }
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
        if self.snap.dji.connected && !self.snap.dji.stereo {
            warnings.push((Level::Warn, "REC while the DJI receiver is not in Stereo: tracks may be a mix".into()));
        }
        for (level, text) in warnings {
            self.snap.push_event(level, text);
        }
        let dji = &self.snap.dji;
        let mut track_names: Vec<String> = self
            .picked
            .iter()
            .map(|&i| match dji.tx.get(i).filter(|t| dji.connected && t.link) {
                Some(t) => t.name.clone(),
                None => channel_name(&self.settings, self.audio.cap.as_ref(), i),
            })
            .collect();
        let track_numbers: Vec<u16> = self.picked.iter().map(|&i| i as u16 + 1).collect();
        // Two of the same microphone: tell them apart.
        let same = |name: &String| track_names.iter().filter(|n| *n == name).count() > 1;
        let double: Vec<bool> = track_names.iter().map(same).collect();
        for ((name, n), _) in track_names.iter_mut().zip(&track_numbers).zip(double).filter(|(_, double)| *double) {
            *name = format!("{name} {n}");
        }

        let (format, files) = (self.format, self.settings.files);
        let info = TakeInfo {
            take,
            scene: scene.clone(),
            project: self.settings.project.clone(),
            tape: self.settings.tape.clone(),
            sample_rate,
            channels,
            format,
            files,
            time_reference,
            rate,
            stamped_by,
            track_names,
            track_numbers,
            started,
        };
        // Every destination opens its file on its own thread and takes the
        // audio from the first sample on: a slow card holds up neither the
        // others nor this thread. A file that cannot be opened shows up as a
        // failed destination in the next ticks.
        let mut writers = Vec::new();
        let (mut failed, mut skipped) = (Vec::new(), Vec::new());
        let per_file = files.channels_per_file(channels);
        let file_bytes_per_sec = u64::from(sample_rate) * u64::from(per_file) * format.bytes();
        for (d, dest) in self.dests.iter().enumerate() {
            let dir = dest.dir.display();
            let report = match dest.status(now) {
                Ok(report) => report,
                Err(why) => {
                    self.snap.push_event(Level::Error, format!("REC not on {dir}: {why}"));
                    skipped.push(d);
                    continue;
                }
            };
            if let Some(limit) = report.max_file_bytes {
                let secs = limit / file_bytes_per_sec;
                let text = format!("{dir} is FAT32: the take ends there after {}h{:02}m", secs / 3600, secs / 60 % 60);
                self.snap.push_event(Level::Warn, text);
            }
            match Recorder::start(&dest.dir, info.clone()) {
                Ok(rec) => {
                    writers.push(Writer { dest: d, rec, reported_dropped: 0, open_reported: false, stalled: false })
                }
                Err(e) => {
                    self.snap.push_event(Level::Error, format!("REC on {dir} failed: {e}"));
                    failed.push(d);
                }
            }
        }
        if writers.is_empty() {
            self.snap.push_event(Level::Error, "REC failed: no destination is usable");
            return Err("No destination is usable.".into());
        }
        let (n, total) = (writers.len(), self.dests.len());
        self.snap.push_event(
            Level::Info,
            format!(
                "REC {} {}{} at {tc_text}, time_reference {time_reference}, on {n}/{total} destinations",
                take_label(scene.as_deref(), take),
                format.label(),
                if per_file < channels { format!(", {channels} mono files") } else { String::new() }
            ),
        );
        self.snap.recording = Some(Recording { take, started: Instant::now(), holes: false });
        self.snap.last_end = None;
        self.snap.next_take = take;
        self.last_take = Some((started.date_naive(), (scene, take)));
        self.take_override = None;
        self.take = Some(Take { writers, failed, skipped, losses_before: self.audio.losses, next_drop_report: now });
        Ok(None)
    }

    /// Scene and number of the next take.
    fn set_slate(&mut self, scene: Option<String>, take: Option<u32>) -> Reply {
        if self.take.is_some() || self.resume {
            return Err("Stop recording first.".into());
        }
        let scene = scene.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        if let Some(s) = &scene {
            settings::check_scene(s)?;
        }
        let now = Instant::now();
        let today = Local::now().date_naive();
        if take == Some(0) {
            return Err("Takes count from 1.".into());
        }
        if let Some(n) = take
            && storage::taken(&self.dests, self.last_take.as_ref(), today, now, scene.as_deref(), n)
        {
            return Err(format!("{} was recorded today already.", take_label(scene.as_deref(), n)));
        }
        if scene != self.settings.scene {
            self.settings.scene = scene.clone();
            self.snap.settings = Some(self.settings.clone());
            if let Some(path) = &self.save_to
                && let Err(e) = self.settings.save(path)
            {
                self.snap.push_event(Level::Warn, format!("Settings not saved ({}: {e})", path.display()));
            }
        }
        self.take_override = take;
        let (next, set) =
            next_take(&self.dests, self.last_take.as_ref(), &mut self.take_override, scene.as_deref(), now);
        (self.snap.next_take, self.snap.take_set) = (next, set);
        let text =
            format!("Next take: {}{}", take_label(scene.as_deref(), next), if set { " (set by hand)" } else { "" });
        self.snap.push_event(Level::Info, text.clone());
        Ok(Some(text))
    }

    /// Passes a setting on to the DJI receiver. The answer is that it was
    /// sent; an event says whether the receiver took it.
    fn set_dji(&mut self, id: &str, value: String, tx: Option<u8>) -> Reply {
        if self.take.is_some() || self.resume {
            return Err("Stop recording first.".into());
        }
        let ask = dji_ask(&self.snap.dji, id, value, tx)?;
        let text = ask.setting.say(&ask.value);
        self.dji_tx.send(ask).map_err(|_| "The DJI control has stopped.".to_string())?;
        Ok(Some(text))
    }

    fn stop(&mut self, t: Take) {
        stop_take(t, EndWhy::User, self.audio.losses, &mut self.closing, &self.dests, &mut self.snap);
    }
}

/// Ends a take. The files are finished in the background; `tick` reports
/// each one when it is done.
fn stop_take(take: Take, why: EndWhy, losses: Losses, closing: &mut Vec<Writer>, dests: &[Dest], snap: &mut Snapshot) {
    if let Some(rec) = snap.recording.take() {
        let incomplete = take.failed.iter().chain(&take.skipped).map(|&d| dests[d].dir.display().to_string());
        snap.last_end = Some(TakeEnd {
            take: rec.take,
            why,
            length: rec.started.elapsed(),
            at: Local::now().time(),
            incomplete: incomplete.collect(),
        });
    }
    let dropped = losses.dropped - take.losses_before.dropped;
    let gaps = losses.gaps - take.losses_before.gaps;
    if dropped > 0 || gaps > 0 {
        snap.push_event(
            Level::Error,
            format!("Take has holes: {dropped} samples dropped (now silence), {gaps} input gaps"),
        );
    }
    for mut w in take.writers {
        w.rec.begin_stop();
        closing.push(w);
    }
    for d in take.failed {
        snap.push_event(Level::Warn, format!("Take incomplete on {} (destination failed)", dests[d].dir.display()));
    }
    for d in take.skipped {
        snap.push_event(Level::Warn, format!("Take not on {} (not usable at REC)", dests[d].dir.display()));
    }
}

impl Source for Live {
    fn snapshot(&mut self) -> &Snapshot {
        self.tick();
        &self.snap
    }

    /// Ends a running take and waits until its files are finished (each
    /// writer gives up by itself after a while), so the last events exist.
    fn finish(&mut self) {
        self.resume = false;
        if let Some(t) = self.take.take() {
            self.snap.push_event(Level::Info, "Wildtrack is stopping: ending the take");
            self.stop(t);
        }
        let give_up = Instant::now() + FINISH_WITHIN;
        while !self.closing.is_empty() && Instant::now() < give_up {
            std::thread::sleep(Duration::from_millis(10));
            self.tick();
        }
    }

    fn note(&mut self, level: Level, text: String) {
        self.snap.push_event(level, text);
    }

    fn command(&mut self, cmd: Command) -> Reply {
        let running = self.snap.recording.as_ref().map(|r| r.take);
        match cmd {
            Command::ToggleRecord => {
                // A bounced or repeated key must not stop the take it started.
                let now = Instant::now();
                if self.last_toggle.is_some_and(|t| now.duration_since(t) < TOGGLE_GUARD) {
                    return Err("Pressed twice".into());
                }
                self.last_toggle = Some(now);
                match self.take.take() {
                    Some(t) => self.stop(t),
                    None if self.resume => {
                        self.resume = false;
                        self.snap.rec_waiting = false;
                        self.snap.push_event(Level::Info, "Resume cancelled");
                    }
                    None => return self.start_take(),
                }
            }
            Command::StartRecord => {
                if let Some(take) = running {
                    return Err(format!("T{take:03} is already recording."));
                }
                if self.resume {
                    return Err("The audio input is gone. Recording resumes by itself when it is back.".into());
                }
                return self.start_take();
            }
            Command::StopRecord { take } => match self.take.take() {
                Some(t) if running == Some(take) => self.stop(t),
                other => {
                    self.take = other;
                    return Err(format!("T{take:03} is not recording any more."));
                }
            },
            Command::TerminalLost => {
                let text = match self.take.is_some() || self.resume {
                    true => "Screen lost: recording goes on. To stop it: `pkill wildtrack` from a new login",
                    false => "Screen lost",
                };
                self.snap.push_event(Level::Warn, text);
            }
            Command::Mark => {
                let at = self.snap.master().and_then(|m| m.timecode).map_or("no timecode".into(), |t| t.to_string());
                self.snap.push_event(Level::Info, format!("MARK at {at}"));
                return Ok(Some(at));
            }
            Command::Configure(settings) => return self.configure(*settings),
            Command::UseLtcFps => {
                let Some(fps) = self.snap.fps_mismatch.clone() else {
                    return Err("The LTC already runs at the project frame rate.".into());
                };
                return self.configure(Settings { fps, ..self.settings.clone() });
            }
            Command::ListDevices => self.list_inputs(),
            Command::SetSlate { scene, take } => return self.set_slate(scene, take),
            Command::SetDji { setting, value, tx } => return self.set_dji(&setting, value, tx),
            Command::SimulateFault(_) => {}
        }
        Ok(None)
    }
}

/// A change of one of the settings the receiver offers now, or why not.
pub fn dji_ask(dji: &DjiStatus, id: &str, value: String, tx: Option<u8>) -> Result<dji::Ask, String> {
    if !dji.connected {
        return Err("No DJI receiver is connected.".into());
    }
    let setting = dji.settings.iter().find(|s| s.id == id && s.tx == tx);
    match setting.filter(|s| s.choices.iter().any(|c| c.0 == value)) {
        Some(s) => Ok(dji::Ask { setting: s.clone(), value }),
        None => Err("The microphones do not offer this now. Are they switched on?".into()),
    }
}

/// The next take's number, and whether it was set by hand: the one set, as
/// long as no such take exists (else it is dropped), or the next free one.
fn next_take(
    dests: &[Dest],
    last: Option<&(NaiveDate, TakeId)>,
    set: &mut Option<u32>,
    scene: Option<&str>,
    now: Instant,
) -> (u32, bool) {
    let today = Local::now().date_naive();
    *set = set.filter(|&n| !storage::taken(dests, last, today, now, scene, n));
    match *set {
        Some(n) => (n, true),
        None => (storage::next_take(dests, last, today, now, scene), false),
    }
}

/// A channel of the audio input, for people: the port's description ("USB
/// mic"), with the channel number if it has more than one ("USB mic 2");
/// "CH2" without a description.
fn channel_name(settings: &Settings, cap: Option<&Capture>, i: usize) -> String {
    match cap.and_then(|c| settings.labels.inputs.get(&c.device_name).map(|l| (l, c.channels))) {
        Some((label, 1)) => label.clone(),
        Some((label, _)) => format!("{label} {}", i + 1),
        None => format!("CH{}", i + 1),
    }
}

/// A wireless microphone on a small screen: "1 Mic Mini". The number comes
/// first, as "Mic Mini 2" is a model.
pub fn short_name(i: usize, product: &str) -> String {
    format!("{} {}", i + 1, product.strip_prefix("DJI ").unwrap_or(product))
}

fn row(name: String, r: Reading) -> ChannelMeter {
    ChannelMeter {
        short: name.clone(),
        name,
        rms_db: r.rms_db,
        peak_db: r.peak_db,
        peak_hold_db: r.peak_hold_db,
        clipped: r.clipped,
        ltc: false,
    }
}

fn disconnected_dji() -> DjiStatus {
    DjiStatus {
        connected: false,
        stereo: false,
        gain_db: None,
        tx: std::array::from_fn(|_| TxStatus { name: String::new(), battery_pct: None, link: false }),
        settings: Vec::new(),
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
        position: None,
        drop_frame: false,
    };
    Snapshot {
        recording: None,
        rec_waiting: false,
        next_take: 1,
        take_set: false,
        storage_left_secs: None,
        rec_dir: String::new(),
        rec_format: "24-bit",
        channels: Vec::new(),
        ltc: tc("LTC", String::new()),
        ble: tc("BLE", String::new()),
        ltc_ble_offset_ms: None,
        dji: disconnected_dji(),
        mic_in: MicInStatus { device: "not open".into(), sample_rate: 0, open: false, receiving: false },
        audio_in: MicInStatus { device: "not open".into(), sample_rate: 0, open: false, receiving: false },
        ble_link: BleLink::new(false, None),
        destinations: Vec::new(),
        last_end: None,
        events: Default::default(),
        events_total: 0,
        demo: false,
        settings: None,
        audio_inputs: Vec::new(),
        audio_outputs: Vec::new(),
        ble_seen: Vec::new(),
        fps_mismatch: None,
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
    /// When the last sample handed out by `drain` arrived; `None` until
    /// the current stream has delivered audio.
    drained_at: Option<Instant>,
    /// Samples the current stream dropped that `drain` has passed on as lost.
    padded: u64,
    /// Backend errors since the last event about them, and the first one.
    stream_errors: u64,
    stream_error: Option<String>,
    next_error_report: Instant,
    /// The real-time priority of the current stream's thread is known.
    rt_checked: bool,
    rt_warned: bool,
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
            padded: 0,
            stream_errors: 0,
            stream_error: None,
            next_error_report: now,
            rt_checked: false,
            rt_warned: false,
        }
    }

    /// Checks the stream; returns `(rate, channels)` when it was just opened.
    fn service(&mut self, now: Instant, snap: &mut Snapshot) -> Option<(u32, usize)> {
        if let Some(cap) = &mut self.cap {
            // An xrun storm is one line per period, not one per error.
            while let Some(err) = cap.take_error() {
                self.stream_errors += 1;
                self.stream_error.get_or_insert_with(|| err.to_string());
            }
            if let Some(first) = self.stream_error.take_if(|_| now >= self.next_error_report) {
                let text = match self.stream_errors {
                    1 => format!("{}: {first}", self.label),
                    n => format!("{}: {n} stream errors, the first: {first}", self.label),
                };
                snap.push_event(Level::Warn, text);
                self.stream_errors = 0;
                self.next_error_report = now + LOSS_REPORT_EVERY;
            }
            if !self.rt_checked {
                let rt = cap.stats.realtime.load(Ordering::Relaxed);
                self.rt_checked = rt != capture::RT_PENDING;
                if rt > 0 && !self.rt_warned {
                    self.rt_warned = true;
                    let why = std::io::Error::from_raw_os_error(rt);
                    snap.push_event(
                        Level::Warn,
                        format!("{}: no real-time priority ({why}); see docs/PI-SETUP.md", self.label),
                    );
                }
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
                let id = if cap.device_id.is_empty() { String::new() } else { format!(" ({})", cap.device_id) };
                snap.push_event(
                    Level::Info,
                    format!(
                        "{}: {}{id}, {} Hz, {} ch, {:?}, buffer {:?}",
                        self.label, cap.device_name, cap.sample_rate, cap.channels, cap.format, cap.buffer
                    ),
                );
                if cap.format == cpal::SampleFormat::I16 {
                    snap.push_event(
                        Level::Warn,
                        format!(
                            "{} delivers 16-bit audio. If the device can do more, name its plughw: id (`wildtrack devices`)",
                            self.label
                        ),
                    );
                }
                let fmt = (cap.sample_rate, usize::from(cap.channels));
                self.last_frames = 0;
                self.padded = 0;
                self.rt_checked = false;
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

    /// Hands everything available to `f`: blocks of interleaved samples,
    /// and how many samples were lost after them.
    fn drain(&mut self, mut f: impl FnMut(Chunk, usize)) {
        let Some(cap) = self.cap.as_mut() else { return };
        let (available, arrived) = cap.available();
        let ch = usize::from(cap.channels);
        if available > 0 {
            self.drained_at = Some(arrived);
            if let Ok(chunk) = cap.consumer.read_chunk(available) {
                let (a, b) = chunk.as_slices();
                for part in [a, b] {
                    if !part.is_empty() {
                        f(Chunk::Audio(part), ch);
                    }
                }
                chunk.commit_all();
            }
        }
        // Samples are only dropped while the ring buffer is full, so they
        // belong right after what was in it: after what was just read.
        let dropped = cap.stats.dropped.load(Ordering::Relaxed);
        if dropped > self.padded {
            f(Chunk::Lost(dropped - self.padded), ch);
            self.padded = dropped;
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
    /// The stream that carries the LTC is open. Without it the decoder gets
    /// no samples and would stay on its last answer: locked.
    stream_open: bool,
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
            stream_open: false,
        }
    }

    fn reset(&mut self, rate: u32, channels: usize, snap: &mut Snapshot) {
        if usize::from(self.channel) > channels {
            snap.push_event(Level::Error, format!("LTC channel {} not in a {channels}-channel input", self.channel));
            self.input = None;
            return;
        }
        // The generator is still the same one: keep the rate measured so far.
        let mut input = LtcInput::new(rate, channels as u16, self.channel);
        if let Some(old) = &self.input {
            input.keep_rate_from(old);
        }
        self.input = Some(input);
        self.rate_reported = false;
        self.stream_open = true;
    }

    fn feed(&mut self, part: &[f32], snap: &mut Snapshot) {
        let events = self.input.as_mut().map(|input| input.push(part));
        self.handle(events, snap);
    }

    /// Samples were lost before the decoder: it gets silence in their place.
    fn lost(&mut self, samples: u64, snap: &mut Snapshot) {
        let events = self.input.as_mut().map(|input| input.skip(samples));
        self.handle(events, snap);
    }

    fn handle(&mut self, events: Option<Result<Vec<LtcEvent>, ltc::LtcError>>, snap: &mut Snapshot) {
        let events = match events {
            Some(Ok(e)) => e,
            Some(Err(e)) => {
                snap.push_event(Level::Error, format!("LTC decoder: {e}"));
                return;
            }
            None => return,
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
        self.stream_open && self.input.as_ref().is_some_and(LtcInput::locked)
    }

    fn rate(&self) -> (FrameRate, bool) {
        (self.last_frame.map_or(FrameRate::FPS_25, |f| f.rate), self.last_frame.is_some_and(|f| f.drop_frame))
    }

    /// Once per tick, after feeding: ties the decoder's position to
    /// `stream_at`, the moment the last sample fed to it arrived. `open`
    /// says whether the stream that carries the LTC is open at all.
    ///
    /// The position is never tied to `now`: without new samples the pair
    /// from the last tick that had some is still the right one, and the
    /// clock runs on from it.
    fn update(&mut self, stream_at: Option<Instant>, open: bool, now: Instant, snap: &mut Snapshot) {
        if self.stream_open && !open {
            if self.locked() {
                self.rate_reported = false;
                snap.push_event(Level::Warn, "LTC lost (its input stopped), freewheeling");
            }
            self.stream_open = false;
        }
        match (self.input.as_ref().filter(|_| self.locked()), stream_at) {
            (Some(input), Some(at)) => {
                self.lost_since = None;
                if let Some(frames) = input.position() {
                    self.anchor = Some((at, frames));
                }
            }
            (Some(_), None) => {}
            (None, _) if self.anchor.is_some() => {
                self.lost_since.get_or_insert(now);
            }
            (None, _) => {}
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

    fn set_layout(&mut self, layout: Option<Layout>, connected: bool) {
        self.clock = layout.as_ref().map(BleClock::new);
        if let Some(c) = self.clock.as_mut() {
            c.set_connected(connected);
        }
        self.layout = layout;
    }

    fn drain(&mut self, snap: &mut Snapshot) {
        while let Ok(update) = self.rx.try_recv() {
            match update {
                BleUpdate::Event(level, text) => snap.push_event(level, text),
                BleUpdate::Seen(names) => snap.ble_seen = names,
                BleUpdate::Device(name) => snap.ble.device = name,
                BleUpdate::Link { connected, rssi_dbm } => {
                    snap.ble_link.connected = connected;
                    snap.ble_link.rssi_dbm = rssi_dbm;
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
        snap.ble_link.last_packet = Some(at);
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
                Jam::Slewed | Jam::Ignored => {}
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
        // Each packet blinks the LED, then it goes dark.
        assert!(snap.ble_link.blink(t0));
        assert!(!snap.ble_link.blink(t0 + BleLink::BLINK));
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
        l.update(Some(t0), true, t0 + Duration::from_secs(1), &mut empty_snapshot());
        assert_eq!(l.lost_since, Some(t0 + Duration::from_secs(1)));
        let (lock, tc, _) = l.now(t0 + Duration::from_millis(2_040));
        assert_eq!(lock, TcLock::Freewheel);
        assert_eq!(tc.unwrap().to_string(), "10:00:02:01");
    }

    /// 25 fps LTC from 10:07:12:00, mono, 48 kHz.
    fn ltc_pcm(frames: usize) -> Vec<f32> {
        use timecode_tools::synth::{SynthConfig, generate};
        let cfg = SynthConfig {
            sample_rate: 48_000,
            rate: 25.0,
            nominal_fps: 25,
            start_index: (10 * 3600 + 7 * 60 + 12) * 25,
            frame_count: frames,
            ..Default::default()
        };
        generate(cfg).pcm.iter().map(|&s| f32::from(s) / 32768.0).collect()
    }

    /// The stream that carries LTC stops (unplugged, stalled): the source
    /// must go to freewheel with a running timecode, not stay locked on the
    /// last value, and a take must be stamped with the running value.
    #[test]
    fn ltc_freewheels_when_its_stream_stops() {
        let mut snap = empty_snapshot();
        let mut l = LtcState::new(1, false);
        l.reset(48_000, 1, &mut snap);
        let t0 = Instant::now();
        // 4 s of signal, the last sample of which arrives at `t0`.
        for block in ltc_pcm(100).chunks(960) {
            l.feed(block, &mut snap);
        }
        l.update(Some(t0), true, t0, &mut snap);
        assert_eq!(l.now(t0).0, TcLock::Locked);
        assert_eq!(l.now(t0).1.unwrap().to_string(), "10:07:16:00");

        // The slot closes its stream: no samples, no arrival time.
        let t1 = t0 + Duration::from_secs(3);
        l.update(None, false, t1, &mut snap);
        let (lock, tc, _) = l.now(t1);
        assert_eq!(lock, TcLock::Freewheel);
        assert_eq!(tc.unwrap().to_string(), "10:07:19:00", "the clock runs on");
        assert_eq!(l.lost_since, Some(t1));
        let lost = |snap: &Snapshot| snap.events.iter().filter(|e| e.text.starts_with("LTC lost")).count();
        l.update(None, false, t1 + Duration::from_millis(20), &mut snap);
        assert_eq!(lost(&snap), 1, "reported once");

        // Reopened, not locked yet: still the old clock, and the rate is kept.
        l.reset(48_000, 1, &mut snap);
        let t2 = t0 + Duration::from_secs(5);
        l.update(None, true, t2, &mut snap);
        assert_eq!(l.now(t2).0, TcLock::Freewheel);
        let (frames, rate, _) = l.frames_at(t2).unwrap();
        assert!((frames - ((10 * 3600 + 7 * 60 + 21) * 25) as f64).abs() < 0.1, "{frames}");
        assert_eq!(rate.label(), "25");
    }

    /// Samples lost before the decoder are replaced by silence, so the
    /// timecode after the hole is still at the right place in the stream.
    #[test]
    fn lost_samples_do_not_shift_the_ltc_position() {
        let mut snap = empty_snapshot();
        let mut l = LtcState::new(1, false);
        l.reset(48_000, 1, &mut snap);
        let pcm = ltc_pcm(200);
        // 100 ms goes missing after 3 s.
        let (before, after) = (&pcm[..144_000], &pcm[148_800..]);
        before.chunks(960).for_each(|b| l.feed(b, &mut snap));
        l.lost(4_800, &mut snap);
        after.chunks(960).for_each(|b| l.feed(b, &mut snap));
        let t0 = Instant::now();
        l.update(Some(t0), true, t0, &mut snap);
        assert_eq!(l.now(t0).0, TcLock::Locked);
        assert_eq!(l.now(t0).1.unwrap().to_string(), "10:07:20:00");
        assert!(!snap.events.iter().any(|e| e.text.contains("jumped")), "{:?}", snap.events);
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
            settings: Settings {
                audio_device: std::env::var("WILDTRACK_AUDIO").ok(),
                rec_dirs: vec![dir.join("a"), dir.join("b")],
                format: SampleFormat::Float32,
                ..Settings::default()
            },
            save_to: None,
            notes: Vec::new(),
        };
        let mut engine = crate::engine::Engine::spawn(move || Live::new(config), starting_snapshot(), None).unwrap();
        let sleep = |ms| std::thread::sleep(Duration::from_millis(ms));
        sleep(1500);
        let _ = engine.command(Command::ToggleRecord);
        // As if the terminal hangs: nobody asks for the state for 2 s.
        sleep(2000);
        let _ = engine.command(Command::ToggleRecord);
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
    fn microphones_have_short_names() {
        assert_eq!(short_name(0, "DJI Mic Mini"), "1 Mic Mini");
        assert_eq!(short_name(1, "DJI Mic Mini 2"), "2 Mic Mini 2");
        assert_eq!(short_name(1, "TX2"), "2 TX2");
    }

    #[test]
    fn empty_snapshot_has_no_master() {
        let s = empty_snapshot();
        assert!(s.master().is_none());
        assert!(!s.demo);
        assert_eq!(s.ltc.lock, TcLock::NoSignal);
    }
}

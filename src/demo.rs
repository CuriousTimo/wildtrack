//! Simulated devices for developing the UI without hardware.
//!
//! LTC and BLE both follow the wall clock (as if fed by the same UltraSync ONE
//! master). Keys in the TUI can drop each device to exercise fallbacks.

use std::collections::VecDeque;
use std::time::Instant;

use chrono::Timelike;

use crate::state::{
    BleLink, ChannelMeter, Command, DestState, DestStatus, DjiStatus, EndWhy, Fault, Level, MicInStatus, Recording,
    Reply, Snapshot, Source, TakeEnd, TcLock, TcSource, TxStatus,
};
use crate::timecode::{FrameRate, Timecode};

const SAMPLE_RATE: u32 = 48_000;
/// 2 channels x 24-bit x 48 kHz.
const BYTES_PER_SEC: u64 = 2 * 3 * SAMPLE_RATE as u64;
const FREE_BYTES_AT_START: u64 = 48 * 1024 * 1024 * 1024;
const FLOOR_DB: f32 = -90.0;
const PEAK_HOLD_SECS: f32 = 1.5;
const PEAK_FALL_DB_PER_SEC: f32 = 20.0;
const CLIP_LATCH_SECS: f32 = 2.0;

pub struct Demo {
    snap: Snapshot,
    rng: XorShift,
    started: Instant,
    last: Instant,
    bytes_written: u64,
    voices: Vec<Voice>,
    ble_down_since: Option<Instant>,
    ltc_down: bool,
    dji_down: bool,
}

/// Per-channel speech-like level generator.
struct Voice {
    talking: bool,
    switch_in: f32,
    level_db: f32,
    hold_left: f32,
    clip_left: f32,
}

impl Demo {
    pub fn new() -> Self {
        let rate = FrameRate::FPS_25;
        let mut snap = Snapshot {
            recording: None,
            rec_waiting: false,
            next_take: 1,
            take_set: false,
            storage_left_secs: Some(FREE_BYTES_AT_START / BYTES_PER_SEC),
            rec_dir: "/media/sd".into(),
            rec_format: "24-bit",
            channels: [("CH1 DJI Mic 2", "1 Mic 2"), ("CH2 DJI Mic Mini", "2 Mic Mini"), ("LTC in", "LTC in")]
                .into_iter()
                .map(|(name, short)| ChannelMeter {
                    name: name.into(),
                    short: short.into(),
                    rms_db: FLOOR_DB,
                    peak_db: FLOOR_DB,
                    peak_hold_db: FLOOR_DB,
                    clipped: false,
                    ltc: name == "LTC in",
                })
                .collect(),
            ltc: TcSource {
                name: "LTC",
                device: "Line in, channel 1".into(),
                lock: TcLock::Locked,
                timecode: None,
                rate,
                rate_assumed: false,
                free_secs: None,
                position: None,
                drop_frame: false,
            },
            ble: TcSource {
                name: "BLE",
                device: "BLE timecode".into(),
                lock: TcLock::Locked,
                timecode: None,
                rate,
                rate_assumed: false,
                free_secs: None,
                position: None,
                drop_frame: false,
            },
            ltc_ble_offset_ms: None,
            dji: DjiStatus {
                connected: true,
                stereo: true,
                gain_db: Some(0),
                tx: [
                    TxStatus { name: "DJI Mic 2".into(), battery_pct: Some(82), link: true },
                    TxStatus { name: "DJI Mic Mini".into(), battery_pct: Some(64), link: true },
                ],
                settings: dji_settings(),
            },
            mic_in: MicInStatus { device: "Onboard in".into(), sample_rate: SAMPLE_RATE, open: true, receiving: true },
            audio_in: MicInStatus { device: "USB audio".into(), sample_rate: SAMPLE_RATE, open: true, receiving: true },
            ble_link: BleLink::new(true, Some(-61)),
            destinations: vec![DestStatus {
                path: "/media/sd".into(),
                free_secs: Some(FREE_BYTES_AT_START / BYTES_PER_SEC),
                state: DestState::Ready,
                note: String::new(),
            }],
            last_end: None,
            events: VecDeque::new(),
            events_total: 0,
            demo: true,
            settings: Some(crate::settings::Settings::default()),
            audio_inputs: Vec::new(),
            audio_outputs: Vec::new(),
            ble_seen: Vec::new(),
            fps_mismatch: None,
            stalled: false,
        };
        snap.push_event(Level::Info, "Demo mode: all devices are simulated");
        snap.push_event(Level::Info, "DJI receiver attached (2ca3), Stereo mode applied");
        snap.push_event(Level::Info, "Mic in opened: 48 kHz, LTC locked at 25 fps");
        snap.push_event(Level::Info, "UltraSync BLUE connected: config read, timecode notifications subscribed");

        let now = Instant::now();
        let mut demo = Self {
            snap,
            rng: XorShift(0x9E37_79B9_7F4A_7C15),
            started: now,
            last: now,
            bytes_written: 0,
            voices: (0..2)
                .map(|i| Voice {
                    talking: i == 0,
                    switch_in: 1.0 + i as f32,
                    level_db: FLOOR_DB,
                    hold_left: 0.0,
                    clip_left: 0.0,
                })
                .collect(),
            ble_down_since: None,
            ltc_down: false,
            dji_down: false,
        };
        demo.update();
        demo
    }

    fn update(&mut self) {
        let now = Instant::now();
        let dt = now.duration_since(self.last).as_secs_f32();
        self.last = now;

        self.update_timecode(now);
        self.update_meters(dt);
        self.update_storage(dt);

        // Slow battery drain so the bars visibly move during a long demo.
        let mins = self.started.elapsed().as_secs_f32() / 60.0;
        if !self.dji_down {
            for (tx, start) in self.snap.dji.tx.iter_mut().zip([82.0, 64.0]) {
                tx.battery_pct = Some((start - mins).max(0.0) as u8);
            }
        }
    }

    fn update_timecode(&mut self, now: Instant) {
        let fps = self.snap.ltc.rate.nominal();
        let wall = chrono::Local::now().time();
        let secs = wall.num_seconds_from_midnight() as f64 + (wall.nanosecond().min(999_999_999) as f64 / 1e9);
        let exact = |offset_ms: f64| (secs + offset_ms / 1000.0) * fps as f64;
        let frames_at = |offset_ms: f64| exact(offset_ms) as u64;

        self.snap.ltc.timecode = (!self.ltc_down).then(|| Timecode::from_frames(frames_at(0.0), fps));
        self.snap.ltc.position = (!self.ltc_down).then(|| (now, exact(0.0)));

        // BLE sits a few ms behind LTC with jitter; while freewheeling it drifts.
        let ble_offset_ms = match self.ble_down_since {
            None => -3.0 - self.rng.next_f32() as f64 * 4.0,
            Some(since) => -3.0 - now.duration_since(since).as_secs_f64() * 2.0,
        };
        let ble_frames = frames_at(ble_offset_ms);
        // Like the BLUE: one packet a second, at frame 08.
        if self.ble_down_since.is_none() && ble_frames % u64::from(fps) == 8 {
            self.snap.ble_link.last_packet = Some(now);
        }
        self.snap.ble.timecode = Some(Timecode::from_frames(ble_frames, fps));
        self.snap.ble.position = Some((now, exact(ble_offset_ms)));
        self.snap.ltc_ble_offset_ms = (!self.ltc_down).then_some(-ble_offset_ms as f32);
        self.snap.ble_link.rssi_dbm = self.ble_down_since.is_none().then(|| -58 - (self.rng.next_f32() * 6.0) as i16);
    }

    fn update_meters(&mut self, dt: f32) {
        for i in 0..2 {
            let level = if self.dji_down { None } else { Some(self.voice_level(i, dt)) };
            let clip = self.voices[i].clip_left > 0.0;
            let (rms, peak) = match level {
                Some((rms, peak)) => (rms, peak),
                None => (FLOOR_DB, FLOOR_DB),
            };
            set_meter(&mut self.snap.channels[i], &mut self.voices[i], rms, peak, clip, dt);
        }

        // LTC is a steady square-ish wave around -20 dBFS.
        let (rms, peak) = if self.ltc_down {
            (FLOOR_DB, FLOOR_DB)
        } else {
            let j = self.rng.next_f32() * 0.4;
            (-20.0 + j, -17.0 + j)
        };
        let ch = &mut self.snap.channels[2];
        ch.rms_db = rms;
        ch.peak_db = peak;
        ch.peak_hold_db = peak;
    }

    /// Returns (rms, peak) in dBFS for a simulated talker.
    fn voice_level(&mut self, i: usize, dt: f32) -> (f32, f32) {
        let r1 = self.rng.next_f32();
        let r2 = self.rng.next_f32();
        let r3 = self.rng.next_f32();
        let v = &mut self.voices[i];
        v.switch_in -= dt;
        if v.switch_in <= 0.0 {
            v.talking = !v.talking;
            v.switch_in = if v.talking { 2.0 + r1 * 5.0 } else { 0.5 + r1 * 3.0 };
        }
        // Syllable-rate wobble around a talking or room-tone level.
        let target = if v.talking { -20.0 + (r2 - 0.5) * 14.0 } else { -58.0 + r2 * 4.0 };
        let speed = if target > v.level_db { 25.0 } else { 6.0 };
        v.level_db += (target - v.level_db) * (speed * dt).min(1.0);

        if v.talking && r3 < 0.002 {
            v.clip_left = CLIP_LATCH_SECS;
            return (v.level_db, 0.0);
        }
        let peak = (v.level_db + 4.0 + r3 * 8.0).min(-0.5);
        (v.level_db, peak)
    }

    fn update_storage(&mut self, dt: f32) {
        if self.snap.recording.is_some() {
            self.bytes_written += (BYTES_PER_SEC as f32 * dt) as u64;
        }
        let free = FREE_BYTES_AT_START.saturating_sub(self.bytes_written);
        self.snap.storage_left_secs = Some(free / BYTES_PER_SEC);
        for d in &mut self.snap.destinations {
            d.free_secs = self.snap.storage_left_secs;
            d.state = if self.snap.recording.is_some() { DestState::Recording } else { DestState::Ready };
        }
    }

    fn toggle_record(&mut self) {
        let master = self.snap.master().and_then(|m| Some((m.timecode?, m.rate, m.name)));
        match self.snap.recording.take() {
            None => {
                let take = self.snap.next_take;
                let msg = match master {
                    Some((tc, rate, name)) => {
                        // bext time_reference: samples since midnight.
                        let samples = tc.to_frames(rate.nominal()) * SAMPLE_RATE as u64 / rate.nominal() as u64;
                        format!("REC T{take:03} at {tc} ({name}), bext time_reference {samples}")
                    }
                    None => format!("REC T{take:03} without timecode"),
                };
                self.snap.push_event(Level::Info, msg);
                self.snap.last_end = None;
                self.snap.recording = Some(Recording { take, started: Instant::now(), holes: false });
            }
            Some(rec) => {
                let secs = rec.started.elapsed().as_secs();
                let msg =
                    format!("STOP T{:03} after {:02}:{:02}:{:02}", rec.take, secs / 3600, secs / 60 % 60, secs % 60);
                self.snap.push_event(Level::Info, msg);
                self.snap.last_end = Some(TakeEnd {
                    take: rec.take,
                    why: EndWhy::User,
                    length: rec.started.elapsed(),
                    at: chrono::Local::now().time(),
                    incomplete: Vec::new(),
                });
                self.snap.next_take += 1;
            }
        }
    }

    fn mark(&mut self) -> String {
        let tc = self.snap.master().and_then(|m| m.timecode);
        let at = tc.map_or("no timecode".to_string(), |t| t.to_string());
        let msg = match &self.snap.recording {
            Some(rec) => format!("MARK in T{:03} at {at}", rec.take),
            None => format!("MARK at {at} (not recording)"),
        };
        self.snap.push_event(Level::Info, msg);
        at
    }

    fn toggle_fault(&mut self, fault: Fault) {
        match fault {
            Fault::Ble => {
                if self.ble_down_since.take().is_some() {
                    self.snap.ble.lock = TcLock::Locked;
                    self.snap.ble_link.connected = true;
                    self.snap
                        .push_event(Level::Info, "UltraSync BLUE reconnected: config read, notifications resubscribed");
                } else {
                    self.ble_down_since = Some(Instant::now());
                    self.snap.ble.lock = TcLock::Freewheel;
                    self.snap.ble_link.connected = false;
                    self.snap.push_event(Level::Warn, "UltraSync BLUE disconnected, BLE clock freewheeling");
                }
            }
            Fault::Ltc => {
                self.ltc_down = !self.ltc_down;
                if self.ltc_down {
                    self.snap.ltc.lock = TcLock::NoSignal;
                    self.snap.push_event(Level::Warn, "LTC signal lost on mic in");
                } else {
                    self.snap.ltc.lock = TcLock::Locked;
                    self.snap.push_event(Level::Info, "LTC locked at 25 fps");
                }
            }
            Fault::Dji => {
                self.dji_down = !self.dji_down;
                let d = &mut self.snap.dji;
                d.connected = !self.dji_down;
                d.stereo = !self.dji_down;
                d.settings = if self.dji_down { Vec::new() } else { dji_settings() };
                // Without the receiver there is no audio input either.
                self.snap.audio_in.open = !self.dji_down;
                for tx in &mut d.tx {
                    tx.link = !self.dji_down;
                    if self.dji_down {
                        tx.battery_pct = None;
                    }
                }
                if self.dji_down {
                    self.snap.push_event(Level::Error, "DJI receiver detached");
                } else {
                    self.snap.push_event(Level::Info, "DJI receiver attached (2ca3), Stereo mode re-applied");
                }
            }
        }
    }
}

/// The settings of a simulated receiver, as they come out of the box.
fn dji_settings() -> Vec<crate::state::DjiSetting> {
    let mut status = dji_device::DeviceStatus::disconnected("dji-mic-mini");
    status.connected = true;
    for (id, value) in [
        ("noise-cancel-power", "off"),
        ("noise-cancel", "basic"),
        ("noise-cancel-button", "on"),
        ("low-cut", "off"),
        ("clip-limiter", "on"),
        ("tx-auto-off-15m", "on"),
        ("auto-off-15m", "on"),
        ("mic-leds", "on"),
    ] {
        status.settings.insert(id.into(), value.into());
    }
    crate::dji::settings(&status)
}

fn set_meter(ch: &mut ChannelMeter, v: &mut Voice, rms: f32, peak: f32, clip: bool, dt: f32) {
    ch.rms_db = rms;
    ch.peak_db = peak;
    if peak >= ch.peak_hold_db {
        ch.peak_hold_db = peak;
        v.hold_left = PEAK_HOLD_SECS;
    } else if v.hold_left > 0.0 {
        v.hold_left -= dt;
    } else {
        ch.peak_hold_db = (ch.peak_hold_db - PEAK_FALL_DB_PER_SEC * dt).max(peak);
    }
    v.clip_left = (v.clip_left - dt).max(0.0);
    ch.clipped = clip;
}

impl Source for Demo {
    fn snapshot(&mut self) -> &Snapshot {
        self.update();
        &self.snap
    }

    fn command(&mut self, cmd: Command) -> Reply {
        let running = self.snap.recording.as_ref().map(|r| r.take);
        match cmd {
            Command::ToggleRecord => self.toggle_record(),
            Command::StartRecord => match running {
                Some(take) => return Err(format!("T{take:03} is already recording.")),
                None => self.toggle_record(),
            },
            Command::StopRecord { take } if running == Some(take) => self.toggle_record(),
            Command::StopRecord { take } => return Err(format!("T{take:03} is not recording any more.")),
            Command::Mark => return Ok(Some(self.mark())),
            Command::SimulateFault(f) => self.toggle_fault(f),
            Command::TerminalLost => {}
            // Settings are kept and shown; the simulated devices stay as they are.
            Command::Configure(settings) => {
                if running.is_some() {
                    return Err("Stop recording first.".into());
                }
                settings.check_from_screen()?;
                self.snap.push_event(Level::Info, format!("Settings changed ({} fps)", settings.fps));
                self.snap.settings = Some(*settings);
            }
            Command::SetSlate { scene, take } => {
                if running.is_some() {
                    return Err("Stop recording first.".into());
                }
                if let Some(s) = self.snap.settings.as_mut() {
                    s.scene = scene;
                }
                (self.snap.next_take, self.snap.take_set) = (take.unwrap_or(1), take.is_some());
            }
            Command::SetDji { setting, value, tx } => {
                if running.is_some() {
                    return Err("Stop recording first.".into());
                }
                let ask = crate::live::dji_ask(&self.snap.dji, &setting, value, tx)?;
                let text = ask.setting.say(&ask.value);
                let all = &mut self.snap.dji.settings;
                all.iter_mut().filter(|s| **s == ask.setting).for_each(|s| s.value = ask.value.clone());
                self.snap.push_event(Level::Info, format!("DJI {text}"));
                return Ok(Some(text));
            }
            Command::UseLtcFps => return Err("The LTC already runs at the project frame rate.".into()),
            Command::ListDevices => {
                self.snap.audio_inputs = vec!["USB audio".into(), "Onboard in".into()];
                self.snap.audio_outputs = vec!["Onboard out".into()];
            }
        }
        Ok(None)
    }

    fn note(&mut self, level: Level, text: String) {
        self.snap.push_event(level, text);
    }
}

/// Tiny deterministic PRNG; good enough for fake meters.
struct XorShift(u64);

impl XorShift {
    fn next_f32(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 40) as f32 / (1u64 << 24) as f32
    }
}

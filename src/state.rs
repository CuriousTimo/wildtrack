//! Recorder status as seen by the user interfaces.
//!
//! A [`Source`] produces a [`Snapshot`] that UIs (the SSH TUI now, the hardware
//! display later) render. Real backends will fill it from lock-free state that
//! the audio/BLE threads publish; the demo source fakes it.

use std::collections::VecDeque;
use std::time::Instant;

use chrono::NaiveTime;

use crate::settings::Settings;
use crate::timecode::{FrameRate, Timecode};

pub const MAX_EVENTS: usize = 200;

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub recording: Option<Recording>,
    /// A take ended because the input went away; recording resumes in a new
    /// take when the input is back.
    pub rec_waiting: bool,
    pub next_take: u32,
    /// `next_take` was set by hand, not counted.
    pub take_set: bool,
    /// Remaining recording time on the target storage, when known.
    pub storage_left_secs: Option<u64>,
    pub rec_dir: String,
    /// File format of takes, e.g. "24-bit".
    pub rec_format: &'static str,
    pub channels: Vec<ChannelMeter>,
    pub ltc: TcSource,
    pub ble: TcSource,
    /// LTC minus BLE, in milliseconds, when both have a timecode.
    pub ltc_ble_offset_ms: Option<f32>,
    pub dji: DjiStatus,
    pub mic_in: MicInStatus,
    /// The main audio input: what is recorded.
    pub audio_in: MicInStatus,
    pub ble_link: BleLink,
    /// Recording destinations (one per `--rec-dir`).
    pub destinations: Vec<DestStatus>,
    /// How the last take ended; `None` until one has, and while one runs.
    pub last_end: Option<TakeEnd>,
    pub events: VecDeque<Event>,
    /// Events pushed so far, including those no longer in `events`.
    pub events_total: u64,
    pub demo: bool,
    /// The settings in effect; `None` where they cannot be changed.
    pub settings: Option<Settings>,
    /// Audio inputs found at the last look, by name.
    pub audio_inputs: Vec<String>,
    /// Audio outputs found at the last look, by name.
    pub audio_outputs: Vec<String>,
    /// BLE devices seen at the last scan, by name.
    pub ble_seen: Vec<String>,
    /// The LTC frame rate, as a settings key ("29.97"), while it differs
    /// from the project's.
    pub fps_mismatch: Option<String>,
    /// The recorder has not reported for a while: everything here is old.
    /// Set by the engine's handle, never by the recorder itself.
    pub stalled: bool,
}

#[derive(Clone, Debug)]
pub struct Recording {
    pub take: u32,
    pub started: Instant,
    /// Audio was lost during this take (dropped samples or input gaps).
    pub holes: bool,
}

#[derive(Clone, Debug)]
pub struct TakeEnd {
    pub take: u32,
    pub why: EndWhy,
    pub length: std::time::Duration,
    pub at: NaiveTime,
    /// Destinations (paths) the take is not complete on.
    pub incomplete: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndWhy {
    /// Someone stopped it.
    User,
    /// The audio input went away.
    InputLost,
    /// Every destination failed.
    NoDestination,
}

#[derive(Clone, Debug)]
pub struct ChannelMeter {
    pub name: String,
    /// For a small screen: "1 Mic Mini".
    pub short: String,
    pub rms_db: f32,
    pub peak_db: f32,
    pub peak_hold_db: f32,
    /// Latched clip indicator.
    pub clipped: bool,
    /// The LTC input's row, not a channel that is recorded.
    pub ltc: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TcLock {
    NoSignal,
    Locked,
    Freewheel,
}

impl TcLock {
    pub fn label(self) -> &'static str {
        match self {
            TcLock::NoSignal => "NOSIG",
            TcLock::Locked => "LOCK",
            TcLock::Freewheel => "FREE",
        }
    }
}

#[derive(Clone, Debug)]
pub struct TcSource {
    /// Short name: "LTC" or "BLE".
    pub name: &'static str,
    /// What it comes from: the port's description or name for LTC, the
    /// connected device's name for BLE.
    pub device: String,
    pub lock: TcLock,
    pub timecode: Option<Timecode>,
    pub rate: FrameRate,
    /// `rate` is a guess: 24 and 23.976 (30 and 29.97) look the same until
    /// the frame spacing has been measured.
    pub rate_assumed: bool,
    /// How long the source has been freewheeling.
    pub free_secs: Option<u64>,
    /// Where the source is, more exactly than `timecode`: frames since
    /// midnight (with a fraction) at a moment. A front end that draws the
    /// timecode itself runs on from this at `rate`.
    pub position: Option<(Instant, f64)>,
    pub drop_frame: bool,
}

#[derive(Clone, Debug)]
pub struct DjiStatus {
    pub connected: bool,
    pub stereo: bool,
    /// Receiver gain in dB, when the receiver reports it.
    pub gain_db: Option<i8>,
    pub tx: [TxStatus; 2],
    /// What can be set on the receiver and its microphones, as it reports it.
    pub settings: Vec<DjiSetting>,
}

/// A setting of the DJI receiver or its microphones. They live there, not in
/// Wildtrack's settings, and stay there after unplugging.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DjiSetting {
    pub id: &'static str,
    /// The microphone it is for, from 1; `None` for all of them or the receiver.
    pub tx: Option<u8>,
    pub label: &'static str,
    pub hint: &'static str,
    pub value: String,
    /// What it can be: the value, and its name for people.
    pub choices: &'static [(&'static str, &'static str)],
}

impl DjiSetting {
    /// "Low cut: On", "Voice tone (mic 2): Rich".
    pub fn say(&self, value: &str) -> String {
        let name = self.choices.iter().find(|c| c.0 == value).map_or(value, |c| c.1);
        let mic = self.tx.map_or_else(String::new, |n| format!(" (mic {n})"));
        format!("{}{mic}: {name}", self.label)
    }
}

#[derive(Clone, Debug)]
pub struct TxStatus {
    pub name: String,
    pub battery_pct: Option<u8>,
    pub link: bool,
}

#[derive(Clone, Debug)]
pub struct MicInStatus {
    pub device: String,
    pub sample_rate: u32,
    pub open: bool,
    /// Audio came in during the last second: the stream is open and runs.
    pub receiving: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DestState {
    /// Writable, not recording.
    Ready,
    Recording,
    /// Recording, but the drive has not taken data for a while; the audio
    /// waits in a queue.
    Stalled,
    /// Failed during this take; the take continues on the others.
    Failed,
    /// Not writable (missing, full or unmounted).
    Unavailable,
}

#[derive(Clone, Debug)]
pub struct DestStatus {
    pub path: String,
    /// Remaining recording time at the current format.
    pub free_secs: Option<u64>,
    pub state: DestState,
    /// Why it is unavailable, e.g. "not mounted"; otherwise a limit worth
    /// showing ("FAT32": 4 GiB per take) or empty.
    pub note: String,
}

#[derive(Clone, Debug)]
pub struct BleLink {
    pub connected: bool,
    pub rssi_dbm: Option<i16>,
    /// When the last timecode packet arrived: the BLUE sends one as its LED
    /// blinks.
    pub last_packet: Option<Instant>,
}

impl BleLink {
    /// How long the LED shows lit after a packet.
    pub const BLINK: std::time::Duration = std::time::Duration::from_millis(200);

    pub fn new(connected: bool, rssi_dbm: Option<i16>) -> Self {
        Self { connected, rssi_dbm, last_packet: None }
    }

    /// The BLUE's LED, mirrored: lit just after each packet.
    pub fn blink(&self, now: Instant) -> bool {
        self.last_packet.is_some_and(|t| now.saturating_duration_since(t) < Self::BLINK)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

#[derive(Clone, Debug)]
pub struct Event {
    pub at: NaiveTime,
    pub level: Level,
    pub text: String,
}

impl Snapshot {
    /// The timecode the recorder stamps files with: a locked source first
    /// (LTC before BLE), then a freewheeling one.
    pub fn master(&self) -> Option<&TcSource> {
        let sources = [&self.ltc, &self.ble];
        let with = |lock| sources.into_iter().find(|s| s.lock == lock && s.timecode.is_some());
        with(TcLock::Locked).or_else(|| with(TcLock::Freewheel))
    }

    pub fn push_event(&mut self, level: Level, text: impl Into<String>) {
        if self.events.len() == MAX_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(Event { at: chrono::Local::now().time(), level, text: text.into() });
        self.events_total += 1;
    }
}

/// User actions the UI forwards to the backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// One key for both, as on the terminal. With several screens it is
    /// unsafe: two people pressing stop together would stop and start again.
    ToggleRecord,
    /// Refused while a take runs.
    StartRecord,
    /// Refused unless this take is the one running.
    StopRecord {
        take: u32,
    },
    Mark,
    /// New settings; refused while a take runs.
    Configure(Box<Settings>),
    /// Make the project frame rate the one the LTC arrives at.
    UseLtcFps,
    /// Scene and number of the next take: a new scene starts counting
    /// afresh; `take: None` numbers it by itself. Refused while recording,
    /// and for a take that exists.
    SetSlate {
        scene: Option<String>,
        take: Option<u32>,
    },
    /// Change a setting of the DJI receiver or its microphones, one of
    /// `DjiStatus::settings`. Refused while recording.
    SetDji {
        setting: String,
        value: String,
        /// The microphone, from 1, where each has its own.
        tx: Option<u8>,
    },
    /// Look for audio inputs again (`Snapshot::audio_inputs`).
    ListDevices,
    /// The screen this program was started from is gone.
    TerminalLost,
    /// Demo only: simulate a device dropping out / coming back.
    SimulateFault(Fault),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Ble,
    Ltc,
    Dji,
}

/// Whether a command was carried out (with a detail worth showing, such as
/// the timecode of a mark), or why not, in words for the user.
pub type Reply = Result<Option<String>, String>;

pub trait Source {
    fn snapshot(&mut self) -> &Snapshot;
    fn command(&mut self, cmd: Command) -> Reply;
    /// Adds a line to the event list on behalf of a front end.
    fn note(&mut self, _level: Level, _text: String) {}
    /// Called once before the program ends: finish what is being written.
    /// May take a few seconds, never much longer.
    fn finish(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(name: &'static str, lock: TcLock, tc: bool) -> TcSource {
        TcSource {
            name,
            device: String::new(),
            lock,
            timecode: tc.then(|| Timecode::from_frames(0, 25)),
            rate: FrameRate::FPS_25,
            rate_assumed: false,
            free_secs: None,
            position: None,
            drop_frame: false,
        }
    }

    fn snap(ltc: TcSource, ble: TcSource) -> Snapshot {
        Snapshot {
            recording: None,
            rec_waiting: false,
            next_take: 1,
            take_set: false,
            storage_left_secs: None,
            rec_dir: String::new(),
            rec_format: "24-bit",
            channels: vec![],
            ltc,
            ble,
            ltc_ble_offset_ms: None,
            dji: DjiStatus {
                connected: false,
                stereo: false,
                gain_db: None,
                tx: [
                    TxStatus { name: String::new(), battery_pct: None, link: false },
                    TxStatus { name: String::new(), battery_pct: None, link: false },
                ],
                settings: Vec::new(),
            },
            mic_in: MicInStatus { device: String::new(), sample_rate: 48_000, open: false, receiving: false },
            audio_in: MicInStatus { device: String::new(), sample_rate: 48_000, open: false, receiving: false },
            ble_link: BleLink::new(false, None),
            destinations: Vec::new(),
            last_end: None,
            events: VecDeque::new(),
            events_total: 0,
            demo: true,
            settings: None,
            audio_inputs: Vec::new(),
            audio_outputs: Vec::new(),
            ble_seen: Vec::new(),
            fps_mismatch: None,
            stalled: false,
        }
    }

    #[test]
    fn master_prefers_locked_ltc() {
        let s = snap(src("LTC", TcLock::Locked, true), src("BLE", TcLock::Locked, true));
        assert_eq!(s.master().unwrap().name, "LTC");
    }

    #[test]
    fn master_falls_back_to_locked_ble_then_freewheel() {
        let s = snap(src("LTC", TcLock::NoSignal, false), src("BLE", TcLock::Locked, true));
        assert_eq!(s.master().unwrap().name, "BLE");
        let s = snap(src("LTC", TcLock::Freewheel, true), src("BLE", TcLock::NoSignal, false));
        assert_eq!(s.master().unwrap().name, "LTC");
        let s = snap(src("LTC", TcLock::NoSignal, false), src("BLE", TcLock::NoSignal, false));
        assert!(s.master().is_none());
    }

    #[test]
    fn event_log_is_bounded() {
        let mut s = snap(src("LTC", TcLock::NoSignal, false), src("BLE", TcLock::NoSignal, false));
        for i in 0..MAX_EVENTS + 5 {
            s.push_event(Level::Info, format!("e{i}"));
        }
        assert_eq!(s.events.len(), MAX_EVENTS);
        assert_eq!(s.events.front().unwrap().text, "e5");
    }
}

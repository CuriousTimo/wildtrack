//! What goes over the WebSocket, as JSON.
//!
//! Kept apart from `Snapshot`, so the recorder's own types can change without
//! breaking the page. The messages are listed in docs/webui/DESIGN.md.

use std::fmt::Write;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::settings::{RATES, Settings};
use crate::state::{DestState, EndWhy, Level, MicInStatus, Snapshot, TcLock, TcSource};

/// Raised when a page built for the old messages could misread the new ones.
pub const PROTO: u32 = 1;

/// Milliseconds from `epoch` to `at`, negative when `at` is the earlier one.
pub fn ms(epoch: Instant, at: Instant) -> f64 {
    let ms = match at.checked_duration_since(epoch) {
        Some(d) => d.as_secs_f64() * 1e3,
        None => -epoch.duration_since(at).as_secs_f64() * 1e3,
    };
    (ms * 10.0).round() / 10.0
}

/// A command from the page.
#[derive(Deserialize)]
pub struct In {
    pub cmd: String,
    pub id: u64,
    #[serde(default)]
    pub take: Option<u32>,
    /// With `set_slate`: the scene, `None` for none.
    #[serde(default)]
    pub scene: Option<String>,
    /// With `configure`: all settings, as the page shows them.
    #[serde(default)]
    pub settings: Option<Box<Settings>>,
    /// With `set_dji`: which setting, its new value, and the microphone
    /// (from 1) where each has its own.
    #[serde(default)]
    pub setting: Option<String>,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub tx: Option<u8>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Out<'a> {
    Hello {
        proto: u32,
        /// Differs after a restart of the recorder.
        boot: &'a str,
        events: Vec<EventMsg<'a>>,
        state: StateMsg<'a>,
    },
    State(StateMsg<'a>),
    /// Per channel: RMS, peak, peak hold (dBFS) and clip (0 or 1).
    Meters {
        t: f64,
        ch: Vec<(f32, f32, f32, u8)>,
    },
    Event(EventMsg<'a>),
    Ack {
        id: u64,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        /// The timecode of a mark.
        #[serde(skip_serializing_if = "Option::is_none")]
        at: Option<String>,
    },
    Pong {
        id: u64,
        t: f64,
    },
}

impl Out<'_> {
    pub fn json(&self) -> String {
        // Nothing in these types can fail to serialise.
        serde_json::to_string(self).unwrap_or_default()
    }
}

#[derive(Serialize)]
pub struct EventMsg<'a> {
    /// Rises by one per event, so the page can tell that it missed some.
    pub id: u64,
    at: String,
    level: &'static str,
    text: &'a str,
}

/// The events with an id above `after` that the snapshot still holds.
pub fn events(s: &Snapshot, after: u64) -> Vec<EventMsg<'_>> {
    let first = s.events_total - s.events.len() as u64 + 1;
    let skip = after.saturating_add(1).saturating_sub(first).min(s.events.len() as u64) as usize;
    (first + skip as u64..)
        .zip(s.events.iter().skip(skip))
        .map(|(id, e)| EventMsg {
            id,
            at: e.at.format("%H:%M:%S").to_string(),
            level: match e.level {
                Level::Info => "Info",
                Level::Warn => "Warn",
                Level::Error => "Error",
            },
            text: &e.text,
        })
        .collect()
}

pub fn meters(s: &Snapshot, t: f64) -> Out<'static> {
    // A page cannot draw "not a number"; the floor is as good as silence.
    let db = |x: f32| if x.is_finite() { (x.clamp(-120.0, 20.0) * 10.0).round() / 10.0 } else { -120.0 };
    let ch = s.channels.iter().map(|c| (db(c.rms_db), db(c.peak_db), db(c.peak_hold_db), u8::from(c.clipped)));
    Out::Meters { t, ch: ch.collect() }
}

#[derive(Serialize)]
pub struct StateMsg<'a> {
    /// The recorder's clock when this was made, in ms.
    t: f64,
    snap: Snap<'a>,
    extra: Extra<'a>,
}

#[derive(Serialize)]
struct Snap<'a> {
    recording: Option<Rec>,
    rec_waiting: bool,
    next_take: u32,
    take_set: bool,
    storage_left_secs: Option<u64>,
    rec_dir: &'a str,
    rec_format: &'a str,
    channels: Vec<Channel<'a>>,
    ltc: Tc<'a>,
    ble: Tc<'a>,
    ltc_ble_offset_ms: Option<f32>,
    dji: Dji<'a>,
    mic_in: Input<'a>,
    audio_in: Input<'a>,
    ble_link: BleLink,
    destinations: Vec<Dest<'a>>,
    demo: bool,
    stalled: bool,
    /// `None` where settings cannot be changed.
    settings: Option<&'a Settings>,
    audio_inputs: &'a [String],
    audio_outputs: &'a [String],
    ble_seen: &'a [String],
    /// The LTC's frame rate while it differs from the project's.
    fps_mismatch: Option<&'a str>,
    fps_options: &'static [&'static str],
}

#[derive(Serialize)]
struct Rec {
    take: u32,
    elapsed_ms: f64,
    holes: bool,
}

#[derive(Serialize)]
struct Channel<'a> {
    name: &'a str,
    /// The row of a separate LTC input, not a recorded channel.
    ltc: bool,
}

#[derive(Serialize)]
struct Tc<'a> {
    name: &'a str,
    device: &'a str,
    lock: &'static str,
    timecode: Option<String>,
    rate: Rate,
    rate_assumed: bool,
}

#[derive(Serialize)]
struct Rate {
    num: u32,
    den: u32,
}

#[derive(Serialize)]
struct Dji<'a> {
    connected: bool,
    stereo: bool,
    gain_db: Option<i8>,
    tx: Vec<Tx<'a>>,
    settings: Vec<DjiSet<'a>>,
}

/// Something that can be set on the receiver or its microphones.
#[derive(Serialize)]
struct DjiSet<'a> {
    id: &'a str,
    /// The microphone, from 1, where each has its own.
    tx: Option<u8>,
    label: &'a str,
    hint: &'a str,
    value: &'a str,
    /// Pairs of value and name.
    choices: &'a [(&'a str, &'a str)],
}

#[derive(Serialize)]
struct Tx<'a> {
    name: &'a str,
    battery_pct: Option<u8>,
    link: bool,
}

#[derive(Serialize)]
struct Input<'a> {
    device: &'a str,
    sample_rate: u32,
    open: bool,
    receiving: bool,
}

#[derive(Serialize)]
struct BleLink {
    connected: bool,
    rssi_dbm: Option<i16>,
    /// The BLUE's LED, mirrored.
    blink: bool,
}

#[derive(Serialize)]
struct Dest<'a> {
    path: &'a str,
    free_secs: Option<u64>,
    state: &'static str,
    note: &'a str,
}

/// What the page needs beyond `Snapshot`'s own fields.
#[derive(Serialize)]
struct Extra<'a> {
    tc: Anchors,
    free_ms: FreeMs,
    take_end: Option<End<'a>>,
}

#[derive(Serialize)]
struct Anchors {
    ltc: Option<Anchor>,
    ble: Option<Anchor>,
}

/// "At recorder time `at` (ms) the source stood at `frames` since midnight."
/// The page runs on from there at the source's rate.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Anchor {
    pub frames: f64,
    pub at: f64,
    drop: bool,
}

impl Anchor {
    /// Whether a page running on from `self` would be more than half a
    /// frame away from `new`: the source jumped, the page must hear of it.
    pub fn misses(&self, new: &Anchor, fps: f64) -> bool {
        let predicted = self.frames + (new.at - self.at) / 1e3 * fps;
        (new.frames - predicted).abs() > 0.5
    }
}

#[derive(Serialize)]
struct FreeMs {
    ltc: Option<u64>,
    ble: Option<u64>,
}

#[derive(Serialize)]
struct End<'a> {
    take: u32,
    why: &'static str,
    elapsed_ms: u64,
    at: String,
    failed: &'a [String],
}

pub fn anchor(source: &TcSource, epoch: Instant) -> Option<Anchor> {
    let (at, frames) = source.position.filter(|_| source.timecode.is_some())?;
    Some(Anchor { frames: (frames * 1e3).round() / 1e3, at: ms(epoch, at), drop: source.drop_frame })
}

pub fn state(s: &Snapshot, epoch: Instant, now: Instant, stalled: bool) -> StateMsg<'_> {
    fn tc(t: &TcSource) -> Tc<'_> {
        Tc {
            name: t.name,
            device: &t.device,
            lock: match t.lock {
                TcLock::Locked => "Locked",
                TcLock::Freewheel => "Freewheel",
                TcLock::NoSignal => "NoSignal",
            },
            timecode: t.timecode.map(|t| t.to_string()),
            rate: Rate { num: t.rate.num, den: t.rate.den },
            rate_assumed: t.rate_assumed,
        }
    }
    fn input(i: &MicInStatus) -> Input<'_> {
        Input { device: &i.device, sample_rate: i.sample_rate, open: i.open, receiving: i.receiving }
    }
    let snap = Snap {
        recording: s.recording.as_ref().map(|r| Rec {
            take: r.take,
            elapsed_ms: now.saturating_duration_since(r.started).as_millis() as f64,
            holes: r.holes,
        }),
        rec_waiting: s.rec_waiting,
        next_take: s.next_take,
        take_set: s.take_set,
        storage_left_secs: s.storage_left_secs,
        rec_dir: &s.rec_dir,
        rec_format: s.rec_format,
        channels: s.channels.iter().map(|c| Channel { name: &c.name, ltc: c.ltc }).collect(),
        ltc: tc(&s.ltc),
        ble: tc(&s.ble),
        ltc_ble_offset_ms: s.ltc_ble_offset_ms.filter(|x| x.is_finite()),
        dji: Dji {
            connected: s.dji.connected,
            stereo: s.dji.stereo,
            gain_db: s.dji.gain_db,
            tx: s.dji.tx.iter().map(|t| Tx { name: &t.name, battery_pct: t.battery_pct, link: t.link }).collect(),
            settings: s
                .dji
                .settings
                .iter()
                .map(|x| DjiSet {
                    id: x.id,
                    tx: x.tx,
                    label: x.label,
                    hint: x.hint,
                    value: &x.value,
                    choices: x.choices,
                })
                .collect(),
        },
        mic_in: input(&s.mic_in),
        audio_in: input(&s.audio_in),
        ble_link: BleLink {
            connected: s.ble_link.connected,
            rssi_dbm: s.ble_link.rssi_dbm,
            blink: s.ble_link.blink(now),
        },
        destinations: s
            .destinations
            .iter()
            .map(|d| Dest {
                path: &d.path,
                free_secs: d.free_secs,
                state: match d.state {
                    DestState::Ready => "Ready",
                    DestState::Recording => "Recording",
                    DestState::Stalled => "Stalled",
                    DestState::Failed => "Failed",
                    DestState::Unavailable => "Unavailable",
                },
                note: &d.note,
            })
            .collect(),
        demo: s.demo,
        stalled,
        settings: s.settings.as_ref(),
        audio_inputs: &s.audio_inputs,
        audio_outputs: &s.audio_outputs,
        ble_seen: &s.ble_seen,
        fps_mismatch: s.fps_mismatch.as_deref(),
        fps_options: &RATES,
    };
    let extra = Extra {
        tc: Anchors { ltc: anchor(&s.ltc, epoch), ble: anchor(&s.ble, epoch) },
        free_ms: FreeMs { ltc: s.ltc.free_secs.map(|x| x * 1000), ble: s.ble.free_secs.map(|x| x * 1000) },
        take_end: s.last_end.as_ref().map(|e| End {
            take: e.take,
            why: match e.why {
                EndWhy::User => "user",
                EndWhy::InputLost => "input",
                EndWhy::NoDestination => "destinations",
            },
            elapsed_ms: e.length.as_millis() as u64,
            at: e.at.format("%H:%M:%S").to_string(),
            failed: &e.incomplete,
        }),
    };
    StateMsg { t: ms(epoch, now), snap, extra }
}

/// Everything in the state that changes in steps. When this differs from
/// what a page was last sent, the page gets the state at once; what moves
/// all the time (timecode, free space, levels) waits for the next second.
pub fn change_key(s: &Snapshot, stalled: bool) -> String {
    let mut k = String::with_capacity(512);
    let tc = |t: &TcSource| (t.lock, t.timecode.is_some(), t.rate, t.rate_assumed, t.drop_frame);
    let _ = write!(
        k,
        "{:?}{:?}",
        (
            s.recording.as_ref().map(|r| (r.take, r.holes)),
            s.rec_waiting,
            (s.next_take, s.take_set),
            s.rec_format,
            s.storage_left_secs.map(|secs| secs < 1800),
            stalled,
        ),
        (
            tc(&s.ltc),
            tc(&s.ble),
            &s.dji,
            &s.mic_in,
            &s.audio_in,
            s.ble_link.connected,
            s.ble_link.blink(Instant::now())
        ),
    );
    for c in &s.channels {
        let _ = write!(k, "{:?}", c.name);
    }
    let _ = write!(k, "{:?}", (&s.settings, &s.audio_inputs, &s.audio_outputs, &s.ble_seen, &s.fps_mismatch));
    for d in &s.destinations {
        let _ = write!(k, "{:?}", (&d.path, d.state, &d.note, d.free_secs.is_some()));
    }
    if let Some(e) = &s.last_end {
        let _ = write!(k, "{:?}", (e.take, e.why, &e.incomplete));
    }
    k
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::demo::Demo;
    use crate::state::Source;

    #[test]
    fn times_are_signed() {
        let epoch = Instant::now();
        assert_eq!(ms(epoch, epoch + Duration::from_micros(1_234_560)), 1234.6);
        assert_eq!(ms(epoch + Duration::from_millis(250), epoch), -250.0);
    }

    #[test]
    fn events_keep_their_ids_when_old_ones_are_gone() {
        let mut snap = Demo::new().snapshot().clone();
        snap.events.clear();
        snap.events_total = 0;
        for i in 1..=crate::state::MAX_EVENTS + 50 {
            snap.push_event(Level::Info, format!("e{i}"));
        }
        let all = events(&snap, 0);
        assert_eq!(all.len(), crate::state::MAX_EVENTS);
        assert_eq!((all[0].id, all[0].text), (51, "e51"));
        let new = events(&snap, 248);
        assert_eq!(new.iter().map(|e| e.id).collect::<Vec<_>>(), [249, 250]);
        assert_eq!(new[1].text, "e250");
        assert!(events(&snap, 250).is_empty());
        assert!(events(&snap, 900).is_empty());
    }

    #[test]
    fn a_running_clock_is_not_a_change_but_a_lost_lock_is() {
        let mut demo = Demo::new();
        let a = demo.snapshot().clone();
        std::thread::sleep(Duration::from_millis(60));
        let mut b = demo.snapshot().clone();
        assert_ne!(a.ltc.timecode, b.ltc.timecode);
        b.dji = a.dji.clone(); // the demo's batteries run down as it goes
        b.ble_link = a.ble_link.clone(); // and a packet may just have come in
        assert_eq!(change_key(&a, false), change_key(&b, false));
        assert_ne!(change_key(&a, false), change_key(&a, true));
        b.ltc.lock = TcLock::Freewheel;
        assert_ne!(change_key(&a, false), change_key(&b, false));
    }

    #[test]
    fn a_jump_of_the_source_is_noticed() {
        let at = |frames, at| Anchor { frames, at, drop: false };
        // One second on at 25 fps is 25 frames.
        assert!(!at(1000.0, 0.0).misses(&at(1025.2, 1000.0), 25.0));
        assert!(at(1000.0, 0.0).misses(&at(1027.0, 1000.0), 25.0));
    }

    #[test]
    fn the_state_has_what_the_page_reads() {
        let mut demo = Demo::new();
        let epoch = Instant::now();
        let snap = demo.snapshot().clone();
        let json = Out::State(state(&snap, epoch, Instant::now(), false)).json();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["type"], "state");
        assert_eq!(v["snap"]["ltc"]["lock"], "Locked");
        assert_eq!(v["snap"]["ltc"]["rate"]["num"], 25);
        assert_eq!(v["snap"]["channels"][2]["ltc"], true);
        assert_eq!(v["snap"]["channels"][0]["ltc"], false);
        assert_eq!(v["snap"]["destinations"][0]["state"], "Ready");
        assert!(v["snap"]["recording"].is_null());
        assert!(v["extra"]["tc"]["ltc"]["frames"].as_f64().unwrap() >= 0.0);
        assert_eq!(v["extra"]["tc"]["ltc"]["drop"], false);
        assert!(v["extra"]["take_end"].is_null());
        assert_eq!(v["snap"]["dji"]["settings"][3]["id"], "low-cut");
        assert_eq!(v["snap"]["dji"]["settings"][3]["choices"][1], serde_json::json!(["on", "On"]));
        // No message may carry what JSON cannot: a level of minus infinity.
        let mut silent = snap.clone();
        silent.channels[0].rms_db = f32::NEG_INFINITY;
        silent.channels[0].peak_db = f32::NAN;
        let json = meters(&silent, 1.0).json();
        assert!(json.starts_with(r#"{"type":"meters","t":1.0,"ch":[[-120.0,-120.0,"#), "{json}");
    }
}

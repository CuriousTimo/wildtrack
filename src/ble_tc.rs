//! BLE timecode client for the UltraSync BLUE (D8).
//!
//! Three parts:
//! - [`Layout`]: how a notification carries the timecode. The UltraSync BLUE
//!   sends a u16 LE frame count once a second ([`Layout::ultrasync`], the
//!   default); `--ble-layout` can still describe H/M/S/F byte fields.
//! - [`BleClock`]: each decoded notification is a jam point tied to the
//!   `Instant` it arrived; in between the clock freewheels. Small errors are
//!   slewed out so BLE jitter does not make the timecode jump.
//! - [`spawn`]: a thread that finds the BLUE, connects, identifies itself
//!   with [`PAIR_ID`], reads the config, subscribes and forwards
//!   notifications, and reconnects after a drop.
//!
//! Pairing: the BLUE drops a connection within seconds unless the client
//! writes its 4-byte ID to [`CCID`]. A new ID shows up in the BLUE's search
//! (Bluetooth menu) once; choose it there and the BLUE keeps it as a known
//! device.

use std::fmt;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use btleplug::api::{Central, CharPropFlags, Peripheral as _, ScanFilter, WriteType};
use btleplug::platform::{Adapter, Peripheral};
use futures_util::StreamExt;
use timecode_tools::label::Label;
use uuid::Uuid;

use crate::ble_explore::{self, FRAME_COUNT_CONFIG, PRIMARY_TC, ULTRASYNC_SERVICE};
use crate::ltc;
use crate::state::{Level, TcLock};
use crate::timecode::{FrameRate, Timecode};

/// Locked while notifications keep coming; after this the clock freewheels.
/// The BLUE sends one a second.
const STALE_AFTER: Duration = Duration::from_millis(2_500);
/// Errors up to this size are slewed out. A larger one re-jams, but only
/// when the next packet agrees: a single late packet is ignored.
const SLEW_LIMIT: Duration = Duration::from_millis(80);
/// Share of the error corrected per notification.
const SLEW_GAIN: f64 = 0.1;
const RECONNECT_AFTER: Duration = Duration::from_secs(2);
const LINK_POLL: Duration = Duration::from_secs(2);
const SCAN_FOR: Duration = Duration::from_secs(15);
/// Notifications stopping for this long after some arrived is reported.
const SILENT_AFTER: Duration = Duration::from_secs(3);
/// The ID this recorder pairs with: shown as "WTRK" on the BLUE.
pub const PAIR_ID: [u8; 4] = *b"WTRK";
/// Where the client writes its ID (the BLUE's CCID).
pub const CCID: Uuid = Uuid::from_u128(0xb41d8bd4_a042_4fb4_9509_9bd3036d1ea2);
/// A frame count wraps here.
const COUNT_WRAP: f64 = 65_536.0;

/// Where the timecode sits in a notification payload.
#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    /// The payload starts with a u16 LE frame count; h/m/s/f are unused.
    pub count: bool,
    pub h: usize,
    pub m: usize,
    pub s: usize,
    pub f: usize,
    /// Fields are BCD (0x59 = 59) rather than binary.
    pub bcd: bool,
    pub rate: FrameRate,
    pub drop_frame: bool,
    /// Fixed delay between the timecode on the BLUE and its arrival here.
    pub latency: Duration,
}

impl Layout {
    /// The UltraSync BLUE: a frame count at 25 fps.
    pub fn ultrasync() -> Self {
        Self { count: true, ..Self::fields(0, 0, 0, 0) }
    }

    fn fields(h: usize, m: usize, s: usize, f: usize) -> Self {
        Self {
            count: false,
            h,
            m,
            s,
            f,
            bcd: false,
            rate: FrameRate::FPS_25,
            drop_frame: false,
            latency: Duration::ZERO,
        }
    }

    /// Parses `count` or `h=0,m=1,s=2,f=3[,bcd]`, then
    /// `[,fps=25|23.976|29.97|…][,df][,lat=ms]`.
    pub fn parse(text: &str) -> Result<Self, String> {
        let (mut h, mut m, mut s, mut f) = (None, None, None, None);
        let mut layout = Self {
            count: false,
            h: 0,
            m: 0,
            s: 0,
            f: 0,
            bcd: false,
            rate: FrameRate::FPS_25,
            drop_frame: false,
            latency: Duration::ZERO,
        };
        for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            let offset =
                || value.parse::<usize>().map_err(|_| format!("{key}: expected a byte offset, got \"{value}\""));
            match key {
                "h" => h = Some(offset()?),
                "m" => m = Some(offset()?),
                "s" => s = Some(offset()?),
                "f" => f = Some(offset()?),
                "count" => layout.count = true,
                "bcd" => layout.bcd = true,
                "df" => layout.drop_frame = true,
                "fps" => layout.rate = parse_rate(value)?,
                "lat" => {
                    let ms: f64 = value.parse().map_err(|_| format!("lat: expected milliseconds, got \"{value}\""))?;
                    if !(0.0..1000.0).contains(&ms) {
                        return Err(format!("lat: {ms} ms is out of range (0–1000)"));
                    }
                    layout.latency = Duration::from_secs_f64(ms / 1000.0);
                }
                _ => return Err(format!("unknown key \"{key}\" (use count, h, m, s, f, bcd, fps, df, lat)")),
            }
        }
        match (h, m, s, f) {
            _ if layout.count => Ok(layout),
            (Some(h), Some(m), Some(s), Some(f)) => Ok(Self { h, m, s, f, ..layout }),
            _ => Err("use count, or give h, m, s and f, e.g. h=0,m=1,s=2,f=3".into()),
        }
    }

    /// Where the decoded frame number wraps: a day for a label, 65536 for a
    /// frame count.
    fn wrap(&self) -> f64 {
        if self.count {
            COUNT_WRAP
        } else {
            timecode_tools::label::frames_per_day(self.rate.nominal(), self.drop_frame) as f64
        }
    }

    /// The timecode in `data`, or `None` if it is too short or out of range.
    pub fn decode(&self, data: &[u8]) -> Option<Timecode> {
        if self.count {
            let frames = u16::from_le_bytes([*data.first()?, *data.get(1)?]);
            return Some(ltc::timecode_at(f64::from(frames), self.rate, self.drop_frame));
        }
        let field = |i: usize| -> Option<u8> {
            let b = *data.get(i)?;
            if self.bcd {
                let (hi, lo) = (b >> 4, b & 0x0f);
                (hi < 10 && lo < 10).then_some(hi * 10 + lo)
            } else {
                Some(b)
            }
        };
        let tc = Timecode { h: field(self.h)?, m: field(self.m)?, s: field(self.s)?, f: field(self.f)? };
        let valid = tc.h < 24 && tc.m < 60 && tc.s < 60 && u32::from(tc.f) < self.rate.nominal();
        valid.then_some(tc)
    }
}

impl fmt::Display for Layout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.count {
            write!(f, "count,fps={}", self.rate.label())?;
        } else {
            write!(f, "h={},m={},s={},f={},fps={}", self.h, self.m, self.s, self.f, self.rate.label())?;
        }
        if self.bcd {
            write!(f, ",bcd")?;
        }
        if self.drop_frame {
            write!(f, ",df")?;
        }
        write!(f, ",lat={}", self.latency.as_millis())
    }
}

fn parse_rate(value: &str) -> Result<FrameRate, String> {
    Ok(match value {
        "23.976" | "23.98" => FrameRate { num: 24_000, den: 1001 },
        "29.97" => FrameRate { num: 30_000, den: 1001 },
        "47.952" | "47.95" => FrameRate { num: 48_000, den: 1001 },
        "59.94" => FrameRate { num: 60_000, den: 1001 },
        n => match n.parse::<u32>() {
            Ok(n @ (24 | 25 | 30 | 48 | 50 | 60)) => FrameRate { num: n, den: 1 },
            _ => return Err(format!("fps: unsupported rate \"{value}\"")),
        },
    })
}

/// Frames since midnight for a timecode label (drop-frame aware).
fn label_frames(tc: Timecode, rate: FrameRate, drop_frame: bool) -> f64 {
    let label = Label { hours: tc.h, minutes: tc.m, seconds: tc.s, frames: tc.f, drop_frame };
    label.frame_index(rate.nominal()) as f64
}

/// Freewheeling clock jammed by BLE notifications.
#[derive(Debug)]
pub struct BleClock {
    rate: FrameRate,
    drop_frame: bool,
    latency: Duration,
    /// Where a decoded frame number wraps (see [`Layout::wrap`]).
    wrap: f64,
    /// (when, frames since midnight at that moment).
    anchor: Option<(Instant, f64)>,
    last_jam: Option<Instant>,
    /// The error (in frames) of a packet that was too far off to slew.
    outlier: Option<f64>,
    connected: bool,
}

/// What a jam did, for events.
#[derive(Debug, PartialEq)]
pub enum Jam {
    First,
    Slewed,
    /// Re-jammed: the error (in frames) was too large to slew.
    Jumped(f64),
    /// One packet far off; taken as late unless the next one agrees.
    Ignored,
}

impl BleClock {
    pub fn new(layout: &Layout) -> Self {
        Self {
            rate: layout.rate,
            drop_frame: layout.drop_frame,
            latency: layout.latency,
            wrap: layout.wrap(),
            anchor: None,
            last_jam: None,
            outlier: None,
            connected: false,
        }
    }

    pub fn rate(&self) -> FrameRate {
        self.rate
    }

    pub fn drop_frame(&self) -> bool {
        self.drop_frame
    }

    pub fn set_connected(&mut self, connected: bool) {
        self.connected = connected;
    }

    /// Jams to `tc`, which arrived at `at`.
    pub fn jam(&mut self, at: Instant, tc: Timecode) -> Jam {
        let fps = self.rate.fps();
        let measured = label_frames(tc, self.rate, self.drop_frame) + self.latency.as_secs_f64() * fps;
        let result = match self.frames_at(at) {
            None => {
                self.anchor = Some((at, measured));
                Jam::First
            }
            Some(predicted) => {
                // The clock does not wrap; the decoded value does (midnight,
                // or 65536 for a frame count), so it is taken near the clock.
                let wrap = self.wrap;
                let error = (measured - predicted + wrap / 2.0).rem_euclid(wrap) - wrap / 2.0;
                // Whole wraps only, so the value itself stays exact.
                let measured = measured + ((predicted - measured) / wrap).round() * wrap;
                let limit = SLEW_LIMIT.as_secs_f64() * fps;
                // A stale anchor (after a gap) is re-jammed rather than slewed.
                let fresh = self.last_jam.is_some_and(|t| at.saturating_duration_since(t) < STALE_AFTER);
                if !fresh {
                    self.outlier = None;
                    self.anchor = Some((at, measured));
                    Jam::Jumped(error)
                } else if error.abs() <= limit {
                    self.outlier = None;
                    self.anchor = Some((at, predicted + error * SLEW_GAIN));
                    Jam::Slewed
                } else if self.outlier.is_some_and(|before| (before - error).abs() <= limit) {
                    // Two packets in a row say the same: the timecode moved.
                    self.outlier = None;
                    self.anchor = Some((at, measured));
                    Jam::Jumped(error)
                } else {
                    self.outlier = Some(error);
                    Jam::Ignored
                }
            }
        };
        self.last_jam = Some(at);
        result
    }

    /// Frames since midnight at `now`, extrapolated from the last jam.
    pub fn frames_at(&self, now: Instant) -> Option<f64> {
        let (at, frames) = self.anchor?;
        // `now` can be slightly before a jam stamped later on another thread.
        let elapsed =
            now.checked_duration_since(at).map_or_else(|| -at.duration_since(now).as_secs_f64(), |d| d.as_secs_f64());
        Some(frames + elapsed * self.rate.fps())
    }

    /// Time since the last notification that carried a timecode.
    pub fn since_jam(&self, now: Instant) -> Option<Duration> {
        self.last_jam.map(|t| now.saturating_duration_since(t))
    }

    pub fn now(&self, now: Instant) -> (TcLock, Option<Timecode>) {
        let Some(frames) = self.frames_at(now) else {
            return (TcLock::NoSignal, None);
        };
        let tc = Some(ltc::timecode_at(frames, self.rate, self.drop_frame));
        let fresh = self.last_jam.is_some_and(|t| now.saturating_duration_since(t) < STALE_AFTER);
        if self.connected && fresh { (TcLock::Locked, tc) } else { (TcLock::Freewheel, tc) }
    }
}

#[derive(Clone, Debug)]
pub struct BleConfig {
    pub target: Option<String>,
    /// `None` while the byte layout is unknown: packets are shown, not decoded.
    pub layout: Option<Layout>,
}

/// Messages from the BLE thread.
#[derive(Debug)]
pub enum BleUpdate {
    Event(Level, String),
    Link { connected: bool, rssi_dbm: Option<i16> },
    Packet { at: Instant, data: Vec<u8> },
}

/// Starts the BLE thread. `target` narrows the device by name or id; without
/// it the first device with the UltraSync service or name is used. The
/// thread ends when the receiver is dropped.
pub fn spawn(target: Option<String>) -> mpsc::Receiver<BleUpdate> {
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new().name("ble".into()).spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                let _ = tx.send(BleUpdate::Event(Level::Error, format!("BLE: no async runtime: {e}")));
                return;
            }
        };
        rt.block_on(run(&tx, target));
    });
    if let Err(e) = spawned {
        // The receiver is returned anyway; the UI shows BLE as disconnected.
        eprintln!("BLE thread could not start: {e}");
    }
    rx
}

/// Sender that remembers whether the UI side has gone away.
struct Out<'a> {
    tx: &'a mpsc::Sender<BleUpdate>,
    last_error: Option<String>,
    /// What the previous connection attempt reported, and this one so far.
    /// An attempt is made every 2 s; the same story is told only once.
    before: Vec<String>,
    said: Vec<String>,
}

impl Out<'_> {
    fn send(&self, u: BleUpdate) -> bool {
        self.tx.send(u).is_ok()
    }

    fn event(&mut self, level: Level, text: impl Into<String>) -> bool {
        let text = text.into();
        let repeat = self.before.contains(&text);
        self.said.push(text.clone());
        repeat || self.send(BleUpdate::Event(level, text))
    }

    fn next_attempt(&mut self) {
        self.before = std::mem::take(&mut self.said);
    }

    /// Reports an error once, not on every retry.
    fn error_once(&mut self, text: String) -> bool {
        if self.last_error.as_ref() == Some(&text) {
            return true;
        }
        self.last_error = Some(text.clone());
        self.event(Level::Warn, text)
    }
}

async fn run(tx: &mpsc::Sender<BleUpdate>, target: Option<String>) {
    let mut out = Out { tx, last_error: None, before: Vec::new(), said: Vec::new() };
    loop {
        out.next_attempt();
        let result = session(&mut out, target.as_deref()).await;
        let alive = match result {
            Ok(Ended::Closed) => return,
            Ok(Ended::Disconnected) => out.event(Level::Warn, "UltraSync BLUE disconnected, freewheeling"),
            Err(e) => out.error_once(format!("BLE: {e}")),
        };
        if !alive || !out.send(BleUpdate::Link { connected: false, rssi_dbm: None }) {
            return;
        }
        tokio::time::sleep(RECONNECT_AFTER).await;
    }
}

enum Ended {
    /// The UI side is gone: stop.
    Closed,
    Disconnected,
}

type Res<T> = Result<T, Box<dyn std::error::Error>>;

async fn session(out: &mut Out<'_>, target: Option<&str>) -> Res<Ended> {
    let adapter = ble_explore::adapter().await?;
    let peripheral = find_blue(&adapter, target).await?;
    let name = peripheral
        .properties()
        .await?
        .and_then(|p| p.local_name.or(p.advertisement_name))
        .unwrap_or_else(|| peripheral.id().to_string());
    peripheral.connect().await?;
    let result = stream(out, &peripheral, &name).await;
    peripheral.disconnect().await.ok();
    result
}

async fn stream(out: &mut Out<'_>, peripheral: &Peripheral, name: &str) -> Res<Ended> {
    peripheral.discover_services().await?;
    out.last_error = None;
    let chars = peripheral.characteristics();

    // Identify at once: the BLUE drops an unknown client within seconds.
    let Some(ccid) = chars.iter().find(|c| c.uuid == CCID) else {
        return Err(format!("{name} has no pairing characteristic (wrong device?)").into());
    };
    peripheral.write(ccid, &PAIR_ID, WriteType::WithResponse).await?;

    // Then the frame count / config, then subscribe.
    if let Some(c) = chars.iter().find(|c| c.uuid == FRAME_COUNT_CONFIG && c.properties.contains(CharPropFlags::READ)) {
        match peripheral.read(c).await {
            Ok(v) => out.event(Level::Info, format!("BLE config read: {}", ble_explore::hex(&v))),
            Err(e) => out.event(Level::Warn, format!("BLE config read failed: {e}")),
        };
    } else {
        out.event(Level::Warn, "BLE: no frame count/config characteristic; timecode may be unreliable");
    }

    let notify =
        |c: &&btleplug::api::Characteristic| c.properties.intersects(CharPropFlags::NOTIFY | CharPropFlags::INDICATE);
    let primary: Vec<_> = chars.iter().filter(|c| c.uuid == PRIMARY_TC).filter(notify).collect();
    let picked: Vec<_> = if primary.is_empty() {
        chars.iter().filter(|c| c.service_uuid == ULTRASYNC_SERVICE).filter(notify).collect()
    } else {
        primary
    };
    if picked.is_empty() {
        return Err(format!("{name} has no timecode notifications (wrong device?)").into());
    }
    let mut notifications = peripheral.notifications().await?;
    for c in &picked {
        peripheral.subscribe(c).await?;
    }
    let subscribed: Vec<String> = picked.iter().map(|c| c.uuid.to_string()).collect();
    out.event(Level::Info, format!("UltraSync BLUE {name} connected, subscribed to {}", subscribed.join(", ")));
    if !out.send(BleUpdate::Link { connected: true, rssi_dbm: rssi(peripheral).await }) {
        return Ok(Ended::Closed);
    }

    let mut poll = tokio::time::interval(LINK_POLL);
    let mut count = 0u64;
    let mut last_packet: Option<Instant> = None;
    let mut silence_reported = false;
    loop {
        tokio::select! {
            n = notifications.next() => {
                let Some(n) = n else { return Ok(Ended::Disconnected) };
                let at = Instant::now();
                count += 1;
                last_packet = Some(at);
                silence_reported = false;
                if !out.send(BleUpdate::Packet { at, data: n.value }) {
                    return Ok(Ended::Closed);
                }
            }
            _ = poll.tick() => {
                if !peripheral.is_connected().await.unwrap_or(false) {
                    return Ok(Ended::Disconnected);
                }
                if !out.send(BleUpdate::Link { connected: true, rssi_dbm: rssi(peripheral).await }) {
                    return Ok(Ended::Closed);
                }
                if let Some(t) = last_packet
                    && !silence_reported
                    && t.elapsed() >= SILENT_AFTER
                {
                    silence_reported = true;
                    let id = String::from_utf8_lossy(&PAIR_ID);
                    out.event(
                        Level::Warn,
                        format!("BLE notifications stopped after {count} packets (is {id} paired on the BLUE?)"),
                    );
                }
            }
        }
    }
}

async fn rssi(p: &Peripheral) -> Option<i16> {
    p.properties().await.ok().flatten().and_then(|pr| pr.rssi)
}

/// Scans for the BLUE: the UltraSync service or name, narrowed by `target`.
async fn find_blue(adapter: &Adapter, target: Option<&str>) -> Res<Peripheral> {
    adapter.start_scan(ScanFilter::default()).await?;
    let needle = target.map(str::to_lowercase);
    let deadline = Instant::now() + SCAN_FOR;
    while Instant::now() < deadline {
        for p in adapter.peripherals().await? {
            let Some(props) = p.properties().await? else { continue };
            let name = props.local_name.or(props.advertisement_name).unwrap_or_default().to_lowercase();
            let hit = match &needle {
                Some(n) => name.contains(n) || p.id().to_string().to_lowercase().contains(n),
                None => props.services.contains(&ULTRASYNC_SERVICE) || name.contains("ultrasync"),
            };
            if hit {
                adapter.stop_scan().await.ok();
                return Ok(p);
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    adapter.stop_scan().await.ok();
    Err(match target {
        Some(t) => format!("no BLE device matching \"{t}\" (see `wildtrack ble scan`)"),
        None => "no UltraSync BLUE found (is its Bluetooth menu open?)".to_string(),
    }
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Prints 20 s of updates from a real adapter: run with `--ignored
    /// --nocapture`; WILDTRACK_BLE narrows the device.
    #[test]
    #[ignore]
    fn print_ble_updates() {
        let rx = spawn(std::env::var("WILDTRACK_BLE").ok());
        let end = Instant::now() + Duration::from_secs(20);
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            if let Ok(u) = rx.recv_timeout(left) {
                println!("{u:?}");
            }
        }
    }

    fn layout(text: &str) -> Layout {
        Layout::parse(text).unwrap()
    }

    #[test]
    fn parses_layouts() {
        let l = layout("h=4, m=5, s=6, f=7, bcd, fps=23.976, lat=12");
        assert_eq!((l.h, l.m, l.s, l.f, l.bcd), (4, 5, 6, 7, true));
        assert_eq!(l.rate, FrameRate { num: 24_000, den: 1001 });
        assert_eq!(l.latency, Duration::from_millis(12));
        assert_eq!(Layout::parse(&l.to_string()).unwrap(), l);
        assert!(Layout::parse("h=0,m=1,s=2").is_err());
        assert!(Layout::parse("h=0,m=1,s=2,f=x").is_err());
        assert!(Layout::parse("h=0,m=1,s=2,f=3,fps=26").is_err());
        assert!(Layout::parse("h=0,m=1,s=2,f=3,speed=1").is_err());
        assert_eq!(Layout::parse("count").unwrap(), Layout::ultrasync());
        assert_eq!(Layout::parse(&Layout::ultrasync().to_string()).unwrap(), Layout::ultrasync());
    }

    #[test]
    fn decodes_the_blue_frame_count() {
        // Captured from the BLUE while its display showed about 00:29:35.
        let l = Layout::ultrasync();
        assert_eq!(l.decode(&[0x46, 0xad]).unwrap().to_string(), "00:29:34:08");
        assert!(l.decode(&[0x46]).is_none(), "too short");
    }

    #[test]
    fn a_frame_count_keeps_counting_past_its_wrap() {
        let mut clock = BleClock::new(&Layout::ultrasync());
        clock.set_connected(true);
        let t0 = Instant::now();
        // 65535 frames = 00:43:41:10; one second later the count has wrapped.
        clock.jam(t0, ltc::timecode_at(65_535.0, FrameRate::FPS_25, false));
        let t1 = t0 + Duration::from_secs(1);
        let wrapped = Layout::ultrasync().decode(&24u16.to_le_bytes()).unwrap();
        assert_eq!(clock.jam(t1, wrapped), Jam::Slewed);
        assert_eq!(clock.now(t1).1.unwrap().to_string(), "00:43:42:10");
    }

    #[test]
    fn decodes_binary_and_bcd() {
        let bin = layout("h=1,m=2,s=3,f=4");
        assert_eq!(bin.decode(&[0xaa, 10, 59, 30, 24]).unwrap().to_string(), "10:59:30:24");
        assert!(bin.decode(&[0, 10, 59, 30]).is_none(), "too short");
        assert!(bin.decode(&[0, 10, 59, 30, 25]).is_none(), "frame 25 at 25 fps");
        assert!(bin.decode(&[0, 24, 0, 0, 0]).is_none(), "hour 24");

        let bcd = layout("h=0,m=1,s=2,f=3,bcd");
        assert_eq!(bcd.decode(&[0x10, 0x59, 0x30, 0x24]).unwrap().to_string(), "10:59:30:24");
        assert!(bcd.decode(&[0x1a, 0, 0, 0]).is_none(), "not BCD");
    }

    fn tc(h: u8, m: u8, s: u8, f: u8) -> Timecode {
        Timecode { h, m, s, f }
    }

    #[test]
    fn freewheels_between_jams_and_goes_stale() {
        let mut clock = BleClock::new(&layout("h=0,m=1,s=2,f=3"));
        let t0 = Instant::now();
        assert_eq!(clock.now(t0), (TcLock::NoSignal, None));
        clock.set_connected(true);
        assert_eq!(clock.jam(t0, tc(10, 0, 0, 0)), Jam::First);
        let (lock, at) = clock.now(t0 + Duration::from_millis(500));
        assert_eq!((lock, at.unwrap().to_string()), (TcLock::Locked, "10:00:00:12".into()));
        let (lock, at) = clock.now(t0 + Duration::from_millis(3_040));
        assert_eq!((lock, at.unwrap().to_string()), (TcLock::Freewheel, "10:00:03:01".into()));
        clock.set_connected(false);
        assert_eq!(clock.now(t0 + Duration::from_millis(100)).0, TcLock::Freewheel);
    }

    #[test]
    fn slews_jitter_and_jumps_on_big_errors() {
        let mut clock = BleClock::new(&layout("h=0,m=1,s=2,f=3"));
        clock.set_connected(true);
        let t0 = Instant::now();
        clock.jam(t0, tc(1, 0, 0, 0));
        // One frame later, but arriving 20 ms late (half a frame of jitter).
        let late = t0 + Duration::from_millis(60);
        assert_eq!(clock.jam(late, tc(1, 0, 0, 1)), Jam::Slewed);
        let frames = clock.frames_at(late).unwrap() - label_frames(tc(1, 0, 0, 0), FrameRate::FPS_25, false);
        assert!((frames - 1.45).abs() < 1e-9, "moved only 10% of the 0.5 frame error: {frames}");
        // One packet 200 ms late is ignored; the clock stays where it was.
        let t1 = t0 + Duration::from_millis(280);
        assert_eq!(clock.jam(t1, tc(1, 0, 0, 2)), Jam::Ignored);
        assert_eq!(clock.now(t1).1.unwrap().to_string(), "01:00:00:06");
        assert_eq!(clock.jam(t1 + Duration::from_millis(40), tc(1, 0, 0, 8)), Jam::Slewed);
        // A timecode change on the master: re-jam once two packets agree.
        let t2 = t0 + Duration::from_millis(400);
        assert_eq!(clock.jam(t2, tc(5, 0, 0, 0)), Jam::Ignored);
        let t2 = t2 + Duration::from_millis(40);
        assert!(matches!(clock.jam(t2, tc(5, 0, 0, 1)), Jam::Jumped(_)));
        assert_eq!(clock.now(t2).1.unwrap().to_string(), "05:00:00:01");
        // After a gap the stale anchor is not slewed.
        let t3 = t2 + Duration::from_secs(5);
        assert!(matches!(clock.jam(t3, tc(5, 0, 5, 1)), Jam::Jumped(_)));
    }

    #[test]
    fn a_repeated_connection_attempt_tells_its_story_once() {
        let (tx, rx) = mpsc::channel();
        let mut out = Out { tx: &tx, last_error: None, before: Vec::new(), said: Vec::new() };
        for attempt in 0..3 {
            out.next_attempt();
            out.event(Level::Info, "connected");
            out.event(Level::Warn, "stopped after 10 packets");
            if attempt == 2 {
                out.event(Level::Warn, "something new");
            }
        }
        let texts: Vec<String> = rx
            .try_iter()
            .filter_map(|u| match u {
                BleUpdate::Event(_, text) => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(texts, ["connected", "stopped after 10 packets", "something new"]);
    }

    #[test]
    fn midnight_is_not_a_jump() {
        let mut clock = BleClock::new(&layout("h=0,m=1,s=2,f=3"));
        clock.set_connected(true);
        let t0 = Instant::now();
        clock.jam(t0, tc(23, 59, 59, 24));
        assert_eq!(clock.jam(t0 + Duration::from_millis(40), tc(0, 0, 0, 0)), Jam::Slewed);
        assert_eq!(clock.now(t0 + Duration::from_millis(80)).1.unwrap().to_string(), "00:00:00:01");
    }

    #[test]
    fn latency_and_drop_frame() {
        let mut clock = BleClock::new(&layout("h=0,m=1,s=2,f=3,fps=29.97,df,lat=100"));
        clock.set_connected(true);
        let t0 = Instant::now();
        // 00:01:00;02 is the first label after the dropped ;00 and ;01.
        clock.jam(t0, tc(0, 1, 0, 2));
        // +100 ms latency at 29.97 fps ≈ 3 frames.
        assert_eq!(clock.now(t0).1.unwrap().to_string(), "00:01:00:04");
    }
}

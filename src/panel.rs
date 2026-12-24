//! The recorder's own touch screen: a 480×320 SPI display (`--panel`).
//!
//! The web GUI's language on a small screen, and only what is needed on
//! set: are we recording, is the timecode right, is there sound on each
//! mic. Warnings show only while something is wrong. Everything else is in
//! the web GUI. Like that one it runs on its own thread, reads what the
//! engine publishes and can never hold up a take.
//!
//! The rules of docs/webui/DESIGN.md hold here too: a tap starts, only a
//! hold stops, and old data never looks live.

#[cfg(target_os = "linux")]
mod device;
mod gfx;
mod info;
mod splash;

use std::collections::HashSet;
use std::io;
use std::net::SocketAddr;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::engine::Remote;
use crate::recorder::take_label;
use crate::settings::{self, ProjectRate, RATES, Settings};
use crate::state::{Command, DestState, DjiSetting, EndWhy, Level, Reply, Snapshot, TcLock};
use gfx::{Canvas, Color, Rect};
use info::Info;
#[cfg(target_os = "linux")]
pub use splash::run as splash;

const W: i32 = 480;
const H: i32 = 320;

// The dark colours of the web GUI. Red = recording, nothing else (but for
// the top of a meter); yellow = needs attention.
const BG: Color = 0x000000;
const INK: Color = 0xf3f1ea;
const MID: Color = 0xaaa79d;
const LINE: Color = 0x45433d;
const TRACK: Color = 0x23221f;
const RED: Color = 0xd4122a;
const WHITE: Color = 0xffffff;
const WARN: Color = 0xffd21f;
const LEVELS: [(f32, Color, Color); 3] =
    [(-12.0, 0x2fbf4a, 0x175626), (-6.0, 0xffd21f, 0x735f0e), (0.0, 0xff3b4e, 0x731b23)];
const FLOOR: f32 = -60.0;

/// 25 pictures a second. The driver sends changed rows only, as fast as the
/// SPI clock allows (`pi-display.sh install --speed`), and skips the rest.
const FRAME: Duration = Duration::from_millis(40);
/// The meters are sent less often than that. The driver sends every row
/// from the first to the last that changed, so with the meters in it a
/// picture takes twice as long, and the timecode would run half as smoothly.
const METERS: Duration = Duration::from_millis(200);
/// How long STOP must be held.
const HOLD: Duration = Duration::from_millis(900);
/// Holding any spot this long starts the touch calibration: the way out
/// when it is so far off that no button can be hit.
const RECALIBRATE: Duration = Duration::from_secs(8);
const ANSWER_WITHIN: Duration = Duration::from_millis(2500);
const NOTE_FOR: Duration = Duration::from_secs(5);
/// Without a touch the setup pages go back to the main screen.
const IDLE: Duration = Duration::from_secs(60);
/// How often the info page is brought up to date.
const INFO: Duration = Duration::from_secs(1);
const REOPEN: Duration = Duration::from_secs(2);
/// A finger that lets go for less than this is still pressing: resistive
/// screens drop out now and then.
const RELEASE: Duration = Duration::from_millis(60);

const WHO: &str = "the touch screen";

const STATE: Rect = Rect::new(6, 6, 468, 44);
const MARK: Rect = Rect::new(6, 250, 128, 64);
const REC: Rect = Rect::new(140, 250, 228, 64);
const SETUP: Rect = Rect::new(374, 250, 100, 64);
const ALERT: Rect = Rect::new(6, 180, 468, 26);
const BACK: Rect = Rect::new(6, 6, 96, 38);
const SAVE: Rect = Rect::new(378, 6, 96, 38);
const TAKE_LESS: Rect = Rect::new(286, 52, 48, 42);
const TAKE_MORE: Rect = Rect::new(426, 52, 48, 42);
const OFF: Rect = Rect::new(110, 170, 260, 76);
const ROWS: i32 = 6;
const KEYS: [&str; 4] = ["1234567890", "QWERTYUIOP", "ASDFGHJKL-", "ZXCVBNM.<"];
/// Where the calibration asks for a touch.
const TARGETS: [(i32, i32); 4] = [(40, 40), (440, 40), (440, 280), (40, 280)];

/// What the touch controller reports, in its own units.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Raw {
    down: bool,
    x: i32,
    y: i32,
}

/// Where the web GUI listens, and its PIN: whoever stands at the recorder
/// may know it.
#[derive(Clone)]
pub struct WebAt {
    pub addr: SocketAddr,
    pub pin: String,
}

/// The running screen. Dropping it leaves "stopped" on the display.
pub struct Panel {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Panel {
    /// `web` is where the web GUI listens, for the info page.
    pub fn start(remote: Remote, web: Option<WebAt>) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let thread = std::thread::Builder::new().name("panel".into()).spawn(move || {
            crate::web::lower_priority();
            run(&remote, web, &stopping);
        })?;
        Ok(Self { stop, thread: Some(thread) })
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn run(remote: &Remote, _web: Option<WebAt>, _stop: &AtomicBool) {
    remote.note(Level::Warn, "No touch screen: --panel works on Linux only");
}

#[cfg(target_os = "linux")]
fn run(remote: &Remote, web: Option<WebAt>, stop: &AtomicBool) {
    let path = calibration_path();
    let mut calibration = path.as_deref().and_then(Calibration::load);
    let mut ui = Ui::new(calibration.is_some());
    ui.web = web;
    let (mut info, mut info_at) = (info::Reader::default(), Instant::now());
    let mut canvas = Canvas::new(W, H);
    let (mut screen, mut touch) = (None, None);
    let (mut try_at, mut told) = (Instant::now(), false);
    let mut finger = Finger::default();
    let mut answer: Option<Waiting> = None;
    let mut draw_at = Instant::now();
    let mut going = None;
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        // At boot the screen's driver may load after Wildtrack has started.
        if (screen.is_none() || touch.is_none()) && now >= try_at {
            try_at = now + REOPEN;
            if screen.is_none() {
                match device::Screen::open(device::Owner::Recorder) {
                    Ok(s) if (s.w, s.h) == (W, H) => {
                        remote.note(Level::Info, "Touch screen on");
                        screen = Some(s);
                    }
                    Ok(s) if !told => {
                        remote.note(Level::Warn, format!("Touch screen: {}x{} is not {W}x{H}", s.w, s.h));
                        told = true;
                    }
                    Err(e) if !told && e.kind() != io::ErrorKind::NotFound => {
                        remote.note(Level::Warn, format!("Touch screen: {e}"));
                        told = true;
                    }
                    _ => {}
                }
            }
            if touch.is_none() {
                touch = device::Touch::open().ok();
            }
        }
        let wait = draw_at.saturating_duration_since(now).min(Duration::from_millis(20));
        let raw = match &mut touch {
            Some(t) => match t.read(wait) {
                Ok(raw) => raw,
                Err(_) => {
                    touch = None;
                    Vec::new()
                }
            },
            None => {
                std::thread::sleep(wait);
                Vec::new()
            }
        };

        let now = Instant::now();
        let (_, at, snap) = remote.latest();
        let stale = snap.stalled || Remote::is_stalled(at);
        let mut act = None;
        for event in finger.feed(&raw, now) {
            draw_at = now;
            if let Some(points) = ui.calibrating() {
                if let Event::Up(p) = event {
                    points.push(p);
                    if points.len() == TARGETS.len() {
                        let solved = Calibration::solve(points);
                        if let Some(c) = &solved {
                            let saved = path.as_deref().map(|p| c.save(p));
                            if let Some(Err(e)) = saved {
                                remote.note(Level::Warn, format!("Touch calibration not saved: {e}"));
                            }
                        }
                        ui.calibration_done(solved.is_some(), now);
                        calibration = solved.or(calibration);
                    }
                }
                ui.touched = now;
            } else {
                let c = calibration.unwrap_or(Calibration::GUESS);
                act = ui.touch(event.map(|p| c.apply(p)), &snap, stale, now).or(act);
            }
        }
        act = ui.tick(&snap, stale, now).or(act);
        if let Some(cmd) = act.filter(|_| answer.is_none()) {
            answer = Some(Waiting { reply: remote.ask(cmd.clone(), WHO), cmd, since: now });
        }
        if let Some(w) = &mut answer
            && let Some(result) = w.poll(now)
        {
            ui.answered(&w.cmd, result, now);
            answer = None;
            draw_at = now;
        }
        if ui.power == Power::OffAsked {
            ui.power = Power::GoingOff;
            remote.note(Level::Info, format!("Switching off, asked on {WHO}"));
            going = Some(switch_off());
        }
        if let Some(Err(why)) = going.as_ref().and_then(|rx| rx.try_recv().ok()) {
            remote.note(Level::Error, format!("Not switched off: {why}"));
            ui.power = Power::On;
            ui.say("Could not switch off. See the events", now);
        }
        if now >= draw_at {
            draw_at = now + FRAME;
            if matches!(ui.page, Page::Info) && now >= info_at {
                info_at = now + INFO;
                ui.info = info.read();
            }
            ui.draw(&mut canvas, &snap, stale, now);
            if let Some(s) = &mut screen {
                s.show(&canvas.px, ui.rows_later(now));
            }
        }
    }
    // What was on the screen must not pass for live.
    if ui.power == Power::On {
        canvas.clear(BG);
        canvas.text_mid(Rect::new(0, 0, W, H), 24, true, MID, "Wildtrack stopped");
    } else {
        going_off(&mut canvas);
    }
    if let Some(s) = &mut screen {
        s.show(&canvas.px, 0..0);
    }
}

/// A command on its way.
struct Waiting {
    cmd: Command,
    reply: oneshot::Receiver<Reply>,
    since: Instant,
}

impl Waiting {
    fn poll(&mut self, now: Instant) -> Option<Reply> {
        match self.reply.try_recv() {
            Ok(reply) => Some(reply),
            Err(oneshot::error::TryRecvError::Empty) if now.duration_since(self.since) < ANSWER_WITHIN => None,
            Err(_) => Some(Err("No answer from the recorder".into())),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    Down((i32, i32)),
    Move((i32, i32)),
    Up((i32, i32)),
}

impl Event {
    fn map(self, f: impl Fn((i32, i32)) -> (i32, i32)) -> Self {
        match self {
            Event::Down(p) => Event::Down(f(p)),
            Event::Move(p) => Event::Move(f(p)),
            Event::Up(p) => Event::Up(f(p)),
        }
    }
}

/// Turns the controller's noisy samples into presses.
#[derive(Default)]
struct Finger {
    samples: Vec<(i32, i32)>,
    pressed: bool,
    /// When contact was lost, until that has lasted for [`RELEASE`].
    lifted: Option<Instant>,
}

impl Finger {
    fn feed(&mut self, raw: &[Raw], now: Instant) -> Vec<Event> {
        let mut out = Vec::new();
        for r in raw {
            if !r.down {
                self.lifted = self.lifted.or(Some(now));
                continue;
            }
            self.lifted = None;
            if self.samples.len() == 64 {
                self.samples.remove(0);
            }
            self.samples.push((r.x, r.y));
            // One sample alone is noise as often as a touch.
            if !self.pressed && self.samples.len() >= 3 {
                self.pressed = true;
                out.push(Event::Down(median(&self.samples)));
            } else if self.pressed {
                let last = &self.samples[self.samples.len().saturating_sub(5)..];
                out.push(Event::Move(median(last)));
            }
        }
        if self.lifted.is_some_and(|t| now.duration_since(t) >= RELEASE) {
            if self.pressed {
                out.push(Event::Up(median(&self.samples)));
            }
            *self = Self::default();
        }
        out
    }
}

fn median(samples: &[(i32, i32)]) -> (i32, i32) {
    let mid = |pick: fn(&(i32, i32)) -> i32| {
        let mut v: Vec<i32> = samples.iter().map(pick).collect();
        v.sort_unstable();
        v.get(v.len() / 2).copied().unwrap_or(0)
    };
    (mid(|p| p.0), mid(|p| p.1))
}

/// From the controller's units to pixels: x = a·X + b·Y + c, y = d·X + e·Y + f.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct Calibration {
    x: [f64; 3],
    y: [f64; 3],
}

impl Calibration {
    /// Until it has been calibrated: any touch then starts that.
    const GUESS: Self = Self { x: [0.0, 480.0 / 4096.0, 0.0], y: [320.0 / 4096.0, 0.0, 0.0] };

    fn apply(&self, (x, y): (i32, i32)) -> (i32, i32) {
        let on = |k: &[f64; 3]| (k[0] * f64::from(x) + k[1] * f64::from(y) + k[2]).round() as i32;
        (on(&self.x), on(&self.y))
    }

    /// The best fit through touches on [`TARGETS`]; `None` if they do not
    /// fit: a target was missed.
    fn solve(raw: &[(i32, i32)]) -> Option<Self> {
        if raw.len() != TARGETS.len() {
            return None;
        }
        // Least squares: (MᵀM)k = Mᵀt with rows (X, Y, 1).
        let rows: Vec<[f64; 3]> = raw.iter().map(|&(x, y)| [f64::from(x), f64::from(y), 1.0]).collect();
        let fit = |target: fn(&(i32, i32)) -> i32| -> Option<[f64; 3]> {
            let mut m = [[0.0f64; 4]; 3];
            for (r, t) in rows.iter().zip(&TARGETS) {
                for i in 0..3 {
                    for j in 0..3 {
                        m[i][j] += r[i] * r[j];
                    }
                    m[i][3] += r[i] * f64::from(target(t));
                }
            }
            for i in 0..3 {
                let pivot = (i..3).max_by(|&a, &b| m[a][i].abs().total_cmp(&m[b][i].abs()))?;
                m.swap(i, pivot);
                if m[i][i].abs() < 1e-3 {
                    return None;
                }
                let row = m[i];
                for (j, other) in m.iter_mut().enumerate() {
                    if j != i {
                        let k = other[i] / row[i];
                        other.iter_mut().zip(row).for_each(|(o, r)| *o -= k * r);
                    }
                }
            }
            Some([m[0][3] / m[0][0], m[1][3] / m[1][1], m[2][3] / m[2][2]])
        };
        let c = Self { x: fit(|t| t.0)?, y: fit(|t| t.1)? };
        let near = raw.iter().zip(&TARGETS).all(|(&r, t)| {
            let (x, y) = c.apply(r);
            (x - t.0).abs() <= 12 && (y - t.1).abs() <= 12
        });
        near.then_some(c)
    }

    fn load(path: &Path) -> Option<Self> {
        let c: Self = toml::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
        c.x.iter().chain(&c.y).all(|k| k.is_finite()).then_some(c)
    }

    fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, toml::to_string(self).map_err(io::Error::other)?)
    }
}

/// `touch.toml`, next to the settings.
fn calibration_path() -> Option<PathBuf> {
    Some(settings::default_path()?.with_file_name("touch.toml"))
}

/// The settings that can be changed here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
    Slate,
    Record,
    Ltc,
    LowCut,
    NoiseCancel,
    Ble,
    Rate,
    Touch,
    Info,
    Off,
}

impl Item {
    /// The setting of the DJI receiver it stands for.
    fn dji(self) -> Option<&'static str> {
        match self {
            Item::LowCut => Some("low-cut"),
            Item::NoiseCancel => Some("noise-cancel-power"),
            _ => None,
        }
    }
}

const MENU: [Item; 10] = [
    Item::Slate,
    Item::Record,
    Item::Ltc,
    Item::LowCut,
    Item::NoiseCancel,
    Item::Ble,
    Item::Rate,
    Item::Touch,
    Item::Info,
    Item::Off,
];

/// The menu now: without what the microphones do not offer.
fn menu(s: &Snapshot) -> Vec<Item> {
    MENU.into_iter().filter(|i| i.dji().is_none() || dji_setting(*i, s).is_some()).collect()
}

fn dji_setting(item: Item, s: &Snapshot) -> Option<&DjiSetting> {
    let id = item.dji()?;
    s.dji.settings.iter().find(|x| x.id == id)
}

enum Page {
    Main,
    /// From the n-th row.
    Menu(usize),
    /// The choices of one setting, from the n-th screenful.
    Pick(Item, usize),
    /// `take: None` numbers it by itself.
    Slate {
        scene: String,
        take: Option<u32>,
    },
    /// The touches so far, in the controller's units.
    Calibrate(Vec<(i32, i32)>),
    /// About the machine; nothing to set.
    Info,
    /// Switch the machine off?
    Off,
}

/// Switching the machine off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Power {
    On,
    /// Asked for here; `run` passes it on.
    OffAsked,
    /// The system is on its way down.
    GoingOff,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Button {
    Mark,
    Rec,
    Setup,
    Off,
    Alert,
    Back,
    Save,
    Item(Item),
    Row(usize),
    More,
    Key(char),
    TakeLess,
    TakeMore,
}

struct Press {
    since: Instant,
    on: Option<Button>,
    /// The take that was running when the press began: only that one is stopped.
    take: Option<u32>,
}

/// One line of a list: a label, its value, and whether it is the current choice.
struct Row {
    label: String,
    value: String,
    current: bool,
}

struct Alert {
    /// Dismissed ones stay away under this key; `None` cannot be dismissed.
    key: Option<String>,
    text: String,
}

struct Ui {
    page: Page,
    calibrated: bool,
    press: Option<Press>,
    /// A message for a moment, such as why something was refused.
    note: Option<(String, Instant)>,
    dismissed: HashSet<String>,
    /// Which alert is shown, when there are several.
    alert: usize,
    touched: Instant,
    /// When the meters are sent again.
    meters_at: Instant,
    /// Where the web GUI listens.
    web: Option<WebAt>,
    info: Info,
    power: Power,
}

impl Ui {
    fn new(calibrated: bool) -> Self {
        Self {
            page: Page::Main,
            calibrated,
            press: None,
            note: None,
            dismissed: HashSet::new(),
            alert: 0,
            touched: Instant::now(),
            meters_at: Instant::now(),
            web: None,
            info: Info::default(),
            power: Power::On,
        }
    }

    fn calibrating(&mut self) -> Option<&mut Vec<(i32, i32)>> {
        match &mut self.page {
            Page::Calibrate(points) => Some(points),
            _ => None,
        }
    }

    fn calibration_done(&mut self, ok: bool, now: Instant) {
        if ok {
            self.calibrated = true;
            self.page = Page::Main;
            self.say("Touch is set", now);
        } else {
            self.page = Page::Calibrate(Vec::new());
            self.say("That did not fit. Once more.", now);
        }
    }

    fn say(&mut self, text: impl Into<String>, now: Instant) {
        self.note = Some((text.into(), now + NOTE_FOR));
    }

    /// What came of a command.
    fn answered(&mut self, cmd: &Command, reply: Reply, now: Instant) {
        match (cmd, reply) {
            (Command::ListDevices, _) => {}
            (_, Err(why)) => self.say(why, now),
            (Command::Mark, Ok(at)) => self.say(format!("Marked {}", at.unwrap_or_default()), now),
            (Command::SetSlate { .. }, Ok(_)) => self.page = Page::Main,
            _ => {}
        }
    }

    /// Every button of the page that works now, with its place.
    fn buttons(&self, s: &Snapshot, stale: bool) -> Vec<(Rect, Button)> {
        let mut out = Vec::new();
        match &self.page {
            Page::Main => {
                if !stale {
                    out.extend([(MARK, Button::Mark), (REC, Button::Rec)]);
                    if can_set(s) {
                        out.push((SETUP, Button::Setup));
                    }
                }
                out.push((ALERT, Button::Alert));
            }
            Page::Menu(from) => {
                out.push((BACK, Button::Back));
                let all = menu(s);
                let shown = all.iter().skip(*from).take(ROWS as usize).enumerate();
                out.extend(shown.map(|(i, item)| (row_rect(i), Button::Item(*item))));
                if all.len() > ROWS as usize {
                    out.push((SAVE, Button::More));
                }
            }
            Page::Pick(item, from) => {
                out.push((BACK, Button::Back));
                let n = choices(*item, s).len();
                out.extend((0..n.saturating_sub(*from).min(ROWS as usize)).map(|i| (row_rect(i), Button::Row(i))));
                if n > ROWS as usize {
                    out.push((SAVE, Button::More));
                }
            }
            Page::Slate { .. } => {
                out.extend([
                    (BACK, Button::Back),
                    (SAVE, Button::Save),
                    (TAKE_LESS, Button::TakeLess),
                    (TAKE_MORE, Button::TakeMore),
                ]);
                out.extend(keys().map(|(r, c)| (r, Button::Key(c))));
            }
            Page::Info => out.push((BACK, Button::Back)),
            Page::Off => out.extend([(BACK, Button::Back), (OFF, Button::Off)]),
            Page::Calibrate(_) => {}
        }
        out
    }

    fn touch(&mut self, event: Event, s: &Snapshot, stale: bool, now: Instant) -> Option<Command> {
        self.touched = now;
        match event {
            Event::Down(p) => {
                // The nearest button within a finger's margin.
                let buttons = self.buttons(s, stale);
                let hit = |margin| buttons.iter().find(|(r, _)| r.has(p, margin)).map(|b| b.1);
                let on = hit(0).or_else(|| hit(4));
                self.press = Some(Press { since: now, on, take: s.recording.as_ref().map(|r| r.take) });
                None
            }
            Event::Move(p) => {
                let press = self.press.as_ref()?;
                let on = press.on?;
                let still = self.buttons(s, stale).iter().any(|(r, b)| *b == on && r.has(p, 24));
                if !still {
                    // Slid off: nothing happens on release.
                    self.press.as_mut()?.on = None;
                }
                None
            }
            Event::Up(_) => {
                let press = self.press.take()?;
                if !self.calibrated {
                    self.page = Page::Calibrate(Vec::new());
                    return None;
                }
                let on = press.on?;
                if on == Button::Rec {
                    return match (press.take, &s.recording) {
                        (None, None) if !stale => Some(Command::StartRecord),
                        (Some(_), Some(_)) => {
                            self.say("Hold STOP for one second", now);
                            None
                        }
                        _ => None,
                    };
                }
                if on == Button::Off {
                    self.say("Hold it for one second", now);
                    return None;
                }
                self.tap(on, s, stale, now)
            }
        }
    }

    fn tap(&mut self, on: Button, s: &Snapshot, stale: bool, now: Instant) -> Option<Command> {
        match (on, &mut self.page) {
            (Button::Mark, _) if !stale => return Some(Command::Mark),
            (Button::Setup, _) => {
                self.page = Page::Menu(0);
                return Some(Command::ListDevices);
            }
            (Button::Alert, _) => {
                if self.note.take().is_some() {
                    return None;
                }
                let alerts = self.alerts(s);
                let shown = alerts.get(self.alert % alerts.len().max(1))?;
                match &shown.key {
                    Some(key) => {
                        self.dismissed.insert(key.clone());
                    }
                    None => self.alert = (self.alert + 1) % alerts.len(),
                }
            }
            (Button::Back, Page::Menu(_)) => self.page = Page::Main,
            (Button::Back, _) => self.page = Page::Menu(0),
            (Button::Item(item), Page::Menu(_)) => {
                let settings = s.settings.as_ref()?;
                self.page = match item {
                    Item::Touch => Page::Calibrate(Vec::new()),
                    Item::Info => Page::Info,
                    Item::Off => Page::Off,
                    Item::Slate => Page::Slate {
                        scene: settings.scene.clone().unwrap_or_default(),
                        take: s.take_set.then_some(s.next_take),
                    },
                    item => Page::Pick(item, 0),
                };
            }
            (Button::Row(i), Page::Pick(item, from)) => {
                let (item, i) = (*item, *from + i);
                if let Some(setting) = dji_setting(item, s) {
                    let value = setting.choices.get(i)?.0;
                    self.page = Page::Menu(0);
                    let set = Command::SetDji { setting: setting.id.into(), value: value.into(), tx: None };
                    return (setting.value != value).then_some(set);
                }
                let new = choose(item, i, s)?;
                self.page = Page::Menu(0);
                if Some(&new) != s.settings.as_ref() {
                    return Some(Command::Configure(Box::new(new)));
                }
            }
            (Button::More, Page::Pick(item, from)) => {
                let next = *from + ROWS as usize;
                *from = if next < choices(*item, s).len() { next } else { 0 };
            }
            (Button::More, Page::Menu(from)) => {
                let next = *from + ROWS as usize;
                *from = if next < menu(s).len() { next } else { 0 };
            }
            (Button::Key(c), Page::Slate { scene, take }) => {
                match c {
                    '<' => {
                        scene.pop();
                    }
                    '.' if scene.is_empty() => {}
                    c if scene.len() < 16 => scene.push(c),
                    _ => {}
                }
                // Another scene counts its own takes.
                *take = None;
            }
            (Button::TakeLess | Button::TakeMore, Page::Slate { take, .. }) => {
                let was = take.unwrap_or(s.next_take);
                *take = Some(if on == Button::TakeMore { was + 1 } else { was.saturating_sub(1).max(1) });
            }
            (Button::Save, Page::Slate { scene, take }) => {
                let scene = Some(scene.clone()).filter(|t| !t.is_empty());
                return Some(Command::SetSlate { scene, take: *take });
            }
            _ => {}
        }
        let _ = now;
        None
    }

    /// What happens by itself as time passes.
    fn tick(&mut self, s: &Snapshot, stale: bool, now: Instant) -> Option<Command> {
        if self.note.as_ref().is_some_and(|(_, until)| now >= *until) {
            self.note = None;
        }
        // A take that starts, from any screen, must be seen here at once.
        let away = !matches!(self.page, Page::Main);
        if away && (!can_set(s) || stale || now.duration_since(self.touched) >= IDLE) {
            self.page = Page::Main;
            self.press = None;
        }
        let press = self.press.as_mut()?;
        let held = now.duration_since(press.since);
        if held >= RECALIBRATE && can_set(s) {
            self.press = None;
            self.page = Page::Calibrate(Vec::new());
            return None;
        }
        let running = s.recording.as_ref().map(|r| r.take);
        if self.calibrated && !stale && press.on == Some(Button::Rec) && held >= HOLD {
            let take = press.take.filter(|t| running == Some(*t))?;
            press.on = None;
            return Some(Command::StopRecord { take });
        }
        // Only from its own page, and that one is gone once a take runs.
        if self.calibrated && matches!(self.page, Page::Off) && press.on == Some(Button::Off) && held >= HOLD {
            press.on = None;
            self.power = Power::OffAsked;
        }
        None
    }

    /// The rows of this picture that can wait for a later one.
    fn rows_later(&mut self, now: Instant) -> Range<usize> {
        if matches!(self.page, Page::Main) && now < self.meters_at {
            return ALERT.y as usize..MARK.y as usize;
        }
        self.meters_at = now + METERS;
        0..0
    }

    /// How far STOP or "switch off" has been held, 0 to 1.
    fn hold(&self, now: Instant) -> f32 {
        match &self.press {
            Some(p) if p.on == Some(Button::Off) || p.on == Some(Button::Rec) && p.take.is_some() => {
                (now.duration_since(p.since).as_secs_f32() / HOLD.as_secs_f32()).min(1.0)
            }
            _ => 0.0,
        }
    }

    fn alerts(&self, s: &Snapshot) -> Vec<Alert> {
        let mut out = alerts(s);
        out.retain(|a| a.key.as_ref().is_none_or(|k| !self.dismissed.contains(k)));
        out
    }

    fn draw(&self, c: &mut Canvas, s: &Snapshot, stale: bool, now: Instant) {
        if self.power != Power::On {
            return going_off(c);
        }
        c.clear(BG);
        match &self.page {
            Page::Main => self.draw_main(c, s, stale, now),
            Page::Menu(from) => {
                let all = menu(s);
                self.head(c, "Back", "Setup", if all.len() > ROWS as usize { "More" } else { "" });
                for (i, item) in all.iter().skip(*from).take(ROWS as usize).enumerate() {
                    self.row(c, i, Button::Item(*item), &menu_row(*item, s));
                }
            }
            Page::Pick(item, from) => {
                let all = choices(*item, s);
                let more = if all.len() > ROWS as usize { "More" } else { "" };
                self.head(c, "Back", item_name(*item), more);
                for (i, row) in all.iter().skip(*from).take(ROWS as usize).enumerate() {
                    self.row(c, i, Button::Row(i), row);
                }
            }
            Page::Slate { scene, take } => self.draw_slate(c, s, scene, *take),
            Page::Off => {
                self.head(c, "Back", "Switch off", "");
                c.text_mid(Rect::new(0, 80, W, 30), 18, true, INK, "Switch the recorder off?");
                c.text_mid(Rect::new(0, 112, W, 26), 15, false, MID, "To start it again, unplug it and plug it in.");
                c.frame(OFF, 7, 2, INK, BG);
                let done = ((OFF.w - 8) as f32 * self.hold(now)) as i32;
                c.fill(Rect::new(OFF.x + 4, OFF.y + 4, done, OFF.h - 8), LINE);
                c.text_mid(Rect::new(OFF.x, OFF.y + 10, OFF.w, 34), 22, true, INK, "SWITCH OFF");
                c.text_mid(Rect::new(OFF.x, OFF.y + 46, OFF.w, 18), 13, false, INK, "Hold 1 second");
            }
            Page::Info => {
                self.head(c, "Back", "Info", "");
                for (i, (label, value)) in info_rows(&self.info, self.web.as_ref(), s).iter().enumerate().take(8) {
                    let r = Rect::new(6, 52 + i as i32 * 33, 468, 30);
                    c.fill(r, TRACK);
                    let end = c.text(r.x + 12, r.y + 21, 15, false, MID, label);
                    let value = c.fit(value, r.x + r.w - 12 - end - 16, 16, true);
                    c.text_right(r.x + r.w - 12, r.y + 21, 16, true, INK, &value);
                }
            }
            Page::Calibrate(points) => {
                let text = "Touch the centre of the cross";
                c.text_mid(Rect::new(0, 130, W, 30), 18, true, INK, text);
                if let Some((note, _)) = &self.note {
                    c.text_mid(Rect::new(0, 165, W, 30), 15, false, WARN, note);
                }
                if let Some(&(x, y)) = TARGETS.get(points.len()) {
                    c.fill(Rect::new(x - 18, y - 1, 37, 3), INK);
                    c.fill(Rect::new(x - 1, y - 18, 3, 37), INK);
                }
            }
        }
        // Setup pages have no alert bar: say it over the last row.
        if !matches!(self.page, Page::Main | Page::Calibrate(_))
            && let Some((note, _)) = &self.note
        {
            self.banner(c, Rect::new(6, 288, 468, 26), note, "");
        }
    }

    fn pressed(&self, b: Button) -> bool {
        self.press.as_ref().is_some_and(|p| p.on == Some(b))
    }

    /// An outlined button, filled while it is pressed.
    fn button(&self, c: &mut Canvas, r: Rect, b: Button, size: i32, text: &str) {
        let (ink, inside) = if self.pressed(b) { (BG, INK) } else { (INK, BG) };
        c.frame(r, 7, 2, INK, inside);
        c.text_mid(r, size, true, ink, text);
    }

    fn head(&self, c: &mut Canvas, left: &str, title: &str, right: &str) {
        self.button(c, BACK, Button::Back, 16, left);
        c.text_mid(Rect::new(108, 6, 264, 38), 18, true, INK, title);
        if !right.is_empty() {
            let b = if matches!(self.page, Page::Pick(..) | Page::Menu(_)) { Button::More } else { Button::Save };
            self.button(c, SAVE, b, 16, right);
        }
    }

    fn row(&self, c: &mut Canvas, i: usize, button: Button, row: &Row) {
        let r = row_rect(i);
        let on = self.pressed(button);
        c.fill(r, if on { INK } else { TRACK });
        let (ink, soft) = if on { (BG, BG) } else { (INK, MID) };
        let base = r.y + r.h / 2 + 6;
        if row.current {
            c.fill(Rect::new(r.x, r.y, 6, r.h), INK);
        }
        let room = if row.value.is_empty() { 440 } else { 180 };
        let label = c.fit(&row.label, room, 16, true);
        let end = c.text(r.x + 16, base, 16, true, ink, &label);
        let value = c.fit(&row.value, r.x + r.w - 12 - end - 16, 15, false);
        c.text_right(r.x + r.w - 12, base, 15, false, soft, &value);
    }

    /// Yellow with hazard stripes: needs attention.
    fn banner(&self, c: &mut Canvas, r: Rect, text: &str, right: &str) {
        c.fill(r, WARN);
        c.hatch(Rect::new(r.x, r.y, 12, r.h), BG, WARN);
        let base = r.y + r.h / 2 + 5;
        let end = c.text_right(r.x + r.w - 8, base, 14, true, BG, right);
        let text = c.fit(text, end - r.x - 28, 15, true);
        c.text(r.x + 20, base, 15, true, BG, &text);
    }

    fn draw_main(&self, c: &mut Canvas, s: &Snapshot, stale: bool, now: Instant) {
        let rec = s.recording.as_ref().filter(|_| !stale);
        let scene = s.settings.as_ref().and_then(|x| x.scene.as_deref());
        if rec.is_some() {
            c.fill(Rect::new(0, 0, W, H), RED);
            c.fill(Rect::new(3, 3, W - 6, H - 6), BG);
        }

        // Are we recording?
        let base = STATE.y + 32;
        let right = STATE.x + STATE.w - 12;
        if stale {
            c.hatch(STATE, TRACK, BG);
            let was = if s.recording.is_some() { "NO ANSWER, WAS RECORDING" } else { "NO ANSWER, WAS IN STANDBY" };
            let w = c.text_w(was, 20, true);
            c.fill(Rect::new(STATE.x + 8, STATE.y + 8, w + 12, 28), BG);
            c.text(STATE.x + 14, STATE.y + 29, 20, true, INK, was);
        } else if let Some(rec) = rec {
            c.round(STATE, 4, RED);
            let hold = self.hold(now);
            if hold > 0.0 {
                c.fill(Rect::new(STATE.x, STATE.y, (STATE.w as f32 * hold) as i32, STATE.h), 0x750a17);
            }
            c.round(Rect::new(STATE.x + 12, STATE.y + 13, 18, 18), 9, WHITE);
            let word = c.text(STATE.x + 38, base, 27, true, WHITE, "REC");
            let secs = now.saturating_duration_since(rec.started).as_secs();
            let time = format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60);
            let at = c.text_right(right, base, 27, true, WHITE, &time) - 14;
            let take = c.fit(&take_label(scene, rec.take), at - word - 12, 20, true);
            c.text_right(at, base - 1, 20, true, WHITE, &take);
        } else {
            c.frame(STATE, 4, 2, INK, BG);
            let word = if s.rec_waiting { "WAITING" } else { "STANDBY" };
            let end = c.text(STATE.x + 14, base - 1, 25, true, INK, word);
            let next = c.fit(&take_label(scene, s.next_take), right - end - 60, 25, true);
            let at = c.text_right(right, base - 1, 25, true, INK, &next);
            c.text_right(at - 8, base - 2, 14, false, MID, "next");
        }

        // Is the timecode right?
        let (x, y, w) = (19, 59, 442);
        let master = s.master().filter(|_| !stale);
        let time = master.and_then(|m| m.timecode).map_or("--:--:--:--".into(), |t| t.to_string());
        c.timecode(x, y, w, if master.is_some() { INK } else { MID }, &time);
        let y = y + Canvas::timecode_h(w) + 5;
        let (word, back, ink) = match master.map(|m| m.lock) {
            Some(TcLock::Locked) => ("LOCK", INK, BG),
            Some(TcLock::Freewheel) => ("FREE", WARN, BG),
            _ => ("NO TIMECODE", BG, INK),
        };
        let badge = Rect::new(x, y, c.text_w(word, 13, true) + 14, 19);
        c.frame(badge, 3, 2, if back == BG { INK } else { back }, back);
        c.text_mid(badge, 13, true, ink, word);
        if let Some(m) = master {
            let text = format!("{}  {} fps", m.name, m.rate.label());
            c.text(badge.x + badge.w + 10, y + 15, 15, true, INK, &text);
        }

        // Is something wrong?
        let alerts = self.alerts(s);
        let mut top = ALERT.y + 4;
        let bar = if let Some((note, _)) = &self.note {
            Some((note.clone(), String::new()))
        } else if stale {
            Some(("The recorder does not respond".to_string(), String::new()))
        } else if !self.calibrated {
            Some(("Touch the screen to set it up".to_string(), String::new()))
        } else {
            let n = alerts.len();
            let i = self.alert % n.max(1);
            alerts.get(i).map(|a| (a.text.clone(), if n > 1 { format!("{}/{n}", i + 1) } else { String::new() }))
        };
        if let Some((text, right)) = bar {
            self.banner(c, ALERT, &text, &right);
            top = ALERT.y + ALERT.h + 4;
        }

        // Is there sound on each mic? The LTC input is no sound: its lock says enough.
        let channels: Vec<_> = s.channels.iter().filter(|ch| !ch.ltc).collect();
        let bottom = MARK.y - 4;
        let step = ((bottom - top) / channels.len().max(1) as i32).clamp(9, 30);
        let size = (step - 5).clamp(8, 14);
        for (i, ch) in channels.iter().enumerate() {
            let y = top + i as i32 * step;
            if y + step > bottom + 1 {
                break;
            }
            let name = c.fit(&ch.short, 128, size, true);
            c.text(8, y + step / 2 + size / 3, size, true, INK, &name);
            let bar = Rect::new(142, y + 2, 330, step - 5);
            if stale || !s.audio_in.open {
                c.hatch(bar, TRACK, BG);
            } else {
                meter(c, bar, ch.rms_db, ch.peak_db, ch.peak_hold_db);
                if ch.clipped {
                    let clip = Rect::new(bar.x + bar.w - 44, bar.y, 44, bar.h);
                    c.fill(clip, INK);
                    c.text_mid(clip, size.min(13), true, BG, "CLIP");
                }
            }
        }

        // Controls.
        if stale {
            for (r, text) in [(MARK, "MARK"), (REC, "REC"), (SETUP, "SETUP")] {
                off(c, r, text);
            }
            return;
        }
        self.button(c, MARK, Button::Mark, 20, "MARK");
        if can_set(s) {
            self.button(c, SETUP, Button::Setup, 16, "SETUP");
        } else {
            off(c, SETUP, "SETUP");
        }
        let mid = REC.x + REC.w / 2;
        let base = REC.y + 40;
        if rec.is_some() {
            c.round(REC, 7, INK);
            c.fill(Rect::new(REC.x + 4, REC.y + 4, ((REC.w - 8) as f32 * self.hold(now)) as i32, REC.h - 8), MID);
            c.fill(Rect::new(mid - 58, REC.y + 15, 17, 17), BG);
            c.text(mid - 32, REC.y + 33, 25, true, BG, "STOP");
            c.text_mid(Rect::new(REC.x, REC.y + 40, REC.w, 16), 13, false, BG, "Hold 1 second");
        } else {
            let (ink, inside) = if self.pressed(Button::Rec) { (BG, INK) } else { (INK, BG) };
            c.frame(REC, 7, 2, INK, inside);
            c.round(Rect::new(mid - 50, REC.y + 22, 20, 20), 10, RED);
            c.text(mid - 18, base + 1, 25, true, ink, "REC");
        }
    }

    fn draw_slate(&self, c: &mut Canvas, s: &Snapshot, scene: &str, take: Option<u32>) {
        self.head(c, "Back", "Scene and take", "Save");
        c.text(10, 80, 15, false, MID, "Scene");
        c.fill(Rect::new(62, 52, 212, 42), TRACK);
        let shown = c.fit(scene, 196, 22, true);
        let end = c.text(70, 81, 22, true, INK, &shown);
        c.fill(Rect::new(end + 2, 60, 2, 26), INK);
        self.button(c, TAKE_LESS, Button::TakeLess, 22, "−");
        self.button(c, TAKE_MORE, Button::TakeMore, 22, "+");
        let same = s.settings.as_ref().and_then(|x| x.scene.as_deref()).unwrap_or("") == scene;
        let text = match take {
            Some(n) => take_label(None, n),
            None if same && !s.take_set => take_label(None, s.next_take),
            None => "Auto".into(),
        };
        c.text_mid(Rect::new(334, 52, 92, 42), 20, true, INK, &text);
        for (r, key) in keys() {
            let on = self.pressed(Button::Key(key));
            c.round(r, 5, if on { INK } else { TRACK });
            let label = if key == '<' { "Del".to_string() } else { key.to_string() };
            c.text_mid(r, 20, true, if on { BG } else { INK }, &label);
        }
    }
}

/// The last picture before the machine goes off: it stays on the screen.
fn going_off(c: &mut Canvas) {
    c.clear(BG);
    c.text_mid(Rect::new(0, 118, W, 40), 26, true, INK, "Switching off");
    c.text_mid(Rect::new(0, 164, W, 30), 16, false, MID, "Wait 15 seconds before you unplug it.");
}

/// Has the system switch the machine off. It ends the recorder the normal
/// way, so its files are finished first. The answer comes when that has
/// begun, or cannot. `pi-display.sh gui on` gives the right to do it.
#[cfg(target_os = "linux")]
fn switch_off() -> std::sync::mpsc::Receiver<Result<(), String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let done = std::process::Command::new("systemctl").args(["--no-ask-password", "poweroff"]).output();
        let _ = tx.send(match done {
            Ok(out) if out.status.success() => Ok(()),
            Ok(out) => Err(String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or("systemctl failed").into()),
            Err(e) => Err(format!("systemctl: {e}")),
        });
    });
    rx
}

/// A button that does not work now.
fn off(c: &mut Canvas, r: Rect, text: &str) {
    c.frame(r, 7, 2, LINE, BG);
    c.text_mid(r, 16, true, LINE, text);
}

fn meter(c: &mut Canvas, r: Rect, rms: f32, peak: f32, hold: f32) {
    let at = |db: f32| (((db - FLOOR) / -FLOOR).clamp(0.0, 1.0) * r.w as f32) as i32;
    c.fill(r, TRACK);
    let mut from = 0;
    for (up_to, bright, dim) in LEVELS {
        let to = at(up_to);
        for (level, colour) in [(peak, dim), (rms, bright)] {
            c.fill(Rect::new(r.x + from, r.y, at(level).min(to) - from, r.h), colour);
        }
        from = to;
    }
    if hold > FLOOR {
        let (w, colour) = if hold >= -6.0 { (6, WARN) } else { (3, INK) };
        c.fill(Rect::new(r.x + (at(hold) - w).max(0), r.y, w, r.h), colour);
    }
}

fn row_rect(i: usize) -> Rect {
    Rect::new(6, 50 + i as i32 * 45, 468, 41)
}

fn keys() -> impl Iterator<Item = (Rect, char)> {
    KEYS.iter().enumerate().flat_map(|(row, line)| {
        line.chars().enumerate().map(move |(i, ch)| {
            // The last key, delete, is two wide.
            let w = if ch == '<' { 90 } else { 43 };
            (Rect::new(6 + i as i32 * 47, 102 + row as i32 * 54, w, 50), ch)
        })
    })
}

/// Settings can be changed: not during a take.
fn can_set(s: &Snapshot) -> bool {
    s.settings.is_some() && s.recording.is_none() && !s.rec_waiting
}

/// Only what someone on set must know, the worst first.
fn alerts(s: &Snapshot) -> Vec<Alert> {
    let mut out = Vec::new();
    let mut add = |key: Option<String>, text: String| out.push(Alert { key, text });
    let take = |n: u32| take_label(None, n);
    let rec = s.recording.as_ref();
    if let Some(e) = &s.last_end {
        let id = |what: &str| Some(format!("{what} {} {}", e.take, e.at));
        match e.why {
            EndWhy::User => {}
            EndWhy::InputLost => add(id("end"), format!("{} stopped: audio input lost", take(e.take))),
            EndWhy::NoDestination => add(id("end"), format!("{} stopped: storage failed", take(e.take))),
        }
        if rec.is_none() && !e.incomplete.is_empty() {
            add(id("part"), format!("{} is incomplete on {}", take(e.take), e.incomplete.join(", ")));
        }
    }
    if rec.is_none() && s.rec_waiting {
        add(None, "Audio input lost. Resumes by itself".into());
    } else if !s.audio_in.open {
        add(None, "No audio input".into());
    } else if !s.audio_in.receiving {
        add(None, "The audio input sends no sound".into());
    }
    if let Some(r) = rec.filter(|r| r.holes) {
        add(Some(format!("holes {} {:?}", r.take, r.started)), format!("Audio was lost in {}", take(r.take)));
    }
    for d in &s.destinations {
        match d.state {
            DestState::Failed if rec.is_some() => add(None, format!("{} failed", d.path)),
            DestState::Stalled => add(None, format!("{} is not taking data", d.path)),
            DestState::Unavailable if d.note.is_empty() => add(None, format!("{} is not writable", d.path)),
            DestState::Unavailable => add(None, format!("{}: {}", d.path, d.note)),
            _ => {}
        }
    }
    if let Some(left) = s.storage_left_secs.filter(|&l| l < 1800) {
        add(None, format!("Storage almost full: {} min left", left / 60));
    }
    let ltc_on = s.settings.as_ref().is_none_or(|x| x.ltc_channel().is_some());
    match s.master() {
        None => add(None, "No timecode: takes get the clock time".into()),
        Some(m) if m.lock == TcLock::Freewheel => add(None, "Timecode source lost, running on".into()),
        Some(m) if ltc_on && s.ltc.lock != TcLock::Locked => add(None, format!("LTC lost, now on {}", m.name)),
        _ => {}
    }
    if let (Some(fps), Some(set)) = (&s.fps_mismatch, &s.settings) {
        add(None, format!("LTC runs at {fps} fps, the project at {}", set.fps));
    }
    for (i, t) in s.dji.tx.iter().enumerate() {
        if t.battery_pct.is_some_and(|p| p < 20) {
            add(Some(format!("battery {i}")), format!("Mic {}: battery almost empty", i + 1));
        }
    }
    out
}

/// The lines of the info page, at most eight.
fn info_rows(info: &Info, web: Option<&WebAt>, s: &Snapshot) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut add = |label: &str, value: String| out.push((label.into(), value));
    for (name, ip) in info.nets.iter().take(2) {
        add(&format!("IP address ({name})"), ip.to_string());
    }
    if info.nets.is_empty() {
        add("IP address", "no network".into());
    }
    match (web.map(|w| w.addr), info.nets.first()) {
        (None, _) => add("Web GUI", "off".into()),
        (Some(at), _) if at.ip().is_loopback() => add("Web GUI", "on this machine only".into()),
        (Some(at), Some((_, ip))) if at.ip().is_unspecified() => add("Web GUI", format!("http://{ip}:{}", at.port())),
        (Some(at), None) if at.ip().is_unspecified() => add("Web GUI", format!("port {}", at.port())),
        (Some(at), _) => add("Web GUI", format!("http://{at}")),
    }
    if let Some(w) = web {
        add("Web GUI PIN", w.pin.clone());
    }
    let unknown = || "–".to_string();
    let busy = info.cpu_pct.map_or_else(unknown, |p| format!("{p}%"));
    add("Processor", info.temp_c.map_or(busy.clone(), |t| format!("{busy}, {t} °C")));
    let gb = |kb: u64| kb as f64 / 1024.0 / 1024.0;
    let memory = info.mem_kb.map(|(used, all)| format!("{:.1} of {:.1} GB used", gb(used), gb(all)));
    add("Memory", memory.unwrap_or_else(unknown));
    let time = |secs: u64| match secs / 3600 {
        h if h >= 48 => format!("{} days", h / 24),
        h => format!("{h} h {:02} m", secs / 60 % 60),
    };
    add(
        "Recording time left",
        s.storage_left_secs.map_or_else(|| "no storage".into(), |n| format!("{} h {:02} m", n / 3600, n / 60 % 60)),
    );
    add("Switched on for", info.up.map_or_else(unknown, |up| time(up.as_secs())));
    out
}

fn item_name(item: Item) -> &'static str {
    match item {
        Item::Slate => "Scene and take",
        Item::Record => "Record from",
        Item::Ltc => "LTC from",
        Item::LowCut => "Low cut (mics)",
        Item::NoiseCancel => "Noise cancelling",
        Item::Ble => "BLE timecode",
        Item::Rate => "Frame rate",
        Item::Touch => "Calibrate touch",
        Item::Info => "Info",
        Item::Off => "Switch off",
    }
}

fn menu_row(item: Item, s: &Snapshot) -> Row {
    let value = match item {
        Item::Slate => take_label(s.settings.as_ref().and_then(|x| x.scene.as_deref()), s.next_take),
        Item::Touch | Item::Info | Item::Off => String::new(),
        _ => choices(item, s).into_iter().find(|r| r.current).map(|r| r.label).unwrap_or_default(),
    };
    Row { label: item_name(item).into(), value, current: false }
}

/// The audio inputs to choose from: those that are there, and those set.
fn inputs(s: &Snapshot, set: &Settings) -> Vec<String> {
    let mut all = s.audio_inputs.clone();
    for name in [&set.audio_device, &set.ltc_device].into_iter().flatten() {
        if !all.contains(name) {
            all.push(name.clone());
        }
    }
    all
}

/// The input LTC comes in on: `None` = off, `Some(None)` = the default input.
fn ltc_input(set: &Settings) -> Option<Option<String>> {
    set.ltc_channel().map(|_| set.ltc_device.clone().or_else(|| set.audio_device.clone()))
}

fn choices(item: Item, s: &Snapshot) -> Vec<Row> {
    let Some(set) = &s.settings else { return Vec::new() };
    let input = |name: &String, current: bool| Row {
        label: set.labels.inputs.get(name).unwrap_or(name).clone(),
        value: if s.audio_inputs.contains(name) { "" } else { "not connected" }.into(),
        current,
    };
    let plain = |label: &str, current: bool| Row { label: label.into(), value: String::new(), current };
    match item {
        Item::Record => std::iter::once(plain("System default", set.audio_device.is_none()))
            .chain(inputs(s, set).iter().map(|n| input(n, set.audio_device.as_ref() == Some(n))))
            .collect(),
        Item::Ltc => {
            let now = ltc_input(set);
            std::iter::once(plain("Off", now.is_none()))
                .chain(inputs(s, set).iter().map(|n| input(n, now.as_ref() == Some(&Some(n.clone())))))
                .collect()
        }
        Item::Ble => vec![plain("Off", !set.ble), plain("On", set.ble)],
        Item::Rate => RATES
            .iter()
            .map(|r| plain(&ProjectRate::parse(r).map_or(r.to_string(), ProjectRate::label), set.fps == *r))
            .collect(),
        Item::LowCut | Item::NoiseCancel => dji_setting(item, s)
            .map(|x| x.choices.iter().map(|c| plain(c.1, c.0 == x.value)).collect())
            .unwrap_or_default(),
        Item::Slate | Item::Touch | Item::Info | Item::Off => Vec::new(),
    }
}

/// The settings with the i-th of [`choices`] in effect.
fn choose(item: Item, i: usize, s: &Snapshot) -> Option<Settings> {
    let mut set = s.settings.clone()?;
    let name = |set: &Settings| i.checked_sub(1).map(|i| inputs(s, set).get(i).cloned());
    match item {
        Item::Record => {
            let ltc = ltc_input(&set);
            let new = match name(&set) {
                None => None,
                Some(n) => Some(n?),
            };
            // LTC stays on the port it was on.
            if let Some(Some(port)) = ltc {
                set.ltc_channel = set.ltc_channel();
                set.ltc_device = Some(port);
            }
            set.audio_device = new;
        }
        Item::Ltc => match name(&set) {
            None => (set.ltc_device, set.ltc_channel) = (None, None),
            Some(n) => {
                set.ltc_channel = set.ltc_channel().or(Some(1));
                set.ltc_device = Some(n?);
            }
        },
        Item::Ble => set.ble = i == 1,
        Item::Rate => set.fps = RATES.get(i)?.to_string(),
        Item::LowCut | Item::NoiseCancel | Item::Slate | Item::Touch | Item::Info | Item::Off => return None,
    }
    Some(set.tidy())
}

#[cfg(test)]
mod tests;

//! Full-screen terminal UI for testing and debugging over SSH.
//!
//! Renders a [`Snapshot`] at ~25 fps and forwards key presses as [`Command`]s.

use std::io::{self, IsTerminal};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Row, Table};
use ratatui::{DefaultTerminal, Frame};

use crate::recorder::take_label;
use crate::state::{ChannelMeter, Command, DestState, Fault, Level, MicInStatus, Snapshot, Source, TcLock};
use crate::timecode::Timecode;
use crate::tui_settings::{Form, Outcome, Slate, SlateOutcome};

const FRAME_TIME: Duration = Duration::from_millis(40);
const MIN_W: u16 = 80;
const MIN_H: u16 = 24;
const METER_MIN_DB: f32 = -60.0;
const LABEL_W: usize = 17;
const VALUE_W: usize = 22;

/// Signals from outside, as flags the screen loop looks at.
pub struct Signals {
    /// SIGTERM or SIGINT: stop cleanly.
    pub quit: Arc<AtomicBool>,
    /// SIGHUP: the terminal (the SSH session) is gone.
    pub hangup: Arc<AtomicBool>,
}

impl Signals {
    /// Takes over the three signals; without this any of them would end the
    /// program at once, in the middle of a take.
    pub fn install() -> io::Result<Self> {
        use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
        let signals = Self { quit: Arc::default(), hangup: Arc::default() };
        for signal in [SIGTERM, SIGINT] {
            // A second one ends the program at once, should the first not get through.
            signal_hook::flag::register_conditional_shutdown(signal, 1, signals.quit.clone())?;
            signal_hook::flag::register(signal, signals.quit.clone())?;
        }
        signal_hook::flag::register(SIGHUP, signals.hangup.clone())?;
        Ok(signals)
    }
}

/// How the screen ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Exit {
    /// The user quit, or the program was asked to stop.
    Quit,
    /// The terminal went away; the recorder may still be busy.
    TerminalLost,
}

/// What the terminal has for us.
enum Input {
    /// Nothing within the time given (or a signal came in).
    None,
    Ready,
    /// The terminal has gone away.
    Gone,
}

/// Waits for key presses, at most for `wait`.
///
/// This stands in front of crossterm's own `poll`, which must not be called
/// on a terminal that has gone away (a closed SSH session): it then reads
/// "end of file" in a loop and never returns, and the program could neither
/// carry on without a screen nor stop.
#[cfg(unix)]
fn wait_for_input(wait: Duration) -> Input {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let stdin = io::stdin();
    let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
    let timeout = Timespec { tv_sec: wait.as_secs() as _, tv_nsec: wait.subsec_nanos() as _ };
    match poll(&mut fds, Some(&timeout)) {
        Ok(0) | Err(rustix::io::Errno::INTR) => Input::None,
        Ok(_) => {
            let gone = fds[0].revents().intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL);
            // End of file shows as "readable" with nothing to read.
            let empty = rustix::io::ioctl_fionread(&stdin).is_ok_and(|bytes| bytes == 0);
            if gone || empty { Input::Gone } else { Input::Ready }
        }
        Err(_) => Input::Gone,
    }
}

#[cfg(not(unix))]
fn wait_for_input(wait: Duration) -> Input {
    match event::poll(wait) {
        Ok(true) => Input::Ready,
        Ok(false) => Input::None,
        Err(_) => Input::Gone,
    }
}

/// `note` is shown at the right of the bottom line (the web GUI's port and PIN).
pub fn run(source: &mut impl Source, signals: &Signals, note: Option<&str>) -> io::Result<Exit> {
    // Keys are read from standard input, which must be the terminal itself.
    if !io::stdin().is_terminal() {
        return Err(io::Error::other("the screen needs a terminal (standard input is not one)"));
    }
    let mut terminal = ratatui::try_init()?;
    let result = event_loop(&mut terminal, source, signals, note);
    let lost = match &result {
        Ok(exit) => *exit == Exit::TerminalLost,
        Err(_) => !io::stdin().is_terminal(),
    };
    if lost {
        discard_output();
    }
    let _ = ratatui::try_restore();
    result
}

/// Sends everything printed from now on nowhere. Printing to a terminal
/// that has gone away fails, and code that prints with `eprintln!` (the
/// terminal library does, when it is dropped) then takes the whole program
/// down, take and all.
#[cfg(unix)]
fn discard_output() {
    if let Ok(null) = std::fs::OpenOptions::new().write(true).open("/dev/null") {
        let _ = rustix::stdio::dup2_stdout(&null);
        let _ = rustix::stdio::dup2_stderr(&null);
    }
}

#[cfg(not(unix))]
fn discard_output() {}

fn event_loop(
    terminal: &mut DefaultTerminal,
    source: &mut impl Source,
    signals: &Signals,
    note: Option<&str>,
) -> io::Result<Exit> {
    let mut next_frame = Instant::now();
    let mut form: Option<Form> = None;
    let mut slate: Option<Slate> = None;
    loop {
        if signals.quit.load(Ordering::Relaxed) {
            return Ok(Exit::Quit);
        }
        if signals.hangup.load(Ordering::Relaxed) {
            return Ok(Exit::TerminalLost);
        }
        let snap = source.snapshot();
        if let Some(form) = form.as_mut() {
            form.sync(snap);
        }
        terminal.draw(|f| {
            draw(f, snap, note);
            if let Some(form) = &form {
                form.draw(f, snap);
            }
            if let Some(slate) = &slate {
                slate.draw(f, snap);
            }
        })?;

        next_frame = (next_frame + FRAME_TIME).max(Instant::now());
        loop {
            match wait_for_input(next_frame.saturating_duration_since(Instant::now())) {
                Input::None => break,
                Input::Gone => return Ok(Exit::TerminalLost),
                Input::Ready => {}
            }
            // The bytes may not be a whole key press yet.
            if !event::poll(Duration::ZERO)? {
                continue;
            }
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind != KeyEventKind::Press {
                continue;
            }
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                return Ok(Exit::Quit);
            }
            if let Some(open) = form.as_mut() {
                let snap = source.snapshot().clone();
                match open.key(key, &snap) {
                    Outcome::Stay => {}
                    Outcome::Close => form = None,
                    Outcome::Apply(settings) => match source.command(Command::Configure(settings)) {
                        Ok(_) => form = None,
                        Err(e) => open.error = Some(e),
                    },
                }
                continue;
            }
            if let Some(open) = slate.as_mut() {
                match open.key(key) {
                    SlateOutcome::Stay => {}
                    SlateOutcome::Close => slate = None,
                    SlateOutcome::Apply { scene, take } => match source.command(Command::SetSlate { scene, take }) {
                        Ok(_) => slate = None,
                        Err(e) => open.error = Some(e),
                    },
                }
                continue;
            }
            let cmd = match key.code {
                KeyCode::Char('t') => {
                    slate = Some(Slate::new(source.snapshot()));
                    continue;
                }
                KeyCode::Char('s') => {
                    if let Some(settings) = source.snapshot().settings.clone() {
                        let _ = source.command(Command::ListDevices);
                        form = Some(Form::new(&settings));
                    }
                    continue;
                }
                KeyCode::Char('f') => Command::UseLtcFps,
                KeyCode::Char('q') | KeyCode::Esc => return Ok(Exit::Quit),
                KeyCode::Char('r') | KeyCode::Char(' ') => Command::ToggleRecord,
                KeyCode::Char('m') => Command::Mark,
                KeyCode::Char('l') => Command::SimulateFault(Fault::Ltc),
                KeyCode::Char('b') => Command::SimulateFault(Fault::Ble),
                KeyCode::Char('u') => Command::SimulateFault(Fault::Dji),
                _ => continue,
            };
            let _ = source.command(cmd); // the screen shows what came of it
        }
    }
}

fn draw(f: &mut Frame, s: &Snapshot, note: Option<&str>) {
    let area = f.area();
    if area.width < MIN_W || area.height < MIN_H {
        let msg = format!("Terminal too small: {}x{}, need {MIN_W}x{MIN_H}", area.width, area.height);
        let y = area.y + area.height / 2;
        f.render_widget(Paragraph::new(msg).alignment(Alignment::Center), Rect { y, height: 1, ..area });
        // Whether it records must stay visible at any size.
        if y > area.y {
            let state = Paragraph::new(Line::from(state_span(s))).alignment(Alignment::Center);
            f.render_widget(state, Rect { y: y - 1, height: 1, ..area });
        }
        return;
    }

    let meter_h = s.channels.len() as u16 + 3;
    let [header, tc, meters, lower, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(7),
        Constraint::Length(meter_h),
        Constraint::Min(6),
        Constraint::Length(1),
    ])
    .areas(area);
    let [devices, events] = Layout::horizontal([Constraint::Length(44), Constraint::Min(30)]).areas(lower);

    draw_header(f, header, s);
    draw_timecode(f, tc, s);
    draw_meters(f, meters, s);
    draw_devices(f, devices, s);
    draw_events(f, events, s);
    draw_footer(f, footer, s, note);
}

/// The recorder's state in a few words: the first thing to read.
fn state_span(s: &Snapshot) -> Span<'static> {
    match &s.recording {
        // Old data must never look live.
        _ if s.stalled => Span::styled(
            " ■ RECORDER NOT RESPONDING · this screen is old ",
            Style::new().fg(Color::Black).bg(Color::Yellow).add_modifier(Modifier::BOLD),
        ),
        Some(rec) => Span::styled(
            format!(
                " ● REC {}  {} {}",
                take_label(s.settings.as_ref().and_then(|c| c.scene.as_deref()), rec.take),
                hms(rec.started.elapsed().as_secs()),
                if rec.holes { "· AUDIO LOST " } else { "" }
            ),
            Style::new().fg(Color::White).bg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        None if s.rec_waiting => Span::styled(
            " ■ INPUT LOST · resumes when it is back ",
            Style::new().fg(Color::White).bg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        // Standby with nothing to record from is not standby.
        None if !s.audio_in.open => Span::styled(
            " ■ NO AUDIO INPUT ",
            Style::new().fg(Color::White).bg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        None => {
            let scene = s.settings.as_ref().and_then(|c| c.scene.as_deref());
            let set = if s.take_set { " (set)" } else { "" };
            let text = format!(" STBY  next {}{set} ", take_label(scene, s.next_take));
            Span::styled(text, Style::new().fg(Color::Black).bg(Color::Gray))
        }
    }
}

fn draw_header(f: &mut Frame, area: Rect, s: &Snapshot) {
    let state = state_span(s);
    let mut left = vec![Span::styled(" WILDTRACK ", Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)), state];
    if s.demo {
        left.push(Span::raw(" "));
        left.push(Span::styled(" DEMO ", Style::new().fg(Color::Black).bg(Color::Yellow)));
    }
    let left_width: usize = left.iter().map(|sp| sp.width()).sum();
    let clock = chrono::Local::now().format("%H:%M:%S");
    // From complete to bare: the time left is the last thing to go.
    let right = match s.storage_left_secs.map(storage) {
        Some(left) => [
            format!("{} · {left} left on {}   {clock} ", s.rec_format, s.rec_dir),
            format!("{} · {left} left on {} ", s.rec_format, s.rec_dir),
            format!("{left} left "),
        ],
        None => [
            format!("{} · {} not writable   {clock} ", s.rec_format, s.rec_dir),
            format!("{} not writable ", s.rec_dir),
            "not writable ".to_string(),
        ],
    };
    f.render_widget(Paragraph::new(Line::from(left)), area);
    // Never overwrite the state on a narrow terminal.
    if let Some(right) = right.into_iter().find(|r| left_width + r.chars().count() < area.width as usize) {
        f.render_widget(Paragraph::new(right).alignment(Alignment::Right), area);
    }
}

fn draw_timecode(f: &mut Frame, area: Rect, s: &Snapshot) {
    let [big, sources] = Layout::horizontal([Constraint::Length(44), Constraint::Min(30)]).areas(area);

    let (title, color, tc) = match s.master() {
        Some(m) => (
            // Lock and age first: they must fit, whatever follows.
            format!(
                " {}{} · {} · {}{} fps ",
                m.lock.label(),
                m.free_secs.map_or_else(String::new, |s| format!(" {}", age(s))),
                m.name,
                m.rate.label(),
                if m.rate_assumed { "?" } else { "" },
            ),
            lock_color(m.lock),
            m.timecode,
        ),
        None => (" TC · no source ".to_string(), Color::Red, None),
    };
    let lines: Vec<Line> = big_digits(tc).into_iter().map(|row| Line::styled(row, Style::new().fg(color))).collect();
    f.render_widget(Paragraph::new(lines).alignment(Alignment::Center).block(Block::bordered().title(title)), big);

    let rows = [&s.ltc, &s.ble].map(|src| {
        Row::new(vec![
            Span::raw(src.name),
            Span::raw(src.timecode.map_or("--:--:--:--".into(), |t| t.to_string())),
            Span::raw(format!("{}{}", src.rate.label(), if src.rate_assumed { "?" } else { "" })),
            Span::styled(src.lock.label(), Style::new().fg(lock_color(src.lock)).add_modifier(Modifier::BOLD)),
            Span::styled(src.device.as_str(), dim()),
        ])
    });
    let offset = match s.ltc_ble_offset_ms {
        Some(ms) => {
            let frame_ms = 1000.0 * s.ltc.rate.den as f32 / s.ltc.rate.num as f32;
            format!(" LTC−BLE {ms:+.1} ms ({:+.2} fr) ", ms / frame_ms)
        }
        None => " LTC−BLE n/a ".to_string(),
    };
    let table = Table::new(
        rows,
        [
            Constraint::Length(4),
            Constraint::Length(11),
            Constraint::Length(7),
            Constraint::Length(5),
            Constraint::Min(0),
        ],
    )
    .header(Row::new(["Src", "Timecode", "fps", "Lock", "Device"]).style(dim()))
    .block(Block::bordered().title(" Sources ").title_bottom(offset));
    f.render_widget(table, sources);
}

fn draw_meters(f: &mut Frame, area: Rect, s: &Snapshot) {
    let block = Block::bordered().title(" Levels (dBFS) ");
    let inner = block.inner(area);
    f.render_widget(block, area);

    let bar_w = (inner.width as usize).saturating_sub(LABEL_W + VALUE_W);
    let mut lines: Vec<Line> = s.channels.iter().map(|ch| meter_line(ch, bar_w)).collect();
    lines.push(scale_line(bar_w));
    f.render_widget(Paragraph::new(lines), inner);
}

fn meter_line(ch: &ChannelMeter, bar_w: usize) -> Line<'static> {
    let name: String = ch.name.chars().take(LABEL_W - 1).collect();
    let mut spans = vec![Span::raw(format!("{name:<w$} ", w = LABEL_W - 1))];

    let rms = db_to_cells(ch.rms_db, bar_w);
    let peak = db_to_cells(ch.peak_db, bar_w);
    let hold = db_to_cells(ch.peak_hold_db, bar_w).checked_sub(1);
    for i in 0..bar_w {
        let zone = Style::new().fg(zone_color(cell_db(i, bar_w)));
        let span = if i < rms {
            Span::styled("█", zone)
        } else if i < peak {
            Span::styled("▒", zone)
        } else if Some(i) == hold {
            Span::styled("▌", zone)
        } else {
            Span::styled("·", dim())
        };
        spans.push(span);
    }

    spans.push(Span::raw(format!(" {:>6} pk {:>6} ", db_text(ch.rms_db), db_text(ch.peak_db))));
    spans.push(if ch.clipped {
        Span::styled("CLIP", Style::new().fg(Color::White).bg(Color::Red).add_modifier(Modifier::BOLD))
    } else {
        Span::raw("    ")
    });
    Line::from(spans)
}

fn scale_line(bar_w: usize) -> Line<'static> {
    let mut cells = vec![' '; bar_w + 2];
    for db in [-48, -36, -24, -18, -12, -6, 0] {
        let label = db.to_string();
        let pos = db_to_cells(db as f32, bar_w).min(bar_w);
        let start = pos.saturating_sub(label.len() / 2).min(cells.len() - label.len());
        let free = cells[start.saturating_sub(1)..start + label.len()].iter().all(|c| *c == ' ');
        if free {
            cells.splice(start..start + label.len(), label.chars());
        }
    }
    let scale: String = cells.into_iter().collect();
    Line::from(vec![Span::raw(" ".repeat(LABEL_W)), Span::styled(scale, dim())])
}

fn draw_devices(f: &mut Frame, area: Rect, s: &Snapshot) {
    let d = &s.dji;
    let labels = s.settings.as_ref().map(|c| &c.labels.inputs);
    let input = |title: &str, x: &MicInStatus| {
        let (text, color) = match (x.open, x.receiving) {
            (true, true) => ("receiving", Color::Green),
            (true, false) => ("no audio", Color::Yellow),
            (false, _) => ("not open", Color::Red),
        };
        let mut spans = vec![Span::raw(format!("{title:<11}")), Span::styled("●", Style::new().fg(color))];
        spans.push(Span::raw(format!(" {text}")));
        if x.open {
            let name = labels.and_then(|l| l.get(&x.device)).unwrap_or(&x.device);
            spans.push(Span::styled(format!(" · {name} · {} kHz", x.sample_rate / 1000), dim()));
        }
        Line::from(spans)
    };
    let mut lines = vec![input("Audio in", &s.audio_in)];
    if d.connected {
        lines.push(Line::from(vec![
            Span::raw("DJI RX     "),
            Span::styled(
                if d.stereo { "Stereo" } else { "Mono  " },
                Style::new().fg(if d.stereo { Color::Green } else { Color::Yellow }),
            ),
            Span::raw(match d.gain_db {
                Some(g) => format!("  gain {g:+} dB"),
                None => "  gain ?".to_string(),
            }),
        ]));
        for (i, tx) in d.tx.iter().enumerate() {
            let mut spans = vec![Span::raw(format!("  TX{} {:<13}", i + 1, tx.name))];
            spans.extend(battery(tx.battery_pct));
            spans.push(Span::raw("  "));
            spans.push(if tx.link {
                Span::styled("RF ok", Style::new().fg(Color::Green))
            } else {
                Span::styled("no RF", Style::new().fg(Color::Red))
            });
            lines.push(Line::from(spans));
        }
    }
    if s.channels.iter().any(|c| c.ltc) {
        lines.push(input("LTC in", &s.mic_in));
    }
    let ble = &s.ble_link;
    let ble_text = match (ble.connected, ble.rssi_dbm) {
        (true, Some(rssi)) => format!(" connected · RSSI {rssi} dBm"),
        (true, None) => " connected".to_string(),
        (false, _) => " disconnected".to_string(),
    };
    let led = if ble.blink(Instant::now()) {
        Span::styled(" ◉", Style::new().fg(Color::Yellow))
    } else {
        Span::styled(" ◦", Style::new().fg(Color::DarkGray))
    };
    let ble_name = if s.ble.device.is_empty() { "BLE" } else { s.ble.device.as_str() };
    lines.push(Line::from(vec![Span::raw(format!("{ble_name}  ")), dot(ble.connected), led, Span::raw(ble_text)]));
    for dest in &s.destinations {
        let (mark, color) = match dest.state {
            DestState::Ready => ("●", Color::Green),
            DestState::Recording => ("●", Color::Red),
            DestState::Stalled => ("●", Color::Yellow),
            DestState::Failed => ("✕", Color::Red),
            DestState::Unavailable => ("○", Color::DarkGray),
        };
        let mut detail = match (dest.state, dest.free_secs) {
            (DestState::Failed, _) => "FAILED".to_string(),
            (DestState::Unavailable, _) if !dest.note.is_empty() => dest.note.clone(),
            (DestState::Unavailable, _) => "not writable".to_string(),
            (DestState::Stalled, _) => "REC STALLED".to_string(),
            (DestState::Recording, Some(secs)) => format!("REC {}", storage(secs)),
            (_, Some(secs)) => storage(secs),
            (_, None) => String::new(),
        };
        if dest.state != DestState::Unavailable && !dest.note.is_empty() {
            detail = format!("{detail} {}", dest.note);
        }
        // The path gets what is left of the row, and is cut at the front.
        let detail = format!(" {detail:<12} ");
        let room = (area.width as usize).saturating_sub(2 + 11 + 1 + detail.chars().count());
        lines.push(Line::from(vec![
            Span::raw("Rec        "),
            Span::styled(mark, Style::new().fg(color)),
            Span::styled(detail, Style::new().fg(color)),
            Span::raw(if room >= 4 { tail(&dest.path, room) } else { String::new() }),
        ]));
    }

    f.render_widget(Paragraph::new(lines).block(Block::bordered().title(" Devices ")), area);
}

fn draw_events(f: &mut Frame, area: Rect, s: &Snapshot) {
    /// "HH:MM:SS TAG  " before the text.
    const PREFIX: usize = 14;
    let block = Block::bordered().title(" Events ");
    let inner = block.inner(area);
    let (rows, text_w) = (inner.height as usize, (inner.width as usize).saturating_sub(PREFIX).max(8));
    // The newest events that fit, each on as many rows as its text needs.
    let mut lines: Vec<Line> = Vec::new();
    for e in s.events.iter().rev() {
        let pieces = wrap(&e.text, text_w);
        if lines.len() + pieces.len() > rows {
            break;
        }
        let (tag, color) = match e.level {
            Level::Info => ("INFO", Color::Gray),
            Level::Warn => ("WARN", Color::Yellow),
            Level::Error => ("ERR ", Color::Red),
        };
        // Built bottom-up, so the last piece goes in first.
        for (i, piece) in pieces.into_iter().enumerate().rev() {
            lines.push(match i {
                0 => Line::from(vec![
                    Span::styled(e.at.format("%H:%M:%S ").to_string(), dim()),
                    Span::styled(tag, Style::new().fg(color).add_modifier(Modifier::BOLD)),
                    Span::raw(" "),
                    Span::raw(piece),
                ]),
                _ => Line::from(format!("{:PREFIX$}{piece}", "")),
            });
        }
    }
    lines.reverse();
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_footer(f: &mut Frame, area: Rect, s: &Snapshot, note: Option<&str>) {
    let key = |k: &'static str| Span::styled(k, Style::new().fg(Color::Black).bg(Color::Gray));
    // The note goes first when the line is too short for both; the keys
    // then lose their names, but for REC.
    let note_w = note.map_or(0, |n| n.chars().count() as u16 + 1).min(area.width);
    let compact = note.is_some() && area.width.saturating_sub(note_w) < 78;
    let name = |text: &'static str| Span::raw(if compact { " " } else { text });
    let mut spans = vec![key(" q "), name(" quit  "), key(" r "), Span::raw(" rec/stop  "), key(" m "), name(" mark")];
    if s.settings.is_some() {
        spans.extend([Span::raw("  "), key(" t "), name(" take  "), key(" s "), name(" settings")]);
    }
    // LTC at another rate than the project: hard to miss, one key to fix.
    if let (Some(seen), Some(set)) = (&s.fps_mismatch, &s.settings) {
        let label = |k: &str| crate::settings::ProjectRate::parse(k).map_or(k.to_string(), |r| r.label());
        let warn = Style::new().fg(Color::Black).bg(Color::Yellow).add_modifier(Modifier::BOLD);
        spans.extend([
            Span::raw("  "),
            Span::styled(format!(" LTC {} fps, project {} ", label(seen), label(&set.fps)), warn),
            Span::raw(" "),
            key(" f "),
            Span::raw(" use LTC fps"),
        ]);
    }
    let [area, note_area] = Layout::horizontal([Constraint::Min(0), Constraint::Length(note_w)]).areas(area);
    if let Some(note) = note {
        f.render_widget(Paragraph::new(Span::styled(note, dim())).alignment(Alignment::Right), note_area);
    }
    if s.demo && compact {
        spans.extend([Span::styled("   simulate: ", dim()), key(" l "), key(" b "), key(" u ")]);
    } else if s.demo {
        spans.extend([
            Span::styled("   simulate: ", dim()),
            key(" l "),
            Span::raw(" LTC  "),
            key(" b "),
            Span::raw(" BLE  "),
            key(" u "),
            Span::raw(" DJI unplug"),
        ]);
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

// ---------- helpers ----------

const DIGITS: [[&str; 5]; 10] = [
    ["███", "█ █", "█ █", "█ █", "███"],
    [" █ ", "██ ", " █ ", " █ ", "███"],
    ["███", "  █", "███", "█  ", "███"],
    ["███", "  █", "███", "  █", "███"],
    ["█ █", "█ █", "███", "  █", "  █"],
    ["███", "█  ", "███", "  █", "███"],
    ["███", "█  ", "███", "█ █", "███"],
    ["███", "  █", "  █", "  █", "  █"],
    ["███", "█ █", "███", "█ █", "███"],
    ["███", "█ █", "███", "  █", "███"],
];

/// Five rows of block glyphs for `HH:MM:SS:FF` (or dashes without a timecode).
fn big_digits(tc: Option<Timecode>) -> [String; 5] {
    let text = tc.map_or("--:--:--:--".to_string(), |t| t.to_string());
    let mut rows: [String; 5] = Default::default();
    for (i, ch) in text.chars().enumerate() {
        let glyph = match ch {
            '0'..='9' => DIGITS[ch as usize - '0' as usize],
            ':' => [" ", "█", " ", "█", " "],
            _ => ["   ", "   ", "███", "   ", "   "],
        };
        for (row, part) in rows.iter_mut().zip(glyph) {
            if i > 0 {
                row.push(' ');
            }
            row.push_str(part);
        }
    }
    rows
}

fn db_to_cells(db: f32, width: usize) -> usize {
    let frac = ((db - METER_MIN_DB) / -METER_MIN_DB).clamp(0.0, 1.0);
    (frac * width as f32).round() as usize
}

fn cell_db(i: usize, width: usize) -> f32 {
    METER_MIN_DB + -METER_MIN_DB * (i as f32 + 0.5) / width as f32
}

fn zone_color(db: f32) -> Color {
    if db >= -6.0 {
        Color::Red
    } else if db >= -12.0 {
        Color::Yellow
    } else {
        Color::Green
    }
}

fn db_text(db: f32) -> String {
    if db <= METER_MIN_DB { "-inf".into() } else { format!("{db:.1}") }
}

fn lock_color(lock: TcLock) -> Color {
    match lock {
        TcLock::Locked => Color::Green,
        TcLock::Freewheel => Color::Yellow,
        TcLock::NoSignal => Color::Red,
    }
}

fn dot(ok: bool) -> Span<'static> {
    if ok {
        Span::styled("●", Style::new().fg(Color::Green))
    } else {
        Span::styled("○", Style::new().fg(Color::Red))
    }
}

fn battery(pct: Option<u8>) -> Vec<Span<'static>> {
    let Some(pct) = pct else {
        return vec![Span::styled("▯▯▯▯▯   --", dim())];
    };
    let color = match pct {
        0..20 => Color::Red,
        20..40 => Color::Yellow,
        _ => Color::Green,
    };
    let full = (pct as usize).div_ceil(20).min(5);
    vec![
        Span::styled("▮".repeat(full), Style::new().fg(color)),
        Span::styled("▯".repeat(5 - full), dim()),
        Span::raw(format!("{:>4}%", format!("~{pct}"))),
    ]
}

fn dim() -> Style {
    Style::new().fg(Color::DarkGray)
}

fn hms(secs: u64) -> String {
    format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}

/// The last `max` characters of a path, with "…" when cut.
fn tail(path: &str, max: usize) -> String {
    let n = path.chars().count();
    if n <= max { path.to_string() } else { format!("…{}", path.chars().skip(n - max + 1).collect::<String>()) }
}

/// `text` in rows of at most `width` characters, broken at spaces where
/// possible. Always at least one row.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut rows = vec![String::new()];
    let mut used = 0;
    for word in text.split(' ') {
        let mut word: Vec<char> = word.chars().collect();
        if used > 0 && used + 1 + word.len() <= width {
            rows.last_mut().unwrap().push(' ');
            used += 1;
        } else if used > 0 {
            rows.push(String::new());
            used = 0;
        }
        // A word longer than a row (a path) is cut.
        while word.len() > width - used {
            let rest = word.split_off(width - used);
            rows.last_mut().unwrap().extend(word);
            rows.push(String::new());
            (word, used) = (rest, 0);
        }
        used += word.len();
        rows.last_mut().unwrap().extend(word);
    }
    rows
}

/// Short age: "45s", "12m", "3h05m".
fn age(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        _ => storage(secs),
    }
}

fn storage(secs: u64) -> String {
    format!("{}h{:02}m", secs / 3600, secs / 60 % 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::Demo;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn meter_cells_map_db_range() {
        assert_eq!(db_to_cells(-60.0, 60), 0);
        assert_eq!(db_to_cells(-90.0, 60), 0);
        assert_eq!(db_to_cells(-30.0, 60), 30);
        assert_eq!(db_to_cells(0.0, 60), 60);
        assert_eq!(db_to_cells(3.0, 60), 60);
    }

    #[test]
    fn big_digits_are_aligned() {
        let rows = big_digits(Some(Timecode::from_frames(910_814, 25)));
        let w = rows[0].chars().count();
        assert!(rows.iter().all(|r| r.chars().count() == w));
        assert_eq!(w, 37);
        let dashes = big_digits(None);
        assert_eq!(dashes[0].chars().count(), 37);
    }

    #[test]
    fn renders_demo_at_minimum_size() {
        let mut demo = Demo::new();
        let mut term = Terminal::new(TestBackend::new(MIN_W, MIN_H)).unwrap();
        term.draw(|f| draw(f, demo.snapshot(), None)).unwrap();
        let text: String = term.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        for needle in ["WILDTRACK", "Sources", "Levels", "Devices", "Events", "CH1 DJI Mic 2"] {
            assert!(text.contains(needle), "missing {needle}");
        }
    }

    #[test]
    fn the_footer_note_stays_whole_on_a_narrow_screen() {
        let mut demo = Demo::new();
        let mut term = Terminal::new(TestBackend::new(MIN_W, MIN_H)).unwrap();
        term.draw(|f| draw(f, demo.snapshot(), Some("web :8080 PIN 246810"))).unwrap();
        let text: String = term.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(text.ends_with("web :8080 PIN 246810"), "{:?}", &text[text.len() - 90..]);
        assert!(text.contains(" rec/stop ") && text.contains("simulate:"));
    }

    /// `cargo test print_demo_screen -- --ignored --nocapture` prints the
    /// demo screen as plain text, handy for checking the layout.
    #[test]
    #[ignore]
    fn print_demo_screen() {
        let mut demo = Demo::new();
        let _ = demo.command(Command::ToggleRecord);
        let _ = demo.command(Command::SimulateFault(Fault::Ble));
        let (w, h) = (100, 30);
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| draw(f, demo.snapshot(), None)).unwrap();
        let buf = term.backend().buffer();
        for y in 0..h {
            let row: String = (0..w).map(|x| buf[(x, y)].symbol()).collect();
            println!("{row}");
        }
    }

    /// Like `print_demo_screen`, but with real devices: set WILDTRACK_AUDIO
    /// (and optionally WILDTRACK_LTC_CHANNEL) and run with `--ignored`.
    #[test]
    #[ignore]
    fn print_live_screen() {
        use crate::live::{Live, LiveConfig, starting_snapshot};
        let config = LiveConfig {
            settings: crate::settings::Settings {
                audio_device: std::env::var("WILDTRACK_AUDIO").ok(),
                buffer: Some(128),
                ltc_channel: std::env::var("WILDTRACK_LTC_CHANNEL").ok().and_then(|c| c.parse().ok()),
                rec_dirs: vec![std::env::temp_dir()],
                ..Default::default()
            },
            save_to: None,
            notes: Vec::new(),
        };
        let mut live = crate::engine::Engine::spawn(move || Live::new(config), starting_snapshot(), None).unwrap();
        let (w, h) = (100, 30);
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        for _ in 0..75 {
            term.draw(|f| draw(f, live.snapshot(), None)).unwrap();
            std::thread::sleep(FRAME_TIME);
        }
        let buf = term.backend().buffer();
        for y in 0..h {
            let row: String = (0..w).map(|x| buf[(x, y)].symbol()).collect();
            println!("{row}");
        }
    }

    #[test]
    fn too_small_terminal_shows_message() {
        let mut demo = Demo::new();
        let mut term = Terminal::new(TestBackend::new(40, 10)).unwrap();
        term.draw(|f| draw(f, demo.snapshot(), None)).unwrap();
        let text: String = term.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("too small"));
    }
}

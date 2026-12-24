//! The settings screen of the terminal UI: a list of fields over the main
//! screen. ↑↓ choose a field, ←→ step through what it offers, Enter edits
//! or switches, `a` applies, Esc closes. Each audio port has a row with its
//! description: `r` records from an input, `l` takes LTC from it.

use std::collections::BTreeMap;
use std::path::PathBuf;

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Wrap};

use crate::recorder::{SampleFormat, TakeFiles};
use crate::settings::{Labels, ProjectRate, RATES, Settings};
use crate::state::Snapshot;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Id {
    Fps,
    /// Audio input, by its place in `Form::inputs`.
    Input(usize),
    Channels,
    LtcChannel,
    Buffer,
    Ble,
    BleDevice,
    BleLayout,
    RecDirs,
    Format,
    Files,
    Project,
    Tape,
    /// Audio output, by its place in `Form::outputs`.
    Output(usize),
}

/// An audio port: its name ("" is the default input), whether it is there
/// now, and its description.
struct Port {
    name: String,
    present: bool,
    label: String,
}

struct Field {
    id: Id,
    label: &'static str,
    /// Shown when the value is empty.
    empty: &'static str,
    hint: &'static str,
    value: String,
}

/// What a key did to the form.
pub enum Outcome {
    Stay,
    Close,
    Apply(Box<Settings>),
}

pub struct Form {
    /// Every field but the ports'.
    fields: Vec<Field>,
    inputs: Vec<Port>,
    outputs: Vec<Port>,
    /// The input recorded from, by name; "" for the default one.
    rec: String,
    /// The input LTC comes in on; `None` for no LTC.
    ltc: Option<String>,
    /// Set from the main screen, kept as it is.
    scene: Option<String>,
    sel: usize,
    /// The text being typed into the selected field.
    editing: Option<String>,
    pub error: Option<String>,
}

const FORMATS: [&str; 2] = ["int24", "float32"];
const FILES: [&str; 2] = ["mono", "poly"];

impl Form {
    pub fn new(s: &Settings) -> Self {
        let opt = |v: &Option<String>| v.clone().unwrap_or_default();
        let num = |v: Option<u32>| v.map_or_else(String::new, |n| n.to_string());
        let f = |id, label, empty, hint, value| Field { id, label, empty, hint, value };
        let fields = vec![
            f(
                Id::Fps,
                "Frame rate",
                "",
                "The project's. BLE runs at it; LTC at another rate is pointed out.",
                s.fps.clone(),
            ),
            f(
                Id::Channels,
                "Channels",
                "all",
                "Of the Record input, shown and recorded, e.g. 1 or 1,2.",
                s.channels.iter().map(u8::to_string).collect::<Vec<_>>().join(","),
            ),
            f(Id::LtcChannel, "LTC channel", "1", "Of the LTC input.", num(s.ltc_channel.map(u32::from))),
            f(Id::Buffer, "Buffer", "the default", "Audio buffer in frames, e.g. 128.", num(s.buffer)),
            f(
                Id::Ble,
                "BLE timecode",
                "",
                "On or off; speaks the UltraSync BLUE protocol.",
                if s.ble { "on" } else { "off" }.into(),
            ),
            f(
                Id::BleDevice,
                "BLE device",
                "the first UltraSync",
                "Its name or part of it. ←→ steps through the devices seen.",
                opt(&s.ble_device),
            ),
            f(
                Id::BleLayout,
                "BLE layout",
                "the UltraSync BLUE's",
                "Where the timecode sits in a packet; leave empty.",
                opt(&s.ble_layout),
            ),
            f(
                Id::RecDirs,
                "Folders",
                "",
                "Comma-separated, on a removable drive (/media/…). Every take goes to each.",
                s.rec_dirs.iter().map(|d| d.display().to_string()).collect::<Vec<_>>().join(", "),
            ),
            f(Id::Format, "Format", "", "24-bit, or 32-bit float for float inputs.", FORMATS[s.format as usize].into()),
            f(
                Id::Files,
                "Files",
                "",
                "One file with a track per channel, or a mono file for each.",
                FILES[s.files as usize].into(),
            ),
            f(Id::Project, "Project", "none", "Project name, in every take's iXML.", opt(&s.project)),
            f(Id::Tape, "Tape", "the date", "Tape or roll, in every take's iXML.", opt(&s.tape)),
        ];
        let rec = opt(&s.audio_device);
        let ltc = s.ltc_device.clone().or_else(|| s.ltc_channel.map(|_| rec.clone()));
        let port =
            |(name, label): (&String, &String)| Port { name: name.clone(), present: false, label: label.clone() };
        let mut form = Self {
            fields,
            inputs: s.labels.inputs.iter().map(port).collect(),
            outputs: s.labels.outputs.iter().map(port).collect(),
            rec,
            ltc,
            scene: s.scene.clone(),
            sel: 0,
            editing: None,
            error: None,
        };
        form.sync_ports(&[], &[]);
        form
    }

    /// Takes in the ports found since the form opened.
    pub fn sync(&mut self, snap: &Snapshot) {
        self.sync_ports(&snap.audio_inputs, &snap.audio_outputs);
    }

    /// The ports: those found, then those with a description that are not
    /// there. Of these only the chosen ones are shown.
    /// Descriptions typed so far are kept.
    fn sync_ports(&mut self, inputs: &[String], outputs: &[String]) {
        let selected = self.rows().get(self.sel).copied();
        let named: Vec<String> = [Some(&self.rec), self.ltc.as_ref()].into_iter().flatten().cloned().collect();
        self.inputs = merge(std::mem::take(&mut self.inputs), inputs, &named);
        if self.inputs.first().is_none_or(|p| !p.name.is_empty()) {
            self.inputs.insert(0, Port { name: String::new(), present: true, label: String::new() });
        }
        self.outputs = merge(std::mem::take(&mut self.outputs), outputs, &[]);
        if let Some(row) = selected {
            self.sel = self.rows().iter().position(|&r| r == row).unwrap_or(self.sel.min(self.rows().len() - 1));
        }
    }

    /// The rows in screen order.
    fn rows(&self) -> Vec<Id> {
        let mut rows = vec![Id::Fps];
        let chosen = |p: &Port| p.name == self.rec || self.ltc.as_ref() == Some(&p.name);
        let shown = |ports: &[Port], i: &usize| ports[*i].present || chosen(&ports[*i]);
        rows.extend((0..self.inputs.len()).filter(|i| shown(&self.inputs, i)).map(Id::Input));
        rows.extend(self.fields.iter().map(|f| f.id).filter(|&id| id != Id::Fps));
        let at = rows.iter().position(|&id| id == Id::Buffer).map_or(rows.len(), |i| i + 1);
        let outputs = (0..self.outputs.len()).filter(|&i| self.outputs[i].present);
        rows.splice(at..at, outputs.map(Id::Output));
        rows
    }

    fn port(&mut self, id: Id) -> Option<&mut Port> {
        match id {
            Id::Input(i) => self.inputs.get_mut(i),
            Id::Output(i) => self.outputs.get_mut(i),
            _ => None,
        }
    }

    fn hint(&self, id: Id) -> &'static str {
        match id {
            Id::Input(_) => "⏎ description · r record from it · l LTC comes in on it (again: no LTC)",
            Id::Output(_) => "⏎ description",
            _ => self.fields.iter().find(|f| f.id == id).map_or("", |f| f.hint),
        }
    }

    pub fn key(&mut self, key: KeyEvent, snap: &Snapshot) -> Outcome {
        let rows = self.rows();
        let id = rows[self.sel];
        if let Some(text) = self.editing.as_mut() {
            match key.code {
                KeyCode::Enter => {
                    let text = text.trim().to_string();
                    self.editing = None;
                    match self.port(id) {
                        Some(port) => port.label = text,
                        None => self.field_mut(id).value = text,
                    }
                }
                KeyCode::Esc => self.editing = None,
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char(c) => text.push(c),
                _ => {}
            }
            return Outcome::Stay;
        }
        if let Id::Input(i) = id {
            let name = self.inputs[i].name.clone();
            match key.code {
                KeyCode::Char('r') => self.rec = name,
                KeyCode::Char('l') if self.ltc.as_ref() == Some(&name) => self.ltc = None,
                KeyCode::Char('l') => self.ltc = Some(name),
                KeyCode::Enter if i == 0 => {}
                KeyCode::Enter => self.editing = Some(self.inputs[i].label.clone()),
                _ => return self.move_or_apply(key, rows.len()),
            }
            // An absent port that is no longer chosen has gone from the list.
            self.sel = self.rows().iter().position(|&r| r == id).unwrap_or(0);
            return Outcome::Stay;
        }
        if let Id::Output(i) = id {
            match key.code {
                KeyCode::Enter => self.editing = Some(self.outputs[i].label.clone()),
                _ => return self.move_or_apply(key, rows.len()),
            }
            return Outcome::Stay;
        }
        let field = self.field_mut(id);
        match key.code {
            KeyCode::Left | KeyCode::Right => {
                let forward = key.code == KeyCode::Right;
                let choices: Vec<String> = match field.id {
                    Id::Fps => RATES.iter().map(|r| r.to_string()).collect(),
                    Id::Format => FORMATS.iter().map(|r| r.to_string()).collect(),
                    Id::Files => FILES.iter().map(|r| r.to_string()).collect(),
                    Id::Ble => vec!["off".into(), "on".into()],
                    Id::BleDevice => std::iter::once(String::new()).chain(snap.ble_seen.iter().cloned()).collect(),
                    _ => Vec::new(),
                };
                field.value = step(&choices, &field.value, forward).unwrap_or_else(|| field.value.clone());
            }
            KeyCode::Enter => match field.id {
                Id::Fps | Id::Format | Id::Files | Id::Ble => {
                    return self.key(KeyEvent::from(KeyCode::Right), snap);
                }
                _ => self.editing = Some(field.value.clone()),
            },
            _ => return self.move_or_apply(key, rows.len()),
        }
        Outcome::Stay
    }

    /// The keys every row has.
    fn move_or_apply(&mut self, key: KeyEvent, rows: usize) -> Outcome {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Outcome::Close,
            KeyCode::Up => self.sel = self.sel.checked_sub(1).unwrap_or(rows - 1),
            KeyCode::Down | KeyCode::Tab => self.sel = (self.sel + 1) % rows,
            KeyCode::Char('a') => match self.settings() {
                Ok(s) => return Outcome::Apply(Box::new(s)),
                Err(e) => self.error = Some(e),
            },
            _ => {}
        }
        Outcome::Stay
    }

    fn field_mut(&mut self, id: Id) -> &mut Field {
        self.fields.iter_mut().find(|f| f.id == id).expect("a field for every row but the ports")
    }

    fn value(&self, id: Id) -> &str {
        self.fields.iter().find(|f| f.id == id).map_or("", |f| f.value.as_str())
    }

    /// The settings as the form shows them.
    fn settings(&self) -> Result<Settings, String> {
        let opt = |id| Some(self.value(id).to_string()).filter(|v| !v.is_empty());
        let num = |id, what: &str| -> Result<Option<u32>, String> {
            match self.value(id) {
                "" => Ok(None),
                v => v.parse().map(Some).map_err(|_| format!("{what}: \"{v}\" is not a number")),
            }
        };
        let channels = self
            .value(Id::Channels)
            .split([',', ' '])
            .filter(|c| !c.is_empty())
            .map(|c| c.parse::<u8>().map_err(|_| format!("Channels: \"{c}\" is not a channel number")))
            .collect::<Result<Vec<_>, _>>()?;
        let ltc_channel = match num(Id::LtcChannel, "LTC channel")? {
            Some(n) => Some(u8::try_from(n).map_err(|_| format!("LTC channel: {n} is too high"))?),
            None => None,
        };
        if self.ltc.as_deref() == Some("") && !self.rec.is_empty() {
            return Err("LTC: pick an input by name, or record from the default input".into());
        }
        let labels = |ports: &[Port]| -> BTreeMap<String, String> {
            ports
                .iter()
                .filter(|p| !p.name.is_empty() && !p.label.is_empty())
                .map(|p| (p.name.clone(), p.label.clone()))
                .collect()
        };
        let s = Settings {
            fps: ProjectRate::parse(self.value(Id::Fps))?.key(),
            audio_device: Some(self.rec.clone()).filter(|r| !r.is_empty()),
            ltc_device: self.ltc.clone().filter(|l| *l != self.rec),
            ltc_channel: self.ltc.as_ref().map(|_| ltc_channel.unwrap_or(1)),
            buffer: num(Id::Buffer, "Buffer")?,
            channels,
            rec_dirs: self
                .value(Id::RecDirs)
                .split(',')
                .map(str::trim)
                .filter(|d| !d.is_empty())
                .map(PathBuf::from)
                .collect(),
            format: if self.value(Id::Format) == "float32" { SampleFormat::Float32 } else { SampleFormat::Int24 },
            files: if self.value(Id::Files) == "poly" { TakeFiles::Poly } else { TakeFiles::Mono },
            ble: self.value(Id::Ble) == "on",
            ble_device: opt(Id::BleDevice),
            ble_layout: opt(Id::BleLayout),
            scene: self.scene.clone(),
            project: opt(Id::Project),
            tape: opt(Id::Tape),
            labels: Labels { inputs: labels(&self.inputs), outputs: labels(&self.outputs) },
        };
        let s = s.tidy();
        s.check_from_screen()?;
        Ok(s)
    }

    pub fn draw(&self, f: &mut Frame, snap: &Snapshot) {
        let rows = self.rows();
        let area = centered(f.area(), 78, rows.len() as u16 + 9);
        f.render_widget(Clear, area);
        let block = Block::bordered().title(" Settings ").title_bottom(Line::from(vec![
            key(" ↑↓ "),
            Span::raw(" field  "),
            key(" ←→ "),
            Span::raw(" choose  "),
            key(" ⏎ "),
            Span::raw(" edit  "),
            key(" a "),
            Span::raw(" apply  "),
            key(" esc "),
            Span::raw(" close "),
        ]));
        let inner = block.inner(area);
        f.render_widget(block, area);

        let mut lines = Vec::new();
        for (i, &id) in rows.iter().enumerate() {
            let selected = i == self.sel;
            let editing = selected && self.editing.is_some();
            let mark = if selected { "▶ " } else { "  " };
            let label = Style::new().add_modifier(if selected { Modifier::BOLD } else { Modifier::empty() });
            if let Id::Input(n) | Id::Output(n) = id {
                let first = i == 0 || std::mem::discriminant(&rows[i - 1]) != std::mem::discriminant(&id);
                lines.push(self.port_line(id, n, first, mark, label, editing));
                continue;
            }
            let field = self.fields.iter().find(|f| f.id == id).expect("a field");
            let value = match (&self.editing, editing) {
                (Some(text), true) => Span::styled(format!("{text}▏"), Style::new().fg(Color::Black).bg(Color::White)),
                _ if field.value.is_empty() => Span::styled(field.empty.to_string(), Style::new().fg(Color::DarkGray)),
                _ if field.id == Id::Fps => {
                    Span::raw(ProjectRate::parse(&field.value).map_or(field.value.clone(), |r| r.label()))
                }
                _ if field.id == Id::Format => {
                    Span::raw(if field.value == "float32" { "32-bit float" } else { "24-bit" })
                }
                _ if field.id == Id::Files => Span::raw(if field.value == "poly" {
                    "one, a mono track per channel"
                } else {
                    "one mono file per channel"
                }),
                _ => Span::raw(field.value.clone()),
            };
            lines.push(Line::from(vec![Span::raw(mark), Span::styled(format!("{:<13}", field.label), label), value]));
        }
        // Keep the selected row in sight when the ports do not all fit.
        let room = usize::from(inner.height.saturating_sub(3)).max(1);
        let lines: Vec<Line> = lines.into_iter().skip((self.sel + 1).saturating_sub(room)).take(room).collect();
        let mut lines = lines;
        lines.push(Line::raw(""));
        lines.push(Line::styled(self.hint(rows[self.sel]), Style::new().fg(Color::Gray)));
        let busy = snap.recording.is_some() || snap.rec_waiting;
        if let Some(e) = &self.error {
            lines.push(Line::styled(format!(" {e} "), Style::new().fg(Color::Black).bg(Color::Yellow)));
        } else if busy {
            lines.push(Line::styled(
                " Stop recording to change settings ",
                Style::new().fg(Color::Black).bg(Color::Yellow),
            ));
        }
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }
}

impl Form {
    /// "(•) [x] name  description": recorded from, LTC, the port.
    fn port_line(
        &self,
        id: Id,
        n: usize,
        first: bool,
        mark: &'static str,
        label: Style,
        editing: bool,
    ) -> Line<'static> {
        let (title, port) = match id {
            Id::Input(_) => ("Inputs", &self.inputs[n]),
            _ => ("Outputs", &self.outputs[n]),
        };
        let mut spans = vec![Span::raw(mark), Span::styled(format!("{:<13}", if first { title } else { "" }), label)];
        if let Id::Input(_) = id {
            let rec = if self.rec == port.name { "(•)" } else { "( )" };
            let ltc = if self.ltc.as_ref() == Some(&port.name) { "[LTC]" } else { "[   ]" };
            spans.push(Span::raw(format!("{rec} {ltc} ")));
        }
        let name: String =
            if port.name.is_empty() { "default input".into() } else { port.name.chars().take(28).collect() };
        spans.push(Span::styled(
            name,
            if port.name.is_empty() { Style::new().fg(Color::DarkGray) } else { Style::new() },
        ));
        if !port.present && !port.name.is_empty() {
            spans.push(Span::styled(" (not connected)", Style::new().fg(Color::DarkGray)));
        }
        match (&self.editing, editing) {
            (Some(text), true) => {
                spans.push(Span::raw("  "));
                spans.push(Span::styled(format!("{text}▏"), Style::new().fg(Color::Black).bg(Color::White)));
            }
            _ if !port.label.is_empty() => {
                spans.push(Span::styled(format!("  {}", port.label), Style::new().fg(Color::Cyan)))
            }
            _ => {}
        }
        Line::from(spans)
    }
}

/// `old` ports in the order of `found`, then the others `old` or `named`
/// have; descriptions kept.
fn merge(old: Vec<Port>, found: &[String], named: &[String]) -> Vec<Port> {
    let mut out: Vec<Port> = Vec::new();
    let label = |name: &str| old.iter().find(|p| p.name == name).map(|p| p.label.clone()).unwrap_or_default();
    if old.first().is_some_and(|p| p.name.is_empty()) {
        out.push(Port { name: String::new(), present: true, label: String::new() });
    }
    for name in found {
        if !name.is_empty() && !out.iter().any(|p| &p.name == name) {
            out.push(Port { name: name.clone(), present: true, label: label(name) });
        }
    }
    let rest = old.iter().map(|p| &p.name).chain(named);
    for name in rest {
        if !name.is_empty() && !out.iter().any(|p| &p.name == name) {
            out.push(Port { name: name.clone(), present: false, label: label(name) });
        }
    }
    out
}

/// Scene and take of the next take, over the main screen: type, ↑↓ or Tab
/// to the other field, Enter sets, Esc closes. An empty take is counted.
pub struct Slate {
    fields: [String; 2],
    sel: usize,
    pub error: Option<String>,
}

pub enum SlateOutcome {
    Stay,
    Close,
    Apply { scene: Option<String>, take: Option<u32> },
}

impl Slate {
    pub fn new(snap: &Snapshot) -> Self {
        let scene = snap.settings.as_ref().and_then(|s| s.scene.clone()).unwrap_or_default();
        let take = if snap.take_set { snap.next_take.to_string() } else { String::new() };
        Self { fields: [scene, take], sel: 0, error: None }
    }

    pub fn key(&mut self, key: KeyEvent) -> SlateOutcome {
        match key.code {
            KeyCode::Esc => return SlateOutcome::Close,
            KeyCode::Up | KeyCode::Down | KeyCode::Tab | KeyCode::BackTab => self.sel = 1 - self.sel,
            KeyCode::Backspace => {
                self.fields[self.sel].pop();
            }
            KeyCode::Char(c) if self.sel == 1 && !c.is_ascii_digit() => {}
            KeyCode::Char(c) => self.fields[self.sel].push(c),
            KeyCode::Enter => {
                let scene = Some(self.fields[0].trim().to_string()).filter(|s| !s.is_empty());
                let take = match self.fields[1].trim() {
                    "" => None,
                    t => match t.parse() {
                        Ok(n) => Some(n),
                        Err(_) => {
                            self.error = Some(format!("Take: \"{t}\" is not a number"));
                            return SlateOutcome::Stay;
                        }
                    },
                };
                return SlateOutcome::Apply { scene, take };
            }
            _ => {}
        }
        SlateOutcome::Stay
    }

    pub fn draw(&self, f: &mut Frame, snap: &Snapshot) {
        let area = centered(f.area(), 52, 9);
        f.render_widget(Clear, area);
        let block = Block::bordered().title(" Next take ").title_bottom(Line::from(vec![
            key(" ↑↓ "),
            Span::raw(" field  "),
            key(" ⏎ "),
            Span::raw(" set  "),
            key(" esc "),
            Span::raw(" close "),
        ]));
        let inner = block.inner(area);
        f.render_widget(block, area);
        let mut lines = Vec::new();
        for (i, (label, empty)) in [("Scene", "none"), ("Take", "counted")].into_iter().enumerate() {
            let value = match (i == self.sel, self.fields[i].is_empty()) {
                (true, _) => {
                    Span::styled(format!("{}▏", self.fields[i]), Style::new().fg(Color::Black).bg(Color::White))
                }
                (false, true) => Span::styled(empty, Style::new().fg(Color::DarkGray)),
                (false, false) => Span::raw(self.fields[i].clone()),
            };
            let mark = if i == self.sel { "▶ " } else { "  " };
            lines.push(Line::from(vec![Span::raw(mark), Span::raw(format!("{label:<7}")), value]));
        }
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            "Empty take: the next free number. A new scene starts at 1.",
            Style::new().fg(Color::Gray),
        ));
        if let Some(e) = &self.error {
            lines.push(Line::styled(format!(" {e} "), Style::new().fg(Color::Black).bg(Color::Yellow)));
        } else if snap.recording.is_some() || snap.rec_waiting {
            lines.push(Line::styled(" Stop recording to change it ", Style::new().fg(Color::Black).bg(Color::Yellow)));
        }
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }
}

/// The choice after (or before) `current`; the first one if it is not among them.
fn step(choices: &[String], current: &str, forward: bool) -> Option<String> {
    if choices.is_empty() {
        return None;
    }
    let n = choices.len();
    let next = match choices.iter().position(|c| c == current) {
        Some(i) if forward => (i + 1) % n,
        Some(i) => (i + n - 1) % n,
        None => 0,
    };
    Some(choices[next].clone())
}

fn key(k: &'static str) -> Span<'static> {
    Span::styled(k, Style::new().fg(Color::Black).bg(Color::Gray))
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let [v] = Layout::vertical([Constraint::Length(h.min(area.height))]).flex(Flex::Center).areas(area);
    let [r] = Layout::horizontal([Constraint::Length(w.min(area.width))]).flex(Flex::Center).areas(v);
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(form: &mut Form, snap: &Snapshot, keys: &[KeyCode]) -> Option<Settings> {
        let mut out = None;
        for &k in keys {
            if let Outcome::Apply(s) = form.key(KeyEvent::from(k), snap) {
                out = Some(*s);
            }
        }
        out
    }

    #[test]
    fn the_form_edits_and_applies() {
        let snap = crate::state::Source::snapshot(&mut crate::demo::Demo::new()).clone();
        let mut form = Form::new(&Settings::default());
        // Frame rate: 25 → 29.97; channels: type "1"; BLE on.
        let mut keys =
            vec![KeyCode::Right, KeyCode::Down, KeyCode::Down, KeyCode::Enter, KeyCode::Char('1'), KeyCode::Enter];
        keys.extend([KeyCode::Down; 3]);
        keys.extend([KeyCode::Enter, KeyCode::Char('a')]);
        let s = press(&mut form, &snap, &keys).expect("applied");
        assert_eq!(s.fps, "29.97");
        assert_eq!(s.channels, vec![1]);
        assert!(s.ble);
        assert_eq!(s.rec_dirs, Settings::default().rec_dirs);
    }

    #[test]
    fn ports_get_descriptions_and_pick_record_and_ltc() {
        let mut snap = crate::state::Source::snapshot(&mut crate::demo::Demo::new()).clone();
        snap.audio_inputs = vec!["USB".into(), "Onboard".into()];
        snap.audio_outputs = vec!["Onboard".into()];
        let mut form = Form::new(&Settings { audio_device: Some("Gone".into()), ..Settings::default() });
        form.sync(&snap);
        let names: Vec<&str> = form.inputs.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["", "USB", "Onboard", "Gone"]);
        assert!(!form.inputs[3].present);
        // Fps, default, USB: record from it; Onboard: LTC and a description.
        let mut keys = vec![KeyCode::Down, KeyCode::Down, KeyCode::Char('r'), KeyCode::Down, KeyCode::Char('l')];
        keys.push(KeyCode::Enter);
        keys.extend("Headset jack".chars().map(KeyCode::Char));
        keys.extend([KeyCode::Enter, KeyCode::Char('a')]);
        let s = press(&mut form, &snap, &keys).expect("applied");
        assert_eq!(s.audio_device.as_deref(), Some("USB"));
        assert_eq!((s.ltc_device.as_deref(), s.ltc_channel), (Some("Onboard"), Some(1)));
        assert_eq!(s.labels.inputs.get("Onboard").map(String::as_str), Some("Headset jack"));
        assert_eq!(s.ltc_source(), "Headset jack");
        assert_eq!(form.rows().iter().filter(|r| matches!(r, Id::Input(_))).count(), 3, "Gone is not shown any more");
        // LTC off again.
        let s = press(&mut form, &snap, &[KeyCode::Char('l'), KeyCode::Char('a')]).expect("applied");
        assert_eq!((s.ltc_device, s.ltc_channel), (None, None));
    }

    #[test]
    fn an_absent_port_is_not_shown_but_keeps_its_description() {
        let mut snap = crate::state::Source::snapshot(&mut crate::demo::Demo::new()).clone();
        snap.audio_inputs = vec!["USB".into()];
        let mut set = Settings::default();
        set.labels.inputs.insert("Samson".into(), "USB mic".into());
        set.labels.outputs.insert("Old card".into(), "Speaker".into());
        let mut form = Form::new(&set);
        form.sync(&snap);
        let ports = form.rows().iter().filter(|r| matches!(r, Id::Input(_) | Id::Output(_))).count();
        assert_eq!(ports, 2, "the default input and USB");
        let s = press(&mut form, &snap, &[KeyCode::Char('a')]).expect("applied");
        assert_eq!(s.labels, set.labels);
    }

    #[test]
    fn the_form_fits_on_the_smallest_screen() {
        use ratatui::{Terminal, backend::TestBackend};
        let snap = crate::state::Source::snapshot(&mut crate::demo::Demo::new()).clone();
        let form = Form::new(&Settings { fps: "29.97df".into(), ..Settings::default() });
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| form.draw(f, &snap)).unwrap();
        let screen: String = term.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        for text in ["Frame rate", "29.97 DF", "Folders", "/media/sd", "apply"] {
            assert!(screen.contains(text), "{text} is missing");
        }
    }

    #[test]
    fn a_folder_on_the_system_disk_is_refused_in_the_form() {
        let snap = crate::state::Source::snapshot(&mut crate::demo::Demo::new()).clone();
        let mut form = Form::new(&Settings { rec_dirs: vec!["/home/x".into()], ..Settings::default() });
        assert!(press(&mut form, &snap, &[KeyCode::Char('a')]).is_none());
        assert!(form.error.as_deref().unwrap_or("").contains("removable"));
    }
}

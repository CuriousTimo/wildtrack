//! The recorder's settings: read from a file at the start, changed from the
//! TUI or the web GUI while it runs, and written back when they change.
//!
//! Options on the command line go before the file. A change made in a
//! screen is saved with everything in effect at that moment, so it is
//! there at the next start, unless the same option is given again.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::ble_tc::{self, BleConfig, Layout};
use crate::capture::CaptureConfig;
use crate::recorder::{SampleFormat, TakeFiles};
use crate::storage::MOUNT_ROOTS;
use crate::timecode::FrameRate;

/// Where takes go when nothing else is set: the microSD card, never the eMMC.
pub const DEFAULT_REC_DIR: &str = "/media/sd";
/// The frame rates a screen offers, as [`ProjectRate::parse`] reads them.
pub const RATES: [&str; 10] = ["23.976", "24", "25", "29.97", "29.97df", "30", "48", "50", "59.94", "60"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// The project's frame rate, e.g. "25" or "29.97df". The BLE timecode
    /// runs at it; LTC that arrives at another rate is pointed out.
    pub fps: String,
    /// Main audio input: its id or part of its name; the default input if unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_device: Option<String>,
    /// Separate input carrying LTC.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ltc_device: Option<String>,
    /// One-based LTC channel; unset means channel 1 of `ltc_device`, or no
    /// LTC without one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ltc_channel: Option<u8>,
    /// Fixed audio buffer in frames.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buffer: Option<u32>,
    /// One-based channels of the main input that are shown and recorded;
    /// empty for all of them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub channels: Vec<u8>,
    pub rec_dirs: Vec<PathBuf>,
    pub format: SampleFormat,
    /// One file with a track per channel, or a mono file for each.
    pub files: TakeFiles,
    pub ble: bool,
    /// BLE device, part of its name or id; the first UltraSync if unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ble_device: Option<String>,
    /// Where the timecode sits in a BLE packet; the UltraSync BLUE's if unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ble_layout: Option<String>,
    /// Scene, e.g. "12A": in the file names and the iXML. Take numbers count
    /// per scene.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scene: Option<String>,
    /// Project name, for the iXML.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Tape or roll, for the iXML; the date if unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tape: Option<String>,
    /// A description for each audio port, by the name it is listed under.
    #[serde(skip_serializing_if = "Labels::is_empty")]
    pub labels: Labels,
}

/// Descriptions people give the audio ports, e.g. "Headset jack" or
/// "Timecode box". Inputs and outputs apart: a card has the same name for both.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Labels {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub outputs: BTreeMap<String, String>,
}

impl Labels {
    pub fn is_empty(&self) -> bool {
        self.inputs.is_empty() && self.outputs.is_empty()
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            fps: "25".into(),
            audio_device: None,
            ltc_device: None,
            ltc_channel: None,
            buffer: None,
            channels: Vec::new(),
            rec_dirs: vec![PathBuf::from(DEFAULT_REC_DIR)],
            format: SampleFormat::default(),
            files: TakeFiles::default(),
            ble: false,
            ble_device: None,
            ble_layout: None,
            scene: None,
            project: None,
            tape: None,
            labels: Labels::default(),
        }
    }
}

/// A frame rate with its drop-frame flag, as a project sets it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProjectRate {
    pub rate: FrameRate,
    pub drop_frame: bool,
}

impl ProjectRate {
    /// "25", "29.97", "29.97df" (drop-frame exists for 29.97 and 59.94 only).
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim().to_lowercase();
        let (num, drop_frame) = match text.strip_suffix("df") {
            Some(n) => (n.trim().trim_end_matches(['-', ' ']), true),
            None => (text.as_str(), false),
        };
        let rate = ble_tc::parse_rate(num)?;
        if drop_frame && rate.den != 1001 {
            return Err(format!("fps: {num} has no drop-frame timecode"));
        }
        Ok(Self { rate, drop_frame })
    }

    /// As `parse` reads it: "29.97df".
    pub fn key(self) -> String {
        format!("{}{}", self.rate.label(), if self.drop_frame { "df" } else { "" })
    }

    /// For people: "29.97 DF".
    pub fn label(self) -> String {
        format!("{}{}", self.rate.label(), if self.drop_frame { " DF" } else { "" })
    }
}

impl Settings {
    pub fn rate(&self) -> Result<ProjectRate, String> {
        ProjectRate::parse(&self.fps)
    }

    /// The same settings written one way: LTC on the audio input itself is
    /// no separate LTC input, and an empty description is none.
    pub fn tidy(mut self) -> Self {
        if self.ltc_device.is_some() && self.ltc_device == self.audio_device {
            self.ltc_device = None;
            self.ltc_channel = self.ltc_channel.or(Some(1));
        }
        for text in [&mut self.scene, &mut self.project, &mut self.tape] {
            *text = text.take().map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
        }
        for map in [&mut self.labels.inputs, &mut self.labels.outputs] {
            map.retain(|name, text| {
                *text = text.trim().to_string();
                !name.is_empty() && !text.is_empty()
            });
        }
        self
    }

    /// Where the LTC comes from, for people: the port's description, else
    /// its name and the channel. Empty with LTC off.
    pub fn ltc_source(&self) -> String {
        let Some(channel) = self.ltc_channel() else { return String::new() };
        let port = self.ltc_device.as_ref().or(self.audio_device.as_ref());
        match port.and_then(|p| self.labels.inputs.get(p)) {
            Some(text) => text.clone(),
            None => format!("{}, channel {channel}", port.map_or("default input", String::as_str)),
        }
    }

    /// Everything that can be checked without the hardware.
    pub fn check(&self) -> Result<(), String> {
        self.rate()?;
        if self.ltc_channel == Some(0) || self.channels.contains(&0) {
            return Err("channels count from 1".into());
        }
        if let Some(b) = self.buffer
            && !(16..=8192).contains(&b)
        {
            return Err(format!("buffer: {b} frames is out of range (16–8192)"));
        }
        if self.rec_dirs.is_empty() {
            return Err("give at least one recording folder".into());
        }
        if let Some(l) = &self.ble_layout {
            Layout::parse(l).map_err(|e| format!("BLE layout: {e}"))?;
        }
        if let Some(scene) = &self.scene {
            check_scene(scene)?;
        }
        for (what, text) in [("Project", &self.project), ("Tape", &self.tape)] {
            if let Some(t) = text
                && (t.chars().count() > 64 || t.chars().any(char::is_control))
            {
                return Err(format!("{what}: at most 64 characters, on one line"));
            }
        }
        Ok(())
    }

    /// What a screen may set: on top of [`check`](Self::check), recording
    /// folders only on a removable drive, so a take never lands on the
    /// system disk.
    pub fn check_from_screen(&self) -> Result<(), String> {
        self.check()?;
        for dir in &self.rec_dirs {
            let removable = dir.is_absolute() && MOUNT_ROOTS.iter().any(|root| dir.starts_with(root));
            if !removable {
                return Err(format!(
                    "{}: recording folders go on a removable drive, under {}",
                    dir.display(),
                    MOUNT_ROOTS.join(", ")
                ));
            }
        }
        Ok(())
    }

    /// The audio input settings.
    pub fn audio(&self) -> CaptureConfig {
        CaptureConfig { device: self.audio_device.clone(), buffer_frames: self.buffer, ..Default::default() }
    }

    /// Indices (from 0) of the channels to show and record, of an input
    /// with `count` channels. Those it does not have are left out; if none
    /// is left, all of them.
    pub fn picked(&self, count: usize) -> Vec<usize> {
        let mut picked: Vec<usize> = self.channels.iter().map(|&c| usize::from(c) - 1).filter(|&i| i < count).collect();
        picked.sort_unstable();
        picked.dedup();
        if picked.is_empty() { (0..count).collect() } else { picked }
    }

    /// The LTC channel in effect: channel 1 of a separate LTC input by default.
    pub fn ltc_channel(&self) -> Option<u8> {
        self.ltc_channel.or(self.ltc_device.as_ref().map(|_| 1))
    }

    /// BLE timecode, running at the project's frame rate; `None` when off.
    /// Call after [`check`](Self::check).
    pub fn ble_config(&self) -> Option<BleConfig> {
        if !self.ble {
            return None;
        }
        let mut layout = match &self.ble_layout {
            Some(text) => Layout::parse(text).unwrap_or_else(|_| Layout::ultrasync()),
            None => Layout::ultrasync(),
        };
        if let Ok(r) = self.rate() {
            layout.rate = r.rate;
            layout.drop_frame = r.drop_frame;
        }
        Some(BleConfig { target: self.ble_device.clone(), layout: Some(layout) })
    }

    /// Reads the file; a missing file gives the defaults.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let settings: Self = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let settings = settings.tidy();
        settings.check().map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(settings)
    }

    /// Writes the file whole: a new one next to it, then renamed over it.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let text = toml::to_string(self).map_err(io::Error::other)?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let new = path.with_extension("toml.new");
        fs::write(&new, format!("# Wildtrack settings; the TUI and the web GUI write this file too.\n{text}"))?;
        fs::rename(&new, path)
    }
}

/// A scene goes into file names: letters, digits, `-` and `.`, up to 16.
pub fn check_scene(scene: &str) -> Result<(), String> {
    let ok = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '.';
    if scene.is_empty() || scene.len() > 16 || !scene.chars().all(ok) || scene.starts_with('.') {
        return Err(format!("Scene \"{scene}\": letters, digits, - and . only, up to 16, e.g. 12A"));
    }
    Ok(())
}

/// `$XDG_CONFIG_HOME/wildtrack/config.toml`, or under `~/.config`.
pub fn default_path() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(config.join("wildtrack/config.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_read_and_print_alike() {
        for key in RATES {
            assert_eq!(ProjectRate::parse(key).unwrap().key(), key);
        }
        assert_eq!(ProjectRate::parse("29.97 DF").unwrap().label(), "29.97 DF");
        assert!(ProjectRate::parse("25df").is_err());
        assert!(ProjectRate::parse("26").is_err());
    }

    #[test]
    fn a_file_round_trips_and_may_be_partial() {
        let dir = std::env::temp_dir().join(format!("wildtrack-settings-{}", std::process::id()));
        let path = dir.join("config.toml");
        let s = Settings {
            fps: "29.97".into(),
            audio_device: Some("rk809".into()),
            ltc_channel: Some(1),
            ble: true,
            ..Settings::default()
        };
        s.save(&path).unwrap();
        assert_eq!(Settings::load(&path).unwrap(), s);

        fs::write(&path, "ble = true\n").unwrap();
        let partial = Settings::load(&path).unwrap();
        assert!(partial.ble);
        assert_eq!(partial.files, TakeFiles::Poly, "one file per take unless asked otherwise");
        assert_eq!(partial.rec_dirs, vec![PathBuf::from(DEFAULT_REC_DIR)]);

        fs::write(&path, "bel = true\n").unwrap();
        assert!(Settings::load(&path).is_err(), "a typo is refused, not ignored");
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(Settings::load(&path).unwrap(), Settings::default());
    }

    #[test]
    fn screens_keep_takes_off_the_system_disk() {
        let mut s = Settings { rec_dirs: vec!["/home/orangepi/takes".into()], ..Settings::default() };
        assert!(s.check().is_ok());
        assert!(s.check_from_screen().is_err());
        s.rec_dirs = vec!["/media/usb".into()];
        assert!(s.check_from_screen().is_ok());
    }

    #[test]
    fn picked_channels_fall_back_to_all() {
        let s = Settings { channels: vec![2, 1, 2, 5], ..Settings::default() };
        assert_eq!(s.picked(2), vec![0, 1]);
        assert_eq!(Settings { channels: vec![1], ..Settings::default() }.picked(2), vec![0]);
        assert_eq!(Settings { channels: vec![3], ..Settings::default() }.picked(2), vec![0, 1]);
        assert_eq!(Settings::default().picked(2), vec![0, 1]);
    }

    #[test]
    fn labels_name_the_ltc_source_and_round_trip() {
        let mut s =
            Settings { audio_device: Some("USB".into()), ltc_device: Some("Onboard".into()), ..Settings::default() };
        assert_eq!(s.ltc_source(), "Onboard, channel 1");
        s.labels.inputs.insert("Onboard".into(), " Headset jack ".into());
        s.labels.outputs.insert("Onboard".into(), "".into());
        let s = s.tidy();
        assert_eq!(s.ltc_source(), "Headset jack");
        assert!(s.labels.outputs.is_empty(), "an empty description is dropped");
        let text = toml::to_string(&s).unwrap();
        assert_eq!(toml::from_str::<Settings>(&text).unwrap(), s);
        assert_eq!(Settings::default().ltc_source(), "");
    }

    #[test]
    fn scenes_fit_in_file_names() {
        for good in ["12A", "1", "INT-3", "4.2"] {
            assert!(check_scene(good).is_ok(), "{good}");
        }
        for bad in ["", "12 A", "12_A", "a/b", ".x", "12345678901234567"] {
            assert!(check_scene(bad).is_err(), "{bad}");
        }
        let s = Settings { scene: Some(" 12A ".into()), project: Some("  ".into()), ..Settings::default() }.tidy();
        assert_eq!((s.scene.as_deref(), s.project), (Some("12A"), None));
    }

    #[test]
    fn ltc_on_the_audio_input_is_no_separate_input() {
        let s =
            Settings { audio_device: Some("USB".into()), ltc_device: Some("USB".into()), ..Settings::default() }.tidy();
        assert_eq!((s.ltc_device, s.ltc_channel), (None, Some(1)));
    }

    #[test]
    fn ble_runs_at_the_project_rate() {
        let s = Settings { fps: "29.97df".into(), ble: true, ..Settings::default() };
        let layout = s.ble_config().unwrap().layout.unwrap();
        assert_eq!((layout.rate, layout.drop_frame), (FrameRate { num: 30_000, den: 1001 }, true));
        assert!(Settings::default().ble_config().is_none());
    }
}

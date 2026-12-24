//! DJI Mic receiver control: keeps every attached receiver in Stereo mode
//! (TX1 left, TX2 right), changes its other settings on request and reports
//! its status.
//!
//! USB access and the protocol come from ShadowBitBasher/DJI-Mic-Control
//! (`dji-device`). Only the vendor control interface is claimed; the USB
//! audio interface stays with the OS, so capture is unaffected.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use dji_device::{DeviceManager, DeviceStatus, protocol};

use crate::state::{DjiSetting, DjiStatus, TxStatus};

/// Wait this long before asking again when a receiver is still in mono.
const STEREO_RETRY: Duration = Duration::from_secs(3);
/// After this many requests without effect it is reported once, and asked
/// again only now and then.
const STEREO_TRIES: u32 = 5;
const STEREO_RETRY_SLOW: Duration = Duration::from_secs(30);

/// A changed setting must show up in what the receiver reports within this time.
const SETTLE: Duration = Duration::from_secs(4);

type Choices = &'static [(&'static str, &'static str)];
const OFF_ON: Choices = &[("off", "Off"), ("on", "On")];
const TONE: &str = "voice-tone";

/// The settings that are offered: id, name, explanation and choices. Left
/// out are "stereo" (Wildtrack needs it on), "safety-track" (excludes
/// stereo), and those that tie the receiver to a camera or a phone.
const OFFERED: [(&str, &str, &str, Choices); 9] = [
    ("noise-cancel-power", "Noise cancelling", "Less background noise; the voice loses a little too.", OFF_ON),
    ("noise-cancel", "Strength", "Of the noise cancelling.", &[("basic", "Basic"), ("strong", "Strong")]),
    ("noise-cancel-button", "Button on the mic", "Whether it can switch noise cancelling.", OFF_ON),
    ("low-cut", "Low cut", "Less rumble, wind and handling noise.", OFF_ON),
    ("clip-limiter", "Clipping control", "Turns the level down when the sound gets too loud.", OFF_ON),
    ("tx-auto-off-15m", "Mics switch off", "After 15 minutes without use.", OFF_ON),
    ("auto-off-15m", "Receiver switches off", "After 15 minutes without use.", OFF_ON),
    ("mic-leds", "Lights on the mics", "", OFF_ON),
    (TONE, "Voice tone", "", &[("standard", "Standard"), ("rich", "Rich"), ("bright", "Bright")]),
];

/// A change of a setting, as asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ask {
    pub setting: DjiSetting,
    pub value: String,
}

/// What can be set now, with the values the receiver reports. Some are known
/// only while a microphone is on, or do not exist in older firmware.
pub fn settings(status: &DeviceStatus) -> Vec<DjiSetting> {
    if !status.connected {
        return Vec::new();
    }
    let known = protocol::model_by_id(&status.model_id).map_or(&[][..], |m| m.settings());
    let settable =
        |id: &str| known.iter().any(|s| s.id == id && (status.protocol_version != Some(1) || s.v1_command.is_some()));
    let mut out = Vec::new();
    for (id, label, hint, choices) in OFFERED.into_iter().filter(|o| settable(o.0)) {
        let mut add = |tx, value: &String| {
            out.push(DjiSetting { id, tx, label, hint, value: value.clone(), choices });
        };
        if id != TONE {
            if let Some(value) = status.settings.get(id) {
                add(None, value);
            }
            continue;
        }
        // Other microphones report a tone too, but have only the one.
        for (tx, n) in status.tx.iter().zip(1..) {
            let Some(tx) = tx else { continue };
            if let Some(tone) = &tx.voice_tone
                && tx.product_name.as_ref().is_some_and(|name| name.contains("Mini 2"))
            {
                add(Some(n), tone);
            }
        }
    }
    out
}

/// The part of the USB layer [`DjiControl`] needs; faked in tests.
pub trait Bus {
    /// Rescans the bus, adopting new receivers and dropping vanished ones.
    fn refresh(&self);
    fn ids(&self) -> Vec<String>;
    fn status(&self, id: &str) -> Option<DeviceStatus>;
    /// Sends a setting; `tx` (from 0) for one that each microphone has.
    fn set(&self, id: &str, setting: &str, value: &str, tx: Option<usize>) -> Result<(), String>;
    /// A receiver is present but could not be opened (Linux: udev rule).
    fn permission_issue(&self) -> bool;
}

impl Bus for DeviceManager {
    fn refresh(&self) {
        DeviceManager::refresh(self);
    }
    fn ids(&self) -> Vec<String> {
        self.list().into_iter().map(|d| d.id).collect()
    }
    fn status(&self, id: &str) -> Option<DeviceStatus> {
        DeviceManager::status(self, id).ok()
    }
    fn set(&self, id: &str, setting: &str, value: &str, tx: Option<usize>) -> Result<(), String> {
        match tx {
            Some(tx) => self.set_tx(id, tx, setting, value),
            None => DeviceManager::set(self, id, setting, value),
        }
        .map_err(|e| e.to_string())
    }
    fn permission_issue(&self) -> bool {
        self.probe().permission_issue
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DjiEvent {
    Attached(String),
    Detached(String),
    /// Stereo was asked for; whether it took effect is not known yet.
    StereoRequested(String),
    /// The receiver now reports Stereo after it was asked to.
    StereoConfirmed(String),
    /// The request could not be sent.
    StereoFailed {
        id: String,
        error: String,
    },
    /// Asked several times; the receiver still reports Mono.
    StereoIgnored(String),
    /// The receiver reports the new value ("Low cut: On").
    Set(String),
    /// A setting was not changed, and why.
    NotSet {
        what: String,
        error: String,
    },
    PermissionDenied,
}

/// The Stereo requests made to one receiver since it was attached.
#[derive(Default)]
struct Asked {
    last: Option<Instant>,
    tries: u32,
    /// The last request failed with this error (reported once).
    error: Option<String>,
}

pub struct DjiControl<B: Bus> {
    bus: B,
    /// Tracked receivers and the Stereo requests made to each.
    known: HashMap<String, Asked>,
    /// Settings sent to a receiver that it does not report yet.
    pending: Vec<(String, Ask, Instant)>,
    permission_reported: bool,
}

impl DjiControl<DeviceManager> {
    pub fn usb() -> Self {
        Self::new(DeviceManager::new())
    }
}

impl<B: Bus> DjiControl<B> {
    pub fn new(bus: B) -> Self {
        Self { bus, known: HashMap::new(), pending: Vec::new(), permission_reported: false }
    }

    /// Sends a setting to the receiver, the first one if there are several.
    /// Whether it took effect shows in the next polls.
    pub fn ask(&mut self, ask: Ask, now: Instant) -> Option<DjiEvent> {
        let what = ask.setting.say(&ask.value);
        let Some(id) = self.bus.ids().into_iter().min() else {
            return Some(DjiEvent::NotSet { what, error: "no receiver".into() });
        };
        let tx = ask.setting.tx.map(|n| usize::from(n) - 1);
        if let Err(error) = self.bus.set(&id, ask.setting.id, &ask.value, tx) {
            return Some(DjiEvent::NotSet { what, error });
        }
        let key = (ask.setting.id, ask.setting.tx);
        self.pending.retain(|(_, a, _)| (a.setting.id, a.setting.tx) != key);
        self.pending.push((id, ask, now));
        None
    }

    /// Rescans, enforces Stereo mode and returns what happened plus the
    /// current status of every receiver (sorted by id).
    pub fn poll(&mut self, now: Instant) -> (Vec<DjiEvent>, Vec<(String, DeviceStatus)>) {
        self.bus.refresh();
        let mut events = Vec::new();

        if self.bus.permission_issue() {
            if !self.permission_reported {
                events.push(DjiEvent::PermissionDenied);
                self.permission_reported = true;
            }
        } else {
            self.permission_reported = false;
        }

        let mut ids = self.bus.ids();
        ids.sort();
        let gone: Vec<String> = self.known.keys().filter(|k| !ids.contains(k)).cloned().collect();
        for id in gone {
            self.known.remove(&id);
            events.push(DjiEvent::Detached(id));
        }

        let mut statuses = Vec::new();
        for id in ids {
            let asked = self.known.entry(id.clone()).or_insert_with(|| {
                events.push(DjiEvent::Attached(id.clone()));
                Asked::default()
            });
            let Some(status) = self.bus.status(&id) else {
                continue;
            };

            let mode = status.settings.get("stereo").filter(|_| status.connected);
            if mode.is_some_and(|v| v == "stereo") {
                if asked.tries > 0 {
                    events.push(DjiEvent::StereoConfirmed(id.clone()));
                }
                *asked = Asked::default();
            }
            let wait = if asked.tries < STEREO_TRIES { STEREO_RETRY } else { STEREO_RETRY_SLOW };
            let due = asked.last.is_none_or(|t| now.duration_since(t) >= wait);
            if mode.is_some_and(|v| v == "mono") && due {
                asked.last = Some(now);
                asked.tries += 1;
                match self.bus.set(&id, "stereo", "stereo", None) {
                    Ok(()) => {
                        asked.error = None;
                        if asked.tries == 1 {
                            events.push(DjiEvent::StereoRequested(id.clone()));
                        }
                    }
                    // The same error again is not news.
                    Err(error) if asked.error.as_ref() != Some(&error) => {
                        asked.error = Some(error.clone());
                        events.push(DjiEvent::StereoFailed { id: id.clone(), error });
                    }
                    Err(_) => {}
                }
                if asked.tries == STEREO_TRIES {
                    events.push(DjiEvent::StereoIgnored(id.clone()));
                }
            }
            statuses.push((id, status));
        }
        self.pending.retain(|(id, ask, since)| {
            let what = || ask.setting.say(&ask.value);
            let status = statuses.iter().find(|(i, _)| i == id).map(|(_, s)| s);
            let set = status.is_some_and(|s| {
                let now = settings(s);
                now.iter().any(|x| (x.id, x.tx) == (ask.setting.id, ask.setting.tx) && x.value == ask.value)
            });
            if set {
                events.push(DjiEvent::Set(what()));
            } else if now.duration_since(*since) >= SETTLE {
                events.push(DjiEvent::NotSet { what: what(), error: "the receiver did not take it".into() });
            } else {
                return true;
            }
            false
        });
        (events, statuses)
    }
}

/// Battery gauge 1 (full) … 7 (empty) as a percentage. Seven steps is all
/// the receiver tells, so the screens show it with a "~".
pub fn battery_pct(gauge: u8) -> u8 {
    let g = gauge.clamp(1, 7);
    ((7 - g) as u32 * 100 / 6) as u8
}

/// Maps a receiver status onto the UI model.
pub fn to_ui(status: &DeviceStatus) -> DjiStatus {
    let tx = std::array::from_fn(|i| match &status.tx[i] {
        Some(t) => TxStatus {
            name: t.product_name.clone().unwrap_or_else(|| format!("TX{}", i + 1)),
            battery_pct: t.battery.map(battery_pct),
            link: true,
        },
        None => TxStatus { name: String::new(), battery_pct: None, link: false },
    });
    // Without a connection the rest is what the receiver said last, not now.
    if !status.connected {
        return DjiStatus {
            connected: false,
            stereo: false,
            gain_db: None,
            tx: std::array::from_fn(|_| TxStatus { name: String::new(), battery_pct: None, link: false }),
            settings: Vec::new(),
        };
    }
    DjiStatus {
        connected: true,
        stereo: status.settings.get("stereo").is_some_and(|v| v == "stereo"),
        gain_db: status.gain_dial,
        tx,
        settings: settings(status),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dji_device::protocol::TxInfo;
    use std::cell::RefCell;

    #[derive(Default)]
    struct FakeBus {
        devices: RefCell<HashMap<String, DeviceStatus>>,
        set_calls: RefCell<Vec<String>>,
        /// When set, a stereo request does not change the device.
        ignore_set: RefCell<bool>,
        permission: RefCell<bool>,
    }

    impl FakeBus {
        fn plug(&self, id: &str, stereo: &str) {
            let mut st = DeviceStatus::disconnected("dji-mic-mini");
            st.connected = true;
            st.settings.insert("stereo".into(), stereo.into());
            self.devices.borrow_mut().insert(id.into(), st);
        }
        fn unplug(&self, id: &str) {
            self.devices.borrow_mut().remove(id);
        }
    }

    impl Bus for &FakeBus {
        fn refresh(&self) {}
        fn ids(&self) -> Vec<String> {
            self.devices.borrow().keys().cloned().collect()
        }
        fn status(&self, id: &str) -> Option<DeviceStatus> {
            self.devices.borrow().get(id).cloned()
        }
        fn set(&self, id: &str, setting: &str, value: &str, tx: Option<usize>) -> Result<(), String> {
            self.set_calls.borrow_mut().push(format!("{id} {setting} {value} {tx:?}"));
            if !*self.ignore_set.borrow()
                && let Some(st) = self.devices.borrow_mut().get_mut(id)
            {
                match tx.map(|i| st.tx[i].as_mut().unwrap()) {
                    Some(tx) => tx.voice_tone = Some(value.into()),
                    None => _ = st.settings.insert(setting.into(), value.into()),
                }
            }
            Ok(())
        }
        fn permission_issue(&self) -> bool {
            *self.permission.borrow()
        }
    }

    #[test]
    fn applies_stereo_on_attach_once() {
        let bus = FakeBus::default();
        let mut ctl = DjiControl::new(&bus);
        let t0 = Instant::now();
        bus.plug("rx1", "mono");
        let (events, statuses) = ctl.poll(t0);
        assert_eq!(events, [DjiEvent::Attached("rx1".into()), DjiEvent::StereoRequested("rx1".into())]);
        assert_eq!(statuses.len(), 1);
        // Confirmed only once the receiver itself says Stereo.
        let (events, _) = ctl.poll(t0 + Duration::from_secs(10));
        assert_eq!(events, [DjiEvent::StereoConfirmed("rx1".into())]);
        assert!(ctl.poll(t0 + Duration::from_secs(20)).0.is_empty());
        assert_eq!(bus.set_calls.borrow().len(), 1);
    }

    #[test]
    fn leaves_stereo_receiver_alone() {
        let bus = FakeBus::default();
        let mut ctl = DjiControl::new(&bus);
        bus.plug("rx1", "stereo");
        let (events, _) = ctl.poll(Instant::now());
        assert_eq!(events, [DjiEvent::Attached("rx1".into())]);
        assert!(bus.set_calls.borrow().is_empty());
    }

    #[test]
    fn retries_while_still_mono() {
        let bus = FakeBus::default();
        *bus.ignore_set.borrow_mut() = true;
        let mut ctl = DjiControl::new(&bus);
        let t0 = Instant::now();
        bus.plug("rx1", "mono");
        ctl.poll(t0);
        ctl.poll(t0 + Duration::from_secs(1)); // too soon
        assert_eq!(bus.set_calls.borrow().len(), 1);
        let (events, _) = ctl.poll(t0 + STEREO_RETRY);
        assert_eq!(bus.set_calls.borrow().len(), 2);
        assert!(events.is_empty(), "asked again without saying so again");
        // After a few tries it is reported once and asked far less often.
        let mut events = Vec::new();
        for i in 2..40 {
            events.extend(ctl.poll(t0 + STEREO_RETRY * i).0);
        }
        assert_eq!(events, [DjiEvent::StereoIgnored("rx1".into())]);
        assert!(bus.set_calls.borrow().len() < 12, "{} requests", bus.set_calls.borrow().len());
    }

    #[test]
    fn reapplies_after_replug() {
        let bus = FakeBus::default();
        let mut ctl = DjiControl::new(&bus);
        let t0 = Instant::now();
        bus.plug("rx1", "mono");
        ctl.poll(t0);
        bus.unplug("rx1");
        let (events, _) = ctl.poll(t0 + Duration::from_millis(500));
        assert_eq!(events, [DjiEvent::Detached("rx1".into())]);
        bus.plug("rx1", "mono"); // e.g. reset to mono meanwhile
        let (events, _) = ctl.poll(t0 + Duration::from_secs(1));
        assert_eq!(events, [DjiEvent::Attached("rx1".into()), DjiEvent::StereoRequested("rx1".into())]);
    }

    #[test]
    fn reports_permission_problem_once() {
        let bus = FakeBus::default();
        *bus.permission.borrow_mut() = true;
        let mut ctl = DjiControl::new(&bus);
        let now = Instant::now();
        assert_eq!(ctl.poll(now).0, [DjiEvent::PermissionDenied]);
        assert!(ctl.poll(now).0.is_empty());
    }

    #[test]
    fn maps_status_for_ui() {
        let mut st = DeviceStatus::disconnected("dji-mic-mini");
        st.connected = true;
        st.gain_dial = Some(-6);
        st.settings.insert("stereo".into(), "stereo".into());
        st.tx[0] = Some(TxInfo {
            level: None,
            serial: None,
            firmware: None,
            product_name: Some("DJI Mic 2".into()),
            voice_tone: None,
            charging: Some(false),
            battery: Some(1),
        });
        let ui = to_ui(&st);
        assert!(ui.connected && ui.stereo);
        assert_eq!(ui.gain_db, Some(-6));
        assert_eq!((ui.tx[0].name.as_str(), ui.tx[0].battery_pct, ui.tx[0].link), ("DJI Mic 2", Some(100), true));
        assert_eq!((ui.tx[1].name.as_str(), ui.tx[1].link), ("", false));
        // What a receiver said before it went quiet is not shown as current.
        st.connected = false;
        let ui = to_ui(&st);
        assert!(!ui.connected && !ui.stereo && !ui.tx[0].link && ui.gain_db.is_none());
    }

    fn mic(name: &str) -> Option<TxInfo> {
        Some(TxInfo {
            level: None,
            serial: None,
            firmware: None,
            product_name: Some(name.into()),
            voice_tone: Some("standard".into()),
            charging: None,
            battery: None,
        })
    }

    #[test]
    fn every_offered_setting_exists_on_the_receiver() {
        let known = protocol::model_by_id("dji-mic-mini").unwrap().settings();
        for (id, _, _, choices) in OFFERED {
            let setting = known.iter().find(|s| s.id == id).unwrap_or_else(|| panic!("{id}"));
            let mut ours: Vec<&str> = choices.iter().map(|c| c.0).collect();
            let mut theirs = setting.value_slugs();
            ours.sort();
            theirs.sort();
            assert_eq!(ours, theirs, "{id}");
            assert_eq!(id == TONE, setting.v2_target == protocol::V2Target::Tx, "{id}");
        }
    }

    #[test]
    fn offers_what_the_receiver_reports() {
        let mut st = DeviceStatus::disconnected("dji-mic-mini");
        st.connected = true;
        st.protocol_version = Some(2);
        for (id, value) in [("stereo", "stereo"), ("low-cut", "off"), ("noise-cancel-power", "on")] {
            st.settings.insert(id.into(), value.into());
        }
        st.tx = [mic("DJI Mic Mini"), mic("DJI Mic Mini 2")];
        let ids = |st: &DeviceStatus| settings(st).iter().map(|s| (s.id, s.tx)).collect::<Vec<_>>();
        assert_eq!(ids(&st), [("noise-cancel-power", None), ("low-cut", None), (TONE, Some(2))]);
        // Older firmware reports noise cancelling, but only the mic's button switches it.
        st.protocol_version = Some(1);
        assert!(!ids(&st).contains(&("noise-cancel-power", None)));
        st.connected = false;
        assert!(settings(&st).is_empty());
    }

    #[test]
    fn a_setting_counts_once_the_receiver_reports_it() {
        let bus = FakeBus::default();
        let mut ctl = DjiControl::new(&bus);
        let t0 = Instant::now();
        bus.plug("rx1", "stereo");
        {
            let mut devices = bus.devices.borrow_mut();
            let st = devices.get_mut("rx1").unwrap();
            st.settings.insert("low-cut".into(), "off".into());
            st.tx[1] = mic("DJI Mic Mini 2");
        }
        let (_, statuses) = ctl.poll(t0);
        let offered = settings(&statuses[0].1);
        let ask = |id, value: &str| Ask {
            setting: offered.iter().find(|s| s.id == id).unwrap().clone(),
            value: value.into(),
        };
        assert_eq!(ctl.ask(ask("low-cut", "on"), t0), None);
        assert_eq!(ctl.ask(ask(TONE, "rich"), t0), None);
        assert_eq!(*bus.set_calls.borrow(), ["rx1 low-cut on None", "rx1 voice-tone rich Some(1)"]);
        let (events, _) = ctl.poll(t0);
        assert_eq!(events, [DjiEvent::Set("Low cut: On".into()), DjiEvent::Set("Voice tone (mic 2): Rich".into())]);
        assert!(ctl.poll(t0).0.is_empty(), "said once");

        *bus.ignore_set.borrow_mut() = true;
        ctl.ask(ask("low-cut", "off"), t0);
        assert!(ctl.poll(t0 + SETTLE / 2).0.is_empty());
        let (events, _) = ctl.poll(t0 + SETTLE);
        assert!(matches!(&events[..], [DjiEvent::NotSet { what, .. }] if what == "Low cut: Off"));
        bus.unplug("rx1");
        assert!(matches!(ctl.ask(ask("low-cut", "off"), t0), Some(DjiEvent::NotSet { .. })));
    }

    #[test]
    fn battery_gauge_to_percent() {
        assert_eq!(battery_pct(1), 100);
        assert_eq!(battery_pct(4), 50);
        assert_eq!(battery_pct(7), 0);
        assert_eq!(battery_pct(0), 100);
    }
}

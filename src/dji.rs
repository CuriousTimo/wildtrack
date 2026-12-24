//! DJI Mic receiver control: keeps every attached receiver in Stereo mode
//! (TX1 left, TX2 right) and reports its status.
//!
//! USB access and the protocol come from ShadowBitBasher/DJI-Mic-Control
//! (`dji-device`). Only the vendor control interface is claimed; the USB
//! audio interface stays with the OS, so capture is unaffected.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use dji_device::{DeviceManager, DeviceStatus};

use crate::state::{DjiStatus, TxStatus};

/// Wait this long before asking again when a receiver is still in mono.
const STEREO_RETRY: Duration = Duration::from_secs(3);
/// After this many requests without effect it is reported once, and asked
/// again only now and then.
const STEREO_TRIES: u32 = 5;
const STEREO_RETRY_SLOW: Duration = Duration::from_secs(30);

/// The part of the USB layer [`DjiControl`] needs; faked in tests.
pub trait Bus {
    /// Rescans the bus, adopting new receivers and dropping vanished ones.
    fn refresh(&self);
    fn ids(&self) -> Vec<String>;
    fn status(&self, id: &str) -> Option<DeviceStatus>;
    fn set_stereo(&self, id: &str) -> Result<(), String>;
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
    fn set_stereo(&self, id: &str) -> Result<(), String> {
        self.set(id, "stereo", "stereo").map_err(|e| e.to_string())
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
    permission_reported: bool,
}

impl DjiControl<DeviceManager> {
    pub fn usb() -> Self {
        Self::new(DeviceManager::new())
    }
}

impl<B: Bus> DjiControl<B> {
    pub fn new(bus: B) -> Self {
        Self { bus, known: HashMap::new(), permission_reported: false }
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
                match self.bus.set_stereo(&id) {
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
        };
    }
    DjiStatus {
        connected: true,
        stereo: status.settings.get("stereo").is_some_and(|v| v == "stereo"),
        gain_db: status.gain_dial,
        tx,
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
        fn set_stereo(&self, id: &str) -> Result<(), String> {
            self.set_calls.borrow_mut().push(id.into());
            if !*self.ignore_set.borrow()
                && let Some(st) = self.devices.borrow_mut().get_mut(id)
            {
                st.settings.insert("stereo".into(), "stereo".into());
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

    #[test]
    fn battery_gauge_to_percent() {
        assert_eq!(battery_pct(1), 100);
        assert_eq!(battery_pct(4), 50);
        assert_eq!(battery_pct(7), 0);
        assert_eq!(battery_pct(0), 100);
    }
}

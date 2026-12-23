//! The event log file: every event with its date, to read afterwards.
//!
//! The screen shows only the last few events, and nobody sees any when the
//! recorder runs on without a screen. A thread of its own writes the file,
//! so a slow disk never holds up the recorder.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, SyncSender};
use std::thread::JoinHandle;

use chrono::Local;

use crate::state::{Level, Snapshot};

/// Lines waiting for the disk; more than this are dropped.
const QUEUE: usize = 1024;
/// At the start, a log larger than this is kept as `<name>.1` and a new one begun.
const ROTATE_ABOVE: u64 = 5 * 1024 * 1024;

pub struct EventLog {
    tx: Option<SyncSender<String>>,
    thread: Option<JoinHandle<()>>,
    /// How many of the snapshot's events have been queued.
    seen: u64,
}

/// `$XDG_STATE_HOME/wildtrack/events.log`, or the same under `~/.local/state`.
pub fn default_path() -> Option<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))?;
    Some(state.join("wildtrack/events.log"))
}

impl EventLog {
    /// Opens (or continues) the log and starts its writer thread.
    pub fn open(path: &Path) -> io::Result<Self> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        if fs::metadata(path).is_ok_and(|m| m.len() > ROTATE_ABOVE) {
            let mut old = path.as_os_str().to_owned();
            old.push(".1");
            fs::rename(path, old)?;
        }
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        let (tx, rx) = mpsc::sync_channel::<String>(QUEUE);
        let thread = std::thread::Builder::new().name("event-log".into()).spawn(move || {
            for line in rx {
                // A log that cannot be written must not stop anything.
                let _ = writeln!(file, "{line}");
            }
        })?;
        Ok(Self { tx: Some(tx), thread: Some(thread), seen: 0 })
    }

    /// Queues the events of `snap` that are not in the file yet. Never blocks.
    pub fn note(&mut self, snap: &Snapshot) {
        let new = snap.events_total.saturating_sub(self.seen).min(snap.events.len() as u64) as usize;
        self.seen = snap.events_total;
        if new == 0 {
            return;
        }
        let today = Local::now().date_naive();
        for e in snap.events.iter().skip(snap.events.len() - new) {
            let tag = match e.level {
                Level::Info => "INFO",
                Level::Warn => "WARN",
                Level::Error => "ERR ",
            };
            if let Some(tx) = &self.tx {
                let _ = tx.try_send(format!("{today} {} {tag} {}", e.at.format("%H:%M:%S"), e.text));
            }
        }
    }
}

impl Drop for EventLog {
    /// Lets the thread write what is queued before the program ends.
    fn drop(&mut self) {
        self.tx = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::Demo;
    use crate::state::Source;

    #[test]
    fn writes_each_event_once() {
        let path = std::env::temp_dir().join(format!("wildtrack-log-{}/events.log", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut log = EventLog::open(&path).unwrap();
        let mut demo = Demo::new();
        let mut snap = demo.snapshot().clone();
        snap.events.clear();
        snap.events_total = 0;
        snap.push_event(Level::Info, "first");
        log.note(&snap);
        log.note(&snap);
        snap.push_event(Level::Error, "second");
        log.note(&snap);
        drop(log); // waits until the queue is on disk
        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(lines[0].ends_with("INFO first") && lines[1].ends_with("ERR  second"), "{text}");
        fs::remove_dir_all(path.parent().unwrap()).ok();
    }
}

//! The engine thread: runs the recorder core whether or not anyone watches.
//!
//! The core (`Live`) drains the capture ring buffers on every tick, so it
//! must never wait for a user interface: a stalled SSH session would
//! otherwise cost audio. The engine owns the core on its own thread, ticks
//! it at a fixed rate and publishes a copy of its state after every tick.
//! User interfaces hold an [`Engine`], which is a [`Source`] that returns
//! the latest copy and queues commands.

use std::io;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::eventlog::EventLog;
use crate::state::{Command, Level, Snapshot, Source};

/// How often the core runs.
const TICK: Duration = Duration::from_millis(20);
/// Without a new state for this long, what a UI shows is marked as old.
const STALLED_AFTER: Duration = Duration::from_secs(1);
/// How long quitting waits for the core to finish its files.
const QUIT_WITHIN: Duration = Duration::from_secs(15);

struct Published {
    seq: u64,
    at: Instant,
    snap: Arc<Snapshot>,
}

/// A user interface's handle on the engine thread.
pub struct Engine {
    shared: Arc<Mutex<Published>>,
    commands: Option<mpsc::Sender<Command>>,
    thread: Option<JoinHandle<()>>,
    /// The state this handle last handed out.
    view: Arc<Snapshot>,
    seen: u64,
    reported_dead: bool,
}

impl Engine {
    /// Starts the thread. `make` builds the core there, because audio
    /// streams must stay on the thread that opened them; `starting` is shown
    /// until the core's first tick. Every event also goes to `log`.
    pub fn spawn<S: Source>(
        make: impl FnOnce() -> S + Send + 'static,
        starting: Snapshot,
        log: Option<EventLog>,
    ) -> io::Result<Self> {
        let view = Arc::new(starting);
        let shared = Arc::new(Mutex::new(Published { seq: 0, at: Instant::now(), snap: view.clone() }));
        let (commands, rx) = mpsc::channel();
        let publisher = shared.clone();
        let thread =
            std::thread::Builder::new().name("engine".into()).spawn(move || run(make(), &rx, &publisher, log))?;
        Ok(Self { shared, commands: Some(commands), thread: Some(thread), view, seen: 0, reported_dead: false })
    }
}

fn run(
    mut core: impl Source,
    commands: &mpsc::Receiver<Command>,
    shared: &Mutex<Published>,
    mut log: Option<EventLog>,
) {
    let mut next = Instant::now();
    loop {
        // The copy is made outside the lock, which is held for a swap only.
        let snap = Arc::new(core.snapshot().clone());
        if let Some(log) = log.as_mut() {
            log.note(&snap);
        }
        {
            let mut p = shared.lock().unwrap_or_else(PoisonError::into_inner);
            *p = Published { seq: p.seq + 1, at: Instant::now(), snap };
        }
        // A late tick is not made up for: the next one is a full period away.
        next = (next + TICK).max(Instant::now());
        loop {
            match commands.recv_timeout(next.saturating_duration_since(Instant::now())) {
                Ok(cmd) => core.command(cmd),
                Err(RecvTimeoutError::Timeout) => break,
                // Every handle is gone: stop, and keep the last events.
                Err(RecvTimeoutError::Disconnected) => {
                    core.finish();
                    if let Some(log) = log.as_mut() {
                        log.note(core.snapshot());
                    }
                    return;
                }
            }
            if Instant::now() >= next {
                break; // commands never hold up a tick
            }
        }
    }
}

impl Source for Engine {
    /// The latest published state. Never waits for the core.
    fn snapshot(&mut self) -> &Snapshot {
        let (seq, at, latest) = {
            let p = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
            (p.seq, p.at, (p.seq != self.seen).then(|| p.snap.clone()))
        };
        if let Some(latest) = latest {
            self.view = latest;
            self.seen = seq;
        }
        let dead = self.thread.as_ref().is_none_or(|t| t.is_finished());
        if dead && !self.reported_dead {
            self.reported_dead = true;
            Arc::make_mut(&mut self.view)
                .push_event(Level::Error, "The recorder stopped unexpectedly: restart Wildtrack");
        }
        if (dead || at.elapsed() >= STALLED_AFTER) && !self.view.stalled {
            Arc::make_mut(&mut self.view).stalled = true;
        }
        &self.view
    }

    fn command(&mut self, cmd: Command) {
        if let Some(tx) = &self.commands {
            let _ = tx.send(cmd); // a stopped engine shows as stalled
        }
    }
}

impl Drop for Engine {
    /// Stops the engine and waits, for a limited time, until the core has
    /// finished its files.
    fn drop(&mut self) {
        self.commands = None;
        let Some(thread) = self.thread.take() else { return };
        let deadline = Instant::now() + QUIT_WITHIN;
        while !thread.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if thread.is_finished() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::Demo;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    /// A core that counts its ticks in `next_take` and can hang or panic.
    struct Fake {
        snap: Snapshot,
        hang: Arc<AtomicBool>,
        dropped: Arc<AtomicU32>,
    }

    impl Source for Fake {
        fn snapshot(&mut self) -> &Snapshot {
            while self.hang.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
            }
            self.snap.next_take += 1;
            &self.snap
        }

        fn command(&mut self, cmd: Command) {
            match cmd {
                Command::Mark => self.snap.push_event(Level::Info, "marked"),
                _ => panic!("fake core failure"),
            }
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn fake() -> (Engine, Arc<AtomicBool>, Arc<AtomicU32>) {
        let hang = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicU32::new(0));
        let (h, d) = (hang.clone(), dropped.clone());
        let mut snap = Demo::new().snapshot().clone();
        snap.next_take = 0;
        let starting = snap.clone();
        let engine = Engine::spawn(move || Fake { snap, hang: h, dropped: d }, starting, None).unwrap();
        (engine, hang, dropped)
    }

    fn wait_for(engine: &mut Engine, what: impl Fn(&Snapshot) -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end {
            if what(engine.snapshot()) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn ticks_without_anyone_watching_and_takes_commands() {
        let (mut engine, _, dropped) = fake();
        std::thread::sleep(Duration::from_millis(200));
        let ticks = engine.snapshot().next_take;
        assert!((5..=12).contains(&ticks), "{ticks} ticks in 200 ms at 20 ms each");
        assert!(!engine.snapshot().stalled);
        engine.command(Command::Mark);
        assert!(wait_for(&mut engine, |s| s.events.iter().any(|e| e.text == "marked")));
        drop(engine);
        assert_eq!(dropped.load(Ordering::Relaxed), 1, "quitting waits for the core to wind down");
    }

    #[test]
    fn a_hanging_core_never_blocks_the_ui_and_shows_as_stalled() {
        let (mut engine, hang, _) = fake();
        assert!(wait_for(&mut engine, |s| s.next_take > 0));
        hang.store(true, Ordering::Relaxed);
        std::thread::sleep(STALLED_AFTER + Duration::from_millis(100));
        let t = Instant::now();
        assert!(engine.snapshot().stalled);
        assert!(t.elapsed() < Duration::from_millis(50));
        hang.store(false, Ordering::Relaxed);
        assert!(wait_for(&mut engine, |s| !s.stalled), "fresh state clears the mark");
    }

    #[test]
    fn a_crashed_core_is_reported() {
        let (mut engine, _, dropped) = fake();
        engine.command(Command::ToggleRecord);
        assert!(wait_for(&mut engine, |s| s.stalled));
        assert!(engine.snapshot().events.iter().any(|e| e.text.contains("stopped unexpectedly")));
        assert_eq!(dropped.load(Ordering::Relaxed), 1, "the core is dropped, which finishes its takes");
        engine.command(Command::Mark);
    }
}

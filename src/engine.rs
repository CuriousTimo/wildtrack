//! The engine thread: runs the recorder core whether or not anyone watches.
//!
//! The core (`Live`) drains the capture ring buffers on every tick, so it
//! must never wait for a user interface: a stalled SSH session would
//! otherwise cost audio. The engine owns the core on its own thread, ticks
//! it at a fixed rate and publishes a copy of its state after every tick.
//! User interfaces hold an [`Engine`], which is a [`Source`] that returns
//! the latest copy and queues commands.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use crate::eventlog::EventLog;
use crate::state::{Command, Level, Reply, Snapshot, Source};

/// How often the core runs.
const TICK: Duration = Duration::from_millis(20);
/// Without a new state for this long, what a UI shows is marked as old.
const STALLED_AFTER: Duration = Duration::from_secs(1);
/// How long quitting waits for the core to finish its files.
const QUIT_WITHIN: Duration = Duration::from_secs(15);
/// A command older than this is refused instead of carried out.
const COMMAND_MAX_AGE: Duration = Duration::from_secs(2);

struct Published {
    seq: u64,
    at: Instant,
    snap: Arc<Snapshot>,
}

/// What a front end sends to the core.
enum Request {
    Command {
        cmd: Command,
        sent: Instant,
        /// Who asked, when it was not the recorder's own screen; goes into the event list.
        from: Option<String>,
        reply: Option<oneshot::Sender<Reply>>,
    },
    Note(Level, String),
}

/// The handle of the screen the program was started from. Dropping it
/// stops the engine.
pub struct Engine {
    remote: Remote,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// The state this handle last handed out.
    view: Arc<Snapshot>,
    seen: u64,
    reported_dead: bool,
}

/// A handle for any further front end (the web server): the latest state
/// and a way to send commands. Holding one does not keep the engine alive.
#[derive(Clone)]
pub struct Remote {
    shared: Arc<Mutex<Published>>,
    commands: mpsc::Sender<Request>,
}

impl Remote {
    /// The latest published state, its number and when it was published.
    /// Never waits for the core.
    pub fn latest(&self) -> (u64, Instant, Arc<Snapshot>) {
        let p = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        (p.seq, p.at, p.snap.clone())
    }

    /// Whether the state published at `at` is too old to pass for live.
    pub fn is_stalled(at: Instant) -> bool {
        at.elapsed() >= STALLED_AFTER
    }

    /// Sends a command on behalf of `from`; the answer comes when the core
    /// has dealt with it, or never when the engine has stopped (the receiver
    /// then errors).
    pub fn ask(&self, cmd: Command, from: &str) -> oneshot::Receiver<Reply> {
        let (reply, answer) = oneshot::channel();
        let from = Some(from.to_string());
        let _ = self.commands.send(Request::Command { cmd, sent: Instant::now(), from, reply: Some(reply) });
        answer
    }

    /// Adds a line to the event list.
    pub fn note(&self, level: Level, text: impl Into<String>) {
        let _ = self.commands.send(Request::Note(level, text.into()));
    }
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
        let stop = Arc::new(AtomicBool::new(false));
        let (publisher, stopping) = (shared.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("engine".into())
            .spawn(move || run(make(), &rx, &publisher, &stopping, log))?;
        let remote = Remote { shared, commands };
        Ok(Self { remote, stop, thread: Some(thread), view, seen: 0, reported_dead: false })
    }

    /// A handle for another front end.
    pub fn remote(&self) -> Remote {
        self.remote.clone()
    }
}

fn run(
    mut core: impl Source,
    commands: &mpsc::Receiver<Request>,
    shared: &Mutex<Published>,
    stop: &AtomicBool,
    mut log: Option<EventLog>,
) {
    let mut next = Instant::now();
    while !stop.load(Ordering::Relaxed) {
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
        // Commands never hold up a tick.
        while Instant::now() < next && !stop.load(Ordering::Relaxed) {
            match commands.recv_timeout(next.saturating_duration_since(Instant::now())) {
                Ok(request) => handle(&mut core, request),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
    // Asked to stop: finish the files and keep the last events.
    core.finish();
    if let Some(log) = log.as_mut() {
        log.note(core.snapshot());
    }
}

fn handle(core: &mut impl Source, request: Request) {
    let (cmd, sent, from, reply) = match request {
        Request::Note(level, text) => return core.note(level, text),
        Request::Command { cmd, sent, from, reply } => (cmd, sent, from, reply),
    };
    // A command that had to wait is not carried out: a late STOP could hit
    // something other than what the user saw.
    let what = match &cmd {
        Command::StartRecord => "REC".to_string(),
        Command::StopRecord { take } => format!("STOP T{take:03}"),
        Command::Mark => "MARK".to_string(),
        Command::Configure(_) => "Settings".to_string(),
        Command::UseLtcFps => "Use the LTC frame rate".to_string(),
        Command::SetSlate { .. } => "Scene and take".to_string(),
        Command::SetDji { .. } => "Microphone setting".to_string(),
        other => format!("{other:?}"),
    };
    // Looking for devices changes nothing: not worth an event.
    let from = from.filter(|_| cmd != Command::ListDevices);
    let answer = match sent.elapsed() > COMMAND_MAX_AGE {
        true => Err("The recorder was busy. Nothing was done.".to_string()),
        false => core.command(cmd),
    };
    if let Some(from) = from {
        match &answer {
            Ok(_) => core.note(Level::Info, format!("{what} came from {from}")),
            Err(why) => core.note(Level::Warn, format!("{what} from {from} refused: {why}")),
        }
    }
    if let Some(reply) = reply {
        let _ = reply.send(answer); // the asker may have gone
    }
}

impl Source for Engine {
    /// The latest published state. Never waits for the core.
    fn snapshot(&mut self) -> &Snapshot {
        let (seq, at, latest) = self.remote.latest();
        if seq != self.seen {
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

    /// Queues the command; the screen sees its effect in the state.
    fn command(&mut self, cmd: Command) -> Reply {
        // A stopped engine shows as stalled.
        let _ = self.remote.commands.send(Request::Command { cmd, sent: Instant::now(), from: None, reply: None });
        Ok(None)
    }
}

impl Drop for Engine {
    /// Stops the engine and waits, for a limited time, until the core has
    /// finished its files.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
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
    use std::sync::atomic::AtomicU32;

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

        fn command(&mut self, cmd: Command) -> Reply {
            match cmd {
                Command::Mark => self.snap.push_event(Level::Info, "marked"),
                Command::StartRecord => return Err("no".into()),
                _ => panic!("fake core failure"),
            }
            Ok(Some("done".into()))
        }

        fn note(&mut self, level: Level, text: String) {
            self.snap.push_event(level, text);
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
        let _ = engine.command(Command::Mark);
        assert!(wait_for(&mut engine, |s| s.events.iter().any(|e| e.text == "marked")));
        drop(engine);
        assert_eq!(dropped.load(Ordering::Relaxed), 1, "quitting waits for the core to wind down");
    }

    #[test]
    fn another_front_end_gets_state_and_answers() {
        let (engine, _, dropped) = fake();
        let remote = engine.remote();
        assert_eq!(remote.ask(Command::Mark, "web 10.0.0.2").blocking_recv().unwrap(), Ok(Some("done".into())));
        assert_eq!(remote.ask(Command::StartRecord, "web 10.0.0.2").blocking_recv().unwrap(), Err("no".into()));
        remote.note(Level::Info, "hello");
        std::thread::sleep(Duration::from_millis(60));
        let (seq, at, snap) = remote.latest();
        assert!(seq > 0 && !Remote::is_stalled(at));
        let texts: Vec<&str> = snap.events.iter().map(|e| e.text.as_str()).collect();
        // Who asked is on record, also when it was refused.
        for wanted in ["marked", "MARK came from web 10.0.0.2", "REC from web 10.0.0.2 refused: no", "hello"] {
            assert!(texts.contains(&wanted), "{wanted:?} missing in {texts:?}");
        }
        // The other handle does not keep the engine going.
        drop(engine);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        assert!(remote.ask(Command::Mark, "x").blocking_recv().is_err(), "no answer from a stopped engine");
    }

    #[test]
    fn a_command_that_waited_too_long_is_not_carried_out() {
        let mut core = Fake { snap: Demo::new().snapshot().clone(), hang: Arc::default(), dropped: Arc::default() };
        let (reply, mut answer) = oneshot::channel();
        let sent = Instant::now() - COMMAND_MAX_AGE - Duration::from_millis(10);
        handle(&mut core, Request::Command { cmd: Command::Mark, sent, from: None, reply: Some(reply) });
        assert!(answer.try_recv().unwrap().is_err());
        assert!(!core.snap.events.iter().any(|e| e.text == "marked"));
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
        let _ = engine.command(Command::ToggleRecord);
        assert!(wait_for(&mut engine, |s| s.stalled));
        assert!(engine.snapshot().events.iter().any(|e| e.text.contains("stopped unexpectedly")));
        assert_eq!(dropped.load(Ordering::Relaxed), 1, "the core is dropped, which finishes its takes");
        let _ = engine.command(Command::Mark);
    }
}

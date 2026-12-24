mod ble_explore;
mod ble_tc;
mod capture;
mod commands;
mod demo;
mod dji;
mod engine;
mod eventlog;
mod files;
mod live;
mod ltc;
mod ltc_file;
mod meters;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // it draws on Linux only
mod panel;
mod recorder;
mod settings;
mod state;
mod storage;
mod timecode;
mod tui;
mod tui_settings;
mod web;
mod zip;

use std::error::Error;
use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};

use crate::capture::CaptureConfig;
use crate::state::{Command, Level, Source};

/// Wildtrack: multi-channel field recorder with LTC and BLE timecode.
// The options below belong to the recorder itself: with a subcommand they
// would be silently ignored, so that combination is refused.
#[derive(Parser)]
#[command(version, about, args_conflicts_with_subcommands = true)]
struct Cli {
    /// Run the terminal UI with simulated devices (no hardware needed).
    #[arg(long, conflicts_with_all = ["audio_device", "ltc_device", "ltc_channel", "buffer", "ble", "ble_device", "ble_layout", "log", "config", "fps"])]
    demo: bool,

    /// Settings file. The options below go before it; a change made in the
    /// TUI or the web GUI is written to it
    /// [default: ~/.config/wildtrack/config.toml].
    #[arg(long, value_name = "FILE")]
    config: Option<PathBuf>,

    /// Project frame rate: 23.976, 24, 25, 29.97, 29.97df, 30, 48, 50,
    /// 59.94 or 60. BLE timecode runs at it; LTC at another rate is pointed
    /// out [default: 25].
    #[arg(long, value_parser = parse_fps)]
    fps: Option<String>,

    /// Main audio input: its id or part of its name (see `wildtrack devices`);
    /// the default input if omitted.
    #[arg(long)]
    audio_device: Option<String>,

    /// Separate input carrying LTC (e.g. the RK809 mic in): its id or part of its name.
    #[arg(long)]
    ltc_device: Option<String>,

    /// One-based LTC channel (of --ltc-device, or of the main input without it).
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..))]
    ltc_channel: Option<u8>,

    /// Fixed audio buffer size in frames (e.g. 128).
    #[arg(long)]
    buffer: Option<u32>,

    /// Where takes are recorded (a dated folder is created inside).
    /// Repeat to record every take to several drives at once. The default is
    /// the microSD card's mount point: takes never go to the eMMC, so while no
    /// card is mounted there the destination shows `not mounted`
    /// [default: /media/sd].
    #[arg(long = "rec-dir")]
    rec_dirs: Vec<PathBuf>,

    /// Sample format of the recorded files. Use float32 with inputs that
    /// deliver 32-bit float; with 24-bit inputs it only makes files larger
    /// [default: int24].
    #[arg(long, value_enum)]
    format: Option<recorder::SampleFormat>,

    /// One file with a separate track per channel, or a mono file for each
    /// channel [default: poly].
    #[arg(long, value_enum)]
    files: Option<recorder::TakeFiles>,

    /// Receive BLE timecode from the UltraSync BLUE.
    #[arg(long)]
    ble: bool,

    /// BLE device, part of its name or id; the first UltraSync if omitted. Implies --ble.
    #[arg(long)]
    ble_device: Option<String>,

    /// Where the timecode sits in a BLE packet [default: h=2,m=3,s=4,f=5,
    /// the UltraSync BLUE timecode state]: h=..,m=..,s=..,f=..[,bcd] or count,
    /// then [,lat=ms]. The frame rate is --fps. Implies --ble.
    #[arg(long, value_parser = parse_layout)]
    ble_layout: Option<String>,

    /// File that gets every event, with date and time
    /// [default: ~/.local/state/wildtrack/events.log].
    #[arg(long)]
    log: Option<PathBuf>,

    /// Serve the web GUI on this address and port; just `--web` means every
    /// network interface, port 8080. Use it on the recorder's own wifi only:
    /// it is plain HTTP.
    #[arg(long, value_name = "ADDR:PORT", num_args = 0..=1, default_missing_value = web::DEFAULT_ADDR)]
    web: Option<SocketAddr>,

    /// PIN the web GUI asks for, 4 to 12 digits; a new random one at every start if omitted.
    #[arg(long, value_name = "PIN", requires = "web", value_parser = web::parse_pin)]
    web_pin: Option<String>,

    /// Run without the terminal UI, as a system service: the recorder runs
    /// until SIGTERM or SIGINT and is steered from the web GUI. With --web it
    /// needs --web-pin, as there is no screen to show a random PIN on.
    #[arg(long)]
    headless: bool,

    /// Use the 3.5" SPI touch screen (scripts/pi-display.sh) as the
    /// recorder's own screen, next to the terminal UI or --headless.
    #[arg(long)]
    panel: bool,

    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// List audio inputs and DJI receivers.
    Devices,
    /// The touch screen's picture while the system starts, until the
    /// recorder takes over (started by scripts/pi-display.sh).
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    Splash,
    /// Capture from an audio input and report levels, rate and dropouts each second.
    Capture {
        /// Part of the input device name (see `wildtrack devices`); default input if omitted.
        #[arg(short, long)]
        device: Option<String>,
        /// Sample rate in Hz.
        #[arg(short, long, default_value_t = 48_000)]
        rate: u32,
        /// Channel count; the device default if omitted.
        #[arg(short, long)]
        channels: Option<u16>,
        /// Fixed buffer size in frames, e.g. 128; the backend default if omitted.
        #[arg(short, long)]
        buffer: Option<u32>,
        /// Stop after this many seconds (exit code 1 if anything was lost).
        #[arg(short, long)]
        seconds: Option<u64>,
        /// Decode LTC live from this one-based channel.
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..))]
        ltc: Option<u8>,
    },
    /// Explore BLE devices (for capturing the UltraSync BLUE protocol).
    Ble {
        #[command(subcommand)]
        action: BleCmd,
    },
    /// Put the DJI receiver in Stereo mode and show its status.
    Dji {
        /// Keep running: show changes and handle unplug/replug.
        #[arg(short, long)]
        watch: bool,
    },
    /// Decode LTC from a WAV file, e.g. a TC-1 recording made with arecord.
    Ltc {
        /// WAV file to read.
        file: PathBuf,
        /// One-based channel that carries the LTC.
        #[arg(short, long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..))]
        channel: u8,
        /// Print every decoded frame.
        #[arg(short, long)]
        frames: bool,
    },
}

#[derive(Subcommand)]
enum BleCmd {
    /// List nearby BLE devices with advertisement data.
    Scan {
        /// Scan duration in seconds.
        #[arg(short, long, default_value_t = 8)]
        seconds: u64,
    },
    /// Connect, list the GATT table, read everything, then hex-dump notifications.
    Dump {
        /// Part of the device name or id (see `wildtrack ble scan`).
        target: String,
        /// How long to record notifications, in seconds.
        #[arg(short, long, default_value_t = 30)]
        seconds: u64,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result: Result<bool, Box<dyn Error>> = match cli.command {
        Some(Cmd::Devices) => commands::devices().map(|()| true),
        Some(Cmd::Capture { device, rate, channels, buffer, seconds, ltc }) => {
            commands::capture(commands::CaptureArgs {
                config: CaptureConfig {
                    device,
                    sample_rate: rate,
                    channels,
                    buffer_frames: buffer,
                    ..Default::default()
                },
                seconds,
                ltc_channel: ltc,
            })
        }
        Some(Cmd::Dji { watch }) => commands::dji(watch),
        Some(Cmd::Ble { action: BleCmd::Scan { seconds } }) => ble_explore::scan(seconds).map(|()| true),
        Some(Cmd::Ble { action: BleCmd::Dump { target, seconds } }) => {
            ble_explore::dump(&target, seconds).map(|()| true)
        }
        Some(Cmd::Ltc { file, channel, frames }) => ltc_file::analyze(&file, channel)
            .map(|report| ltc_file::print(&report, &file, frames))
            .map_err(|e| format!("{}: {e}", file.display()).into()),
        #[cfg(target_os = "linux")]
        Some(Cmd::Splash) => panel::splash().map(|()| true).map_err(Into::into),
        None => record(cli),
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            // Not `eprintln!`: it panics when the terminal is gone.
            let _ = writeln!(std::io::stderr(), "wildtrack: {e}");
            ExitCode::from(2)
        }
    }
}

/// The recorder (or the demo) with its screen, and the web GUI when asked for.
fn record(cli: Cli) -> Result<bool, Box<dyn Error>> {
    if cli.headless && cli.web.is_some() && cli.web_pin.is_none() {
        return Err("--headless with --web needs --web-pin: there is no screen to show a random PIN on".into());
    }
    let signals = tui::Signals::install()?;
    let demo = cli.demo;
    let headless = cli.headless;
    let with_panel = cli.panel;
    let mut cli = cli;
    let web_pin = match (cli.web, cli.web_pin.take()) {
        (Some(addr), Some(pin)) => Some((addr, pin)),
        (Some(addr), None) => Some((addr, web::random_pin()?)),
        (None, _) => None,
    };
    // Either way the recorder runs on its own thread; the screens only watch it.
    let mut engine = match demo {
        true => engine::Engine::spawn(demo::Demo::new, demo::Demo::new().snapshot().clone(), None)?,
        false => live_engine(cli)?,
    };
    // The web GUI is a help, not a condition: without it the recorder still runs.
    let mut footer = None;
    let shown_pin = web_pin.as_ref().map(|(_, pin)| pin.clone());
    let _web = web_pin.and_then(|(addr, pin)| match web::Web::start(addr, pin.clone(), engine.remote()) {
        Ok(web) => {
            let at = web.addr();
            let place = match at.ip().is_unspecified() {
                true => format!("port {}, every network interface", at.port()),
                false => format!("http://{at}"),
            };
            let pin_at = match headless {
                true => "PIN as given with --web-pin",
                false => "PIN: bottom right of this screen",
            };
            engine.remote().note(Level::Info, format!("Web GUI on {place} ({pin_at})"));
            // The PIN is shown, never logged.
            footer = Some(format!("web :{} PIN {pin}", at.port()));
            Some(web)
        }
        Err(e) => {
            engine.remote().note(Level::Warn, format!("No web GUI ({addr}: {e})"));
            footer = Some("web off".to_string());
            None
        }
    });
    // Neither is the touch screen.
    let web_at = _web.as_ref().zip(shown_pin).map(|(web, pin)| panel::WebAt { addr: web.addr(), pin });
    let _panel = with_panel.then(|| panel::Panel::start(engine.remote(), web_at)).and_then(|started| match started {
        Ok(panel) => Some(panel),
        Err(e) => {
            engine.remote().note(Level::Warn, format!("No touch screen ({e})"));
            None
        }
    });
    if headless {
        // Stderr goes to the service's journal; the PIN stays out of it.
        let web = footer.as_deref().map_or("no web GUI", |f| f.split(" PIN").next().unwrap_or(f));
        let _ = writeln!(std::io::stderr(), "wildtrack: running headless ({web}); stop with SIGTERM");
        while !signals.quit.load(std::sync::atomic::Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(200));
        }
        return Ok(true);
    }
    match tui::run(&mut engine, &signals, footer.as_deref()) {
        Ok(tui::Exit::Quit) => Ok(true),
        // The screen is gone (SSH closed, terminal error); a take is not.
        Ok(tui::Exit::TerminalLost) if demo => Ok(true),
        Ok(tui::Exit::TerminalLost) => {
            finish_without_screen(&mut engine, &signals);
            Ok(true)
        }
        Err(e) => {
            if !demo {
                finish_without_screen(&mut engine, &signals);
            }
            Err(e.into())
        }
    }
    // Dropping the engine here ends a running take and finishes its files.
}

fn live_engine(cli: Cli) -> Result<engine::Engine, Box<dyn Error>> {
    // The event log is a help, not a condition: without it the recorder still runs.
    let mut notes = Vec::new();
    let log = match cli.log.clone().or_else(eventlog::default_path) {
        Some(path) => match eventlog::EventLog::open(&path) {
            Ok(log) => {
                notes.push((Level::Info, format!("Events are also written to {}", path.display())));
                Some(log)
            }
            Err(e) => {
                notes.push((Level::Warn, format!("No event log ({}: {e})", path.display())));
                None
            }
        },
        None => None,
    };
    // A broken settings file stops the start: guessing could record to the wrong place.
    let save_to = cli.config.clone().or_else(settings::default_path);
    let mut s = match &save_to {
        Some(path) => {
            let s = settings::Settings::load(path)?;
            if path.exists() {
                notes.push((Level::Info, format!("Settings from {}", path.display())));
            }
            s
        }
        None => settings::Settings::default(),
    };
    apply_cli(&mut s, cli);
    s.check()?;
    let config = live::LiveConfig { settings: s, save_to, notes };
    Ok(engine::Engine::spawn(move || live::Live::new(config), live::starting_snapshot(), log)?)
}

/// Options given on the command line go before the settings file.
fn apply_cli(s: &mut settings::Settings, cli: Cli) {
    if let Some(fps) = cli.fps {
        s.fps = fps;
    }
    if cli.audio_device.is_some() {
        s.audio_device = cli.audio_device;
    }
    if cli.ltc_device.is_some() {
        s.ltc_device = cli.ltc_device;
    }
    if cli.ltc_channel.is_some() {
        s.ltc_channel = cli.ltc_channel;
    }
    if cli.buffer.is_some() {
        s.buffer = cli.buffer;
    }
    if !cli.rec_dirs.is_empty() {
        s.rec_dirs = cli.rec_dirs;
    }
    if let Some(f) = cli.format {
        s.format = f;
    }
    if let Some(f) = cli.files {
        s.files = f;
    }
    if cli.ble || cli.ble_device.is_some() || cli.ble_layout.is_some() {
        s.ble = true;
    }
    if cli.ble_device.is_some() {
        s.ble_device = cli.ble_device;
    }
    if cli.ble_layout.is_some() {
        s.ble_layout = cli.ble_layout;
    }
}

fn parse_fps(text: &str) -> Result<String, String> {
    settings::ProjectRate::parse(text).map(|r| r.key())
}

fn parse_layout(text: &str) -> Result<String, String> {
    ble_tc::Layout::parse(text).map(|_| text.to_string())
}

/// Keeps a running take going after the screen was lost, until the take
/// ends by itself or the program is told to stop (`pkill wildtrack`).
fn finish_without_screen(engine: &mut engine::Engine, signals: &tui::Signals) {
    let _ = engine.command(Command::TerminalLost);
    loop {
        let snap = engine.snapshot();
        let busy = snap.recording.is_some() || snap.rec_waiting;
        if !busy || snap.stalled || signals.quit.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

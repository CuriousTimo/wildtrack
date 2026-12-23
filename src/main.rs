mod ble_explore;
mod ble_tc;
mod capture;
mod commands;
mod demo;
mod dji;
mod engine;
mod eventlog;
mod live;
mod ltc;
mod ltc_file;
mod meters;
mod recorder;
mod state;
mod storage;
mod timecode;
mod tui;
mod web;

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
    #[arg(long, conflicts_with_all = ["audio_device", "ltc_device", "ltc_channel", "buffer", "ble", "ble_device", "ble_layout", "log"])]
    demo: bool,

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
    /// card is mounted there the destination shows `not mounted`.
    #[arg(long = "rec-dir", default_value = "/media/sd")]
    rec_dirs: Vec<PathBuf>,

    /// Sample format of the recorded files. Use float32 with inputs that
    /// deliver 32-bit float; with 24-bit inputs it only makes files larger.
    #[arg(long, value_enum, default_value_t)]
    format: recorder::SampleFormat,

    /// Receive BLE timecode from the UltraSync BLUE.
    #[arg(long)]
    ble: bool,

    /// BLE device, part of its name or id; the first UltraSync if omitted. Implies --ble.
    #[arg(long)]
    ble_device: Option<String>,

    /// Where the timecode sits in a BLE packet [default: h=2,m=3,s=4,f=5,
    /// the UltraSync BLUE timecode state]: h=..,m=..,s=..,f=..[,bcd] or count,
    /// then [,fps=25][,df][,lat=ms]. Implies --ble.
    #[arg(long, value_parser = ble_tc::Layout::parse)]
    ble_layout: Option<ble_tc::Layout>,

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

    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// List audio inputs and DJI receivers.
    Devices,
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
    let signals = tui::Signals::install()?;
    let demo = cli.demo;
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
    let _web = web_pin.and_then(|(addr, pin)| match web::Web::start(addr, pin.clone(), engine.remote()) {
        Ok(web) => {
            let at = web.addr();
            let place = match at.ip().is_unspecified() {
                true => format!("port {}, every network interface", at.port()),
                false => format!("http://{at}"),
            };
            engine.remote().note(Level::Info, format!("Web GUI on {place} (PIN: bottom right of this screen)"));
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

fn live_engine(cli: Cli) -> std::io::Result<engine::Engine> {
    // The event log is a help, not a condition: without it the recorder still runs.
    let mut notes = Vec::new();
    let log = match cli.log.or_else(eventlog::default_path) {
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
    let ltc_channel = cli.ltc_channel.or(cli.ltc_device.as_ref().map(|_| 1));
    let config = live::LiveConfig {
        audio: CaptureConfig { device: cli.audio_device, buffer_frames: cli.buffer, ..Default::default() },
        ltc_device: cli.ltc_device,
        ltc_channel,
        rec_dirs: cli.rec_dirs,
        format: cli.format,
        ble: (cli.ble || cli.ble_device.is_some() || cli.ble_layout.is_some()).then_some(ble_tc::BleConfig {
            target: cli.ble_device,
            layout: Some(cli.ble_layout.unwrap_or_else(ble_tc::Layout::ultrasync)),
        }),
        notes,
    };
    engine::Engine::spawn(move || live::Live::new(config), live::starting_snapshot(), log)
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

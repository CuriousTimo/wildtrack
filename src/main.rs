mod ble_explore;
mod ble_tc;
mod capture;
mod commands;
mod demo;
mod dji;
mod engine;
mod live;
mod ltc;
mod ltc_file;
mod meters;
mod recorder;
mod state;
mod storage;
mod timecode;
mod tui;

use std::error::Error;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::capture::CaptureConfig;

/// Wildtrack: multi-channel field recorder with LTC and BLE timecode.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Run the terminal UI with simulated devices (no hardware needed).
    #[arg(long)]
    demo: bool,

    /// Main audio input, part of its name (the DJI receiver); default input if omitted.
    #[arg(long)]
    audio_device: Option<String>,

    /// Separate input carrying LTC (e.g. the RK809 mic in), part of its name.
    #[arg(long)]
    ltc_device: Option<String>,

    /// One-based LTC channel (of --ltc-device, or of the main input without it).
    #[arg(long)]
    ltc_channel: Option<u8>,

    /// Fixed audio buffer size in frames (e.g. 128).
    #[arg(long)]
    buffer: Option<u32>,

    /// Where takes are recorded (a dated folder is created inside).
    /// Repeat to record every take to several drives at once.
    #[arg(long = "rec-dir", default_value = "/recordings")]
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

    /// Where the timecode sits in a BLE notification (unknown until captured):
    /// h=0,m=1,s=2,f=3[,bcd][,fps=25][,df][,lat=ms]. Implies --ble.
    #[arg(long, value_parser = ble_tc::Layout::parse)]
    ble_layout: Option<ble_tc::Layout>,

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
        #[arg(long)]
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
        #[arg(short, long, default_value_t = 1)]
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
        None if cli.demo => tui::run(&mut demo::Demo::new()).map(|()| true).map_err(Into::into),
        None => {
            let ltc_channel = cli.ltc_channel.or(cli.ltc_device.as_ref().map(|_| 1));
            let config = live::LiveConfig {
                audio: CaptureConfig { device: cli.audio_device, buffer_frames: cli.buffer, ..Default::default() },
                ltc_device: cli.ltc_device,
                ltc_channel,
                rec_dirs: cli.rec_dirs,
                format: cli.format,
                ble: (cli.ble || cli.ble_device.is_some() || cli.ble_layout.is_some())
                    .then_some(ble_tc::BleConfig { target: cli.ble_device, layout: cli.ble_layout }),
            };
            // The recorder runs on its own thread; the UI only watches it.
            engine::Engine::spawn(move || live::Live::new(config), live::starting_snapshot())
                .and_then(|mut engine| tui::run(&mut engine))
                .map(|()| true)
                .map_err(Into::into)
        }
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("wildtrack: {e}");
            ExitCode::from(2)
        }
    }
}

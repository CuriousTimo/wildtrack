mod capture;
mod commands;
mod demo;
mod dji;
mod ltc;
mod ltc_file;
mod state;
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
        Some(Cmd::Ltc { file, channel, frames }) => ltc_file::analyze(&file, channel)
            .map(|report| ltc_file::print(&report, &file, frames))
            .map_err(|e| format!("{}: {e}", file.display()).into()),
        None if cli.demo => tui::run(&mut demo::Demo::new()).map(|()| true).map_err(Into::into),
        None => {
            eprintln!("Try `wildtrack --demo`, or `wildtrack help` for the hardware test commands.");
            return ExitCode::from(2);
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

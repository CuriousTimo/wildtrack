mod demo;
mod ltc;
mod ltc_file;
mod state;
mod timecode;
mod tui;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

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
    match cli.command {
        Some(Cmd::Ltc { file, channel, frames }) => match ltc_file::analyze(&file, channel) {
            Ok(report) if ltc_file::print(&report, &file, frames) => ExitCode::SUCCESS,
            Ok(_) => ExitCode::from(1),
            Err(e) => {
                eprintln!("wildtrack: {}: {e}", file.display());
                ExitCode::from(2)
            }
        },
        None if cli.demo => match tui::run(&mut demo::Demo::new()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("wildtrack: {e}");
                ExitCode::FAILURE
            }
        },
        None => {
            eprintln!(
                "No hardware backends yet. Try `wildtrack --demo` or `wildtrack ltc <file.wav>`."
            );
            ExitCode::from(2)
        }
    }
}

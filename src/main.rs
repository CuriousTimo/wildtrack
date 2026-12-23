mod demo;
#[allow(dead_code)] // wired to live capture in D6
mod ltc;
mod state;
mod timecode;
mod tui;

use std::process::ExitCode;

use clap::Parser;

/// Wildtrack: multi-channel field recorder with LTC and BLE timecode.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Run the terminal UI with simulated devices (no hardware needed).
    #[arg(long)]
    demo: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if !cli.demo {
        eprintln!("No hardware backends yet. Run `wildtrack --demo` for the UI with simulated devices.");
        return ExitCode::from(2);
    }
    match tui::run(&mut demo::Demo::new()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("wildtrack: {e}");
            ExitCode::FAILURE
        }
    }
}

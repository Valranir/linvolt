//! CLI frontend for `linvolt-core`.

use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "linvolt-cli",
    version,
    about = "Hardware-safe Intel CPU tuning CLI"
)]
struct Cli {}

fn main() {
    let _cli = Cli::parse();
    println!("linvolt {}", linvolt_core::crate_version());
}

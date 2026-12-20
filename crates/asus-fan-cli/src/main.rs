mod cli;
mod client;
mod commands;
mod finder;
mod safety;
mod service_mgr;
mod verify_signature;

use crate::cli::{Cli, legacy_flag_order};
use crate::safety::MIN_SAFE_PERCENT;
use clap::{CommandFactory, FromArgMatches};

fn main() {
    let matches = Cli::command().get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());

    if cli.command.is_some() && cli.has_legacy_flags() {
        eprintln!("error: cannot mix subcommands with legacy flags");
        std::process::exit(2);
    }

    if let Err(err) = cli.check_fan_speed_safety(MIN_SAFE_PERCENT) {
        eprintln!("error: {err}");
        std::process::exit(2);
    }

    let result = match cli.command {
        Some(cmd) => commands::run_subcommand(cmd, &cli.pipe, cli.json),
        None if cli.has_legacy_flags() => {
            let order = legacy_flag_order(&matches);
            commands::run_legacy(&cli, &order)
        }
        None => {
            let _ = Cli::command().print_help();
            println!();
            std::process::exit(1);
        }
    };

    if let Err(err) = result {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

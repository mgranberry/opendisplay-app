//! OpenDisplay upload CLI (`od`) modeled on `py-opendisplay` `scan`, `info`, and `upload`.
//!
//! Thin entry point delegating CLI parsing, transport wiring, and subcommands to
//! cohesive modules under `src/bin/od/`.

#[path = "od/cli.rs"]
mod cli;
#[path = "od/config.rs"]
mod config;
#[path = "od/info.rs"]
mod info;
#[path = "od/interrupt.rs"]
mod interrupt;
#[path = "od/lan_target.rs"]
mod lan_target;
#[path = "od/ota.rs"]
mod ota;
#[path = "od/render_only.rs"]
mod render_only;
#[path = "od/scan.rs"]
mod scan;
#[path = "od/transport.rs"]
mod transport;
#[path = "od/upload.rs"]
mod upload;

use std::env;
use std::process::ExitCode;

pub(crate) use cli::{
    emit_report, parse_cli_transport, resolve_encryption_key, CliTransportChoice, UploadArgs,
    EXIT_CANCELLED, EXIT_OK, EXIT_RUNTIME, EXIT_UNSUPPORTED, EXIT_USAGE,
};
pub(crate) use transport::{
    block_on_single, build_cli_authenticator_for_keys, configured_cli_protection_overhead_for_keys,
    effective_cli_payload, open_cli_vault, select2, Select2,
};
#[cfg(feature = "ble-btleplug")]
pub(crate) use transport::{
    build_cli_authenticator, configured_cli_protection_overhead, BleDisconnectGuard,
};
pub(crate) use upload::{is_pattern_spec, render_image_file, synthesize_pattern};

fn main() -> ExitCode {
    interrupt::install_signal_handlers();
    let args: Vec<String> = env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("scan") => scan::run(&args[1..]),
        Some("info") => info::run(&args[1..]),
        Some("upload") => upload::run(&args[1..]),
        Some("config") => config::run(&args[1..]),
        Some("ota") => ota::run(&args[1..]),
        Some("--help") | Some("-h") | None => {
            cli::print_usage();
            EXIT_USAGE
        }
        Some(other) => {
            eprintln!("error: unknown subcommand '{other}'");
            EXIT_USAGE
        }
    };
    ExitCode::from(code)
}

#[cfg(test)]
#[path = "od/od165_budget_tests.rs"]
mod od165_budget_tests;

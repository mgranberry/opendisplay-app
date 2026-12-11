use std::process::ExitCode;

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("help") | None => {
            println!("Usage: cargo xtask <command>\n\nCommands:\n  help  Show this help\n\nsync-spec is planned in OD-03 and OD-04.");
            ExitCode::SUCCESS
        }
        Some(command) => {
            eprintln!("Unknown or unimplemented command: {command}");
            ExitCode::FAILURE
        }
    }
}

mod cli;
mod commands;
mod domain;
mod error;
mod external;
mod git;
mod materialize;
mod object_copy;
mod operation_state;
mod output;
mod symlinks;
mod worktree;

use std::process;

use clap::Parser;

fn main() -> process::ExitCode {
    #[cfg(windows)]
    if let Some(result) = materialize::run_cache_helper_if_requested() {
        match result {
            Ok(code) => process::exit(code),
            Err(error) => {
                eprintln!("error: {error}");
                return error.code.into();
            }
        }
    }
    let cli = cli::Cli::try_parse().unwrap_or_else(|error| {
        if error.use_stderr() && requests_json_errors() {
            let response = serde_json::json!({
                "ok": false, "reason": "invalid_arguments",
                "message": error.to_string(), "exit_code": error.exit_code()
            });
            output::print_json(&response).unwrap_or_else(|e| eprintln!("error: {e}"));
        }
        error.exit()
    });

    git::configure(cli.non_interactive, cli.remote_timeout_ms);
    let json = match &cli.command {
        cli::Command::Capabilities { json }
        | cli::Command::List { json, .. }
        | cli::Command::Add { json, .. }
        | cli::Command::Go { json, .. }
        | cli::Command::Remove { json, .. }
        | cli::Command::Merge { json, .. }
        | cli::Command::Materialize { json, .. }
        | cli::Command::Prune { json, .. }
        | cli::Command::Setup { json, .. }
        | cli::Command::Doctor { json, .. } => *json,
        // Exec owns native child streams/status, including resolution failures.
        _ => false,
    };
    match commands::run(cli) {
        Ok(commands::RunOutcome::Success) => process::ExitCode::SUCCESS,
        Ok(commands::RunOutcome::Exit(code)) => process::exit(code),
        Err(e) => {
            if json && !output::json_response_written() {
                let response = serde_json::json!({
                    "ok": false, "reason": e.reason, "message": e.message, "exit_code": e.code as u8,
                });
                output::print_json(&response).unwrap_or_else(|error| eprintln!("error: {error}"));
            }
            eprintln!("error: {e}");
            e.code.into()
        }
    }
}

fn requests_json_errors() -> bool {
    let mut args = std::env::args_os().skip(1).take_while(|arg| arg != "--");
    while let Some(arg) = args.next() {
        if arg == "--remote-timeout-ms" {
            args.next();
            continue;
        }
        if !arg.to_string_lossy().starts_with('-') {
            return arg != "exec" && args.any(|arg| arg == "--json");
        }
    }
    false
}

mod claude;
mod cli;
mod config;
mod error;
mod git;
mod jobs;
mod mcp;
mod process;
mod relay;
mod service;
mod sessions;
mod state;
mod worker;

use std::process::ExitCode;

fn main() -> ExitCode {
    match cli::run() {
        Ok(value) => {
            if let Some(value) = value {
                println!("{value:#}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{:#}", e.to_json());
            ExitCode::FAILURE
        }
    }
}

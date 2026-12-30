mod camera_cli;

use clap::Parser;
use std::process::ExitCode;

#[derive(Parser)]
struct CameraArguments {
    #[command(subcommand)]
    command: camera_cli::CameraCommand,
}

fn main() -> ExitCode {
    camera_cli::execute(async {
        CameraArguments::parse().command.run().await?;
        Ok(ExitCode::SUCCESS)
    })
}

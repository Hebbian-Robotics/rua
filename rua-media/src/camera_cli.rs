use livekit_camera_publisher::capture;
use rua_media::error::PublisherError;
use std::{ffi::OsString, process::ExitCode};

#[derive(clap::Subcommand)]
pub enum CameraCommand {
    #[command(
        about = "List local video capture devices.",
        override_usage = "rua camera devices"
    )]
    CameraDevices,
    #[command(disable_help_flag = true)]
    Livekit {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<OsString>,
    },
}

impl CameraCommand {
    pub async fn run(self) -> Result<(), PublisherError> {
        match self {
            Self::CameraDevices => list_camera_devices()?,
            Self::Livekit { arguments } => {
                let publisher_arguments =
                    std::iter::once(OsString::from("rua camera livekit")).chain(arguments);
                livekit_camera_publisher::cli::run_process_from(publisher_arguments).await?;
            }
        }
        Ok(())
    }
}

pub fn execute(run: impl Future<Output = Result<ExitCode, PublisherError>>) -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,rua_media=info")),
        )
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
    // WHY: LiveKit signaling needs an explicit default when both TLS providers are enabled.
    if rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .is_err()
    {
        tracing::error!("A rustls crypto provider is already installed");
        return ExitCode::FAILURE;
    }
    let result = if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "__capture")
    {
        capture::run_capture_process()
            .map(|()| ExitCode::SUCCESS)
            .map_err(PublisherError::from)
    } else {
        run_with_runtime(run)
    };
    match result {
        Ok(exit_code) => exit_code,
        Err(error) => {
            eprintln!("{}: {error}", env!("CARGO_BIN_NAME"));
            ExitCode::FAILURE
        }
    }
}

fn run_with_runtime(
    run: impl Future<Output = Result<ExitCode, PublisherError>>,
) -> Result<ExitCode, PublisherError> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run)
}

fn list_camera_devices() -> Result<(), PublisherError> {
    cameras::initialize()?;
    let devices: Vec<_> = cameras::list_cameras()?
        .into_iter()
        .map(|camera| {
            serde_json::json!({
                "name": camera.human_name(),
                "device": camera.index().as_string(),
            })
        })
        .collect();
    println!("{}", serde_json::Value::Array(devices));
    Ok(())
}

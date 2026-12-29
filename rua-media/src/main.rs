mod camera_lifecycle;
mod camera_worker;
mod config;
mod snapshots;

use rua_media::error;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "hebbian-rua-media")]
struct MediaArguments {
    #[command(subcommand)]
    command: MediaCommand,
}

#[derive(Subcommand)]
enum MediaCommand {
    /// List local video capture devices.
    CameraDevices,
    #[command(disable_help_flag = true)]
    Livekit {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<OsString>,
    },
    #[command(hide = true)]
    ProbeLivekit,
    Record(rua_media::recorder::Arguments),
    Serve(config::ServeArguments),
}

use config::ServeArguments;
use error::PublisherError;
use hebbian_contracts::{
    RECORDER_CONTROLLER_INTERRUPTED_EXIT_CODE, RECORDER_LOW_DISK_SPACE_EXIT_CODE, RecordingWarning,
};
use livekit_camera_publisher::capture;
use server_access::Credentials;
use std::{ffi::OsString, io, process::ExitCode, sync::Arc};
use tokio_util::sync::CancellationToken;

async fn serve(arguments: ServeArguments) -> Result<(), PublisherError> {
    // WHY: Capture subprocesses handle native permissions so HTTP can start while
    // macOS is still waiting for camera access.
    let cameras = arguments.cameras()?;
    let publish_rooms = arguments.publish_rooms()?;
    let mut termination =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let listener = tokio::net::TcpListener::bind(arguments.address).await?;
    let stopped = CancellationToken::new();
    let mut publishing_tasks = tokio::task::JoinSet::new();
    let room = match &arguments.room {
        Some(room) if !cameras.is_empty() => Some(Arc::new(camera_worker::RoomPublication {
            room: room.clone(),
            credentials: Credentials::from_environment()?,
        })),
        _ => None,
    };
    if room.is_some() {
        let telemetry_stopped = stopped.clone();
        publishing_tasks.spawn(async move {
            if let Err(error) =
                rua_media::follow_server(&arguments.telemetry, telemetry_stopped).await
            {
                tracing::warn!(%error, "Server telemetry stopped");
            }
        });
    }
    let snapshots = snapshots::Snapshots::start(
        cameras
            .iter()
            .map(|camera| hebbian_contracts::CameraName::try_from(camera.name()))
            .collect::<Result<_, _>>()?,
        arguments.camera_socket,
    );
    publishing_tasks.spawn(
        snapshots.clone().follow_rooms(
            arguments
                .room
                .into_iter()
                .chain(arguments.subscribe_rooms)
                .collect(),
            arguments.subscription_file,
            stopped.child_token(),
        ),
    );
    for camera in cameras {
        let publication =
            if let (Some(default), Some(camera_room)) = (&room, publish_rooms.get(camera.name())) {
                Some(Arc::new(camera_worker::RoomPublication {
                    room: camera_room.clone(),
                    credentials: default.credentials.clone(),
                }))
            } else {
                room.clone()
            };
        publishing_tasks.spawn(camera_worker::supervise(
            camera,
            publication,
            snapshots.clone(),
            stopped.clone(),
        ));
    }
    let shutdown = stopped.clone();
    let result = axum::serve(listener, snapshots.router())
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                _ = termination.recv() => {},
                () = rua_media::parent_process::wait_for_server_exit(arguments.server_pid) => {},
            }
            shutdown.cancel();
        })
        .await;
    stopped.cancel();
    while let Some(result) = publishing_tasks.join_next().await {
        if let Err(error) = result {
            tracing::error!(%error, "Camera publishing task failed");
        }
    }
    result?;
    Ok(())
}

fn main() -> ExitCode {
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
        run_with_runtime()
    };
    match result {
        Ok(exit_code) => exit_code,
        Err(error) => {
            eprintln!("hebbian-rua-media: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run_with_runtime() -> Result<ExitCode, PublisherError> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> Result<ExitCode, PublisherError> {
    match MediaArguments::parse().command {
        MediaCommand::CameraDevices => list_camera_devices()?,
        MediaCommand::Livekit { arguments } => {
            let publisher_arguments =
                std::iter::once(OsString::from("rua camera livekit")).chain(arguments);
            livekit_camera_publisher::cli::run_process_from(publisher_arguments).await?;
        }
        MediaCommand::ProbeLivekit => probe_livekit().await?,
        MediaCommand::Serve(arguments) => serve(arguments).await?,
        MediaCommand::Record(arguments) => match rua_media::recorder::record(arguments).await? {
            None => {}
            Some(RecordingWarning::ControllerInterrupted) => {
                tracing::warn!("Recording finalized with a gap in control group telemetry");
                return Ok(ExitCode::from(RECORDER_CONTROLLER_INTERRUPTED_EXIT_CODE));
            }
            Some(RecordingWarning::LowDiskSpace) => {
                tracing::warn!("Recording finalized early because the disk is nearly full");
                return Ok(ExitCode::from(RECORDER_LOW_DISK_SPACE_EXIT_CODE));
            }
        },
    }
    Ok(ExitCode::SUCCESS)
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

async fn probe_livekit() -> Result<(), PublisherError> {
    // INVARIANT: Read short-lived room tokens from stdin to keep them out of process arguments.
    let access: hebbian_contracts::RoomAccess = serde_json::from_reader(io::stdin().lock())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid room access input"))?;
    let mut probes = tokio::task::JoinSet::new();
    probes.spawn(room_has_video(access.server_url, access.token));
    for camera in access.shared_cameras {
        probes.spawn(room_has_video(camera.server_url, camera.token));
    }
    let mut joined = false;
    let mut first_error = None;
    while let Some(result) = probes.join_next().await {
        match result
            .map_err(io::Error::other)
            .and_then(|result| result.map_err(io::Error::other))
        {
            Ok(true) => {
                println!("true");
                return Ok(());
            }
            Ok(false) => joined = true,
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    if !joined && let Some(error) = first_error {
        return Err(error.into());
    }
    println!("false");
    Ok(())
}

async fn room_has_video(server_url: String, token: String) -> Result<bool, livekit::RoomError> {
    use livekit::{Room, RoomOptions, track::TrackKind};
    let mut options = RoomOptions::default();
    options.auto_subscribe = false;
    let (room, _events) = Room::connect(&server_url, &token, options).await?;
    let has_video = room.remote_participants().values().any(|participant| {
        participant
            .track_publications()
            .values()
            .any(|publication| publication.kind() == TrackKind::Video && !publication.is_muted())
    });
    room.close().await?;
    Ok(has_video)
}

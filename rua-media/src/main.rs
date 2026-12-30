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
    #[command(flatten)]
    Camera(camera_cli::CameraCommand),
    #[command(hide = true)]
    ProbeLivekit,
    Record(rua_media::recorder::Arguments),
    Serve(config::ServeArguments),
}

use config::ServeArguments;
use error::PublisherError;
use hebbian_contracts::{
    RECORDER_CONTROLLER_INTERRUPTED_EXIT_CODE, RECORDER_LOW_DISK_SPACE_AT_STARTUP_EXIT_CODE,
    RECORDER_LOW_DISK_SPACE_EXIT_CODE, RecordingWarning,
};
mod camera_cli;
use server_access::Credentials;
use std::{io, process::ExitCode, sync::Arc};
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
    camera_cli::execute(run())
}

async fn run() -> Result<ExitCode, PublisherError> {
    match MediaArguments::parse().command {
        MediaCommand::Camera(command) => command.run().await?,
        MediaCommand::ProbeLivekit => probe_livekit().await?,
        MediaCommand::Serve(arguments) => serve(arguments).await?,
        MediaCommand::Record(arguments) => match rua_media::recorder::record(arguments).await {
            Err(error @ rua_media::recorder::RecorderError::LowDiskSpaceAtStartup { .. }) => {
                tracing::error!(%error, "Recording not started");
                return Ok(ExitCode::from(RECORDER_LOW_DISK_SPACE_AT_STARTUP_EXIT_CODE));
            }
            Err(error) => return Err(error.into()),
            Ok(None) => {}
            Ok(Some(RecordingWarning::ControllerInterrupted)) => {
                tracing::warn!("Recording finalized with a gap in control group telemetry");
                return Ok(ExitCode::from(RECORDER_CONTROLLER_INTERRUPTED_EXIT_CODE));
            }
            Ok(Some(RecordingWarning::LowDiskSpace)) => {
                tracing::warn!("Recording finalized early because the disk is nearly full");
                return Ok(ExitCode::from(RECORDER_LOW_DISK_SPACE_EXIT_CODE));
            }
        },
    }
    Ok(ExitCode::SUCCESS)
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

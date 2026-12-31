mod archive;
mod error;
mod server_telemetry;
#[cfg(test)]
mod tests;
mod video_output;

use archive::RecordingArchive;
use clap::Parser;
pub use error::RecorderError;
use hebbian_contracts::{CONTROLLER_INTERRUPTION_MARKER, RecordingWarning, unix_nanoseconds};
use livekit_camera_recorder::{VideoOutput, record_room};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const ARCHIVE_FLUSH_INTERVAL: Duration = Duration::from_secs(1);
const DISK_SPACE_CHECK_INTERVAL: Duration = Duration::from_secs(5);
const DEFAULT_MINIMUM_FREE_DISK_BYTES: u64 = 1 << 30;

#[derive(clap::Args)]
pub struct TelemetryArguments {
    #[arg(long, default_value = "http://127.0.0.1:8792")]
    server_url: String,
    /// Provisioned controller membership, including inactive control groups.
    #[arg(long = "expected-control-group")]
    expected_control_groups: Vec<String>,
}

/// Follow server telemetry independently of `LiveKit` publishing.
/// # Errors
/// Returns local telemetry errors; connection loss is retried with resume.
pub async fn follow_server(
    telemetry: &TelemetryArguments,
    stopped: CancellationToken,
) -> Result<(), RecorderError> {
    server_telemetry::subscribe(telemetry, None, stopped).await
}

#[derive(Parser)]
#[command(about = "Record cameras and server telemetry to one MCAP")]
pub struct Arguments {
    #[arg(long)]
    room: String,
    #[arg(long = "camera-room")]
    camera_rooms: Vec<String>,
    /// Current shared rooms allowed for this recording. Rooms can only be removed.
    #[arg(long)]
    camera_rooms_file: Option<PathBuf>,
    #[arg(long)]
    directory: PathBuf,
    #[command(flatten)]
    telemetry: TelemetryArguments,
    /// The launching server. If it exits, the recorder finalizes the file as incomplete.
    #[arg(long)]
    pub(crate) server_pid: Option<u32>,
    /// Notify the supervising server on stdout once the archive has its initial snapshot.
    #[arg(long)]
    notify_ready: bool,
    /// Finalize the recording early when free space on its disk falls below this
    /// many bytes, so the MCAP index can still be written. 0 turns the check off.
    #[arg(long, default_value_t = DEFAULT_MINIMUM_FREE_DISK_BYTES)]
    minimum_free_disk_bytes: u64,
}

/// Record until Ctrl-C or SIGTERM, then finish the encoders and MCAP index.
///
/// # Errors
/// Returns credential, room, file, encoding, or MCAP errors. A single camera's
/// failure is logged to `/server/recording_errors` without stopping the others.
pub async fn record(arguments: Arguments) -> Result<Option<RecordingWarning>, RecorderError> {
    ensure_disk_space_to_start(
        &arguments.directory,
        arguments.minimum_free_disk_bytes,
        available_disk_space,
    )?;
    let archive = RecordingArchive::create(&arguments.directory, arguments.notify_ready)?;
    let interruption_marker = arguments.directory.join(CONTROLLER_INTERRUPTION_MARKER);
    archive.metadata(&arguments.room)?;
    let stopped = CancellationToken::new();
    let mut interruption =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut termination =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let signal_stopped = stopped.clone();
    let signal_task = tokio::spawn(async move {
        tokio::select! { _ = interruption.recv() => {}, _ = termination.recv() => {} }
        signal_stopped.cancel();
    });
    let server_exit_detected = Arc::new(AtomicBool::new(false));
    let server_exit_watcher = arguments.server_pid.map(|server_pid| {
        let server_exit_detected = server_exit_detected.clone();
        let stopped = stopped.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = stopped.cancelled() => {}
                () = crate::parent_process::wait_for_server_exit(Some(server_pid)) => {
                    tracing::warn!(server_pid, "Supervising server is gone; finalizing recording");
                    server_exit_detected.store(true, Ordering::SeqCst);
                    stopped.cancel();
                }
            }
        })
    });
    // WHY: The first telemetry snapshot confirms startup. Probing the video
    // encoder can take longer than the server's readiness deadline.
    let state_archive = archive.clone();
    let state_stopped = stopped.clone();
    let state_task = tokio::spawn(async move {
        let result = server_telemetry::subscribe(
            &arguments.telemetry,
            Some(&state_archive),
            state_stopped.clone(),
        )
        .await;
        state_stopped.cancel();
        result
    });
    let (low_disk_space, disk_task) = watch_disk_space(
        &arguments.directory,
        arguments.minimum_free_disk_bytes,
        &stopped,
    );
    let flush_archive = archive.clone();
    let flush_stopped = stopped.clone();
    let flush_task = tokio::spawn(flush_periodically(
        flush_archive,
        flush_stopped,
        ARCHIVE_FLUSH_INTERVAL,
        || {},
    ));
    let result = record_camera_rooms(
        arguments.room,
        arguments.camera_rooms,
        arguments.camera_rooms_file.as_deref(),
        &archive,
        &stopped,
    )
    .await;
    stopped.cancel();
    let state_result = state_task.await;
    let flush_result = flush_task
        .await
        .map_err(RecorderError::from)
        .and_then(|result| result);
    signal_task.abort();
    if let Some(disk_task) = disk_task {
        disk_task.abort();
    }
    if let Some(server_exit_watcher) = server_exit_watcher {
        server_exit_watcher.abort();
    }
    let server_exited = server_exit_detected.load(Ordering::SeqCst);
    let state_result = state_result
        .map_err(RecorderError::from)
        .and_then(|state| state)
        .and_then(|()| archive.check_startup());
    let interruption_marker_exists = interruption_marker.try_exists()?;
    let controller_interrupted = archive.controller_interrupted()? || interruption_marker_exists;
    finalize_recording(
        &archive,
        interruption_marker_exists,
        server_exited,
        low_disk_space
            .load(Ordering::SeqCst)
            .then_some(arguments.minimum_free_disk_bytes),
        result,
        state_result,
        flush_result,
        controller_interrupted,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "Each input is one separately collected outcome of the recording."
)]
fn finalize_recording(
    archive: &RecordingArchive,
    interruption_marker_exists: bool,
    server_exited: bool,
    low_disk_minimum_bytes: Option<u64>,
    result: Result<(), RecorderError>,
    state_result: Result<(), RecorderError>,
    flush_result: Result<(), RecorderError>,
    controller_interrupted: bool,
) -> Result<Option<RecordingWarning>, RecorderError> {
    let interruption_marker_result = if interruption_marker_exists {
        archive.json(
            "/server/recording_errors",
            &json!({"source": "controller", "detail": "Motor controller unavailable during recording"}),
            unix_nanoseconds(),
        )
    } else {
        Ok(())
    };
    let low_disk_result = if let Some(minimum) = low_disk_minimum_bytes {
        archive.json(
            "/server/recording_errors",
            &json!({"source": "disk", "detail": low_disk_space_reason(minimum)}),
            unix_nanoseconds(),
        )
    } else {
        Ok(())
    };
    let status = recording_verdict(
        server_exited,
        low_disk_minimum_bytes,
        result
            .as_ref()
            .err()
            .or(state_result.as_ref().err())
            .or(flush_result.as_ref().err()),
        controller_interrupted,
    );
    // INVARIANT: Written last, so a reader sees how the recording ended; a file without it was killed.
    let status_result = archive.json("/recording/status", &status, unix_nanoseconds());
    let finish_result = archive.finish();
    // WHY: A failed periodic flush poisons GroupedWriter, so preserve its original I/O error.
    flush_result?;
    interruption_marker_result?;
    low_disk_result?;
    status_result?;
    finish_result?;
    if server_exited {
        // WHY: Distinct from a requested stop, so the exit status says it ended early.
        return Err(RecorderError::ServerExited);
    }
    if let Some(minimum_bytes) = low_disk_minimum_bytes
        && archive.check_startup().is_err()
    {
        // WHY: The disk check stopped the recorder before its initial snapshot, so
        // report low disk space instead of the startup failure it caused.
        return Err(RecorderError::LowDiskSpaceAtStartup { minimum_bytes });
    }
    result?;
    state_result?;
    if low_disk_minimum_bytes.is_some() {
        return Ok(Some(RecordingWarning::LowDiskSpace));
    }
    Ok(controller_interrupted.then_some(RecordingWarning::ControllerInterrupted))
}

/// Start the low disk space watcher, unless the check is turned off.
fn watch_disk_space(
    directory: &Path,
    minimum_bytes: u64,
    stopped: &CancellationToken,
) -> (Arc<AtomicBool>, Option<tokio::task::JoinHandle<()>>) {
    let low_disk_space = Arc::new(AtomicBool::new(false));
    let task = (minimum_bytes > 0).then(|| {
        tokio::spawn(stop_on_low_disk_space(
            directory.to_path_buf(),
            minimum_bytes,
            DISK_SPACE_CHECK_INTERVAL,
            available_disk_space,
            low_disk_space.clone(),
            stopped.clone(),
        ))
    });
    (low_disk_space, task)
}

/// Refuse to start a recording that the disk watcher would stop right away.
///
/// # Errors
/// Returns [`RecorderError::LowDiskSpaceAtStartup`] when free space is already
/// below `minimum_bytes`. A failed check does not block the recording.
fn ensure_disk_space_to_start<F>(
    directory: &Path,
    minimum_bytes: u64,
    available: F,
) -> Result<(), RecorderError>
where
    F: Fn(&Path) -> std::io::Result<u64>,
{
    if minimum_bytes == 0 {
        return Ok(());
    }
    // WHY: The recording directory is created later, so check the disk that will hold it.
    // A relative path is resolved first, because its ancestors end before the working
    // directory and would otherwise skip the check.
    let directory = match std::path::absolute(directory) {
        Ok(directory) => directory,
        Err(error) => {
            tracing::warn!(%error, "Cannot resolve the recording directory before recording");
            return Ok(());
        }
    };
    let Some(existing) = directory.ancestors().find(|path| path.exists()) else {
        return Ok(());
    };
    match available(existing) {
        Ok(free) if free < minimum_bytes => {
            tracing::warn!(
                free,
                minimum_bytes,
                "Disk is nearly full; not starting a recording"
            );
            Err(RecorderError::LowDiskSpaceAtStartup { minimum_bytes })
        }
        Ok(_) => Ok(()),
        Err(error) => {
            // WHY: A failed check says nothing about the recording, so let it start.
            tracing::warn!(%error, "Cannot check free disk space before recording");
            Ok(())
        }
    }
}

fn low_disk_space_reason(minimum_bytes: u64) -> String {
    format!(
        "Free disk space fell below {minimum_bytes} bytes; the recording was finalized early so the disk would not fill up"
    )
}

/// Free bytes an unprivileged process can still write on the disk holding `directory`.
fn available_disk_space(directory: &Path) -> std::io::Result<u64> {
    let stats = rustix::fs::statvfs(directory)?;
    Ok(stats.f_bavail.saturating_mul(stats.f_frsize))
}

/// Stop the recording before a full disk can stop the MCAP index from being written.
async fn stop_on_low_disk_space<F>(
    directory: PathBuf,
    minimum_bytes: u64,
    period: Duration,
    available: F,
    low_disk_space: Arc<AtomicBool>,
    stopped: CancellationToken,
) where
    F: Fn(&Path) -> std::io::Result<u64> + Send + 'static,
{
    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // WHY: The startup check already ran, so the first check waits one period
    // and cannot stop the recorder before its initial snapshot.
    interval.tick().await;
    let mut reported_error = false;
    loop {
        tokio::select! {
            biased;
            () = stopped.cancelled() => return,
            _ = interval.tick() => match available(&directory) {
                Ok(free) if free < minimum_bytes => {
                    tracing::warn!(free, minimum_bytes, "Disk is nearly full; finalizing recording");
                    low_disk_space.store(true, Ordering::SeqCst);
                    stopped.cancel();
                    return;
                }
                // WHY: A failed check says nothing about the recording, so keep it running.
                Err(error) if !reported_error => {
                    reported_error = true;
                    tracing::warn!(%error, "Cannot check free disk space for the recording");
                }
                Ok(_) | Err(_) => {}
            },
        }
    }
}

async fn flush_periodically<F>(
    archive: RecordingArchive,
    stopped: CancellationToken,
    period: Duration,
    mut after_flush: F,
) -> Result<(), RecorderError>
where
    F: FnMut() + Send + 'static,
{
    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval.tick().await;

    loop {
        tokio::select! {
            biased;
            () = stopped.cancelled() => return Ok(()),
            _ = interval.tick() => {
                let flush_archive = archive.clone();
                let flush_result = tokio::task::spawn_blocking(move || flush_archive.flush())
                    .await
                    .map_err(RecorderError::from)
                    .and_then(|result| result);
                if let Err(error) = flush_result {
                    stopped.cancel();
                    return Err(error);
                }
                after_flush();
            }
        }
    }
}

fn recording_verdict(
    server_exited: bool,
    low_disk_minimum_bytes: Option<u64>,
    capture_error: Option<&RecorderError>,
    controller_interrupted: bool,
) -> serde_json::Value {
    if server_exited {
        json!({"status": "incomplete", "reason": "The supervising server exited; the recording ended before it was asked to stop"})
    } else if let Some(error) = capture_error {
        json!({"status": "incomplete", "reason": error.to_string()})
    } else if let Some(minimum) = low_disk_minimum_bytes {
        json!({"status": "incomplete", "reason": low_disk_space_reason(minimum)})
    } else if controller_interrupted {
        json!({"status": "incomplete", "reason": "The motor controller was unavailable during the recording; control group telemetry has a gap"})
    } else {
        json!({"status": "complete"})
    }
}

async fn probe_hardware_encoder() -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    // WHY: The synchronous encoder check would keep the runtime alive after
    // cancellation. Own the FFmpeg child so ending capture also ends the probe.
    let probe = tokio::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error"])
        .args(["-vaapi_device", "/dev/dri/renderD128"])
        .args(["-f", "lavfi", "-i", "color=size=640x480:rate=15"])
        .args(["-frames:v", "1", "-vf", "format=nv12,hwupload"])
        .args(["-c:v", "h264_vaapi", "-f", "null", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status();
    matches!(
        tokio::time::timeout(Duration::from_secs(10), probe).await,
        Ok(Ok(status)) if status.success()
    )
}

async fn record_camera_rooms(
    primary_room: String,
    shared_rooms: Vec<String>,
    rooms_file: Option<&std::path::Path>,
    archive: &RecordingArchive,
    stopped: &CancellationToken,
) -> Result<(), RecorderError> {
    let hardware = tokio::select! {
        biased;
        () = stopped.cancelled() => return Ok(()),
        available = probe_hardware_encoder() => available,
    };
    let encoder = if hardware {
        "Intel VAAPI"
    } else {
        "software H.264"
    };
    tracing::info!(encoder, "Selected recording encoder");
    let mut camera_tasks = tokio::task::JoinSet::new();
    let mut shared_subscriptions = std::collections::BTreeMap::new();
    for (room, shared) in std::iter::once((primary_room, false))
        .chain(shared_rooms.into_iter().map(|room| (room, true)))
    {
        let camera_archive = archive.clone();
        let camera_stopped = stopped.child_token();
        if shared {
            shared_subscriptions.insert(room.clone(), camera_stopped.clone());
        }
        camera_tasks.spawn(async move {
            record_camera_room(&room, &camera_archive, hardware, camera_stopped).await
        });
    }
    let mut result = Ok(());
    let mut refresh = tokio::time::interval(Duration::from_millis(250));
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut unreadable_since = None;
    while !camera_tasks.is_empty() {
        tokio::select! {
            completed = camera_tasks.join_next() => {
                if let Some(Err(error)) = completed.map(|result| result
                    .map_err(RecorderError::from).and_then(|result| result))
                {
                    stopped.cancel();
                    if result.is_ok() {
                        result = Err(error);
                    }
                }
            }
            _ = refresh.tick(), if rooms_file.is_some() && !shared_subscriptions.is_empty() => {
                if let Some(file) = rooms_file {
                    let allowed = match crate::read_rooms(file).await {
                        Ok(rooms) => {
                            unreadable_since = None;
                            rooms
                        }
                        Err(error) => {
                            let since = unreadable_since.get_or_insert_with(tokio::time::Instant::now);
                            if since.elapsed() < Duration::from_secs(1) {
                                continue;
                            }
                            tracing::warn!(%error, "Could not read recording camera permissions; dropping shared rooms");
                            std::collections::BTreeSet::new()
                        }
                    };
                    shared_subscriptions.retain(|room, token| {
                        if allowed.contains(room) {
                            true
                        } else {
                            token.cancel();
                            false
                        }
                    });
                }
            }
        }
    }
    result
}

async fn record_camera_room(
    room: &str,
    archive: &RecordingArchive,
    hardware: bool,
    stopped: CancellationToken,
) -> Result<(), RecorderError> {
    let mut backoff = hebbian_contracts::Backoff::new(Duration::from_secs(3));
    loop {
        let result = async {
            let credentials = server_access::Credentials::from_environment()?;
            let access = credentials.watcher_access(room, server_access::WatcherRole::Recorder)?;
            Ok::<(), RecorderError>(
                record_room(
                    &access.server_url,
                    &access.token,
                    &(std::sync::Arc::new(archive.clone()) as std::sync::Arc<dyn VideoOutput>),
                    hardware,
                    stopped.child_token(),
                )
                .await?,
            )
        }
        .await;
        if stopped.is_cancelled() {
            return Ok(());
        }
        match result {
            Ok(()) => backoff.reset(),
            Err(error) => {
                tracing::warn!(%error, "Recording cameras unavailable");
                archive.json(
                    "/server/recording_errors",
                    &json!({"detail": format!("cameras unavailable: {error}")}),
                    unix_nanoseconds(),
                )?;
            }
        }
        tokio::select! {
            () = stopped.cancelled() => return Ok(()),
            () = tokio::time::sleep(backoff.next_delay()) => {},
        }
    }
}

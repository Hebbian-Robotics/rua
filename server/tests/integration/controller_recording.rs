use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use hebbian_contracts::{CONTROLLER_INTERRUPTION_MARKER, RecordingStatus, RecordingWarning};
use hebbian_rua_server::recording::{RecordingConfiguration, RecordingManager};
use hebbian_rua_server::web::TelemetrySource;
use server_access::Credentials;

fn recorder_fixture(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn delay_authorization(
    manager: &RecordingManager,
    result: Result<(), &'static str>,
) -> (Arc<tokio::sync::Notify>, mpsc::Sender<()>) {
    let waiting = Arc::new(tokio::sync::Notify::new());
    let started = Arc::clone(&waiting);
    let (release, delayed) = mpsc::channel();
    let delayed = Mutex::new(delayed);
    manager.require_authorization(Arc::new(move || {
        started.notify_one();
        delayed
            .lock()
            .map_err(|_| "Authorization interrupted")?
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "Authorization timed out")?;
        result
    }));
    (waiting, release)
}

#[tokio::test]
async fn maintenance_and_stop_see_a_pending_recording_before_authorization_finishes()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let manager = recording_manager(
        directory.path(),
        recorder_fixture("offline-recorder.sh"),
        || true,
    )?;
    let (waiting, release) = delay_authorization(&manager, Ok(()));
    let starter = manager.clone();
    let starting = tokio::spawn(async move { starter.start_recording().await });
    tokio::time::timeout(Duration::from_secs(5), waiting.notified()).await?;
    assert!(!manager.ready_for_maintenance());
    manager.stop_recording();
    release.send(())?;
    assert_eq!(starting.await?.unwrap_err(), "Recording start was canceled");
    assert!(manager.ready_for_maintenance());
    assert!(matches!(manager.recording_status(), RecordingStatus::Idle));
    Ok(())
}

#[tokio::test]
async fn a_dropped_agent_start_still_orders_completion_and_publishes_its_receipt()
-> Result<(), Box<dyn std::error::Error>> {
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use hebbian_rua_core::server_api::{DiscardTelemetry, HttpScope};
    use serde_json::json;
    use tower::ServiceExt;

    for authorization in [Ok(()), Err("Assignment unavailable")] {
        let directory = tempfile::tempdir()?;
        let manager = recording_manager(
            directory.path(),
            recorder_fixture("offline-recorder.sh"),
            || true,
        )?;
        let (waiting, release) = delay_authorization(&manager, authorization);
        let job_runtime = hebbian_rua_core::runtime::JobRuntime::new(
            &tokio::runtime::Handle::current(),
            Arc::default(),
        );
        job_runtime.attach_job_history(
            &directory.path().join("history.sqlite3"),
            hebbian_rua_core::runtime::HistorySources::none(),
        )?;
        let scope = HttpScope::new(job_runtime, Vec::new(), Arc::new(DiscardTelemetry));
        let observer = manager.clone();
        scope.attach_agent_task_observer(move |task_id, activity| {
            let observer = observer.clone();
            async move { observer.agent_task_activity(&task_id, activity).await }
        });
        let routes = scope.routes();
        let send = |event_id: &str, event| {
            let body = json!({
                "event_id":event_id, "task_id":"inspection", "occurred_unix_nano":"1",
                "event":event
            });
            let request = Request::post("/history/events")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            routes.clone().oneshot(request)
        };
        let start = json!({"kind":"task_started", "description":"Inspect", "record":true});
        let original = tokio::spawn(send("start", start.clone()));
        tokio::time::timeout(Duration::from_secs(5), waiting.notified()).await?;
        original.abort();
        assert!(original.await.unwrap_err().is_cancelled());
        assert!(!manager.ready_for_maintenance());
        let mut finish = Box::pin(send(
            "finish",
            json!({"kind":"task_finished", "outcome":"abandoned"}),
        ));
        let mut retry = Box::pin(send("start", start));
        for request in [&mut finish, &mut retry] {
            assert!(
                tokio::time::timeout(Duration::from_millis(50), request)
                    .await
                    .is_err()
            );
        }
        release.send(())?;
        assert!(finish.await?.status().is_success());
        assert!(matches!(
            (authorization, manager.recording_status()),
            (Ok(()), RecordingStatus::Finished { warning: None, .. })
                | (Err(_), RecordingStatus::Idle)
        ));
        let response = retry.await?;
        assert!(response.status().is_success());
        let receipt: hebbian_contracts::AgentHistoryEventReceipt =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
        assert_eq!(receipt.recording_warning.as_deref(), authorization.err());
    }
    Ok(())
}

fn recording_manager(
    root: &std::path::Path,
    executable: std::path::PathBuf,
    controller_available: impl Fn() -> bool + Send + Sync + 'static,
) -> Result<RecordingManager, Box<dyn std::error::Error>> {
    let credentials = Credentials::from_values([
        Some("ws://127.0.0.1:1".into()),
        Some("key".into()),
        Some("secret".into()),
    ])?;
    Ok(RecordingManager::new(
        Some(RecordingConfiguration {
            credentials,
            room: "test".into(),
            camera_rooms: std::collections::BTreeMap::new(),
            directory: root.join("recordings"),
            executable,
            archive: None,
        }),
        TelemetrySource::new(([127, 0, 0, 1], 1).into(), None),
        controller_available,
    ))
}

#[tokio::test]
async fn a_failed_launch_releases_the_session_for_retry() -> Result<(), Box<dyn std::error::Error>>
{
    let directory = tempfile::tempdir()?;
    let executable = directory.path().join("recorder");
    let manager = recording_manager(directory.path(), executable.clone(), || true)?;
    let error = manager.start_recording().await.unwrap_err();
    let RecordingStatus::Failed {
        name: failed_name,
        detail,
    } = manager.recording_status()
    else {
        return Err("missing failed launch status".into());
    };
    assert_eq!(detail, error);
    assert!(!manager.is_active());
    assert!(manager.ready_for_maintenance());
    std::os::unix::fs::symlink("/bin/false", &executable)?;
    let (started, joined) =
        tokio::join!(biased; manager.start_recording(), manager.ensure_recording());
    let failure = started.unwrap_err();
    assert_eq!(joined.unwrap_err(), failure);
    assert!(
        matches!(manager.recording_status(), RecordingStatus::Failed { detail, .. } if detail == failure)
    );
    assert!(!manager.is_active());
    std::fs::remove_file(&executable)?;
    std::os::unix::fs::symlink(recorder_fixture("offline-recorder.sh"), executable)?;
    let retry = manager.start_recording().await?;
    assert_ne!(retry, failed_name);
    assert!(!manager.ready_for_maintenance());
    manager.stop_recording();
    tokio::time::timeout(Duration::from_secs(5), manager.wait_until_inactive()).await?;
    assert!(
        matches!(manager.recording_status(), RecordingStatus::Finished { name, warning: None } if name == retry)
    );
    Ok(())
}

#[tokio::test]
async fn recording_started_offline_stays_incomplete_after_controller_recovers()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let executable = recorder_fixture("offline-recorder.sh");
    let (availability, controller) = tokio::sync::watch::channel(false);
    let manager = recording_manager(directory.path(), executable, move || *controller.borrow())?;
    let name = manager.start_recording().await?;
    assert!(
        directory
            .path()
            .join("recordings")
            .join(&name)
            .join(CONTROLLER_INTERRUPTION_MARKER)
            .exists()
    );
    availability.send_replace(true);
    manager.stop_recording();
    tokio::time::timeout(Duration::from_secs(5), manager.wait_until_inactive()).await?;
    assert!(matches!(
        manager.recording_status(),
        RecordingStatus::Finished {
            warning: Some(RecordingWarning::ControllerInterrupted),
            ..
        }
    ));
    let active_name = manager.start_recording().await?;
    manager.stop_recording();
    manager.stop_recording();
    assert!(
        matches!(manager.recording_status(), RecordingStatus::Stopping { name } if name == active_name)
    );
    assert!(!manager.ready_for_maintenance());
    availability.send_replace(false);
    manager.mark_controller_interruption();
    availability.send_replace(true);
    assert!(
        directory
            .path()
            .join("recordings")
            .join(&active_name)
            .join(CONTROLLER_INTERRUPTION_MARKER)
            .exists()
    );
    tokio::time::timeout(Duration::from_secs(5), manager.wait_until_inactive()).await?;
    assert!(matches!(
        manager.recording_status(),
        RecordingStatus::Finished {
            warning: Some(RecordingWarning::ControllerInterrupted),
            ..
        }
    ));
    Ok(())
}

#[tokio::test]
async fn recorder_workers_are_stopped_when_the_leader_exits()
-> Result<(), Box<dyn std::error::Error>> {
    for shutdown in [RecorderShutdown::Requested, RecorderShutdown::Unexpected] {
        exercise_recorder_cleanup(shutdown).await?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum RecorderShutdown {
    Requested,
    Unexpected,
}

struct RecorderGroupCleanup(Option<nix::unistd::Pid>);

impl Drop for RecorderGroupCleanup {
    fn drop(&mut self) {
        if let Some(group) = self.0.take() {
            let _ = nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGKILL);
        }
    }
}

async fn exercise_recorder_cleanup(
    shutdown: RecorderShutdown,
) -> Result<(), Box<dyn std::error::Error>> {
    use tokio::io::AsyncReadExt;

    let directory = tempfile::tempdir()?;
    let executable = recorder_fixture("worker-recorder.sh");
    let worker_pipe = directory.path().join("worker-pipe");
    let leader_pid = directory.path().join("leader-pid");
    let worker_ready = directory.path().join("worker-ready");
    let quit = directory.path().join("quit");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&worker_pipe)
            .status()?
            .success()
    );
    let mut worker_output =
        tokio::net::unix::pipe::OpenOptions::new().open_receiver(&worker_pipe)?;
    let manager = recording_manager(directory.path(), executable, || true)?;

    let name = manager.start_recording().await?;
    let deadline = Duration::from_secs(5);
    tokio::time::timeout(deadline, async {
        while !worker_ready.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let mut cleanup = RecorderGroupCleanup(Some(nix::unistd::Pid::from_raw(
        std::fs::read_to_string(leader_pid)?.parse()?,
    )));
    assert_eq!(
        tokio::time::timeout(deadline, worker_output.read_u8()).await??,
        b'x'
    );

    match shutdown {
        RecorderShutdown::Requested => manager.stop_recording(),
        RecorderShutdown::Unexpected => std::fs::write(quit, [])?,
    }
    tokio::time::timeout(deadline, manager.wait_until_inactive()).await?;
    match shutdown {
        RecorderShutdown::Requested => assert!(
            matches!(manager.recording_status(), RecordingStatus::Finished { name: finished, warning: None } if name == finished)
        ),
        RecorderShutdown::Unexpected => assert!(
            matches!(manager.recording_status(), RecordingStatus::Failed { name: failed, detail } if name == failed && detail.contains("exited unexpectedly"))
        ),
    }
    let mut remaining = [0];
    let end =
        tokio::time::timeout(Duration::from_secs(1), worker_output.read(&mut remaining)).await;
    assert!(
        matches!(end, Ok(Ok(0))),
        "{shutdown:?}: recorder worker kept its pipe open: {end:?}"
    );
    cleanup.0 = None;
    Ok(())
}

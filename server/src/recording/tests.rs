use super::*;
use std::os::unix::process::ExitStatusExt as _;
use tokio::sync::mpsc;

#[tokio::test(start_paused = true)]
async fn recording_outage_grace_restarts_after_controller_recovery() {
    let (online, receiver) = watch::channel(false);
    let disconnect = wait_for_controller_outage(receiver);
    tokio::pin!(disconnect);
    let brief_outage = CONTROLLER_RECORDING_GRACE.saturating_sub(Duration::from_secs(1));
    assert!(
        tokio::time::timeout(brief_outage, &mut disconnect)
            .await
            .is_err()
    );

    online.send_replace(true);
    assert!(
        tokio::time::timeout(CONTROLLER_RECORDING_GRACE, &mut disconnect)
            .await
            .is_err()
    );

    online.send_replace(false);
    assert!(
        tokio::time::timeout(brief_outage, &mut disconnect)
            .await
            .is_err()
    );
    tokio::time::timeout(Duration::from_secs(2), disconnect)
        .await
        .expect("a second, sustained outage must end the recording");
}

#[tokio::test(start_paused = true)]
async fn partial_group_recovery_does_not_clear_a_recording_outage() {
    let first_online = Arc::new(AtomicBool::new(false));
    let second_online = Arc::new(AtomicBool::new(false));
    let manager = RecordingManager::new(None, String::new(), {
        let first_online = Arc::clone(&first_online);
        let second_online = Arc::clone(&second_online);
        move || first_online.load(Ordering::Acquire) && second_online.load(Ordering::Acquire)
    });

    first_online.store(true, Ordering::Release);
    second_online.store(true, Ordering::Release);
    crate::controller_supervisor::ControllerSupervisor::unmanaged().attach_recording(&manager);
    assert!(*manager.controller_online.borrow());

    first_online.store(false, Ordering::Release);
    second_online.store(false, Ordering::Release);
    manager.refresh_controller_availability();
    let disconnect = wait_for_controller_outage(manager.controller_online.subscribe());
    tokio::pin!(disconnect);
    let brief_outage = CONTROLLER_RECORDING_GRACE.saturating_sub(Duration::from_secs(1));
    assert!(
        tokio::time::timeout(brief_outage, &mut disconnect)
            .await
            .is_err()
    );

    first_online.store(true, Ordering::Release);
    manager.refresh_controller_availability();
    assert!(!*manager.controller_online.borrow());
    tokio::time::timeout(Duration::from_secs(2), disconnect)
        .await
        .expect("recording must stop while one group remains offline");
}

#[tokio::test(start_paused = true)]
async fn recording_inactivity_resets_when_the_agent_makes_progress() {
    let (progress, activity) = watch::channel(());
    let inactivity = wait_for_agent_inactivity(Some(activity));
    tokio::pin!(inactivity);
    let almost_idle = AGENT_RECORDING_IDLE_TIMEOUT.saturating_sub(Duration::from_secs(1));
    assert!(
        tokio::time::timeout(almost_idle, &mut inactivity)
            .await
            .is_err()
    );
    progress.send_replace(());
    assert!(
        tokio::time::timeout(almost_idle, &mut inactivity)
            .await
            .is_err()
    );
    tokio::time::timeout(Duration::from_secs(2), inactivity)
        .await
        .expect("an abandoned task must expire");
}

#[tokio::test]
async fn a_task_completion_stops_only_its_own_recording() {
    let manager = RecordingManager::new(None, String::new(), || true);
    for owner in [None, Some("inspection-42")] {
        let (stop, mut stopped) = oneshot::channel();
        *manager.state.lock().unwrap() = RecordingState::Recording {
            session: RecordingSession {
                name: "take".into(),
                controller_interrupted: false,
                agent: owner.map(|task_id| AgentRecording {
                    task_id: task_id.into(),
                    activity: watch::Sender::new(()),
                }),
            },
            stop,
        };
        manager.agent_task_activity("unrelated", AgentTaskActivity::Finished);
        assert!(matches!(
            stopped.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        manager.agent_task_activity("inspection-42", AgentTaskActivity::Finished);
        if owner.is_some() {
            assert_eq!(stopped.try_recv(), Ok(()));
        } else {
            assert!(matches!(
                stopped.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
        }
    }
}

#[test]
fn delayed_stop_only_finishes_the_named_session() {
    let (stop, _stopped) = oneshot::channel();
    let mut state = RecordingState::Recording {
        session: RecordingSession {
            name: "replacement".into(),
            controller_interrupted: false,
            agent: None,
        },
        stop,
    };
    assert!(state.stop(Some("previous")).is_none());
    assert!(matches!(state, RecordingState::Recording { .. }));
    assert!(state.stop(Some("replacement")).is_some());
    assert!(matches!(state, RecordingState::Stopping(_)));
}

#[test]
fn only_a_confirmed_finalization_can_report_a_controller_warning() {
    let requested_exit = |code| {
        Ok(ProcessExit::Requested(std::process::ExitStatus::from_raw(
            code << 8,
        )))
    };
    assert!(matches!(
        finalized_recording(
            "take".into(),
            false,
            requested_exit(i32::from(RECORDER_CONTROLLER_INTERRUPTED_EXIT_CODE)),
        ),
        RecordingState::Finished {
            warning: Some(RecordingWarning::ControllerInterrupted),
            ..
        }
    ));
    assert!(matches!(
        finalized_recording("take".into(), true, requested_exit(1)),
        RecordingState::Failed { .. }
    ));
}

#[tokio::test]
async fn shutdown_waits_for_the_final_room_announcement() -> Result<(), Box<dyn std::error::Error>>
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (requested, mut requests) = mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let release_request = Arc::clone(&release);
    let routes = Router::new()
        .route(
            "/twirp/livekit.RoomService/CreateRoom",
            post(|| async { Vec::<u8>::new() }),
        )
        .route(
            "/twirp/livekit.RoomService/UpdateRoomMetadata",
            post(move || {
                let requested = requested.clone();
                let release = Arc::clone(&release_request);
                async move {
                    let _ = requested.send(());
                    release.notified().await;
                    Vec::<u8>::new()
                }
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, routes).await });
    let directory = tempfile::tempdir()?;
    let manager = RecordingManager::new(
        Some(RecordingConfiguration {
            credentials: server_access::Credentials::from_values([
                Some(format!("http://{address}")),
                Some("key".into()),
                Some("secret".into()),
            ])?,
            room: "test".into(),
            camera_rooms: std::collections::BTreeMap::new(),
            directory: directory.path().to_owned(),
            executable: PathBuf::from("unused"),
            archive: None,
        }),
        "http://127.0.0.1:1".into(),
        || true,
    );
    manager.announce(false);
    tokio::time::timeout(Duration::from_secs(2), requests.recv())
        .await?
        .ok_or("announcement did not arrive")?;
    assert!(!manager.ready_for_maintenance());
    let mut shutdown = Box::pin(manager.shutdown());
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut shutdown)
            .await
            .is_err()
    );
    assert_eq!(
        manager.start_recording().unwrap_err(),
        "The server is shutting down"
    );
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), shutdown).await?;
    assert!(manager.ready_for_maintenance());
    server.abort();
    Ok(())
}

#[tokio::test]
async fn archive_finalization_removes_only_successfully_uploaded_recordings()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let store = Arc::new(object_store::memory::InMemory::new());
    let archive = recordings::RecordingArchive::new(store, "staging/group")?;
    let manager = RecordingManager::new(
        Some(RecordingConfiguration {
            credentials: server_access::Credentials::from_values([
                Some("http://127.0.0.1:1".into()),
                Some("key".into()),
                Some("secret".into()),
            ])?,
            room: "test".into(),
            camera_rooms: std::collections::BTreeMap::new(),
            directory: directory.path().to_owned(),
            executable: PathBuf::from("unused"),
            archive: Some(archive.clone()),
        }),
        "http://127.0.0.1:1".into(),
        || true,
    );
    let complete = directory.path().join("complete");
    std::fs::create_dir(&complete)?;
    let complete = complete.join("recording.mcap");
    let mut writer = mcap::Writer::new(std::fs::File::create(&complete)?)?;
    writer.finish()?;
    drop(writer);
    manager.archive_recording("complete").await?;
    assert!(!complete.exists());
    assert_eq!(archive.recordings().await?[0].name, "complete");

    let incomplete = directory.path().join("incomplete");
    std::fs::create_dir(&incomplete)?;
    let incomplete = incomplete.join("recording.mcap");
    std::fs::write(&incomplete, b"unfinished recording")?;
    assert!(manager.archive_recording("incomplete").await.is_err());
    assert_eq!(std::fs::read(incomplete)?, b"unfinished recording");
    assert_eq!(archive.recordings().await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_finished_capture_cannot_be_deleted_while_its_archive_is_uploading()
-> Result<(), Box<dyn std::error::Error>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let store = object_store::azure::MicrosoftAzureBuilder::new()
        .with_account("staging")
        .with_container_name("recordings")
        .with_endpoint(format!("http://{}", listener.local_addr()?))
        .with_allow_http(true)
        .with_bearer_token_authorization("test")
        .build()?;
    let archive = recordings::RecordingArchive::new(Arc::new(store), "staging/group")?;
    let directory = tempfile::tempdir()?;
    let capture = directory.path().join("take");
    std::fs::create_dir(&capture)?;
    let path = capture.join("recording.mcap");
    let mut writer = mcap::Writer::new(std::fs::File::create(&path)?)?;
    writer.finish()?;
    drop(writer);

    let manager = RecordingManager::new(
        Some(RecordingConfiguration {
            credentials: server_access::Credentials::from_values([
                Some("http://127.0.0.1:1".into()),
                Some("key".into()),
                Some("secret".into()),
            ])?,
            room: "test".into(),
            camera_rooms: std::collections::BTreeMap::new(),
            directory: directory.path().to_owned(),
            executable: PathBuf::from("unused"),
            archive: Some(archive),
        }),
        "http://127.0.0.1:1".into(),
        || true,
    );
    let finished = manager.clone();
    let finalizer = tokio::spawn(async move {
        finished
            .finish_capture(
                "take".into(),
                Ok(ProcessExit::Requested(std::process::ExitStatus::from_raw(
                    0,
                ))),
            )
            .await;
    });
    let (_connection, _) =
        tokio::time::timeout(Duration::from_secs(3), listener.accept()).await??;
    assert!(manager.active_recording().is_none());
    assert!(!manager.ready_for_maintenance());
    let library = recordings::RecordingLibrary::new(directory.path())
        .with_archive_upload_guard(move |name| manager.archive_upload_pending(name));
    assert!(matches!(
        library.delete_recording("take"),
        Err(recordings::Error::ArchiveUploadInProgress)
    ));
    assert_eq!(
        library.recording_file("take/recording.mcap")?,
        path.canonicalize()?
    );
    finalizer.abort();
    Ok(())
}

#[test]
fn shared_camera_notice_stays_active_until_the_last_group_stops() {
    let owner_notice = SharedRecordingNotice::default();
    let viewer_notice = owner_notice.clone();
    owner_notice.set_group_recording("owner", true);
    viewer_notice.set_group_recording("viewer", true);
    owner_notice.set_group_recording("owner", false);
    assert!(owner_notice.is_recording());
    viewer_notice.set_group_recording("viewer", false);
    assert!(!owner_notice.is_recording());
}

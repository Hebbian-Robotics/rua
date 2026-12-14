use super::*;
use prost::Message;

#[derive(prost::Message)]
struct RemoveParticipantRequest {
    #[prost(string, tag = "1")]
    room: String,
    #[prost(string, tag = "2")]
    identity: String,
    #[prost(int64, tag = "3")]
    revoke_token_ts: i64,
}

#[tokio::test]
async fn revoked_workspace_access_removes_a_viewer_from_each_livekit_room() -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let credentials = Credentials::from_values([
        Some(format!("http://{}", listener.local_addr()?)),
        Some("fixture-key".into()),
        Some("fixture-secret".into()),
    ])?;
    let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
    let complete_previous_removal = Arc::new(tokio::sync::Notify::new());
    let allow_removal = Arc::clone(&complete_previous_removal);
    let routes = Router::new().route(
        "/twirp/livekit.RoomService/RemoveParticipant",
        post(move |body: axum::body::Bytes| {
            let sender = sender.clone();
            let allow_removal = Arc::clone(&allow_removal);
            async move {
                let recovering = RemoveParticipantRequest::decode(body.clone())
                    .is_ok_and(|request| request.identity == "previous-session");
                let _ = sender.send(body);
                if recovering {
                    allow_removal.notified().await;
                }
                Vec::<u8>::new()
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, routes).await });
    let allowed = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let first_check = Arc::new(tokio::sync::Notify::new());
    let authorization = SessionAuthorization::new({
        let allowed = Arc::clone(&allowed);
        let first_check = Arc::clone(&first_check);
        move || {
            first_check.notify_one();
            std::future::ready(allowed.load(std::sync::atomic::Ordering::Acquire))
        }
    });
    let capacity = Arc::new(tokio::sync::Semaphore::new(2));
    let database = tempfile::tempdir()?;
    let database_path = database.path().join("workspaces.sqlite3");
    let runtime = tokio::runtime::Handle::current();
    let previous_process =
        SharedCameraJournal::recover(&runtime, &database_path, credentials.clone())?;
    previous_process
        .record(
            "previous-session".into(),
            BTreeSet::from(["previous-room".into()]),
        )
        .await?;
    drop(previous_process);
    let recovered = SharedCameraJournal::recover(&runtime, &database_path, credentials.clone())?;
    let body = tokio::time::timeout(Duration::from_secs(5), received.recv())
        .await?
        .context("LiveKit did not receive the recovered viewer removal")?;
    let removal = RemoveParticipantRequest::decode(body)?;
    assert_eq!(removal.identity, "previous-session");
    assert_eq!(removal.room, "previous-room");
    let identity = "workspace-viewer-fixture";
    let rooms = BTreeSet::from(["test-controller".into(), "test-shared".into()]);
    recovered.record(identity.into(), rooms.clone()).await?;
    complete_previous_removal.notify_one();
    let viewer = SharedCameraSession::new(
        authorization,
        Arc::new([
            capacity.clone().try_acquire_owned()?,
            capacity.clone().try_acquire_owned()?,
        ]),
        recovered,
    );
    let watcher = tokio::spawn(watch_shared_viewer(
        credentials,
        viewer,
        rooms.clone(),
        identity.into(),
        BTreeMap::new(),
    ));
    tokio::time::timeout(Duration::from_secs(3), first_check.notified()).await?;
    assert!(received.try_recv().is_err());
    let revoked_at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    allowed.store(false, std::sync::atomic::Ordering::Release);
    let mut requests = Vec::new();
    for _ in 0..rooms.len() {
        let body = tokio::time::timeout(Duration::from_secs(5), received.recv())
            .await?
            .context("LiveKit did not receive viewer removal")?;
        let removal: RemoveParticipantRequest = prost::Message::decode(body)?;
        assert_eq!(removal.identity, identity);
        let cutoff = u128::try_from(removal.revoke_token_ts)?;
        assert!(cutoff >= revoked_at.as_millis());
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
        assert!(cutoff <= now.as_millis());
        requests.push(removal.room);
    }
    assert_eq!(requests.into_iter().collect::<BTreeSet<_>>(), rooms);
    tokio::time::timeout(Duration::from_secs(5), watcher).await??;
    assert_eq!(capacity.available_permits(), 2);
    server.abort();
    Ok(())
}

#[test]
fn only_removed_camera_grants_are_revoked_and_readding_issues_a_new_grant() -> anyhow::Result<()> {
    let wrist = CameraName::try_from("wrist")?;
    let overview = CameraName::try_from("overview")?;
    let camera = |room: &str| SharedCameraRoom {
        room: room.into(),
        can_publish: false,
        recording_notice: SharedRecordingNotice::default(),
    };
    let grants = SharedCameraGrants::from(BTreeMap::from([
        (wrist.clone(), camera("wrist-room")),
        (overview.clone(), camera("overview-room")),
    ]));
    let initial = grants.snapshot();
    grants.replace(BTreeMap::from([(wrist.clone(), camera("wrist-room"))]));
    assert!(initial[&overview].revoked.load(Ordering::Acquire));
    assert!(!initial[&wrist].revoked.load(Ordering::Acquire));
    grants.replace(BTreeMap::from([
        (wrist, camera("wrist-room")),
        (overview.clone(), camera("overview-room")),
    ]));
    assert!(initial[&overview].revoked.load(Ordering::Acquire));
    assert!(!grants.snapshot()[&overview].revoked.load(Ordering::Acquire));
    Ok(())
}

use super::*;
use crate::workspace_catalog::ViewerGrantJournal;
use futures_util::FutureExt;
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
async fn viewer_grants_survive_restart_and_have_one_recovery_owner() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("workspaces.sqlite3");
    let identity = "previous-session";
    let grants = LocalViewerGrants::open(&path)?;
    assert!(LocalViewerGrants::open(&path).is_err());
    for room in ["primary-room", "shared-room", "primary-room"] {
        grants
            .record(identity.into(), BTreeSet::from([room.into()]))
            .await?;
    }
    let rooms = BTreeSet::from(["primary-room".into(), "shared-room".into()]);
    drop(grants);
    let grants = LocalViewerGrants::open(&path)?;
    assert_eq!(grants.pending().await?, [(identity.to_owned(), rooms)]);
    grants.finish(identity.into()).await?;
    drop(grants);
    assert_eq!(LocalViewerGrants::open(&path)?.pending().await?, []);
    Ok(())
}

fn removal_service(
    sender: tokio::sync::mpsc::UnboundedSender<axum::body::Bytes>,
    gate_recovery: Arc<tokio::sync::Notify>,
) -> Router {
    Router::new().route(
        "/twirp/livekit.RoomService/RemoveParticipant",
        post(move |body: axum::body::Bytes| {
            let sender = sender.clone();
            let gate_recovery = Arc::clone(&gate_recovery);
            async move {
                let recovering = RemoveParticipantRequest::decode(body.clone())
                    .is_ok_and(|request| request.identity == "previous-session");
                let _ = sender.send(body);
                if recovering {
                    gate_recovery.notified().await;
                }
                Vec::<u8>::new()
            }
        }),
    )
}

async fn next_removal(
    received: &mut tokio::sync::mpsc::UnboundedReceiver<axum::body::Bytes>,
    missing: &'static str,
) -> anyhow::Result<RemoveParticipantRequest> {
    let body = tokio::time::timeout(Duration::from_secs(5), received.recv())
        .await?
        .context(missing)?;
    Ok(RemoveParticipantRequest::decode(body)?)
}

#[tokio::test]
async fn removals_revoke_shared_rooms_without_closing_the_primary_room() -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let credentials = Credentials::from_values([
        Some(format!("http://{}", listener.local_addr()?)),
        Some("fixture-key".into()),
        Some("fixture-secret".into()),
    ])?;
    let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
    let complete_previous_removal = Arc::new(tokio::sync::Notify::new());
    let routes = removal_service(sender, Arc::clone(&complete_previous_removal));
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
    LocalViewerGrants::open(&database_path)?
        .record(
            "previous-session".into(),
            BTreeSet::from(["previous-room".into()]),
        )
        .await?;
    let runtime = tokio::runtime::Handle::current();
    let recovered = SharedCameraJournal::recover(
        &runtime,
        Arc::new(LocalViewerGrants::open(&database_path)?),
        credentials.clone(),
    )
    .await?;
    let removal = next_removal(
        &mut received,
        "LiveKit did not receive the recovered viewer removal",
    )
    .await?;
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
    let shared_revoked = Arc::new(AtomicBool::new(false));
    let watcher = tokio::spawn(watch_shared_viewer(
        credentials,
        viewer,
        rooms,
        identity.into(),
        BTreeMap::from([("test-shared".into(), Arc::clone(&shared_revoked))]),
    ));
    tokio::time::timeout(Duration::from_secs(3), first_check.notified()).await?;
    shared_revoked.store(true, Ordering::Release);
    let removal = next_removal(
        &mut received,
        "LiveKit did not receive the shared camera removal",
    )
    .await?;
    assert_eq!(removal.room, "test-shared");
    assert_eq!(removal.identity, identity);
    if let Ok(unexpected) = tokio::time::timeout(Duration::from_millis(300), received.recv()).await
    {
        panic!(
            "the shared removal also closed the primary room: {:?}",
            unexpected.and_then(|body| RemoveParticipantRequest::decode(body).ok())
        );
    }
    let revoked_at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    allowed.store(false, std::sync::atomic::Ordering::Release);
    let removal = next_removal(
        &mut received,
        "LiveKit did not receive the controller room removal",
    )
    .await?;
    assert_eq!(removal.room, "test-controller");
    assert_eq!(removal.identity, identity);
    let cutoff = u64::try_from(removal.revoke_token_ts)?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    assert!((revoked_at.as_secs() + 1..=now.as_secs() + 1).contains(&cutoff));
    tokio::time::timeout(Duration::from_secs(5), watcher).await??;
    let duplicate = received.try_recv();
    assert!(
        duplicate.is_err(),
        "the watcher closed a room twice: {duplicate:?}"
    );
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
        role: crate::web::SharedCameraRole::Watch,
        recording_notice: SharedRecordingNotice::default(),
    };
    let grants = SharedCameraGrants::from(BTreeMap::from([
        (wrist.clone(), camera("wrist-room")),
        (overview.clone(), camera("overview-room")),
    ]));
    let initial = grants.snapshot();
    let _ = grants.replace(BTreeMap::from([(wrist.clone(), camera("wrist-room"))]));
    assert!(initial[&overview].revoked.load(Ordering::Acquire));
    assert!(!initial[&wrist].revoked.load(Ordering::Acquire));
    let _ = grants.replace(BTreeMap::from([
        (wrist, camera("wrist-room")),
        (overview.clone(), camera("overview-room")),
    ]));
    assert!(initial[&overview].revoked.load(Ordering::Acquire));
    assert!(!grants.snapshot()[&overview].revoked.load(Ordering::Acquire));
    Ok(())
}

#[test]
fn losing_a_role_revokes_exactly_what_that_role_granted() -> anyhow::Result<()> {
    use crate::web::SharedCameraRole::{Publish, PublishAndWatch, Watch};
    let overview = CameraName::try_from("overview")?;
    let camera = |role| SharedCameraRoom {
        room: "overview-room".into(),
        role,
        recording_notice: SharedRecordingNotice::default(),
    };
    let lost_publisher = [("overview-room".to_owned(), overview.clone())];
    let grants = SharedCameraGrants::from(BTreeMap::from([(overview.clone(), camera(Publish))]));
    let gained_watch = grants.replace(BTreeMap::from([(
        overview.clone(),
        camera(PublishAndWatch),
    )]));
    assert_eq!(gained_watch, []);
    let watching = grants.snapshot();
    assert_eq!(
        grants.replace(BTreeMap::from([(overview.clone(), camera(Publish))])),
        []
    );
    assert!(
        watching[&overview].revoked.load(Ordering::Acquire),
        "Viewers lose the feed"
    );
    let surviving = grants.snapshot();
    assert!(
        !surviving[&overview].revoked.load(Ordering::Acquire),
        "the replacement publish grant is usable"
    );
    assert_eq!(
        grants.replace(BTreeMap::from([(overview.clone(), camera(Watch))])),
        lost_publisher
    );
    assert!(
        !surviving[&overview].revoked.load(Ordering::Acquire),
        "the surviving grant stays usable across the publish-to-watch transition"
    );
    assert_eq!(grants.replace(BTreeMap::new()), []);
    assert!(
        surviving[&overview].revoked.load(Ordering::Acquire),
        "removal revokes the surviving watch grant"
    );
    assert_eq!(
        grants.replace(BTreeMap::from([(overview.clone(), camera(Watch))])),
        []
    );
    let replacement = grants.snapshot();
    assert!(
        !replacement[&overview].revoked.load(Ordering::Acquire),
        "a re-added camera issues a fresh usable grant"
    );
    assert!(
        surviving[&overview].revoked.load(Ordering::Acquire),
        "the removal does not resurrect the replaced grant"
    );
    Ok(())
}

#[tokio::test]
async fn connected_viewer_survives_original_deadline_but_lost_presence_expires()
-> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let credentials = Credentials::from_values([
        Some(format!("http://{}", listener.local_addr()?)),
        Some("fixture-key".into()),
        Some("fixture-secret".into()),
    ])?;
    let (sender, mut removals) = tokio::sync::mpsc::unbounded_channel();
    let connected = Arc::new(AtomicBool::new(true));
    let (checked, mut checks) = tokio::sync::mpsc::unbounded_channel();
    let routes = removal_service(sender, Arc::new(tokio::sync::Notify::new())).route(
        "/twirp/livekit.RoomService/GetParticipant",
        post(move || {
            let status = if connected.swap(false, Ordering::Relaxed) {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            };
            let _ = checked.send(status);
            async move { (status, Vec::<u8>::new()) }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, routes).await });
    let database = tempfile::tempdir()?;
    let journal = SharedCameraJournal::recover(
        &tokio::runtime::Handle::current(),
        Arc::new(LocalViewerGrants::open(
            &database.path().join("workspaces.sqlite3"),
        )?),
        credentials.clone(),
    )
    .await?;
    let rooms = BTreeSet::from(["test-controller".into()]);
    let identity = "workspace-viewer-presence";
    journal.record(identity.into(), rooms.clone()).await?;
    let started = Arc::new(tokio::sync::Notify::new());
    let authorization = SessionAuthorization::new({
        let started = started.clone();
        move || {
            started.notify_one();
            std::future::ready(true)
        }
    });
    let viewer = SharedCameraSession::new(authorization, Arc::new([]), journal);
    let watcher = tokio::spawn(watch_shared_viewer(
        credentials,
        viewer,
        rooms,
        identity.into(),
        BTreeMap::new(),
    ));
    started.notified().await;
    // WHY: Advance only between network calls. The first check renews access until
    // minute 19. The failed check at minute 11 must not extend it to minute 21.
    for (minutes, expected) in [(9, StatusCode::OK), (2, StatusCode::SERVICE_UNAVAILABLE)] {
        tokio::time::pause();
        tokio::time::advance(Duration::from_mins(minutes)).await;
        tokio::time::resume();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), checks.recv()).await?,
            Some(expected)
        );
        // WHY: Wait for the watcher to process the response and recheck authorization.
        let _ = started.notified().now_or_never();
        tokio::time::timeout(Duration::from_secs(6), started.notified()).await?;
    }
    tokio::time::pause();
    tokio::time::advance(Duration::from_mins(9)).await;
    tokio::time::resume();
    let removed = next_removal(&mut removals, "Unconfirmed viewer remained connected").await?;
    assert_eq!(removed.identity, identity);
    watcher.await?;
    server.abort();
    Ok(())
}

#[tokio::test]
async fn failed_removal_releases_capacity_only_after_confirmed_absence() -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let credentials = Credentials::from_values([
        Some(format!("http://{}", listener.local_addr()?)),
        Some("fixture-key".into()),
        Some("fixture-secret".into()),
    ])?;
    let (sender, mut checks) = tokio::sync::mpsc::unbounded_channel();
    let (answer, replies) = tokio::sync::mpsc::unbounded_channel();
    let replies = Arc::new(tokio::sync::Mutex::new(replies));
    let check_presence = post(move || {
        let replies = Arc::clone(&replies);
        let sender = sender.clone();
        async move {
            let _ = sender.send(());
            if replies.lock().await.recv().await == Some(true) {
                let missing =
                    serde_json::json!({"code":"not_found","msg":"participant does not exist"});
                (StatusCode::NOT_FOUND, Json(missing)).into_response()
            } else {
                StatusCode::SERVICE_UNAVAILABLE.into_response()
            }
        }
    });
    let routes = Router::new()
        .route(
            "/twirp/livekit.RoomService/RemoveParticipant",
            post(|| async { StatusCode::SERVICE_UNAVAILABLE }),
        )
        .route("/twirp/livekit.RoomService/GetParticipant", check_presence);
    let server = tokio::spawn(async move { axum::serve(listener, routes).await });
    let capacity = Arc::new(tokio::sync::Semaphore::new(1));
    let database = tempfile::tempdir()?;
    let journal = SharedCameraJournal::recover(
        &tokio::runtime::Handle::current(),
        Arc::new(LocalViewerGrants::open(
            &database.path().join("workspaces.sqlite3"),
        )?),
        credentials.clone(),
    )
    .await?;
    let rooms = BTreeSet::from(["room".to_owned()]);
    journal.record("viewer".into(), rooms.clone()).await?;
    let started = Arc::new(tokio::sync::Notify::new());
    let authorization = SessionAuthorization::new({
        let first = AtomicBool::new(true);
        let started = started.clone();
        move || {
            started.notify_one();
            std::future::ready(first.swap(false, Ordering::Relaxed))
        }
    });
    let viewer = SharedCameraSession::new(
        authorization,
        Arc::new([capacity.clone().acquire_owned().await?]),
        journal,
    );
    let cleanup = tokio::spawn(watch_shared_viewer(
        credentials,
        viewer,
        rooms,
        "viewer".into(),
        BTreeMap::new(),
    ));
    started.notified().await;
    tokio::time::pause();
    tokio::time::advance(SHARED_VIEWER_JOIN_WINDOW).await;
    tokio::time::resume();
    for absent in [false, true] {
        tokio::time::timeout(Duration::from_secs(10), checks.recv())
            .await?
            .context("expected a presence check")?;
        assert_eq!(capacity.available_permits(), 0);
        answer.send(absent)?;
    }
    tokio::time::timeout(Duration::from_secs(5), cleanup).await??;
    assert_eq!(capacity.available_permits(), 1);
    server.abort();
    Ok(())
}

#[tokio::test]
async fn recovery_coalesces_abandoned_grants_and_waits_out_the_join_window() -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let credentials = Credentials::from_values([
        Some(format!("http://{}", listener.local_addr()?)),
        Some("fixture-key".into()),
        Some("fixture-secret".into()),
    ])?;
    let (sender, mut checks) = tokio::sync::mpsc::unbounded_channel();
    let routes = Router::new().route(
        "/twirp/livekit.RoomService/ListParticipants",
        post(move || {
            let _ = sender.send(());
            async { Vec::<u8>::new() }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, routes).await });
    let database = tempfile::tempdir()?;
    let grants = Arc::new(LocalViewerGrants::open(
        &database.path().join("workspaces.sqlite3"),
    )?);
    // WHY: The incident involved 605 grants across 1,252 room assignments on 20 robots.
    for index in 0..605 {
        let count = if index < 42 { 3 } else { 2 };
        let rooms = (0..count)
            .map(|offset| format!("room-{}", (index + offset) % 40))
            .collect();
        grants.record(format!("viewer-{index}"), rooms).await?;
    }
    let _journal = SharedCameraJournal::recover(
        &tokio::runtime::Handle::current(),
        grants.clone(),
        credentials,
    )
    .await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        for _ in 0..40 {
            checks.recv().await.context("missing room lookup")?;
        }
        anyhow::Ok(())
    })
    .await??;
    assert_eq!(grants.pending().await?.len(), 605);
    tokio::time::pause();
    tokio::time::advance(SHARED_VIEWER_JOIN_WINDOW).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(15), async {
        while !grants.pending().await?.is_empty() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        anyhow::Ok(())
    })
    .await??;
    assert_eq!(checks.len(), 40, "one final check per room");
    server.abort();
    Ok(())
}

#[tokio::test]
async fn delayed_camera_revocation_preserves_a_same_second_replacement() -> anyhow::Result<()> {
    #[derive(prost::Message)]
    struct ParticipantJoin {
        #[prost(int64, tag = "17")]
        joined_at_ms: i64,
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let credentials = Credentials::from_values([
        Some(format!("http://{}", listener.local_addr()?)),
        Some("fixture-key".into()),
        Some("fixture-secret".into()),
    ])?;
    let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
    let routes = removal_service(sender, Arc::new(tokio::sync::Notify::new())).route(
        "/twirp/livekit.RoomService/GetParticipant",
        post(|| async {
            ParticipantJoin {
                joined_at_ms: 1_800_000_000_456,
            }
            .encode_to_vec()
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, routes).await });
    let camera = CameraName::try_from("wrist")?;
    let joined = std::time::UNIX_EPOCH + Duration::from_millis(1_800_000_000_456);
    let millisecond = Duration::from_millis(1);
    revoke_publisher(&credentials, "robot", &camera, joined - millisecond).await;
    assert!(received.is_empty());

    revoke_publisher(&credentials, "robot", &camera, joined + millisecond).await;
    let removal = next_removal(&mut received, "former publisher still connected").await?;
    assert_eq!(removal.room, "robot");
    assert_eq!(removal.identity, "wrist");
    assert_eq!(removal.revoke_token_ts, 1_800_000_000);
    server.abort();
    Ok(())
}

#[tokio::test]
async fn recovery_removes_untracked_viewers_including_late_joins_but_keeps_current_grants()
-> anyhow::Result<()> {
    #[derive(prost::Message)]
    struct Participant {
        #[prost(string, tag = "2")]
        identity: String,
    }
    #[derive(prost::Message)]
    struct Participants {
        #[prost(message, repeated, tag = "1")]
        participants: Vec<Participant>,
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let credentials = Credentials::from_values([
        Some(format!("http://{}", listener.local_addr()?)),
        Some("fixture-key".into()),
        Some("fixture-secret".into()),
    ])?;
    let (sender, mut removals) = tokio::sync::mpsc::unbounded_channel();
    let viewer = || format!("workspace-viewer-{}", uuid::Uuid::new_v4().simple());
    let current = viewer();
    let abandoned = viewer();
    let late = viewer();
    let arrivals = [abandoned.clone(), late.clone()].into_iter();
    let snapshots = Arc::new(std::sync::Mutex::new(arrivals));
    let routes = removal_service(sender, Arc::new(tokio::sync::Notify::new())).route(
        "/twirp/livekit.RoomService/ListParticipants",
        post({
            let current = current.clone();
            move || {
                let abandoned = snapshots.lock().unwrap().next().unwrap();
                let participants = [current.clone(), "wrist".into(), abandoned]
                    .into_iter()
                    .map(|identity| Participant { identity })
                    .collect();
                async move { Participants { participants }.encode_to_vec() }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, routes).await });
    let database = tempfile::tempdir()?;
    let grants = Arc::new(LocalViewerGrants::open(
        &database.path().join("workspaces.sqlite3"),
    )?);
    let journal = SharedCameraJournal::recover(
        &tokio::runtime::Handle::current(),
        grants.clone(),
        credentials,
    )
    .await?;
    journal
        .record(current.clone(), BTreeSet::from(["robot".into()]))
        .await?;
    let task = tokio::spawn(async move { journal.recover_room("robot").await });
    assert_eq!(
        next_removal(&mut removals, "untracked viewer stayed connected")
            .await?
            .identity,
        abandoned
    );
    tokio::time::pause();
    tokio::time::advance(SHARED_VIEWER_JOIN_WINDOW).await;
    tokio::time::resume();
    assert_eq!(
        next_removal(&mut removals, "late join was not revoked")
            .await?
            .identity,
        late
    );
    tokio::time::timeout(Duration::from_secs(5), task).await??;
    assert!(removals.is_empty());
    assert_eq!(
        grants.pending().await?,
        [(current, BTreeSet::from(["robot".into()]))]
    );
    server.abort();
    Ok(())
}

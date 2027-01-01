use std::sync::Arc;

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use http_body_util::BodyExt;
use object_store::local::LocalFileSystem;
use recordings::{ArchiveNamespace, Error, RecordingArchive, RecordingLibrary, router};
use tower::ServiceExt as _;

#[tokio::test]
async fn completed_recording_can_be_replayed_off_box_within_its_scope()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let objects = tempfile::tempdir()?;
    let spool = tempfile::tempdir()?;
    let store = Arc::new(LocalFileSystem::new_with_prefix(objects.path())?);
    let groups = ArchiveNamespace::parse("staging/groups")?;
    assert!(matches!(
        groups.open_group("left/recordings", store.clone(), None),
        Err(Error::InvalidArchiveLocation)
    ));
    let left_archive = groups.open_group("left", store.clone(), None)?;
    let right_archive = groups.open_group("right", store, None)?;
    let recording = spool.path().join("recording.mcap");
    {
        let mut writer = mcap::Writer::new(std::fs::File::create(&recording)?)?;
        writer.finish()?;
    }
    let bytes = std::fs::read(&recording)?;
    let incomplete = spool.path().join("incomplete.mcap");
    std::fs::write(&incomplete, &bytes[..bytes.len() - 8])?;
    assert!(matches!(
        left_archive.upload("incomplete", &incomplete).await,
        Err(Error::IncompleteArchive)
    ));
    assert!(left_archive.recordings().await?.is_empty());
    left_archive.upload("take", &recording).await?;
    std::fs::remove_file(recording)?;
    let request = || {
        Request::builder()
            .uri("/recordings/take/recording.mcap")
            .header(header::RANGE, "bytes=0-7")
            .body(Body::empty())
    };
    let left = RecordingLibrary::new(spool.path()).with_archive(Some(left_archive));
    let right = RecordingLibrary::new(spool.path()).with_archive(Some(right_archive));
    assert!(left.contains("take").await?);
    assert!(!right.contains("take").await?);
    let left_router = router(left);
    let right_router = router(right);
    let listing = left_router
        .clone()
        .oneshot(Request::builder().uri("/recordings").body(Body::empty())?)
        .await?;
    assert_eq!(listing.headers()["x-rua-archive-status"], "ok");
    let listing: serde_json::Value =
        serde_json::from_slice(&listing.into_body().collect().await?.to_bytes())?;
    assert_eq!(
        listing["recordings"],
        serde_json::json!([{"name":"take","mcapPath":"take/recording.mcap","sizeBytes":bytes.len()}])
    );
    let deletion = left_router
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/recordings/take")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(deletion.status(), StatusCode::CONFLICT);
    let response = left_router.clone().oneshot(request()?).await?;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response.headers()[header::CONTENT_RANGE],
        format!("bytes 0-7/{}", bytes.len())
    );
    assert_eq!(response.into_body().collect().await?.to_bytes(), bytes[..8]);
    assert_archive_ranges(&left_router, &bytes).await?;
    let response = left_router
        .oneshot(
            Request::builder()
                .method("HEAD")
                .uri("/recordings/take/recording.mcap")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(
        response.headers()[header::CONTENT_LENGTH],
        bytes.len().to_string()
    );
    assert_eq!(response.into_body().collect().await?.to_bytes().len(), 0);
    assert_eq!(
        right_router.oneshot(request()?).await?.status(),
        StatusCode::NOT_FOUND
    );
    Ok(())
}

async fn assert_archive_ranges(
    left_router: &axum::Router,
    bytes: &[u8],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let request = |requested: String| {
        Request::builder()
            .uri("/recordings/take/recording.mcap")
            .header(header::RANGE, requested)
            .body(Body::empty())
    };
    for requested in [
        "bytes=-8".to_owned(),
        format!("bytes={}-", bytes.len() - 8),
        format!("bytes={}-{}", bytes.len() - 8, bytes.len() + 8),
    ] {
        let response = left_router.clone().oneshot(request(requested)?).await?;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response.headers()[header::CONTENT_RANGE],
            format!(
                "bytes {}-{}/{}",
                bytes.len() - 8,
                bytes.len() - 1,
                bytes.len()
            )
        );
        assert_eq!(
            response.into_body().collect().await?.to_bytes(),
            bytes[bytes.len() - 8..]
        );
    }
    for requested in [
        "bytes=3-1".to_owned(),
        format!("bytes={}-{}", bytes.len(), bytes.len() + 1),
        format!("bytes={}-", bytes.len()),
    ] {
        let response = left_router.clone().oneshot(request(requested)?).await?;
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            response.headers()[header::CONTENT_RANGE],
            format!("bytes */{}", bytes.len())
        );
    }
    Ok(())
}

#[tokio::test]
async fn an_unresponsive_archive_leaves_local_recordings_listed()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let store = object_store::azure::MicrosoftAzureBuilder::new()
        .with_account("staging")
        .with_container_name("recordings")
        .with_endpoint(format!("http://{}", listener.local_addr()?))
        .with_allow_http(true)
        .with_bearer_token_authorization("test")
        .build()?;
    let archive = RecordingArchive::new(Arc::new(store), "staging/groups/left")?;
    let spool = tempfile::tempdir()?;
    let local_recording = spool.path().join("local");
    std::fs::create_dir(&local_recording)?;
    std::fs::write(local_recording.join("recording.mcap"), b"local data")?;
    let recording_routes = router(RecordingLibrary::new(spool.path()).with_archive(Some(archive)));
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        recording_routes
            .clone()
            .oneshot(Request::builder().uri("/recordings").body(Body::empty())?),
    )
    .await??;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-rua-archive-status"], "unavailable");
    let listing: serde_json::Value =
        serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
    assert_eq!(listing["recordings"][0]["name"], "local");
    let deletion = recording_routes
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/recordings/local")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(deletion.status(), StatusCode::NO_CONTENT);
    assert!(!local_recording.exists());
    let missing = recording_routes
        .oneshot(
            Request::builder()
                .uri("/recordings/missing/recording.mcap")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(missing.status(), StatusCode::SERVICE_UNAVAILABLE);
    Ok(())
}

#[tokio::test]
async fn large_trace_archives_accept_new_segments_and_preserve_retries()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let objects = tempfile::tempdir()?;
    let spool = tempfile::tempdir()?;
    let store = Arc::new(LocalFileSystem::new_with_prefix(objects.path())?);
    let archive = RecordingArchive::new(store, "staging/left")?.traces();
    let full_control_group = objects.path().join("staging/left/traces/arm");
    std::fs::create_dir_all(&full_control_group)?;
    let existing = "a".repeat(64);
    let incoming = "b".repeat(64);
    std::fs::File::create(full_control_group.join(format!("controller-{existing}-trace.jsonl")))?
        .set_len(1024 * 1024 * 1024)?;
    let segment = spool.path().join("controller-trace.jsonl");
    std::fs::write(&segment, b"{\"cycle\":1}\n")?;
    archive.upload("arm", &incoming, &segment).await?;
    archive.upload("arm", &incoming, &segment).await?;
    assert!(matches!(
        archive.upload("arm", &existing, &segment).await,
        Err(recordings::Error::IncompleteArchive)
    ));
    archive.upload("other-arm", &incoming, &segment).await?;
    assert_eq!(archive.files().await?.len(), 3);
    Ok(())
}

#[derive(Debug)]
struct ReceiptDirectory(std::path::PathBuf);

#[async_trait::async_trait]
impl recordings::ArchiveObserver for ReceiptDirectory {
    async fn stored(&self, receipt: recordings::ArchiveReceipt<'_>) -> std::io::Result<()> {
        let name = match receipt.entry {
            recordings::ArchiveEntry::Recording(name) => name.to_owned(),
            recordings::ArchiveEntry::Trace { id, .. } => id,
        };
        tokio::fs::write(
            self.0.join(receipt.storage_id).join(name),
            format!("{} {} {}", receipt.key, receipt.size_bytes, receipt.sha256),
        )
        .await
    }
}

#[tokio::test]
async fn archive_retries_restore_missing_receipts_before_acknowledging()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use sha2::{Digest, Sha256};
    let objects = tempfile::tempdir()?;
    let spool = tempfile::tempdir()?;
    let receipts = spool.path().join("receipts");
    let store = Arc::new(LocalFileSystem::new_with_prefix(objects.path())?);
    let archive = ArchiveNamespace::parse("staging/groups")?.open_group(
        "left",
        store,
        Some(Arc::new(ReceiptDirectory(receipts.clone()))),
    )?;
    let file = spool.path().join("capture.mcap");
    mcap::Writer::new(std::fs::File::create(&file)?)?.finish()?;
    let bytes = std::fs::read(&file)?;
    let digest = hex::encode(Sha256::digest(&bytes));
    assert!(archive.upload("take", &file).await.is_err());
    assert!(
        archive
            .traces()
            .upload("arm", &digest, &file)
            .await
            .is_err()
    );
    let receipts = receipts.join("left");
    std::fs::create_dir_all(&receipts)?;
    archive.upload("take", &file).await?;
    archive.traces().upload("arm", &digest, &file).await?;
    assert_eq!(
        std::fs::read_to_string(receipts.join("take"))?,
        format!(
            "staging/groups/left/recordings/take/recording.mcap {} {digest}",
            bytes.len()
        )
    );
    assert_eq!(
        std::fs::read_to_string(receipts.join(format!("archive-arm-m{digest}")))?,
        format!(
            "staging/groups/left/traces/arm/controller-{digest}-trace.mcap {} {digest}",
            bytes.len()
        )
    );
    Ok(())
}

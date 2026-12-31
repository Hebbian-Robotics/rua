use std::sync::Arc;

use anyhow::{Context, ensure};
use object_store::aws::AmazonS3Builder;
use recordings::RecordingArchive;

use crate::RecordingArchiveFactory;

pub(super) fn from_environment() -> anyhow::Result<Option<RecordingArchiveFactory>> {
    let Some(location) = std::env::var_os("RUA_RECORDING_ARCHIVE") else {
        return Ok(None);
    };
    // WHY: URL parsing would resolve ".." before the archive can reject it.
    let location = location
        .to_str()
        .and_then(|value| value.strip_prefix("s3://"))
        .context("Expected s3://bucket or s3://bucket/prefix")?;
    let location = location.strip_suffix('/').unwrap_or(location);
    let (bucket, namespace) = match location.split_once('/') {
        Some((bucket, prefix)) => (bucket, format!("{prefix}/groups")),
        None => (location, "groups".to_owned()),
    };
    ensure!(
        bucket.split('.').all(|label| !label.is_empty()
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')),
        "Invalid S3 bucket name"
    );
    let store = Arc::new(
        AmazonS3Builder::from_env()
            .with_bucket_name(bucket)
            .build()?,
    );
    // WHY: A server can start with no groups to open the archive.
    RecordingArchive::new(store.clone(), &namespace)?;
    Ok(Some(Arc::new(move |storage_id| {
        Ok(RecordingArchive::new(
            store.clone(),
            &format!("{namespace}/{storage_id}"),
        )?)
    })))
}

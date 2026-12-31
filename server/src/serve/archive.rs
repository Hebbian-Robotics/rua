use std::sync::Arc;

use anyhow::{Context, ensure};
use object_store::aws::AmazonS3Builder;
use recordings::ArchiveNamespace;

use crate::RecordingArchiveFactory;

struct S3ArchiveLocation<'a> {
    bucket: &'a str,
    groups: ArchiveNamespace,
}

impl<'a> S3ArchiveLocation<'a> {
    fn parse(location: &'a str) -> anyhow::Result<Self> {
        // WHY: URL parsing would resolve ".." before the archive can reject it.
        let path = location
            .strip_prefix("s3://")
            .context("Expected s3://bucket or s3://bucket/prefix")?;
        let path = path.strip_suffix('/').unwrap_or(path);
        let (bucket, groups) = match path.split_once('/') {
            Some((bucket, prefix)) => (bucket, ArchiveNamespace::parse(prefix)?.join("groups")?),
            None => (path, ArchiveNamespace::parse("groups")?),
        };
        ensure!(
            bucket.split('.').all(|label| !label.is_empty()
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')),
            "Invalid S3 bucket name"
        );
        Ok(Self { bucket, groups })
    }
}

pub(super) fn from_environment() -> anyhow::Result<Option<RecordingArchiveFactory>> {
    let Some(location) = std::env::var_os("RUA_RECORDING_ARCHIVE") else {
        return Ok(None);
    };
    let S3ArchiveLocation { bucket, groups } =
        S3ArchiveLocation::parse(location.to_str().context("Expected a UTF-8 archive URL")?)?;
    let store = Arc::new(
        AmazonS3Builder::from_env()
            .with_bucket_name(bucket)
            .build()?,
    );
    Ok(Some(Arc::new(move |storage_id| {
        Ok(groups.clone().join(storage_id)?.open(store.clone()))
    })))
}

use std::sync::Arc;

use anyhow::{Context, ensure};
use object_store::{ObjectStore, aws::AmazonS3Builder};
use recordings::{ArchiveNamespace, ArchiveObserver};

use crate::RecordingArchiveFactory;

pub struct RecordingArchiveStorage {
    store: Arc<dyn ObjectStore>,
    bucket: String,
    groups: ArchiveNamespace,
}

impl RecordingArchiveStorage {
    pub fn new(store: Arc<dyn ObjectStore>, bucket: String, prefix: &str) -> anyhow::Result<Self> {
        let groups = if prefix.is_empty() {
            ArchiveNamespace::parse("groups")?
        } else {
            ArchiveNamespace::parse(prefix)?.join("groups")?
        };
        Ok(Self {
            store,
            bucket,
            groups,
        })
    }

    pub fn s3_from_environment() -> anyhow::Result<Option<Self>> {
        std::env::var_os("RUA_RECORDING_ARCHIVE")
            .map(|location| Self::s3(location.to_str().context("Expected a UTF-8 archive URL")?))
            .transpose()
            .context("Cannot configure RUA_RECORDING_ARCHIVE")
    }

    fn s3(location: &str) -> anyhow::Result<Self> {
        // WHY: URL parsing would resolve ".." before the archive can reject it.
        let path = location
            .strip_prefix("s3://")
            .context("Expected s3://bucket or s3://bucket/prefix")?;
        let (bucket, prefix) = path.split_once('/').unwrap_or((path, ""));
        ensure!(
            bucket.split('.').all(|label| !label.is_empty()
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')),
            "Invalid S3 bucket name"
        );
        ensure!(prefix != "/", "Invalid S3 archive prefix");
        let store = AmazonS3Builder::from_env()
            .with_bucket_name(bucket)
            .build()?;
        Self::new(
            Arc::new(store),
            bucket.to_owned(),
            prefix.strip_suffix('/').unwrap_or(prefix),
        )
    }

    #[must_use]
    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    #[must_use]
    pub fn prefix(&self) -> &str {
        self.groups
            .as_path()
            .as_ref()
            .rsplit_once('/')
            .map_or("", |(prefix, _)| prefix)
    }

    pub async fn verify(&self) -> anyhow::Result<()> {
        self.store
            .list_with_delimiter(Some(self.groups.as_path()))
            .await?;
        Ok(())
    }

    #[must_use]
    pub fn into_factory(
        self,
        observer: Option<Arc<dyn ArchiveObserver>>,
    ) -> RecordingArchiveFactory {
        Arc::new(move |storage_id| {
            let mut archive = self
                .groups
                .clone()
                .join(storage_id)?
                .open(self.store.clone());
            if let Some(observer) = &observer {
                archive = archive.with_observer(observer.clone());
            }
            Ok(archive)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, OnceLock};

    use object_store::memory::InMemory;
    use recordings::{ArchiveObserver, ArchiveReceipt};

    use super::RecordingArchiveStorage;

    #[derive(Debug, Default)]
    struct Receipt(OnceLock<String>);

    #[async_trait::async_trait]
    impl ArchiveObserver for Receipt {
        async fn stored(&self, receipt: ArchiveReceipt<'_>) -> std::io::Result<()> {
            self.0.set(receipt.key.to_owned()).unwrap();
            Ok(())
        }
    }

    #[tokio::test]
    async fn observer_receives_the_namespaced_group_recording_key() -> anyhow::Result<()> {
        let storage = RecordingArchiveStorage::new(
            Arc::new(InMemory::new()),
            "recordings".to_owned(),
            "staging/site",
        )?;
        storage.verify().await?;
        assert_eq!(storage.prefix(), "staging/site");
        let receipt = Arc::new(Receipt::default());
        let open = storage.into_factory(Some(receipt.clone()));
        let recording = tempfile::NamedTempFile::new()?;
        mcap::Writer::new(recording.as_file())?.finish()?;
        open("left")?.upload("take", recording.path()).await?;
        assert_eq!(
            receipt.0.get().map(String::as_str),
            Some("staging/site/groups/left/recordings/take/recording.mcap")
        );
        assert!(open("right")?.recordings().await?.is_empty());
        Ok(())
    }
}

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use futures_util::{Stream, StreamExt, TryStreamExt, stream};
use object_store::azure::MicrosoftAzureBuilder;
use object_store::path::Path as ObjectPath;
use object_store::{
    GetOptions, GetResult, ObjectStore, ObjectStoreExt, RetryConfig, WriteMultipart,
};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::{Error, Recording};

const MCAP_MAGIC: [u8; 8] = *b"\x89MCAP0\r\n";
const CHUNK_BYTES: usize = 4 * 1024 * 1024;
const UPLOAD_TIMEOUT: Duration = Duration::from_mins(15);
pub const TRACE_QUOTA_BYTES: u64 = 512 * 1024 * 1024;
const LIST_CACHE_DURATION: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct RecordingArchive {
    store: Arc<dyn ObjectStore>,
    prefix: ObjectPath,
    listing: ListingCache<Recording>,
    trace_listing: ListingCache<hebbian_contracts::TraceFile>,
    request_timeout: Duration,
}

type ListingCache<Entry> = Arc<tokio::sync::Mutex<Option<ArchiveListing<Entry>>>>;

#[derive(Debug)]
struct ArchiveListing<Entry> {
    expires_at: tokio::time::Instant,
    entries: Vec<Entry>,
}

async fn cached_listing<Entry: Clone>(
    cache: &ListingCache<Entry>,
    fetch: impl Future<Output = Result<Vec<Entry>, Error>>,
) -> Result<Vec<Entry>, Error> {
    let mut listing = cache.lock().await;
    if let Some(cached) = listing
        .as_ref()
        .filter(|cached| cached.expires_at > tokio::time::Instant::now())
    {
        return Ok(cached.entries.clone());
    }
    let entries = fetch.await?;
    *listing = Some(ArchiveListing {
        expires_at: tokio::time::Instant::now() + LIST_CACHE_DURATION,
        entries: entries.clone(),
    });
    Ok(entries)
}

#[derive(Debug, Clone)]
pub struct TraceArchive {
    store: Arc<dyn ObjectStore>,
    prefix: ObjectPath,
    listing: ListingCache<hebbian_contracts::TraceFile>,
}

impl TraceArchive {
    fn key(&self, arm: &str, digest: &str) -> Result<ObjectPath, Error> {
        if !valid_segment(arm) || !valid_digest(digest) {
            return Err(Error::NotFound);
        }
        Ok(self
            .prefix
            .clone()
            .join(arm)
            .join(format!("controller-{digest}-trace.jsonl")))
    }

    pub async fn files(&self) -> Result<Vec<hebbian_contracts::TraceFile>, Error> {
        tokio::time::timeout(
            ARCHIVE_REQUEST_TIMEOUT,
            cached_listing(&self.listing, async {
                let mut objects = self.store.list(Some(&self.prefix));
                let mut files = Vec::new();
                while let Some(object) = objects.try_next().await? {
                    let Some(mut parts) = object.location.prefix_match(&self.prefix) else {
                        continue;
                    };
                    let (Some(arm), Some(name), None) = (parts.next(), parts.next(), parts.next())
                    else {
                        continue;
                    };
                    let arm = arm.as_ref();
                    let name = name.as_ref();
                    let Some(digest) = name
                        .strip_prefix("controller-")
                        .and_then(|value| value.strip_suffix("-trace.jsonl"))
                        .filter(|digest| valid_segment(arm) && valid_digest(digest))
                    else {
                        continue;
                    };
                    let modified_unix_seconds = std::time::SystemTime::from(object.last_modified)
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0.0, |duration| duration.as_secs_f64());
                    files.push(hebbian_contracts::TraceFile {
                        id: format!("archive-{arm}-{digest}"),
                        name: name.to_owned(),
                        size_bytes: object.size,
                        modified_unix_seconds,
                    });
                }
                Ok(files)
            }),
        )
        .await
        .map_err(|_| Error::ArchiveReadTimedOut)?
    }

    pub async fn download(&self, id: &str) -> Result<GetResult, Error> {
        let (arm, digest) = id
            .strip_prefix("archive-")
            .and_then(|value| value.rsplit_once('-'))
            .ok_or(Error::NotFound)?;
        let key = self.key(arm, digest)?;
        tokio::time::timeout(ARCHIVE_REQUEST_TIMEOUT, self.store.get(&key))
            .await
            .map_err(|_| Error::ArchiveReadTimedOut)?
            .map_err(map_store_error)
    }

    pub async fn upload(&self, arm: &str, digest: &str, path: &Path) -> Result<(), Error> {
        let key = self.key(arm, digest)?;
        tokio::time::timeout(Duration::from_secs(45), async {
            match self.store.head(&key).await {
                Ok(_) => return Ok(()),
                Err(object_store::Error::NotFound { .. }) => {}
                Err(error) => return Err(error.into()),
            }
            let file = File::open(path).await?;
            let bytes = file.metadata().await?.len();
            let prefix = self.prefix.clone().join(arm);
            let mut objects = self.store.list(Some(&prefix));
            let mut stored = bytes;
            while let Some(object) = objects.try_next().await? {
                stored = stored.saturating_add(object.size);
                if stored > TRACE_QUOTA_BYTES {
                    return Err(Error::TraceQuotaExceeded);
                }
            }
            if stored > TRACE_QUOTA_BYTES {
                return Err(Error::TraceQuotaExceeded);
            }
            upload_file(&*self.store, &key, file, bytes).await?;
            *self.listing.lock().await = None;
            Ok(())
        })
        .await
        .map_err(|_| Error::ArchiveTimedOut)?
    }
}

const ARCHIVE_REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
const ARCHIVE_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(3);

pub fn archive_read_stream(
    result: GetResult,
) -> impl Stream<Item = std::io::Result<Bytes>> + Send + Unpin {
    Box::pin(stream::unfold(Some(result.into_stream()), |input| async {
        let mut input = input?;
        match tokio::time::timeout(ARCHIVE_STREAM_IDLE_TIMEOUT, input.next()).await {
            Ok(Some(chunk)) => Some((chunk.map_err(std::io::Error::other), Some(input))),
            Ok(None) => None,
            Err(error) => Some((
                Err(std::io::Error::new(std::io::ErrorKind::TimedOut, error)),
                None,
            )),
        }
    }))
}

impl RecordingArchive {
    pub fn azure(account: &str, container: &str, namespace: &str) -> Result<Self, Error> {
        let is_storage_name = |value: &str| {
            !value.is_empty()
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        };
        if !is_storage_name(account) || !is_storage_name(container) {
            return Err(Error::InvalidArchiveLocation);
        }
        let store = MicrosoftAzureBuilder::new()
            .with_account(account)
            .with_container_name(container)
            .with_credential_type("managed_identity")
            .with_retry(RetryConfig {
                max_retries: 3,
                retry_timeout: Duration::from_secs(25),
                ..RetryConfig::default()
            })
            .build()?;
        Self::new(Arc::new(store), namespace)
    }

    pub fn new(store: Arc<dyn ObjectStore>, namespace: &str) -> Result<Self, Error> {
        if namespace.is_empty() || !namespace.split('/').all(valid_segment) {
            return Err(Error::InvalidArchiveLocation);
        }
        Ok(Self {
            store,
            prefix: ObjectPath::from_iter(namespace.split('/')),
            listing: Arc::default(),
            trace_listing: Arc::default(),
            request_timeout: ARCHIVE_REQUEST_TIMEOUT,
        })
    }

    #[must_use]
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    fn key(&self, name: &str) -> Result<ObjectPath, Error> {
        if !valid_segment(name) {
            return Err(Error::NotFound);
        }
        Ok(self
            .prefix
            .clone()
            .join("recordings")
            .join(name)
            .join("recording.mcap"))
    }

    pub async fn upload(&self, name: &str, path: &Path) -> Result<(), Error> {
        tokio::time::timeout(UPLOAD_TIMEOUT, self.upload_completed(name, path))
            .await
            .map_err(|_| Error::ArchiveTimedOut)??;
        *self.listing.lock().await = None;
        Ok(())
    }

    async fn upload_completed(&self, name: &str, path: &Path) -> Result<(), Error> {
        let key = self.key(name)?;
        let mut file = File::open(path).await?;
        let bytes = file.metadata().await?.len();
        if bytes <= 2 * MCAP_MAGIC.len() as u64 {
            return Err(Error::IncompleteArchive);
        }
        let mut signature = [0; MCAP_MAGIC.len()];
        file.read_exact(&mut signature).await?;
        if signature != MCAP_MAGIC {
            return Err(Error::IncompleteArchive);
        }
        file.seek(std::io::SeekFrom::End(-8)).await?;
        file.read_exact(&mut signature).await?;
        if signature != MCAP_MAGIC {
            return Err(Error::IncompleteArchive);
        }
        file.rewind().await?;

        upload_file(&*self.store, &key, file, bytes).await
    }

    #[must_use]
    pub fn traces(&self) -> TraceArchive {
        TraceArchive {
            store: Arc::clone(&self.store),
            prefix: self.prefix.clone().join("traces"),
            listing: Arc::clone(&self.trace_listing),
        }
    }

    pub async fn recordings(&self) -> Result<Vec<Recording>, Error> {
        tokio::time::timeout(
            self.request_timeout,
            cached_listing(&self.listing, self.list_recordings()),
        )
        .await
        .map_err(|_| Error::ArchiveReadTimedOut)?
    }

    async fn list_recordings(&self) -> Result<Vec<Recording>, Error> {
        let prefix = self.prefix.clone().join("recordings");
        let mut objects = self.store.list(Some(&prefix));
        let mut recordings = Vec::new();
        while let Some(object) = objects.try_next().await? {
            let Some(mut parts) = object.location.prefix_match(&prefix) else {
                continue;
            };
            let (Some(name), Some(file), None) = (parts.next(), parts.next(), parts.next()) else {
                continue;
            };
            if file.as_ref() == "recording.mcap" && valid_segment(name.as_ref()) {
                recordings.push(Recording {
                    name: name.as_ref().to_owned(),
                    mcap_path: Some(format!("{}/recording.mcap", name.as_ref())),
                    size_bytes: object.size,
                });
            }
        }
        recordings.sort_by(|left, right| right.name.cmp(&left.name));
        Ok(recordings)
    }

    pub async fn get(&self, name: &str, options: GetOptions) -> Result<GetResult, Error> {
        let key = self.key(name)?;
        tokio::time::timeout(self.request_timeout, self.store.get_opts(&key, options))
            .await
            .map_err(|_| Error::ArchiveReadTimedOut)?
            .map_err(map_store_error)
    }
}

fn map_store_error(error: object_store::Error) -> Error {
    // Preserve all other storage errors, including variants added upstream.
    #[allow(clippy::wildcard_enum_match_arm)]
    match error {
        object_store::Error::NotFound { .. } => Error::NotFound,
        error => Error::Archive(error),
    }
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

async fn upload_file(
    store: &dyn ObjectStore,
    key: &ObjectPath,
    file: File,
    bytes: u64,
) -> Result<(), Error> {
    let mut upload =
        WriteMultipart::new_with_chunk_size(store.put_multipart(key).await?, CHUNK_BYTES);
    if let Err(error) = stream_archive(file, &mut upload, bytes).await {
        let _ = upload.abort().await;
        return Err(error);
    }
    upload.finish().await?;
    Ok(())
}

async fn stream_archive(
    mut file: File,
    upload: &mut WriteMultipart,
    size_bytes: u64,
) -> Result<(), Error> {
    let mut bytes_written = 0;
    let mut buffer = vec![0; CHUNK_BYTES];
    loop {
        let count = file.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        bytes_written += count as u64;
        upload.wait_for_capacity(2).await?;
        upload.write(&buffer[..count]);
    }
    if bytes_written != size_bytes {
        return Err(Error::IncompleteArchive);
    }
    Ok(())
}

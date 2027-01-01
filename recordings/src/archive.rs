use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use futures_util::{Stream, StreamExt, TryStreamExt, stream};
use object_store::path::Path as ObjectPath;
use object_store::{GetOptions, GetResult, ObjectStore, ObjectStoreExt, WriteMultipart};
use sha2::{Digest, Sha256};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::{Error, Recording};

const MCAP_MAGIC: [u8; 8] = *b"\x89MCAP0\r\n";
// CONSTRAINT: Nonfinal S3 multipart parts must be at least five MiB.
const CHUNK_BYTES: usize = 8 * 1024 * 1024;
const UPLOAD_TIMEOUT: Duration = Duration::from_mins(15);
const LIST_CACHE_DURATION: Duration = Duration::from_secs(2);

pub enum ArchiveEntry<'a> {
    Recording(&'a str),
    Trace {
        id: String,
        control_group: &'a str,
        format: TraceFormat,
    },
}

pub struct ArchiveReceipt<'a> {
    pub storage_id: &'a str,
    pub entry: ArchiveEntry<'a>,
    pub key: &'a str,
    pub local_path: &'a Path,
    pub size_bytes: u64,
    pub sha256: &'a str,
}

#[async_trait::async_trait]
pub trait ArchiveObserver: std::fmt::Debug + Send + Sync {
    // INVARIANT: The spool can retry after a stored object loses its acknowledgement.
    async fn stored(&self, receipt: ArchiveReceipt<'_>) -> std::io::Result<()>;
}

#[derive(Debug, Clone)]
struct ObservedGroup {
    storage_id: Arc<str>,
    observer: Arc<dyn ArchiveObserver>,
}

#[derive(Debug, Clone)]
pub struct RecordingArchive {
    store: Arc<dyn ObjectStore>,
    prefix: ObjectPath,
    observed_group: Option<ObservedGroup>,
    listing: ListingCache<Recording>,
    trace_listing: ListingCache<hebbian_contracts::TraceFile>,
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
    observed_group: Option<ObservedGroup>,
    listing: ListingCache<hebbian_contracts::TraceFile>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceFormat {
    Mcap,
    LegacyJsonLines,
}

impl TraceFormat {
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Mcap => "mcap",
            Self::LegacyJsonLines => "jsonl",
        }
    }

    #[must_use]
    pub fn timestamp(name: &str) -> Option<&str> {
        let stem = name.strip_prefix("controller-")?;
        stem.strip_suffix("-trace.mcap")
            .or_else(|| stem.strip_suffix("-trace.jsonl"))
    }

    pub async fn inspect(path: &Path) -> Result<Self, Error> {
        let mut file = File::open(path).await?;
        let bytes = file.metadata().await?.len();
        if bytes == 0 {
            return Err(Error::IncompleteArchive);
        }
        let first = file.read_u8().await?;
        if first == b'{' {
            file.seek(std::io::SeekFrom::End(-1)).await?;
            return if file.read_u8().await? == b'\n' {
                Ok(Self::LegacyJsonLines)
            } else {
                Err(Error::IncompleteArchive)
            };
        }
        // INVARIANT: Only sealed MCAPs may leave the controller spool.
        if bytes < 46 {
            return Err(Error::IncompleteArchive);
        }
        file.rewind().await?;
        let mut signature = [0; 8];
        file.read_exact(&mut signature).await?;
        file.seek(std::io::SeekFrom::End(-37)).await?;
        let mut footer = [0; 37];
        file.read_exact(&mut footer).await?;
        if signature != MCAP_MAGIC
            || footer[0] != 2
            || footer[1..9] != 20_u64.to_le_bytes()
            || footer[29..] != MCAP_MAGIC
        {
            return Err(Error::IncompleteArchive);
        }
        Ok(Self::Mcap)
    }

    fn parse_name(name: &str) -> Option<(Self, &str)> {
        let stem = name.strip_prefix("controller-")?;
        let (digest, format) = stem.split_once("-trace.")?;
        let encoding = match format {
            "mcap" => Self::Mcap,
            "jsonl" => Self::LegacyJsonLines,
            _ => return None,
        };
        valid_digest(digest).then_some((encoding, digest))
    }

    fn id(self, control_group: &str, digest: &str) -> String {
        // WHY: Preserve legacy IDs and choose the correct object without a second storage read.
        let marker = match self {
            Self::Mcap => "m",
            Self::LegacyJsonLines => "",
        };
        format!("archive-{control_group}-{marker}{digest}")
    }
}

impl TraceArchive {
    fn key(
        &self,
        control_group: &str,
        digest: &str,
        format: TraceFormat,
    ) -> Result<ObjectPath, Error> {
        if !valid_segment(control_group) || !valid_digest(digest) {
            return Err(Error::NotFound);
        }
        Ok(self
            .prefix
            .clone()
            .join(control_group)
            .join(format!("controller-{digest}-trace.{}", format.extension())))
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
                    let (Some(control_group), Some(name), None) =
                        (parts.next(), parts.next(), parts.next())
                    else {
                        continue;
                    };
                    let control_group = control_group.as_ref();
                    let name = name.as_ref();
                    let Some((format, digest)) =
                        TraceFormat::parse_name(name).filter(|_| valid_segment(control_group))
                    else {
                        continue;
                    };
                    let modified_unix_seconds = std::time::SystemTime::from(object.last_modified)
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0.0, |duration| duration.as_secs_f64());
                    files.push(hebbian_contracts::TraceFile {
                        id: format.id(control_group, digest),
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
        let (control_group, digest) = id
            .strip_prefix("archive-")
            .and_then(|value| value.rsplit_once('-'))
            .ok_or(Error::NotFound)?;
        let (format, digest) = digest
            .strip_prefix('m')
            .map_or((TraceFormat::LegacyJsonLines, digest), |hex| {
                (TraceFormat::Mcap, hex)
            });
        let key = self.key(control_group, digest, format)?;
        tokio::time::timeout(ARCHIVE_REQUEST_TIMEOUT, self.store.get(&key))
            .await
            .map_err(|_| Error::ArchiveReadTimedOut)?
            .map_err(map_store_error)
    }

    pub async fn upload(
        &self,
        control_group: &str,
        digest: &str,
        path: &Path,
    ) -> Result<(), Error> {
        let format = TraceFormat::inspect(path).await?;
        let key = self.key(control_group, digest, format)?;
        tokio::time::timeout(Duration::from_secs(45), async {
            let file = File::open(path).await?;
            let bytes = file.metadata().await?.len();
            match self.store.head(&key).await {
                Ok(existing) if existing.size == bytes => {}
                Ok(_) => return Err(Error::IncompleteArchive),
                Err(object_store::Error::NotFound { .. }) => {
                    // WHY: The receiver already hashed the trace while staging it.
                    upload_file(&*self.store, &key, file, bytes, None).await?;
                    *self.listing.lock().await = None;
                }
                Err(error) => return Err(error.into()),
            }
            if let Some(group) = &self.observed_group {
                group
                    .observer
                    .stored(ArchiveReceipt {
                        storage_id: &group.storage_id,
                        entry: ArchiveEntry::Trace {
                            id: format.id(control_group, digest),
                            control_group,
                            format,
                        },
                        key: key.as_ref(),
                        local_path: path,
                        size_bytes: bytes,
                        sha256: digest,
                    })
                    .await?;
            }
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

#[derive(Clone)]
pub struct ArchiveNamespace(ObjectPath);

impl ArchiveNamespace {
    pub fn parse(namespace: &str) -> Result<Self, Error> {
        namespace
            .split('/')
            .try_fold(Self(ObjectPath::ROOT), Self::join)
    }

    pub fn join(self, segment: &str) -> Result<Self, Error> {
        if !valid_segment(segment) {
            return Err(Error::InvalidArchiveLocation);
        }
        Ok(Self(self.0.join(segment)))
    }

    #[must_use]
    pub fn as_path(&self) -> &ObjectPath {
        &self.0
    }

    pub fn open_group(
        &self,
        storage_id: &str,
        store: Arc<dyn ObjectStore>,
        observer: Option<Arc<dyn ArchiveObserver>>,
    ) -> Result<RecordingArchive, Error> {
        let prefix = self.clone().join(storage_id)?;
        let observed_group = observer.map(|observer| ObservedGroup {
            storage_id: Arc::from(storage_id),
            observer,
        });
        Ok(prefix.open(store, observed_group))
    }

    fn open(
        self,
        store: Arc<dyn ObjectStore>,
        observed_group: Option<ObservedGroup>,
    ) -> RecordingArchive {
        RecordingArchive {
            store,
            observed_group,
            prefix: self.0,
            listing: Arc::default(),
            trace_listing: Arc::default(),
        }
    }
}

impl RecordingArchive {
    pub fn new(store: Arc<dyn ObjectStore>, namespace: &str) -> Result<Self, Error> {
        Ok(ArchiveNamespace::parse(namespace)?.open(store, None))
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

        let mut checksum = self.observed_group.as_ref().map(|_| Sha256::new());
        upload_file(&*self.store, &key, file, bytes, checksum.as_mut()).await?;
        if let (Some(group), Some(checksum)) = (&self.observed_group, checksum) {
            let digest = hex::encode(checksum.finalize());
            group
                .observer
                .stored(ArchiveReceipt {
                    storage_id: &group.storage_id,
                    entry: ArchiveEntry::Recording(name),
                    key: key.as_ref(),
                    local_path: path,
                    size_bytes: bytes,
                    sha256: &digest,
                })
                .await?;
        }
        Ok(())
    }

    #[must_use]
    pub fn traces(&self) -> TraceArchive {
        TraceArchive {
            store: Arc::clone(&self.store),
            observed_group: self.observed_group.clone(),
            prefix: self.prefix.clone().join("traces"),
            listing: Arc::clone(&self.trace_listing),
        }
    }

    pub async fn recordings(&self) -> Result<Vec<Recording>, Error> {
        tokio::time::timeout(
            ARCHIVE_REQUEST_TIMEOUT,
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
        tokio::time::timeout(ARCHIVE_REQUEST_TIMEOUT, self.store.get_opts(&key, options))
            .await
            .map_err(|_| Error::ArchiveReadTimedOut)?
            .map_err(map_store_error)
    }
}

fn map_store_error(error: object_store::Error) -> Error {
    // WHY: Preserve all other storage errors, including variants added upstream.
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
    checksum: Option<&mut Sha256>,
) -> Result<(), Error> {
    let mut upload =
        WriteMultipart::new_with_chunk_size(store.put_multipart(key).await?, CHUNK_BYTES);
    if let Err(error) = stream_archive(file, &mut upload, bytes, checksum).await {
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
    mut checksum: Option<&mut Sha256>,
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
        if let Some(checksum) = checksum.as_deref_mut() {
            checksum.update(&buffer[..count]);
        }
        upload.write(&buffer[..count]);
    }
    if bytes_written != size_bytes {
        return Err(Error::IncompleteArchive);
    }
    Ok(())
}

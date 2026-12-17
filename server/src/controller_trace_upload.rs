use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt as _;
use tonic::{Status, Streaming};

use hebbian_rua_controller_cloud::wire::{
    TraceUploadFrame, TraceUploadReceipt, trace_upload_frame::Message,
};

pub(crate) const MAX_TRACE_BYTES: u64 = 32 * 1024 * 1024;
pub(crate) const MAX_CHUNK_BYTES: usize = 256 * 1024;

use recordings::TRACE_QUOTA_BYTES;

enum LocalPublication {
    Stored,
    QuotaExceeded,
}

pub(crate) async fn receive(
    mut stream: Streaming<TraceUploadFrame>,
    directories: &BTreeMap<String, PathBuf>,
    archive: Option<&recordings::TraceArchive>,
) -> Result<TraceUploadReceipt, Status> {
    let Some(Message::Header(header)) = stream.message().await?.and_then(|frame| frame.message)
    else {
        return Err(Status::invalid_argument(
            "Expected controller trace metadata",
        ));
    };
    let directory = directories
        .get(&header.arm)
        .ok_or_else(|| Status::permission_denied("Arm is not assigned to this trace receiver"))?;
    if !(1..=MAX_TRACE_BYTES).contains(&header.size_bytes) {
        return Err(Status::invalid_argument(
            "Controller trace size is outside the upload limit",
        ));
    }
    let staging_directory = directory.clone();
    let staged = tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&staging_directory)?;
        tempfile::Builder::new()
            .prefix(".controller-trace-")
            .tempfile_in(staging_directory)
    })
    .await
    .map_err(storage_error)?
    .map_err(storage_error)?;
    let mut output = tokio::fs::File::from_std(staged.reopen().map_err(storage_error)?);
    let mut digest = Sha256::new();
    let mut remaining = header.size_bytes;
    let mut last_byte = None;
    while let Some(frame) = stream.message().await? {
        let Some(Message::Chunk(chunk)) = frame.message else {
            return Err(Status::invalid_argument(
                "Expected a controller trace chunk",
            ));
        };
        if chunk.is_empty() || chunk.len() > MAX_CHUNK_BYTES || chunk.len() as u64 > remaining {
            return Err(Status::invalid_argument(
                "Invalid controller trace chunk size",
            ));
        }
        remaining -= chunk.len() as u64;
        last_byte = chunk.last().copied();
        digest.update(&chunk);
        output.write_all(&chunk).await.map_err(storage_error)?;
    }
    if remaining != 0 || last_byte != Some(b'\n') {
        return Err(Status::invalid_argument("Controller trace is incomplete"));
    }
    output.sync_all().await.map_err(storage_error)?;
    drop(output);
    let sha256 = hex::encode(digest.finalize());
    if let Some(archive) = archive {
        archive
            .upload(&header.arm, &sha256, staged.path())
            .await
            .map_err(|error| match error {
                recordings::Error::TraceQuotaExceeded => {
                    Status::resource_exhausted(error.to_string())
                }
                error @ (recordings::Error::NotFound
                | recordings::Error::RecordingInProgress
                | recordings::Error::ArchiveUploadInProgress
                | recordings::Error::ArchivedRecording
                | recordings::Error::InvalidArchiveLocation
                | recordings::Error::IncompleteArchive
                | recordings::Error::ArchiveTimedOut
                | recordings::Error::ArchiveReadTimedOut
                | recordings::Error::Archive(_)
                | recordings::Error::Io(_)
                | recordings::Error::Json(_)
                | recordings::Error::Task(_)) => storage_error(error),
            })?;
        return Ok(TraceUploadReceipt { sha256 });
    }
    let directory = directory.clone();
    let name = format!("controller-{sha256}-trace.jsonl");
    let publication = tokio::task::spawn_blocking(move || {
        publish_local(&directory, &name, header.size_bytes, staged)
    })
    .await
    .map_err(storage_error)?
    .map_err(storage_error)?;
    match publication {
        LocalPublication::Stored => Ok(TraceUploadReceipt { sha256 }),
        LocalPublication::QuotaExceeded => Err(Status::resource_exhausted(
            "Local controller trace storage is full",
        )),
    }
}

fn publish_local(
    directory: &Path,
    name: &str,
    size: u64,
    staged: tempfile::NamedTempFile,
) -> std::io::Result<LocalPublication> {
    let destination = directory.join(name);
    if !destination.try_exists()? {
        let mut stored = 0_u64;
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let entry_name = entry.file_name();
            let is_received_trace = entry_name.to_str().is_some_and(|name| {
                name.strip_prefix("controller-")
                    .and_then(|suffix| suffix.strip_suffix("-trace.jsonl"))
                    .is_some_and(|digest| {
                        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
            });
            if is_received_trace && entry.file_type()?.is_file() {
                stored = stored.saturating_add(entry.metadata()?.len());
            }
        }
        if stored.saturating_add(size) > TRACE_QUOTA_BYTES {
            return Ok(LocalPublication::QuotaExceeded);
        }
        // INVARIANT: Retries are idempotent and cannot overwrite a published segment.
        match staged.persist_noclobber(destination) {
            Ok(_) => {}
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.error),
        }
    }
    // INVARIANT: The controller can discard its copy after this acknowledgement.
    std::fs::File::open(directory)?.sync_all()?;
    Ok(LocalPublication::Stored)
}

fn storage_error(error: impl std::fmt::Display) -> Status {
    tracing::warn!(%error, "Cannot store controller trace");
    Status::unavailable("Controller trace storage is unavailable")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_trace_directory_refuses_new_files_but_acknowledges_retries() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let existing = format!("controller-{}-trace.jsonl", "a".repeat(64));
        std::fs::File::create(directory.path().join(&existing))?.set_len(TRACE_QUOTA_BYTES)?;
        let incoming = format!("controller-{}-trace.jsonl", "b".repeat(64));
        assert!(matches!(
            publish_local(
                directory.path(),
                &incoming,
                1,
                tempfile::NamedTempFile::new_in(directory.path())?
            )?,
            LocalPublication::QuotaExceeded
        ));
        assert!(!directory.path().join(incoming).exists());
        assert!(matches!(
            publish_local(
                directory.path(),
                &existing,
                1,
                tempfile::NamedTempFile::new_in(directory.path())?
            )?,
            LocalPublication::Stored
        ));
        Ok(())
    }
}

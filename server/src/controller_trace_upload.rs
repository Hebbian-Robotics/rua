use std::{collections::BTreeMap, path::PathBuf};

use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt as _;
use tonic::{Status, Streaming};

use crate::controller_grpc::wire::{
    TraceUploadFrame, TraceUploadReceipt, trace_upload_frame::Message,
};

pub(crate) const MAX_TRACE_BYTES: u64 = 32 * 1024 * 1024;
pub(crate) const MAX_CHUNK_BYTES: usize = 256 * 1024;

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
    let sha256 = format!("{:x}", digest.finalize());
    if let Some(archive) = archive {
        archive
            .upload(&header.arm, &sha256, staged.path())
            .await
            .map_err(storage_error)?;
        return Ok(TraceUploadReceipt { sha256 });
    }
    let destination = directory.join(format!("controller-{sha256}-trace.jsonl"));
    // INVARIANT: Retries are idempotent and cannot overwrite a published segment.
    match tokio::task::spawn_blocking(move || staged.persist_noclobber(destination))
        .await
        .map_err(storage_error)?
    {
        Ok(_) => {}
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(storage_error(error)),
    }
    Ok(TraceUploadReceipt { sha256 })
}

fn storage_error(error: impl std::fmt::Display) -> Status {
    tracing::warn!(%error, "Cannot store controller trace");
    Status::unavailable("Controller trace storage is unavailable")
}

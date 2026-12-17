mod archive;
mod library;
mod routes;
mod trace_summary;
pub use archive::{RecordingArchive, TRACE_QUOTA_BYTES, TraceArchive, archive_read_stream};
pub use hebbian_contracts::{Recording, Recordings};
pub use library::{ArchiveStatus, RecordingLibrary};
pub use routes::{router, serve_archive};
pub use trace_summary::{MotorTraceSummary, summarize_motor_trace};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("No such recording")]
    NotFound,
    #[error("Recording is still in progress")]
    RecordingInProgress,
    #[error("The recording is still being archived")]
    ArchiveUploadInProgress,
    #[error("Archived recordings are managed by the storage administrator")]
    ArchivedRecording,
    #[error("Invalid recording archive location")]
    InvalidArchiveLocation,
    #[error("The controller trace archive is full")]
    TraceQuotaExceeded,
    #[error("The recording archive is not complete")]
    IncompleteArchive,
    #[error("Uploading the recording archive timed out")]
    ArchiveTimedOut,
    #[error("Reading the recording archive timed out")]
    ArchiveReadTimedOut,
    #[error(transparent)]
    Archive(#[from] object_store::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Task(#[from] tokio::task::JoinError),
}

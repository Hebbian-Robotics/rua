use crate::{ArchiveStatus, Error, RecordingArchive, RecordingLibrary};
use axum::{
    Json, Router,
    body::Body,
    extract::{Path, State},
    http::{HeaderValue, Method, Request, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use object_store::{GetOptions, GetRange, GetResult};
use tower::ServiceExt;
use tower_http::services::ServeFile;
pub fn router(library: RecordingLibrary) -> Router {
    Router::new()
        .route("/recordings", get(list))
        .route("/recordings/{*path}", get(file).delete(delete))
        .with_state(library)
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = match self {
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::RecordingInProgress | Self::ArchiveUploadInProgress | Self::ArchivedRecording => {
                StatusCode::CONFLICT
            }
            Self::Archive(_) | Self::ArchiveTimedOut | Self::ArchiveReadTimedOut => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            Self::InvalidArchiveLocation
            | Self::IncompleteArchive
            | Self::Io(_)
            | Self::Json(_)
            | Self::Task(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let detail = if matches!(self, Self::Archive(_)) {
            "Recording storage is unavailable".to_owned()
        } else {
            self.to_string()
        };
        (status, Json(serde_json::json!({ "detail": detail }))).into_response()
    }
}
async fn list(State(library): State<RecordingLibrary>) -> Result<impl IntoResponse, Error> {
    let (listed, status) = library.with_archived().await?;
    // WHY: A useful local fallback must not pass as a healthy archive probe.
    let status = match status {
        ArchiveStatus::Ok => "ok",
        ArchiveStatus::Unavailable => "unavailable",
        ArchiveStatus::NotConfigured => "local",
    };
    Ok(([("x-rua-archive-status", status)], Json(listed)))
}
async fn delete(
    State(library): State<RecordingLibrary>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, Error> {
    let archive = library.archive.clone();
    let archive_name = name.clone();
    match tokio::task::spawn_blocking(move || library.delete_recording(&name)).await? {
        Ok(()) => return Ok(StatusCode::NO_CONTENT),
        Err(Error::NotFound) => {}
        Err(error) => return Err(error),
    }
    if let Some(archive) = archive {
        archive
            .get(
                &archive_name,
                GetOptions {
                    head: true,
                    ..GetOptions::default()
                },
            )
            .await?;
        return Err(Error::ArchivedRecording);
    }
    Err(Error::NotFound)
}
async fn file(
    State(library): State<RecordingLibrary>,
    Path(path): Path<String>,
    request: Request<Body>,
) -> Result<Response, Error> {
    let archive = library.archive.clone();
    let archived_name = path.strip_suffix("/recording.mcap").map(str::to_owned);
    let head = request.method() == Method::HEAD;
    let range = request.headers().get(header::RANGE).cloned();
    let local = match tokio::task::spawn_blocking(move || library.recording_file(&path)).await? {
        Ok(path) => serve(path, request).await?,
        Err(Error::NotFound) => Error::NotFound.into_response(),
        Err(error) => return Err(error),
    };
    match (local.status(), archive, archived_name) {
        (StatusCode::NOT_FOUND, Some(archive), Some(name)) => {
            serve_archive(&archive, &name, head, range.as_ref()).await
        }
        _ => Ok(local),
    }
}

pub async fn serve_archive(
    archive: &RecordingArchive,
    name: &str,
    head: bool,
    range: Option<&HeaderValue>,
) -> Result<Response, Error> {
    let mut options = GetOptions {
        head,
        ..GetOptions::default()
    };
    if !head && let Some(raw_range) = range {
        let requested = raw_range.to_str().ok().and_then(parse_range);
        // WHY: The viewer requests bounded byte ranges. One GET returns both
        // the object's size and the selected bytes from the same version.
        let range_error = if let Some(GetRange::Bounded(interval)) = &requested {
            let bounded = GetOptions {
                range: Some(GetRange::Bounded(interval.clone())),
                ..GetOptions::default()
            };
            match archive.get(name, bounded).await {
                Ok(result) => return archive_response(result, false, true),
                Err(error @ Error::Archive(_)) => Some(error),
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        // CONSTRAINT: Azure requires explicit offsets for suffix requests.
        // Failed ranges also need the object size to distinguish 416 from a storage error.
        let metadata = archive
            .get(
                name,
                GetOptions {
                    head: true,
                    ..GetOptions::default()
                },
            )
            .await?
            .meta;
        let Some(interval) = requested
            .and_then(|range| range.as_range(metadata.size).ok())
            .filter(|range| !range.is_empty())
        else {
            return Ok(unsatisfiable_range(metadata.size));
        };
        if let Some(error) = range_error {
            return Err(error);
        }
        options.range = Some(GetRange::Bounded(interval));
        options.if_match = metadata.e_tag;
    }
    let partial = options.range.is_some();
    archive_response(archive.get(name, options).await?, head, partial)
}

fn archive_response(result: GetResult, head: bool, partial: bool) -> Result<Response, Error> {
    if partial && result.range.is_empty() {
        return Ok(unsatisfiable_range(result.meta.size));
    }
    let range = &result.range;
    let length = if head {
        result.meta.size
    } else {
        range.end - range.start
    };
    let mut response = Response::builder()
        .status(if partial {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, length.to_string());
    if partial {
        response = response.header(
            header::CONTENT_RANGE,
            format!(
                "bytes {}-{}/{}",
                range.start,
                range.end - 1,
                result.meta.size
            ),
        );
    }
    let body = if head {
        Body::empty()
    } else {
        Body::from_stream(crate::archive_read_stream(result))
    };
    response
        .body(body)
        .map_err(std::io::Error::other)
        .map_err(Into::into)
}

fn unsatisfiable_range(size: u64) -> Response {
    (
        StatusCode::RANGE_NOT_SATISFIABLE,
        [(header::CONTENT_RANGE, format!("bytes */{size}"))],
    )
        .into_response()
}

fn parse_range(value: &str) -> Option<GetRange> {
    let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
    if start.is_empty() {
        let length = end.parse::<u64>().ok()?;
        return (length != 0).then_some(GetRange::Suffix(length));
    }
    let start = start.parse::<u64>().ok()?;
    if end.is_empty() {
        return Some(GetRange::Offset(start));
    }
    let end = end.parse::<u64>().ok()?.checked_add(1)?;
    (start < end).then_some(GetRange::Bounded(start..end))
}

async fn serve(path: std::path::PathBuf, request: Request<Body>) -> Result<Response, Error> {
    match ServeFile::new(path).oneshot(request).await {
        Ok(response) => Ok(response.map(Body::new)),
        Err(error) => match error {},
    }
}

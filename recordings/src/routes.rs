use crate::{Error, RecordingArchive, RecordingLibrary, archive::ARCHIVE_READ_TIMEOUT};
use axum::{
    Json, Router,
    body::Body,
    extract::{Path, State},
    http::{HeaderValue, Method, Request, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{StreamExt, stream};
use object_store::{GetOptions, GetRange};
use tower::ServiceExt;
use tower_http::services::ServeFile;
// WHY: The server and offline playback server share the recording library routes.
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
            _ => StatusCode::INTERNAL_SERVER_ERROR,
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
    let archive = library.archive.clone();
    let mut listed = tokio::task::spawn_blocking(move || library.recordings()).await??;
    if let Some(archive) = archive {
        let remote = match tokio::time::timeout(ARCHIVE_READ_TIMEOUT, archive.recordings()).await {
            Ok(Ok(recordings)) => recordings,
            Ok(Err(error)) => {
                tracing::warn!(%error, "Cannot list archived recordings");
                return Ok(Json(listed));
            }
            Err(error) => {
                tracing::warn!(%error, "Listing archived recordings timed out");
                return Ok(Json(listed));
            }
        };
        let mut by_name: std::collections::BTreeMap<_, _> = listed
            .recordings
            .into_iter()
            .map(|recording| (recording.name.clone(), recording))
            .collect();
        for recording in remote {
            if listed.active.as_deref() != Some(recording.name.as_str()) {
                by_name.insert(recording.name.clone(), recording);
            }
        }
        listed.recordings = by_name.into_values().rev().collect();
    }
    Ok(Json(listed))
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

async fn serve_archive(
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
        let metadata = archive
            .get(
                name,
                GetOptions {
                    head: true,
                    ..GetOptions::default()
                },
            )
            .await?;
        let Some(range) = raw_range
            .to_str()
            .ok()
            .and_then(parse_range)
            .and_then(|range| range.as_range(metadata.meta.size).ok())
            .filter(|range| !range.is_empty())
        else {
            return Ok((
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(
                    header::CONTENT_RANGE,
                    format!("bytes */{}", metadata.meta.size),
                )],
            )
                .into_response());
        };
        options.range = Some(GetRange::Bounded(range));
        options.if_match = metadata.meta.e_tag;
    }
    let partial = options.range.is_some();
    let result = archive.get(name, options).await?;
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
        Body::from_stream(stream::unfold(Some(result.into_stream()), |input| async {
            let mut input = input?;
            match tokio::time::timeout(ARCHIVE_READ_TIMEOUT, input.next()).await {
                Ok(Some(chunk)) => Some((chunk.map_err(Error::Archive), Some(input))),
                Ok(None) => None,
                Err(_) => Some((Err(Error::ArchiveReadTimedOut), None)),
            }
        }))
    };
    response
        .body(body)
        .map_err(std::io::Error::other)
        .map_err(Into::into)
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

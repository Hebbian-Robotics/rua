use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};

use super::management::{authorize, management_token};

pub(super) fn trace_archive_routes() -> anyhow::Result<Router> {
    Ok(trace_archive_router(
        management_token()?,
        Arc::new(super::configured_recording_archive),
    ))
}

type ArchiveLookup =
    Arc<dyn Fn(Option<&str>) -> anyhow::Result<Option<recordings::RecordingArchive>> + Send + Sync>;

fn trace_archive_router(token: Arc<str>, lookup: ArchiveLookup) -> Router {
    Router::new()
        .route("/v1/trace-archives/{controller}", get(list_archived_traces))
        .route(
            "/v1/trace-archives/{controller}/{trace}",
            get(read_archived_trace),
        )
        .with_state(lookup)
        .route_layer(middleware::from_fn_with_state(token, authorize))
}

async fn list_archived_traces(
    State(lookup): State<ArchiveLookup>,
    Path(controller): Path<String>,
) -> Response {
    let archive = match controller_trace_archive(&lookup, &controller) {
        Ok(archive) => archive,
        Err(status) => return status.into_response(),
    };
    match archive.files().await {
        Ok(files) => Json(files).into_response(),
        Err(error) => {
            tracing::warn!(%error, "Cannot list archived controller traces");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

async fn read_archived_trace(
    State(lookup): State<ArchiveLookup>,
    Path((controller, trace)): Path<(String, String)>,
) -> Response {
    match controller_trace_archive(&lookup, &controller) {
        Ok(archive) => {
            hebbian_rua_core::server_api::download_archived_trace(&archive, &trace).await
        }
        Err(status) => status.into_response(),
    }
}

fn controller_trace_archive(
    lookup: &ArchiveLookup,
    controller: &str,
) -> std::result::Result<recordings::TraceArchive, StatusCode> {
    // WHY: An archive survives removal of its controller from the runtime directory.
    if controller.is_empty()
        || !controller
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(StatusCode::NOT_FOUND);
    }
    lookup(Some(controller))
        .map_err(|error| {
            tracing::warn!(%error, "Cannot open controller trace archive");
            StatusCode::SERVICE_UNAVAILABLE
        })?
        .map(|archive| archive.traces())
        .ok_or(StatusCode::NOT_FOUND)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, header};
    #[tokio::test]
    async fn detached_trace_routes_require_operator_credentials() -> anyhow::Result<()> {
        use tower::ServiceExt;

        let routes = trace_archive_router(
            Arc::from("archive-test-operator-token"),
            Arc::new(|_| Ok(None)),
        );
        for path in [
            "/v1/trace-archives/retired",
            "/v1/trace-archives/retired/archive-arm-digest",
        ] {
            let response = routes
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .body(axum::body::Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        let response = routes
            .oneshot(
                Request::builder()
                    .uri("/v1/trace-archives/invalid.scope")
                    .header(header::AUTHORIZATION, "Bearer archive-test-operator-token")
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        Ok(())
    }

    #[tokio::test]
    async fn retired_controller_archive_lists_and_streams_original_segment() -> anyhow::Result<()> {
        use object_store::{ObjectStoreExt, memory::InMemory, path::Path as ObjectPath};
        use std::io::Read as _;
        use tower::ServiceExt as _;

        let store = Arc::new(InMemory::new());
        let digest = "a".repeat(64);
        let original = "{\"cycle\":1}\n";
        store
            .put(
                &ObjectPath::from(format!(
                    "groups/retired/traces/arm/controller-{digest}-trace.jsonl"
                )),
                original.into(),
            )
            .await?;
        let router = trace_archive_router(
            Arc::from("archive-test-operator-token"),
            Arc::new(move |scope| {
                scope
                    .map(|scope| {
                        recordings::RecordingArchive::new(store.clone(), &format!("groups/{scope}"))
                    })
                    .transpose()
                    .map_err(Into::into)
            }),
        );
        let request = |path: &str| {
            Request::builder()
                .uri(path)
                .header(header::AUTHORIZATION, "Bearer archive-test-operator-token")
                .body(Body::empty())
        };
        let listing = router
            .clone()
            .oneshot(request("/v1/trace-archives/retired")?)
            .await?;
        assert_eq!(listing.status(), StatusCode::OK);
        let files: Vec<hebbian_contracts::TraceFile> =
            serde_json::from_slice(&to_bytes(listing.into_body(), 4096).await?)?;
        assert_eq!(files.len(), 1);
        let download = router
            .oneshot(request(&format!(
                "/v1/trace-archives/retired/{}",
                files[0].id
            ))?)
            .await?;
        assert_eq!(download.status(), StatusCode::OK);
        let compressed = to_bytes(download.into_body(), 4096).await?;
        let mut decoded = String::new();
        flate2::read::GzDecoder::new(compressed.as_ref()).read_to_string(&mut decoded)?;
        assert_eq!(decoded, original);
        Ok(())
    }
}

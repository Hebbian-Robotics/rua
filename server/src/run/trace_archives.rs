use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};

use super::management::{authorize, management_token};

pub(super) fn trace_archive_routes(
    factory: Option<crate::RecordingArchiveFactory>,
) -> anyhow::Result<Router> {
    Ok(trace_archive_router(
        management_token()?,
        factory,
        std::env::var("RUA_HISTORY_NAMESPACE").ok(),
    ))
}

fn trace_archive_router(
    token: Arc<str>,
    factory: Option<crate::RecordingArchiveFactory>,
    history_namespace: Option<String>,
) -> Router {
    Router::new()
        .route("/v1/trace-archives/{controller}", get(list_archived_traces))
        .route(
            "/v1/trace-archives/{controller}/{trace}",
            get(read_archived_trace),
        )
        .route(
            "/internal/recording-archives/{namespace}/{controller}/{recording}",
            get(read_recording),
        )
        .layer(axum::Extension(history_namespace))
        .with_state(factory)
        .route_layer(middleware::from_fn_with_state(token, authorize))
}

async fn read_recording(
    State(factory): State<Option<crate::RecordingArchiveFactory>>,
    axum::Extension(history_namespace): axum::Extension<Option<String>>,
    Path((namespace, controller, recording)): Path<(String, String, String)>,
    method: axum::http::Method,
    headers: axum::http::HeaderMap,
) -> Response {
    // INVARIANT: A session in a different history namespace never resolves against this archive.
    if history_namespace.as_deref() != Some(namespace.as_str()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match controller_archive(factory.as_ref(), &controller) {
        Ok(archive) => recordings::serve_archive(
            &archive,
            &recording,
            method == axum::http::Method::HEAD,
            headers.get(axum::http::header::RANGE),
        )
        .await
        .into_response(),
        Err(status) => status.into_response(),
    }
}

async fn list_archived_traces(
    State(factory): State<Option<crate::RecordingArchiveFactory>>,
    Path(controller): Path<String>,
) -> Response {
    let archive = match controller_trace_archive(factory.as_ref(), &controller) {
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
    State(factory): State<Option<crate::RecordingArchiveFactory>>,
    Path((controller, trace)): Path<(String, String)>,
) -> Response {
    match controller_trace_archive(factory.as_ref(), &controller) {
        Ok(archive) => {
            hebbian_rua_core::server_api::download_archived_trace(&archive, &trace).await
        }
        Err(status) => status.into_response(),
    }
}

fn controller_trace_archive(
    factory: Option<&crate::RecordingArchiveFactory>,
    controller: &str,
) -> std::result::Result<recordings::TraceArchive, StatusCode> {
    controller_archive(factory, controller).map(|archive| archive.traces())
}

fn controller_archive(
    factory: Option<&crate::RecordingArchiveFactory>,
    controller: &str,
) -> std::result::Result<recordings::RecordingArchive, StatusCode> {
    // WHY: An archive survives removal of its controller from the runtime directory.
    if controller.is_empty()
        || !controller
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(StatusCode::NOT_FOUND);
    }
    let open = factory.ok_or(StatusCode::NOT_FOUND)?;
    open(controller).map_err(|error| {
        tracing::warn!(%error, "Cannot open controller trace archive");
        StatusCode::SERVICE_UNAVAILABLE
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, header};
    #[tokio::test]
    async fn detached_trace_routes_require_operator_credentials() -> anyhow::Result<()> {
        use tower::ServiceExt;

        let routes = trace_archive_router(Arc::from("archive-test-operator-token"), None, None);
        for path in [
            "/internal/recording-archives/staging/retired/capture",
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
        store
            .put(
                &ObjectPath::from("groups/retired/recordings/old/recording.mcap"),
                "original recording".into(),
            )
            .await?;
        let router = trace_archive_router(
            Arc::from("archive-test-operator-token"),
            Some(Arc::new(move |scope: &str| {
                Ok(recordings::RecordingArchive::new(
                    store.clone(),
                    &format!("groups/{scope}"),
                )?)
            })),
            Some("staging".to_owned()),
        );
        let request = |path: &str| {
            Request::builder()
                .uri(path)
                .header(header::AUTHORIZATION, "Bearer archive-test-operator-token")
                .body(Body::empty())
        };
        let denied = router
            .clone()
            .oneshot(request(
                "/internal/recording-archives/production/retired/old",
            )?)
            .await?;
        assert_eq!(denied.status(), StatusCode::NOT_FOUND);
        let recording = router
            .clone()
            .oneshot(request("/internal/recording-archives/staging/retired/old")?)
            .await?;
        assert_eq!(recording.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(recording.into_body(), 1024).await?,
            "original recording"
        );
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

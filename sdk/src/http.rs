//! The server's HTTP routes: the generated per-route methods (`generated/http_routes.rs`)
//! and the few that read more than a body.

#[path = "generated/http_routes.rs"]
mod routes;

use hebbian_contracts::MediaStatusReport;
use opentelemetry::propagation::TextMapPropagator;
use opentelemetry_http::HeaderInjector;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use reqwest::{Method, Response};
use serde::Serialize;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

use super::RuaClient;
use crate::error::{Error, Result};
use crate::session::CONNECTION_HEADER;
use crate::transport::endpoint;

/// One JPEG frame and when it was captured.
#[derive(Debug, Clone)]
pub struct CameraJpeg {
    pub jpeg: Vec<u8>,
    /// Receipt time for simulator cameras; none when the service sent no timestamp.
    pub captured_at_unix_ns: Option<u64>,
}

const CAPTURED_AT_HEADER: &str = "X-Captured-At-Unix-Ns";

pub(crate) async fn checked(response: Response) -> Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    Err(Error::Http {
        status: status.as_u16(),
        body: response.text().await.unwrap_or_default(),
    })
}

impl RuaClient {
    /// One request to the server, with a JSON body when there is one.
    async fn request(
        &self,
        method: Method,
        segments: &[&str],
        body: Option<&(impl Serialize + ?Sized)>,
    ) -> Result<Response> {
        self.request_with_query(method, segments, body, &[]).await
    }

    #[tracing::instrument(
        name = "rua.http.request",
        target = "rua::client",
        skip_all,
        fields(otel.kind = "client", http.request.method = %method, http.response.status_code = tracing::field::Empty, otel.status_code = tracing::field::Empty)
    )]
    async fn request_with_query(
        &self,
        method: Method,
        segments: &[&str],
        body: Option<&(impl Serialize + ?Sized)>,
        query: &[(&str, Option<&str>)],
    ) -> Result<Response> {
        let shared = self.reader.observations();
        let mut url = endpoint(shared.url.url().await?, segments)?;
        url.set_query(None);
        for &(key, value) in query {
            if let Some(value) = value {
                url.query_pairs_mut().append_pair(key, value);
            }
        }
        let request = shared
            .authentication
            .request(&self.http, method, url)
            .await?;
        // WHY: Reads and stops ignore the connection, so every request can carry it.
        let request = match self.connection.id() {
            Some(id) => request.header(CONNECTION_HEADER, id.as_str()),
            None => request,
        };
        let request = match body {
            Some(body) => request.json(body),
            None => request,
        };
        let mut request = request.build()?;
        let span = tracing::Span::current();
        TraceContextPropagator::new()
            .inject_context(&span.context(), &mut HeaderInjector(request.headers_mut()));
        let response = self.http.execute(request).await.inspect_err(|_| {
            span.record("otel.status_code", "ERROR");
        })?;
        span.record("http.response.status_code", response.status().as_u16());
        if !response.status().is_success() {
            span.record("otel.status_code", "ERROR");
        }
        checked(response).await
    }

    /// Names of the cameras streaming now.
    ///
    /// # Errors
    /// [`Error::Connection`] when the media service is unreachable.
    pub async fn camera_names(&self) -> Result<Vec<String>> {
        Ok(self
            .list_cameras()
            .await?
            .into_iter()
            .filter(|camera| camera.available)
            .map(|camera| camera.name)
            .collect())
    }

    /// The newest JPEG frame from a camera.
    ///
    /// # Errors
    /// [`Error::CameraUnavailable`] when the media service has no fresh frame for the camera.
    pub async fn camera_jpeg(&self, name: &str) -> Result<CameraJpeg> {
        self.camera_jpeg_bounded(name, None).await
    }

    /// Fetch a frame, enforcing the caller's byte limit as each chunk arrives.
    ///
    /// # Errors
    /// Returns [`Error::FrameTooLarge`] when the response exceeds the byte limit, or the errors from [`Self::camera_jpeg`].
    pub async fn camera_jpeg_bounded(
        &self,
        name: &str,
        maximum_bytes: Option<usize>,
    ) -> Result<CameraJpeg> {
        let mut response = match self.get_camera(name).await {
            Err(Error::Http { status: 404, .. }) => {
                return Err(Error::CameraUnavailable {
                    name: name.to_owned(),
                    listed: self.list_cameras().await.unwrap_or_default(),
                    last_error: self.camera_problem(name).await,
                });
            }
            other => other?,
        };
        let captured_at_unix_ns = response
            .headers()
            .get(CAPTURED_AT_HEADER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok());
        let mut jpeg = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if let Some(limit) = maximum_bytes
                && chunk.len() > limit.saturating_sub(jpeg.len())
            {
                return Err(Error::FrameTooLarge(limit));
            }
            jpeg.extend_from_slice(&chunk);
        }
        Ok(CameraJpeg {
            jpeg,
            captured_at_unix_ns,
        })
    }

    async fn camera_problem(&self, name: &str) -> Option<String> {
        let status: MediaStatusReport = self
            .request(Method::GET, &["media", "status"], None::<&()>)
            .await
            .ok()?
            .json()
            .await
            .ok()?;
        status.cameras.get(name)?.snapshot_problem()
    }

    /// A trace file's bytes exactly as served: gzip-compressed.
    ///
    /// # Errors
    /// [`Error::Http`] with 404 for an unknown name.
    pub async fn download_trace(&self, trace_id: &str) -> Result<Vec<u8>> {
        Ok(self.get_trace_file(trace_id).await?.bytes().await?.to_vec())
    }
}

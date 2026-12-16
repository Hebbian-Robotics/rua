//! Request tracing shared by the native SDK, Python bindings and CLI.

use opentelemetry::{
    Context,
    propagation::TextMapPropagator,
    trace::{SpanKind, TraceContextExt as _, Tracer as _, TracerProvider as _},
};
use opentelemetry_http::HeaderInjector;
use opentelemetry_sdk::{propagation::TraceContextPropagator, trace::SdkTracerProvider};
use reqwest::{Client, Request, Response, header::AUTHORIZATION};
use std::{
    sync::LazyLock,
    time::{Duration, Instant},
};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

static PROVIDER: LazyLock<SdkTracerProvider> =
    LazyLock::new(|| SdkTracerProvider::builder().build());
const REPORT_LIMIT: u16 = 4;
static REPORTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(REPORT_LIMIT as usize);

/// Whether automatic client tracing is enabled.
#[must_use]
pub fn enabled() -> bool {
    !std::env::var("OTEL_SDK_DISABLED").is_ok_and(|value| value.eq_ignore_ascii_case("true"))
        && !std::env::var("OTEL_TRACES_EXPORTER").is_ok_and(|value| value == "none")
}

/// Give outstanding timing reports a bounded chance to finish at CLI exit.
pub async fn flush() {
    let _ = tokio::time::timeout(
        Duration::from_millis(300),
        REPORTS.acquire_many(u32::from(REPORT_LIMIT)),
    )
    .await;
}

pub(crate) async fn send(builder: reqwest::RequestBuilder) -> reqwest::Result<Response> {
    let (client, request) = builder.build_split();
    execute(&client, request?).await
}

/// Execute one RUA HTTP request with trace propagation.
///
/// # Errors
/// Returns the original transport error if the request fails.
pub async fn execute(client: &Client, mut request: Request) -> reqwest::Result<Response> {
    if !enabled() {
        return client.execute(request).await;
    }
    let active = tracing::Span::current().context();
    let parent = if active.span().span_context().is_valid() {
        active
    } else {
        Context::current()
    };
    let context = if parent.span().span_context().is_valid() {
        parent
    } else {
        let tracer = PROVIDER.tracer("rua-sdk");
        parent.with_span(
            tracer
                .span_builder("rua.http.request")
                .with_kind(SpanKind::Client)
                .start(&tracer),
        )
    };
    TraceContextPropagator::new()
        .inject_context(&context, &mut HeaderInjector(request.headers_mut()));
    let authorization = request.headers().get(AUTHORIZATION).cloned();
    let original = request.url().clone();
    let started = Instant::now();
    let response = client.execute(request).await?;
    let elapsed = started.elapsed();
    if response.url() == &original
        && let Some((prefix, _)) = original.path().rsplit_once("/v1/")
        && let Some(parent) = response.headers().get("x-rua-timing-parent")
        && parent.to_str().is_ok_and(|value| {
            value.starts_with(&format!("00-{}-", context.span().span_context().trace_id()))
        })
        && let Ok(permit) = REPORTS.try_acquire()
        && let Ok(runtime) = tokio::runtime::Handle::try_current()
    {
        let mut url = response.url().clone();
        url.set_path(&format!("{prefix}/v1/client-timings"));
        url.set_query(None);
        let mut report = client
            .post(url)
            .header("traceparent", parent)
            .timeout(Duration::from_secs(2))
            .json(&serde_json::json!({"elapsed_ms": elapsed.as_millis().min(600_000)}));
        if let Some(value) = authorization {
            report = report.header(AUTHORIZATION, value);
        }
        runtime.spawn(async move {
            let _permit = permit;
            let _ = report.send().await;
        });
    }
    Ok(response)
}

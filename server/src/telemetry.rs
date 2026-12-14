use axum::{
    extract::{MatchedPath, Request},
    middleware::Next,
    response::Response,
};
use opentelemetry::trace::TracerProvider as _;
use opentelemetry::{propagation::TextMapPropagator, trace::TraceContextExt as _};
use opentelemetry_http::HeaderExtractor;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::{Resource, trace::SdkTracerProvider};
use tracing::Instrument as _;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use tracing_subscriber::{
    EnvFilter, Layer as _, filter::filter_fn, layer::SubscriberExt as _,
    util::SubscriberInitExt as _,
};

pub(crate) struct Telemetry(Option<SdkTracerProvider>);

impl Drop for Telemetry {
    fn drop(&mut self) {
        if let Some(provider) = &self.0
            && let Err(error) = provider.shutdown()
        {
            tracing::warn!(%error, "Could not flush OTLP traces");
        }
    }
}

pub(crate) fn initialize(serving: bool) -> anyhow::Result<Telemetry> {
    let logs = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| {
            EnvFilter::new("warn,hebbian_rua_server=info,hebbian_rua_core=info")
        }));
    let export_requested = serving
        && !std::env::var("OTEL_SDK_DISABLED")
            .is_ok_and(|value| value.eq_ignore_ascii_case("true"))
        && !std::env::var("OTEL_TRACES_EXPORTER").is_ok_and(|value| value == "none")
        && (std::env::var_os("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT").is_some()
            || std::env::var_os("OTEL_EXPORTER_OTLP_ENDPOINT").is_some());
    let provider = export_requested
        .then(|| {
            opentelemetry_otlp::SpanExporter::builder()
                .with_http()
                .build()
                .map(|exporter| {
                    SdkTracerProvider::builder()
                        .with_resource(
                            Resource::builder()
                                .with_service_name(
                                    std::env::var("OTEL_SERVICE_NAME")
                                        .unwrap_or_else(|_| "hebbian-rua-server".into()),
                                )
                                .build(),
                        )
                        .with_batch_exporter(exporter)
                        .build()
                })
        })
        .transpose();
    let (provider, export_failed) = match provider {
        Ok(provider) => (provider, false),
        Err(_) => (None, true),
    };
    let traces = provider.as_ref().map(|provider| {
        tracing_opentelemetry::layer()
            .with_tracer(provider.tracer("hebbian-rua-server"))
            .with_filter(filter_fn(|metadata| {
                metadata.is_span()
                    && matches!(
                        metadata.target(),
                        "rua::jobs" | "rua::workspaces" | "rua::http"
                    )
            }))
    });
    tracing_subscriber::registry()
        .with(logs)
        .with(traces)
        .try_init()?;
    if export_failed {
        tracing::warn!("Could not configure OTLP trace export");
    }
    Ok(Telemetry(provider))
}

pub(crate) async fn trace_request(request: Request, next: Next) -> Response {
    let parent = TraceContextPropagator::new().extract(&HeaderExtractor(request.headers()));
    if !parent.span().span_context().is_valid() {
        return next.run(request).await;
    }
    let span = tracing::info_span!(
        target: "rua::http",
        "rua.http.request",
        otel.kind = "server",
        http.request.method = %request.method(),
        http.route = request.extensions().get::<MatchedPath>().map(MatchedPath::as_str),
        http.response.status_code = tracing::field::Empty,
        otel.status_code = tracing::field::Empty,
    );
    let _ = span.set_parent(parent);
    let response = next.run(request).instrument(span.clone()).await;
    span.record("http.response.status_code", response.status().as_u16());
    if response.status().is_server_error() {
        span.record("otel.status_code", "ERROR");
    }
    response
}

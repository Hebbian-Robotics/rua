use std::time::Duration;

use opentelemetry::trace::TracerProvider as _;
use opentelemetry_otlp::WithExportConfig as _;
use opentelemetry_sdk::{Resource, trace::SdkTracerProvider};
use tracing_subscriber::{Layer as _, filter::filter_fn, layer::SubscriberExt as _};

const EXPORT_TIMEOUT: Duration = Duration::from_millis(300);

pub(super) fn initialize() -> Option<SdkTracerProvider> {
    if std::env::var("OTEL_SDK_DISABLED").is_ok_and(|value| value.eq_ignore_ascii_case("true"))
        || std::env::var("OTEL_TRACES_EXPORTER").is_ok_and(|value| value == "none")
        || (std::env::var_os("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT").is_none()
            && std::env::var_os("OTEL_EXPORTER_OTLP_ENDPOINT").is_none())
    {
        return None;
    }
    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_timeout(EXPORT_TIMEOUT)
        .build()
        .ok()?;
    let provider = SdkTracerProvider::builder()
        .with_resource(
            Resource::builder()
                .with_service_name("rua-cli")
                .with_attribute(opentelemetry::KeyValue::new(
                    "service.version",
                    env!("CARGO_PKG_VERSION"),
                ))
                .build(),
        )
        .with_batch_exporter(exporter)
        .build();
    let traces = tracing_opentelemetry::layer()
        .with_tracer(provider.tracer("rua-cli"))
        .with_filter(filter_fn(|metadata| {
            metadata.is_span() && metadata.target() == "rua::client"
        }));
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(traces)).ok()?;
    Some(provider)
}

pub(super) fn flush(provider: Option<SdkTracerProvider>) {
    if let Some(provider) = provider {
        // WHY: Commands are short-lived. Give the batch exporter a bounded chance to finish.
        let _ = provider.shutdown_with_timeout(EXPORT_TIMEOUT);
    }
}

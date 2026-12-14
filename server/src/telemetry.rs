use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::{Resource, trace::SdkTracerProvider};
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
                metadata.is_span() && matches!(metadata.target(), "rua::jobs" | "rua::workspaces")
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

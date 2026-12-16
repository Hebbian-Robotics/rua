use super::*;

#[tokio::test]
async fn dispatcher_preserves_new_and_parented_http_trace_ids() -> Result<()> {
    use axum::{Extension, body::Body, middleware};
    use hebbian_rua_core::server_api::RequestTraceContext;
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::trace::SdkTracerProvider;
    use tracing::instrument::WithSubscriber as _;
    use tracing_subscriber::layer::SubscriberExt as _;

    let provider = SdkTracerProvider::builder().build();
    let subscriber = tracing_subscriber::registry()
        .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("request-test")));
    let dispatch_target =
        Router::new().route(
            "/",
            get(
                |Extension(context): Extension<RequestTraceContext>| async move {
                    context.0.traceparent
                },
            ),
        );
    let router = Router::new()
        .fallback(move |mut request: Request| async move {
            reset_request_scope(&mut request, SocketAddr::from(([127, 0, 0, 1], 8000)));
            dispatch_target.oneshot(request).await
        })
        .layer(middleware::from_fn(crate::telemetry::trace_request));

    async move {
        let incoming_trace_id = "123456789abcdef0123456789abcdef0";
        let incoming_parent = format!("00-{incoming_trace_id}-123456789abcdef0-01");
        for expected_parent in [None, Some(incoming_parent.as_str())] {
            let mut request = Request::builder().uri("/");
            if let Some(parent) = expected_parent {
                request = request.header("traceparent", parent);
            }
            let response = router.clone().oneshot(request.body(Body::empty())?).await?;
            let trace_id = response.headers()["x-rua-trace-id"].to_str()?.to_owned();
            assert_eq!(trace_id.len(), 32);
            let timing_parent = response.headers()["x-rua-timing-parent"]
                .to_str()?
                .to_owned();
            let forwarded = axum::body::to_bytes(response.into_body(), 128).await?;
            let forwarded = std::str::from_utf8(&forwarded)?;
            assert_eq!(timing_parent, forwarded);
            assert!(forwarded.starts_with(&format!("00-{trace_id}-")));
            if let Some(parent) = expected_parent {
                assert_eq!(trace_id, incoming_trace_id);
                assert_ne!(forwarded, parent);
            }
        }
        Ok(())
    }
    .with_subscriber(subscriber)
    .await
}

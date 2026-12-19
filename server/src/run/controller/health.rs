use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::{Router, http::StatusCode, routing::get};
use tokio::sync::watch;

#[derive(Clone, Default)]
pub(super) struct Health {
    attachment: watch::Sender<Option<Arc<AtomicBool>>>,
}

impl Health {
    pub(super) async fn listen(address: Option<SocketAddr>) -> anyhow::Result<Self> {
        let health = Self::default();
        if let Some(address) = address {
            let listener = tokio::net::TcpListener::bind(address).await?;
            let readiness = health.clone();
            let routes = Router::new()
                .route("/livez", get(|| async { StatusCode::OK }))
                .route(
                    "/readyz",
                    get(move || async move {
                        if readiness
                            .attachment
                            .borrow()
                            .as_ref()
                            .is_some_and(|active| active.load(Ordering::Acquire))
                        {
                            StatusCode::OK
                        } else {
                            StatusCode::SERVICE_UNAVAILABLE
                        }
                    }),
                );
            tokio::spawn(async move {
                if let Err(error) = axum::serve(listener, routes).await {
                    tracing::error!(%error, "Health listener stopped");
                }
            });
        }
        Ok(health)
    }

    pub(super) fn observe(&self, activation: Option<Arc<AtomicBool>>) {
        self.attachment.send_replace(activation);
    }
}

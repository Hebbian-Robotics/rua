use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use axum::{Router, http::StatusCode, routing::get};
use tokio::io::AsyncReadExt;

pub(super) const MOTOR_READINESS_SOCKET: &str = "RUA_INTERNAL_MOTOR_READINESS_SOCKET";

#[derive(Default)]
pub(super) struct Health {
    ready: AtomicBool,
    pub(super) trace_directories: std::sync::Mutex<Option<Vec<(String, std::path::PathBuf)>>>,
    disconnects: AtomicU64,
    last_activation_ms: AtomicU64,
}

impl Health {
    pub(super) fn activate(&self, elapsed: std::time::Duration) {
        self.last_activation_ms.store(
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        self.ready.store(true, Ordering::Release);
    }

    pub(super) fn disconnect(&self) -> bool {
        let was_ready = self.ready.swap(false, Ordering::AcqRel);
        if was_ready {
            self.disconnects.fetch_add(1, Ordering::Relaxed);
        }
        was_ready
    }

    async fn metrics(&self) -> String {
        use std::fmt::Write;
        let mut metrics = format!(
            "rua_controller_ready {}\nrua_controller_disconnects_total {}\nrua_controller_last_activation_seconds {}\n",
            u8::from(self.ready.load(Ordering::Acquire)),
            self.disconnects.load(Ordering::Relaxed),
            std::time::Duration::from_millis(self.last_activation_ms.load(Ordering::Relaxed))
                .as_secs_f64()
        );
        let directories = self
            .trace_directories
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(directories) = directories {
            match crate::controller_grpc::trace_backlog(&directories).await {
                Ok((bytes, oldest)) => {
                    let _ = writeln!(metrics, "rua_controller_trace_pending_bytes {bytes}");
                    let _ = writeln!(
                        metrics,
                        "rua_controller_trace_oldest_seconds {}",
                        oldest.as_secs_f64()
                    );
                }
                Err(error) => tracing::warn!(%error, "Cannot measure pending traces"),
            }
        }
        metrics
    }
}

pub(super) async fn listen(address: Option<SocketAddr>) -> anyhow::Result<Arc<Health>> {
    let active = Arc::new(Health::default());
    if let Some(address) = address {
        let listener = tokio::net::TcpListener::bind(address).await?;
        let readiness = active.clone();
        let metrics = active.clone();
        // WHY: The worker serves probes on the same single-thread runtime as the relay.
        // A blocked event loop fails liveness. Waiting for a peer does not.
        let routes = Router::new()
            .route(
                "/metrics",
                get(move || async move { metrics.metrics().await }),
            )
            .route("/livez", get(|| async { StatusCode::OK }))
            .route(
                "/readyz",
                get(move || async move {
                    if readiness.ready.load(Ordering::Acquire) {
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
    Ok(active)
}

// WHY: The supervisor outlives each motor child while the guard drains.
// Only the activated reader holds a connection. EOF clears readiness even on a crash.
pub(super) async fn supervise_motor(
    address: SocketAddr,
    command: &mut std::process::Command,
) -> anyhow::Result<tempfile::TempDir> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("ready.sock");
    let listener = tokio::net::UnixListener::bind(&path)?;
    command.env(MOTOR_READINESS_SOCKET, path);
    let active = listen(Some(address)).await?;
    tokio::spawn(async move {
        let mut waiting_since = tokio::time::Instant::now();
        while let Ok((mut reader, _)) = listener.accept().await {
            active.activate(waiting_since.elapsed());
            let _ = reader.read_u8().await;
            active.disconnect();
            waiting_since = tokio::time::Instant::now();
        }
    });
    Ok(directory)
}

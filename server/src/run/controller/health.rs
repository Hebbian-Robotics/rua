use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::{Router, http::StatusCode, routing::get};
use tokio::io::AsyncReadExt;

pub(super) const MOTOR_READINESS_SOCKET: &str = "RUA_INTERNAL_MOTOR_READINESS_SOCKET";

pub(super) async fn listen(address: Option<SocketAddr>) -> anyhow::Result<Arc<AtomicBool>> {
    let active = Arc::new(AtomicBool::new(false));
    if let Some(address) = address {
        let listener = tokio::net::TcpListener::bind(address).await?;
        let readiness = active.clone();
        let routes = Router::new()
            .route("/livez", get(|| async { StatusCode::OK }))
            .route(
                "/readyz",
                get(move || async move {
                    if readiness.load(Ordering::Acquire) {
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
        while let Ok((mut reader, _)) = listener.accept().await {
            active.store(true, Ordering::Release);
            let _ = reader.read_u8().await;
            active.store(false, Ordering::Release);
        }
    });
    Ok(directory)
}

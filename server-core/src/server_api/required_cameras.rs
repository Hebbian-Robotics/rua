use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use hebbian_contracts::{CameraListing, ExecutionFailure, SnapshotName};
use tokio::sync::watch;
use tokio::task::JoinSet;

const CAMERA_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const CAMERA_CHECK_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) type CameraInventorySource =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Option<Vec<CameraListing>>> + Send>> + Send + Sync>;

#[derive(Default)]
pub(super) struct RequiredCameras {
    unavailable: Option<watch::Receiver<Option<SnapshotName>>>,
    monitor: JoinSet<()>,
}

impl RequiredCameras {
    pub(super) async fn monitor(
        cameras: Vec<SnapshotName>,
        inventory: Option<CameraInventorySource>,
    ) -> Self {
        if cameras.is_empty() {
            return Self::default();
        }

        let initial_failure = unavailable_camera(&cameras, inventory.as_ref()).await;
        let (reported, unavailable) = watch::channel(initial_failure);
        let mut checks = Self {
            unavailable: Some(unavailable),
            monitor: JoinSet::new(),
        };
        if reported.borrow().is_none() {
            checks.monitor.spawn(async move {
                loop {
                    tokio::time::sleep(CAMERA_CHECK_INTERVAL).await;
                    if let Some(camera) = unavailable_camera(&cameras, inventory.as_ref()).await {
                        reported.send_replace(Some(camera));
                        break;
                    }
                }
            });
        }
        checks
    }

    #[cfg(test)]
    pub(super) fn test_monitor(unavailable: watch::Receiver<Option<SnapshotName>>) -> Self {
        Self {
            unavailable: Some(unavailable),
            monitor: JoinSet::new(),
        }
    }

    pub(super) async fn wait_until_unavailable(&self) {
        if let Some(mut changes) = self.unavailable.clone()
            && changes.wait_for(Option::is_some).await.is_ok()
        {
            return;
        }
        std::future::pending::<()>().await;
    }

    pub(super) fn require(&self, step: usize) -> Result<(), ExecutionFailure> {
        if let Some(unavailable) = &self.unavailable
            && let Some(camera) = unavailable.borrow().as_ref()
        {
            return Err(ExecutionFailure::Authority {
                step,
                detail: format!("Required camera {camera} is unavailable"),
            });
        }
        Ok(())
    }
}

async fn unavailable_camera(
    cameras: &[SnapshotName],
    inventory: Option<&CameraInventorySource>,
) -> Option<SnapshotName> {
    let Some(inventory) = inventory else {
        return cameras.first().cloned();
    };
    let Ok(Some(listed)) = tokio::time::timeout(CAMERA_CHECK_TIMEOUT, inventory()).await else {
        return cameras.first().cloned();
    };
    cameras
        .iter()
        .find(|camera| {
            !listed
                .iter()
                .any(|entry| entry.name == camera.as_str() && entry.available)
        })
        .cloned()
}

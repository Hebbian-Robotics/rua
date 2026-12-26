use std::path::{Path, PathBuf};
use std::time::Duration;

use hebbian_rua_server::controller_grpc::ship_controller_traces;
use sha2::{Digest, Sha256};

use crate::controller_connection::ControllerTarget;

const UPLOAD_POLL_INTERVAL: Duration = Duration::from_secs(5);

pub(crate) fn spool(target: &ControllerTarget, trace_root: &Path, control_group: &str) -> PathBuf {
    // INVARIANT: A controller cannot pick up trace files from a different enrollment.
    let mut digest = Sha256::new();
    digest.update(target.endpoint.uri().to_string());
    digest.update([0]);
    digest.update(&target.credential);
    digest.update([0]);
    digest.update(control_group);
    trace_root
        .join("remote")
        .join(hex::encode(digest.finalize()))
}

pub(crate) async fn keep_shipping(target: ControllerTarget, directories: Vec<(String, PathBuf)>) {
    let mut interval = tokio::time::interval(UPLOAD_POLL_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        ship_controller_traces(&target.endpoint, &target.credential, &directories).await;
    }
}

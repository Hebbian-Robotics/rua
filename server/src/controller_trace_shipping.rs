use std::path::{Path, PathBuf};
use std::time::Duration;

use hebbian_rua_server::controller_grpc::upload_controller_trace;
use sha2::{Digest, Sha256};

use crate::controller_connection::ControllerTarget;

const UPLOAD_POLL_INTERVAL: Duration = Duration::from_secs(5);

pub(crate) fn spool(target: &ControllerTarget, trace_root: &Path, arm: &str) -> PathBuf {
    // INVARIANT: A controller cannot pick up trace files from a different enrollment.
    let mut digest = Sha256::new();
    digest.update(target.endpoint.uri().to_string());
    digest.update([0]);
    digest.update(&target.credential);
    digest.update([0]);
    digest.update(arm);
    trace_root
        .join("remote")
        .join(format!("{:x}", digest.finalize()))
}

pub(crate) async fn keep_shipping(target: ControllerTarget, directories: Vec<(String, PathBuf)>) {
    let mut interval = tokio::time::interval(UPLOAD_POLL_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        ship_available(&target, &directories).await;
    }
}

pub(crate) async fn ship_available(target: &ControllerTarget, directories: &[(String, PathBuf)]) {
    for (arm, directory) in directories {
        if let Err(error) = ship_arm(target, arm, directory).await {
            tracing::debug!(%arm, %error, "Controller trace remains queued locally");
        }
    }
}

async fn ship_arm(target: &ControllerTarget, arm: &str, directory: &Path) -> anyhow::Result<()> {
    let mut entries = match tokio::fs::read_dir(directory).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut traces = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        let Some(timestamp) = name
            .to_str()
            .and_then(|name| name.strip_prefix("controller-"))
            .and_then(|name| name.strip_suffix("-trace.jsonl"))
            .and_then(|timestamp| timestamp.parse::<u128>().ok())
        else {
            continue;
        };
        if entry.file_type().await?.is_file() && entry.metadata().await?.len() > 0 {
            traces.push((timestamp, entry.path()));
        }
    }
    traces.sort_unstable_by_key(|(timestamp, _)| *timestamp);
    for (_, trace) in traces {
        upload_controller_trace(target.endpoint.clone(), &target.credential, arm, &trace).await?;
        tokio::fs::remove_file(&trace).await?;
    }
    Ok(())
}

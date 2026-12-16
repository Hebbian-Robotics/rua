use super::{Failure, RuaClient, Value, connection, json_value, require_completed_job_run};
use hebbian_rua::contracts::LivePose;
use tokio::sync::mpsc;

pub(super) async fn run(
    server: &RuaClient,
    arm: &str,
    takeover: Option<String>,
    revision: Option<u64>,
) -> Result<Value, Failure> {
    if let Some(id) = takeover {
        let prior = server.inspect_run(&id).await?;
        if !prior.arms.iter().any(|name| name == arm) {
            return Err(Failure::Usage(
                "The selected run does not own this arm".into(),
            ));
        }
        if prior.phase.is_active() {
            server.cancel_job_run(&id).await?;
            server.wait_for_job_run(&id).await?;
        }
    }
    let state = server.state().await?;
    let observed = state
        .arms
        .iter()
        .find(|sample| sample.arm == arm)
        .ok_or_else(|| Failure::Usage(format!("Unknown arm {arm}")))?;
    let mut job = server
        .start_interactive_job(arm, revision.unwrap_or(observed.revision), None)
        .await?;
    let id = job.run.id().to_owned();
    eprintln!("Interactive job {id}. Send a JSON pose in metres, hold or finish on each line.");
    // WHY: A blocking stdin read on Tokio's blocking pool prevents exit on Ctrl+C.
    let (sender, mut lines) = mpsc::channel(1);
    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            if sender.blocking_send(line).is_err() {
                break;
            }
        }
    });
    let input = async {
        while let Some(line) = lines.recv().await {
            let line = line.map_err(|error| Failure::Io(error.to_string()))?;
            match line.trim() {
                "finish" => break,
                "hold" => job.hold().await?,
                "" => {}
                pose => {
                    job.update(
                        serde_json::from_str::<LivePose>(pose)
                            .map_err(|error| Failure::Usage(error.to_string()))?,
                    )
                    .await?;
                }
            }
        }
        Ok::<_, Failure>(())
    };
    let outcome = tokio::select! {
        result = input => result,
        () = connection::stop_requested() => Err(Failure::Usage("Interactive job interrupted".into())),
        record = server.wait_for_job_run(&id) => {
            let record = record?;
            require_completed_job_run(&record)?;
            return json_value(&record);
        }
    };
    if let Err(error) = outcome {
        let _ = job.run.cancel().await;
        return Err(error);
    }
    job.finish().await?;
    json_value(&server.inspect_run(&id).await?)
}

use super::{Failure, RuaClient, Value, connection, json_value, require_completed_job_run};
use hebbian_rua::contracts::LivePose;
use tokio::sync::watch;

#[derive(Clone, Default)]
struct Steering {
    holds: u64,
    target: Option<LivePose>,
    finished: bool,
    error: Option<String>,
}

pub(super) async fn run(
    server: &RuaClient,
    control_group: &str,
    takeover: Option<String>,
    revision: Option<u64>,
) -> Result<Value, Failure> {
    if let Some(id) = takeover {
        let prior = server.inspect_run(&id).await?;
        if !prior
            .control_groups
            .iter()
            .any(|name| name == control_group)
        {
            return Err(Failure::Usage(
                "The selected run does not own this control group".into(),
            ));
        }
        if prior.phase.is_active() {
            server.cancel_job_run(&id).await?;
            server.wait_for_job_run(&id).await?;
        }
    }
    let state = server.state().await?;
    let observed = state
        .control_groups
        .iter()
        .find(|sample| sample.control_group == control_group)
        .ok_or_else(|| Failure::Usage(format!("Unknown control group {control_group}")))?;
    let mut job = server
        .start_interactive_job(control_group, revision.unwrap_or(observed.revision), None)
        .await?;
    let id = job.run.id().to_owned();
    eprintln!("Interactive job {id}. Send a JSON pose in metres, hold or finish on each line.");
    // WHY: A blocking stdin read on Tokio's blocking pool prevents exit on Ctrl+C.
    let (sender, mut steering) = watch::channel(Steering::default());
    std::thread::spawn(move || {
        let mut state = Steering::default();
        for line in std::io::stdin().lines() {
            match line.as_deref().map(str::trim) {
                Ok("finish") => break,
                Ok("") => continue,
                Ok("hold") => {
                    state.holds += 1;
                    state.target = None;
                }
                Ok(pose) => match serde_json::from_str(pose) {
                    Ok(target) => state.target = Some(target),
                    Err(error) => {
                        state.error = Some(error.to_string());
                        break;
                    }
                },
                Err(error) => {
                    state.error = Some(error.to_string());
                    break;
                }
            }
            if sender.send(state.clone()).is_err() {
                return;
            }
        }
        state.finished = true;
        let _ = sender.send(state);
    });
    let input = async {
        let mut acknowledged_holds = 0;
        while steering.changed().await.is_ok() {
            let state = steering.borrow_and_update().clone();
            if let Some(error) = state.error {
                return Err(Failure::Usage(error));
            }
            if state.finished {
                break;
            }
            if state.holds != acknowledged_holds {
                job.hold().await?;
                acknowledged_holds = state.holds;
                if steering.has_changed().unwrap_or(true) {
                    continue;
                }
            }
            if let Some(target) = state.target {
                job.update(target).await?;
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

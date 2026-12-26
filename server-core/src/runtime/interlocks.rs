use std::time::Duration;

use hebbian_contracts::{ControlGroupMode, Interlock, MAX_LIVE_FEEDBACK_AGE, Sample};

use hebbian_rua_controller::control_link::LinkHandle;

const FEEDBACK_READ_TIMEOUT: Duration = Duration::from_secs(1);

pub(super) async fn watch_control_group(
    link: LinkHandle,
    admission: super::admission::AdmissionOwner,
) {
    let mut changes = link.changes();
    loop {
        if update(&link, &admission).await.is_err() {
            return;
        }
        if changes.changed().await.is_err() {
            return;
        }
    }
}

async fn update(
    link: &LinkHandle,
    admission: &super::admission::AdmissionOwner,
) -> Result<(), super::admission::AdmissionClosed> {
    let Ok(Some(view)) = tokio::time::timeout(FEEDBACK_READ_TIMEOUT, link.view()).await else {
        return Ok(());
    };
    if view
        .sample_age
        .is_none_or(|age| age > MAX_LIVE_FEEDBACK_AGE)
    {
        return Ok(());
    }
    let Some(sample) = view.sample else {
        return Ok(());
    };
    let link = link.clone();
    admission.decide(move |_| apply_sample(&link, sample)).await
}

enum ConnectionInterlock {
    Keep,
    Clear,
    Hold(Interlock),
}

fn connection_interlock(sample: Sample) -> ConnectionInterlock {
    match sample.mode {
        ControlGroupMode::Disconnected => {
            let interlock = match sample.recovery_issue {
                Some(issue) => Interlock::RecoveryApprovalRequired {
                    motors: issue
                        .motors_without_torque
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                },
                None => Interlock::ControlGroupDisconnected,
            };
            ConnectionInterlock::Hold(interlock)
        }
        ControlGroupMode::Holding
        | ControlGroupMode::Disabled
        | ControlGroupMode::Faulted
        | ControlGroupMode::Reconnected => ConnectionInterlock::Clear,
        ControlGroupMode::Moving => ConnectionInterlock::Keep,
    }
}

fn apply_sample(link: &LinkHandle, sample: Sample) {
    let retained_kind = match connection_interlock(sample) {
        ConnectionInterlock::Keep => return,
        ConnectionInterlock::Clear => None,
        ConnectionInterlock::Hold(interlock) => {
            let kind = std::mem::discriminant(&interlock);
            // INVARIANT: Raise the replacement before clearing to keep motion interlocked.
            link.raise_interlock(interlock);
            Some(kind)
        }
    };
    link.clear_interlocks(|interlock| {
        matches!(
            interlock,
            Interlock::ControlGroupDisconnected | Interlock::RecoveryApprovalRequired { .. }
        ) && Some(std::mem::discriminant(interlock)) != retained_kind
    });
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use hebbian_contracts::ControlGroupRecoveryIssue;

    use super::*;
    use hebbian_rua_controller::config::ControllerConfig;
    use hebbian_rua_controller::control_link::Link;
    use hebbian_rua_controller::motion_authority::MotionAuthority;

    #[tokio::test]
    async fn reconnection_reconciles_recovery_interlocks() {
        let config = ControllerConfig::parse(crate::TEST_CONTROLLER_CONFIG).unwrap();
        let (link, _link_endpoint) = Link::new(&config, Arc::new(MotionAuthority::new())).unwrap();
        let handle = link.handle();
        let admission = super::super::admission::AdmissionOwner::start(
            &tokio::runtime::Handle::current(),
            Arc::new(super::super::events::EventJournal::default()),
        );
        let mut sample = Sample::blank();
        sample.mode = ControlGroupMode::Disconnected;
        sample.recovery_issue = Some(ControlGroupRecoveryIssue {
            motors_without_torque: vec![2],
            detail: "Motor lost torque".into(),
        });
        link.publish_sample(sample.clone());
        update(&handle, &admission).await.unwrap();
        assert_eq!(
            handle.interlocks().0,
            vec![Interlock::RecoveryApprovalRequired {
                motors: vec!["2".into()]
            }]
        );

        sample.recovery_issue = None;
        sample.cycle = 1;
        link.publish_sample(sample.clone());
        update(&handle, &admission).await.unwrap();
        assert_eq!(
            handle.interlocks().0,
            vec![Interlock::ControlGroupDisconnected]
        );

        sample.mode = ControlGroupMode::Moving;
        sample.cycle = 2;
        link.publish_sample(sample.clone());
        update(&handle, &admission).await.unwrap();
        assert_eq!(
            handle.interlocks().0,
            vec![Interlock::ControlGroupDisconnected]
        );

        sample.mode = ControlGroupMode::Reconnected;
        sample.cycle = 3;
        link.publish_sample(sample);
        update(&handle, &admission).await.unwrap();
        assert_eq!(handle.interlocks().0, [] as [Interlock; 0]);
        link.close();
    }
}

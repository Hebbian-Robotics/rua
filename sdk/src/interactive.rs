//! Continuous target input for a server-owned job.
use crate::{Error, JobRunHandle, Result, RuaClient};
use hebbian_contracts::{JobInput, JobProgram, JobRunPhase, JointSpeed, LivePose};

/// A job that retains one control group between gestures. Finish or cancel it before leaving.
pub struct InteractiveJob {
    pub run: JobRunHandle,
    client: RuaClient,
    sequence: u32,
}

impl RuaClient {
    /// Reserve a holding control group without moving it.
    ///
    /// # Errors
    /// Returns a refusal if the control group is busy or the observation is stale.
    pub async fn start_interactive_job(
        &self,
        control_group: &str,
        expected_revision: u64,
        max_joint_speed: Option<JointSpeed>,
    ) -> Result<InteractiveJob> {
        self.start_interactive_job_with(
            control_group,
            max_joint_speed,
            crate::JobSubmissionOptions {
                expected_revisions: [(control_group.to_owned(), expected_revision)].into(),
                ..Default::default()
            },
        )
        .await
    }

    /// Start interactive input with job metadata, revision and camera requirements.
    ///
    /// # Errors
    /// Returns a refusal if the control group or its required cameras are unavailable.
    pub async fn start_interactive_job_with(
        &self,
        control_group: &str,
        max_joint_speed: Option<JointSpeed>,
        options: crate::JobSubmissionOptions,
    ) -> Result<InteractiveJob> {
        let run = self
            .start_program(
                JobProgram::Interactive {
                    control_group: control_group.to_owned(),
                    max_joint_speed,
                },
                "Interactive control".into(),
                options,
            )
            .await?;
        Ok(InteractiveJob {
            run,
            client: self.clone(),
            sequence: 0,
        })
    }
}

impl InteractiveJob {
    async fn send(&mut self, target: Option<LivePose>) -> Result<()> {
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or_else(|| Error::Connection("Job input sequence exhausted".into()))?;
        let sequence = self.sequence;
        let input = match target {
            Some(target) => JobInput::Target { sequence, target },
            None => JobInput::Hold { sequence },
        };
        self.client
            .send_job_input_http(self.run.id(), &input)
            .await?;
        Ok(())
    }

    /// Replace the target and wait for admission only.
    ///
    /// # Errors
    /// Returns a transport failure or a refusal.
    pub async fn update(&mut self, target: LivePose) -> Result<()> {
        self.send(Some(target)).await
    }

    /// Brake and wait for a hold while retaining the control group.
    ///
    /// # Errors
    /// Returns an error if the hold cannot be confirmed.
    pub async fn hold(&mut self) -> Result<()> {
        self.send(None).await
    }

    /// End input and wait until the reservation has been released.
    ///
    /// # Errors
    /// Returns a failure if the job did not complete.
    pub async fn finish(self) -> Result<()> {
        self.client
            .send_job_input_http(self.run.id(), &JobInput::Finish)
            .await?;
        let record = self.run.wait().await?;
        if matches!(record.phase, JobRunPhase::Completed) {
            Ok(())
        } else {
            Err(Error::Connection(format!(
                "Interactive job ended: {:?}",
                record.phase
            )))
        }
    }
}

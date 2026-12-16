//! A live motion replaces one target at a time, without waiting for arrival.
use crate::{Error, Result, RuaClient};
use hebbian_contracts::{JointSpeed, LiveMotionRequest, LivePose};

/// A single arm reservation. Explicitly finish on release. Silence expires at the controller.
pub struct LiveMotion {
    client: RuaClient,
    id: String,
    sequence: u32,
}

impl RuaClient {
    /// Reserve a holding arm without moving it. Send a target promptly after opening.
    ///
    /// # Errors
    /// Returns the server refusal or transport error if the arm cannot be reserved.
    pub async fn open_live_motion(
        &self,
        arm: &str,
        expected_revision: u64,
        max_joint_speed: Option<JointSpeed>,
    ) -> Result<LiveMotion> {
        let receipt = self
            .live_motion_http(&LiveMotionRequest::Open {
                arm: arm.to_owned(),
                expected_revision,
                max_joint_speed,
                server_instance_id: self.get_server_instance().await?.id,
            })
            .await?;
        Ok(LiveMotion {
            client: self.clone(),
            id: receipt.motion_id,
            sequence: 0,
        })
    }
}

impl LiveMotion {
    /// Wait for target admission only. Send fresh targets while input is held.
    ///
    /// # Errors
    /// Returns a failure if the input is refused or the stream ended.
    pub async fn update(&mut self, target: LivePose) -> Result<()> {
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or_else(|| Error::Connection("Live motion sequence exhausted".into()))?;
        self.client
            .live_motion_http(&LiveMotionRequest::Update {
                motion_id: self.id.clone(),
                sequence: self.sequence,
                target,
            })
            .await?;
        Ok(())
    }

    /// Release this motion and request braking.
    ///
    /// # Errors
    /// Returns a failure if the server cannot confirm the release.
    pub async fn finish(self) -> Result<()> {
        self.client
            .live_motion_http(&LiveMotionRequest::Finish { motion_id: self.id })
            .await?;
        Ok(())
    }
}

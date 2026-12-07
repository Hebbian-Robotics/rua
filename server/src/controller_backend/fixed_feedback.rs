use anyhow::{Context, ensure};
use hebbian_rua_core::config::ControllerConfig;
use hebbian_rua_core::plant::{Feedback, ObservationSource};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    positions_radians: Vec<f64>,
    gripper_radians: Option<f64>,
}

impl Settings {
    fn parse(config: &ControllerConfig) -> anyhow::Result<Self> {
        let backend = config
            .backend
            .as_ref()
            .context("Missing fixed feedback settings")?;
        let settings = Self::deserialize(&backend.settings)?;
        ensure!(
            settings.positions_radians.len() == config.joint_count
                && settings
                    .positions_radians
                    .iter()
                    .all(|position| position.is_finite()),
            "positions_radians must contain one finite value per joint"
        );
        ensure!(
            settings.gripper_radians.is_some() == config.gripper.is_some()
                && settings.gripper_radians.is_none_or(f64::is_finite),
            "gripper_radians must contain a finite value when a gripper is configured"
        );
        Ok(settings)
    }
}

struct FixedFeedback(Settings);

impl ObservationSource for FixedFeedback {
    fn read_feedback_into(&mut self, feedback: &mut Feedback) -> anyhow::Result<()> {
        feedback.positions.clone_from(&self.0.positions_radians);
        feedback.velocities.resize(feedback.positions.len(), 0.0);
        feedback.velocities.fill(0.0);
        feedback.efforts.resize(feedback.positions.len(), 0.0);
        feedback.efforts.fill(0.0);
        feedback.temperatures_celsius.clear();
        feedback.voltages_volts.clear();
        feedback.environment_confirmations.clear();
        feedback.gripper_angle = self.0.gripper_radians;
        feedback.fault = None;
        Ok(())
    }
}

pub(super) fn validate(config: &ControllerConfig) -> anyhow::Result<()> {
    Settings::parse(config).map(|_| ())
}

pub(super) fn open(config: &ControllerConfig) -> anyhow::Result<Box<dyn ObservationSource>> {
    Ok(Box::new(FixedFeedback(Settings::parse(config)?)))
}

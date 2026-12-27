use anyhow::Context;
use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller::plant::{Feedback, FeedbackLayout, ObservationSource};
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
        FeedbackLayout::exact(config.joint_count, config.gripper.is_some())
            .validate_positions(&settings.positions_radians, settings.gripper_radians)?;
        Ok(settings)
    }
}

struct FixedFeedback(Settings);

impl ObservationSource for FixedFeedback {
    fn read_feedback_into(&mut self, feedback: &mut Feedback) -> anyhow::Result<()> {
        feedback.clear();
        feedback.positions.clone_from(&self.0.positions_radians);
        feedback.velocities.resize(feedback.positions.len(), 0.0);
        feedback.efforts.resize(feedback.positions.len(), 0.0);
        feedback.gripper_angle = self.0.gripper_radians;
        Ok(())
    }
}

pub fn validate(config: &ControllerConfig) -> anyhow::Result<()> {
    Settings::parse(config).map(|_| ())
}

pub fn open(config: &ControllerConfig) -> anyhow::Result<Box<dyn ObservationSource>> {
    Ok(Box::new(FixedFeedback(Settings::parse(config)?)))
}

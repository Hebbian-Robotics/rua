#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "This adapter translates control-loop operations to the standalone hardware driver."
)]

use crate::plant::{
    CommunicationFailure, Feedback, Plant, PlantWritePermit, Reconnection, RecoveryObservation,
};
use hebbian_so101::driver::{ServoBus, Servos};
use hebbian_so101::telemetry as hardware;

pub(crate) fn server_error(error: anyhow::Error) -> anyhow::Error {
    if error.is::<hardware::CommunicationFailure>() {
        let message = error.to_string();
        error.context(CommunicationFailure(message))
    } else {
        error
    }
}

impl From<hardware::Feedback> for Feedback {
    fn from(feedback: hardware::Feedback) -> Self {
        Self {
            positions: feedback.positions,
            velocities: feedback.velocities,
            efforts: feedback.efforts,
            temperatures_celsius: feedback.temperatures_celsius,
            voltages_volts: feedback.voltages_volts,
            environment_confirmations: feedback.environment_confirmations,
            gripper_angle: feedback.gripper_angle,
            fault: feedback.fault,
        }
    }
}

impl From<Feedback> for hardware::Feedback {
    fn from(feedback: Feedback) -> Self {
        Self {
            positions: feedback.positions,
            velocities: feedback.velocities,
            efforts: feedback.efforts,
            temperatures_celsius: feedback.temperatures_celsius,
            voltages_volts: feedback.voltages_volts,
            environment_confirmations: feedback.environment_confirmations,
            gripper_angle: feedback.gripper_angle,
            fault: feedback.fault,
        }
    }
}

impl From<hardware::RecoveryObservation> for RecoveryObservation {
    fn from(observation: hardware::RecoveryObservation) -> Self {
        Self {
            feedback: observation.feedback.into(),
            motor_torque: observation.motor_torque,
            health_issue: observation.health_issue,
        }
    }
}

impl<B: ServoBus> Plant for Servos<B> {
    fn read_feedback_into(&mut self, feedback: &mut Feedback) -> anyhow::Result<()> {
        // INVARIANT: Move buffers across the boundary and return them even when a read fails.
        let mut hardware_feedback = std::mem::take(feedback).into();
        let result = Servos::read_feedback_into(self, &mut hardware_feedback).map_err(server_error);
        *feedback = hardware_feedback.into();
        result
    }

    fn inspect_startup(&mut self) -> anyhow::Result<RecoveryObservation> {
        Servos::inspect_startup(self)
            .map(Into::into)
            .map_err(server_error)
    }

    fn observe_recovery(&mut self) -> anyhow::Result<RecoveryObservation> {
        Servos::observe_recovery(self)
            .map(Into::into)
            .map_err(server_error)
    }

    fn hold_recovery(&mut self, _permit: &PlantWritePermit) -> anyhow::Result<RecoveryObservation> {
        Servos::hold_recovery(self)
            .map(Into::into)
            .map_err(server_error)
    }

    fn enable_recovery(
        &mut self,
        _permit: &PlantWritePermit,
        drift_limit_radians: f64,
    ) -> anyhow::Result<RecoveryObservation> {
        Servos::enable_recovery(self, drift_limit_radians)
            .map(Into::into)
            .map_err(server_error)
    }

    fn command(
        &mut self,
        _permit: &PlantWritePermit,
        positions: &[f64],
        _seconds: f64,
    ) -> anyhow::Result<()> {
        Servos::command(self, positions).map_err(server_error)
    }

    fn command_gripper(&mut self, _permit: &PlantWritePermit, angle: f64) -> anyhow::Result<()> {
        Servos::command_gripper(self, angle).map_err(server_error)
    }

    fn preflight(&mut self) -> anyhow::Result<()> {
        Servos::preflight(self).map_err(server_error)
    }

    fn enable(&mut self, _permit: &PlantWritePermit) -> anyhow::Result<()> {
        Servos::enable(self).map_err(server_error)
    }

    fn release(&mut self, _permit: &PlantWritePermit) -> anyhow::Result<()> {
        Servos::release(self).map_err(server_error)
    }

    fn reconnect(&mut self) -> Reconnection {
        match Servos::reconnect(self) {
            hardware::Reconnection::Waiting => Reconnection::Waiting,
            hardware::Reconnection::Restored => Reconnection::Restored,
            hardware::Reconnection::Failed(error) => Reconnection::Failed(server_error(error)),
        }
    }
}

use std::borrow::Cow;

use anyhow::{Context, ensure};
use serde::Deserialize;

use crate::config::{ControllerConfig, FeetechConfig};

pub const FEETECH_BACKEND_NAME: &str = "feetech";

pub(super) fn feetech_settings(
    config: &ControllerConfig,
) -> anyhow::Result<Cow<'_, FeetechConfig>> {
    let settings = if let Some(settings) = &config.feetech {
        Cow::Borrowed(settings)
    } else {
        let backend = config
            .backend
            .as_ref()
            .filter(|backend| backend.name == FEETECH_BACKEND_NAME)
            .context("This command needs a Feetech backend")?;
        Cow::Owned(
            FeetechConfig::deserialize(&backend.settings).context("Invalid Feetech settings")?,
        )
    };
    ensure!(
        config.enable_checks.is_some(),
        "A Feetech arm requires enable checks"
    );
    ensure!(
        settings.joints.len() == config.joint_count,
        "The Feetech bus needs one motor per joint"
    );
    settings.validate()?;
    Ok(settings)
}

pub fn open_uart_plant<OpenTransport>(
    config: &ControllerConfig,
    open_transport: OpenTransport,
) -> anyhow::Result<impl Plant + use<OpenTransport>>
where
    OpenTransport: Fn() -> anyhow::Result<Box<dyn hebbian_so101::driver::SerialTransport>>
        + Send
        + Sync
        + 'static,
{
    use hebbian_so101::driver::FeetechBus;

    let settings = feetech_settings(config)?.into_owned();
    let ids: Vec<u8> = settings
        .joints
        .iter()
        .map(|motor| motor.id)
        .chain(settings.gripper.iter().map(|gripper| gripper.motor.id))
        .chain(settings.passive_motor_ids.iter().copied())
        .collect();
    let bus = FeetechBus::open_with_transport("Feetech UART", &ids, open_transport)?;
    Servos::new(bus, settings)
}

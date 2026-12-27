#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "This adapter translates control-loop operations to the standalone hardware driver."
)]

use crate::config::feetech_settings;
use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller::plant::{
    CommunicationFailure, EnvironmentConfirmation, Feedback, Plant, PlantWritePermit, Reconnection,
    RecoveryObservation,
};
use hebbian_so101::driver::{FeetechBus, ServoBus, Servos};
use hebbian_so101::telemetry as hardware;

pub(crate) fn controller_error(error: anyhow::Error) -> anyhow::Error {
    if error.is::<hardware::CommunicationFailure>() {
        let message = error.to_string();
        error.context(CommunicationFailure(message))
    } else {
        error
    }
}

pub struct ServoPlant<B: ServoBus> {
    pub(super) servos: Servos<B>,
    feedback: hardware::Feedback,
}

impl<B: ServoBus> ServoPlant<B> {
    pub(super) fn new(servos: Servos<B>) -> Self {
        Self {
            servos,
            feedback: hardware::Feedback::default(),
        }
    }
}

fn swap_measurements(controller: &mut Feedback, bus: &mut hardware::Feedback) {
    use std::mem::swap;
    swap(&mut controller.positions, &mut bus.positions);
    swap(&mut controller.velocities, &mut bus.velocities);
    swap(&mut controller.efforts, &mut bus.efforts);
    swap(
        &mut controller.temperatures_celsius,
        &mut bus.temperatures_celsius,
    );
    swap(&mut controller.voltages_volts, &mut bus.voltages_volts);
    swap(&mut controller.gripper_angle, &mut bus.gripper_angle);
    swap(&mut controller.fault, &mut bus.fault);
}

fn transfer_feedback(controller: &mut Feedback, bus: &mut hardware::Feedback) {
    swap_measurements(controller, bus);
    controller.source_frame_id = None;
    controller.environment_confirmations.clear();
    controller
        .environment_confirmations
        .extend(
            bus.environment_confirmations
                .iter()
                .map(|reading| EnvironmentConfirmation {
                    motor_id: reading.motor_id,
                    temperature_celsius: reading.temperature_celsius,
                    voltage_volts: reading.voltage_volts,
                    status: reading.status,
                    packet_status: reading.packet_status,
                }),
        );
}

pub(super) fn controller_observation(
    mut observation: hardware::RecoveryObservation,
) -> RecoveryObservation {
    let mut feedback = Feedback::default();
    transfer_feedback(&mut feedback, &mut observation.feedback);
    RecoveryObservation {
        feedback,
        motor_torque: observation.motor_torque,
        health_issue: observation.health_issue,
    }
}

impl<B: ServoBus> Plant for ServoPlant<B> {
    fn read_feedback_into(&mut self, feedback: &mut Feedback) -> anyhow::Result<()> {
        // INVARIANT: Return the controller's buffers even on a failed read.
        swap_measurements(feedback, &mut self.feedback);
        let result = self
            .servos
            .read_feedback_into(&mut self.feedback)
            .map_err(controller_error);
        transfer_feedback(feedback, &mut self.feedback);
        result
    }

    fn inspect_startup(&mut self) -> anyhow::Result<RecoveryObservation> {
        self.servos
            .inspect_startup()
            .map(controller_observation)
            .map_err(controller_error)
    }

    fn observe_recovery(&mut self) -> anyhow::Result<RecoveryObservation> {
        self.servos
            .observe_recovery()
            .map(controller_observation)
            .map_err(controller_error)
    }

    fn hold_recovery(&mut self, _permit: &PlantWritePermit) -> anyhow::Result<RecoveryObservation> {
        self.servos
            .hold_recovery()
            .map(controller_observation)
            .map_err(controller_error)
    }

    fn enable_recovery(
        &mut self,
        _permit: &PlantWritePermit,
        drift_limit_radians: f64,
    ) -> anyhow::Result<RecoveryObservation> {
        self.servos
            .enable_recovery(drift_limit_radians)
            .map(controller_observation)
            .map_err(controller_error)
    }

    fn command(
        &mut self,
        _permit: &PlantWritePermit,
        positions: &[f64],
        _seconds: f64,
    ) -> anyhow::Result<()> {
        self.servos.command(positions).map_err(controller_error)
    }

    fn command_gripper(&mut self, _permit: &PlantWritePermit, angle: f64) -> anyhow::Result<()> {
        self.servos.command_gripper(angle).map_err(controller_error)
    }

    fn preflight(&mut self) -> anyhow::Result<()> {
        self.servos.preflight().map_err(controller_error)
    }

    fn enable(&mut self, _permit: &PlantWritePermit) -> anyhow::Result<()> {
        self.servos.enable().map_err(controller_error)
    }

    fn release(&mut self, _permit: &PlantWritePermit) -> anyhow::Result<()> {
        self.servos.release().map_err(controller_error)
    }

    fn reconnect(&mut self) -> Reconnection {
        match self.servos.reconnect() {
            hardware::Reconnection::Waiting => Reconnection::Waiting,
            hardware::Reconnection::Restored => Reconnection::Restored,
            hardware::Reconnection::Failed(error) => Reconnection::Failed(controller_error(error)),
        }
    }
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
    let settings = feetech_settings(config)?;
    let ids: Vec<u8> = settings
        .joints
        .iter()
        .map(|motor| motor.id)
        .chain(settings.gripper.iter().map(|gripper| gripper.motor.id))
        .chain(settings.passive_motor_ids.iter().copied())
        .collect();
    let bus = FeetechBus::open_with_transport("Feetech UART", &ids, open_transport)?;
    Servos::new(bus, settings).map(ServoPlant::new)
}

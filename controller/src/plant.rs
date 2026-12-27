use crate::motion_values::MeasuredPositions;

/// Authority borrowed by an adapter while the controller applies a plant write.
///
/// Callers outside the controller runner cannot construct the authority.
///
/// ```compile_fail,E0451
/// use hebbian_rua_controller::plant::PlantWritePermit;
///
/// let permit = PlantWritePermit { _private: () };
/// ```
///
/// An adapter needs a permit to apply a setpoint.
///
/// ```compile_fail,E0061
/// use hebbian_rua_controller::plant::{NoPhysicsStandIn, Plant};
///
/// let mut plant = NoPhysicsStandIn::at(vec![0.0], 0.1);
/// plant.command(&[0.1], 0.01).unwrap();
/// ```
pub use crate::control_loop::PlantWritePermit;

#[derive(Debug)]
pub struct CommunicationFailure(pub String);

impl std::fmt::Display for CommunicationFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for CommunicationFailure {}

/// An independent follow-up to a severe environmental reading.
#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentConfirmation {
    pub motor_id: u8,
    pub temperature_celsius: f64,
    pub voltage_volts: f64,
    pub status: i64,
    pub packet_status: u8,
}

#[derive(Clone, Default)]
pub struct Feedback {
    pub source_frame_id: Option<hebbian_contracts::SourceFrameId>,
    pub positions: Vec<f64>,
    pub velocities: Vec<f64>,
    pub efforts: Vec<f64>,
    pub contacts: hebbian_contracts::ContactStates,
    // CONSTRAINT: Telemetry follows driven-motor order, with the gripper last; plants without thermometers leave it empty.
    pub temperatures_celsius: Vec<f64>,
    pub voltages_volts: Vec<f64>,
    // INVARIANT: Follow-up confirmations do not replace the initial telemetry arrays.
    pub environment_confirmations: Vec<EnvironmentConfirmation>,
    pub gripper_angle: Option<f64>,
    pub fault: Option<String>,
}

#[derive(Clone, Copy)]
enum GripperFeedback {
    Required,
    Absent,
    Optional,
}

#[derive(Clone, Copy)]
pub struct FeedbackLayout {
    joint_count: usize,
    gripper: GripperFeedback,
}

impl FeedbackLayout {
    /// A driver must supply exactly the measurements it declared.
    #[must_use]
    pub fn exact(joint_count: usize, has_gripper: bool) -> Self {
        Self {
            joint_count,
            gripper: if has_gripper {
                GripperFeedback::Required
            } else {
                GripperFeedback::Absent
            },
        }
    }

    fn for_controller(config: &crate::config::ControllerConfig) -> Self {
        // CONSTRAINT: Native plants may report a jaw that the controller does not drive.
        Self {
            joint_count: config.joint_count,
            gripper: if config.gripper.is_some() {
                GripperFeedback::Required
            } else {
                GripperFeedback::Optional
            },
        }
    }

    pub fn validate_positions(
        self,
        positions: &[f64],
        gripper_angle: Option<f64>,
    ) -> anyhow::Result<MeasuredPositions<'_>> {
        match (self.gripper, gripper_angle) {
            (GripperFeedback::Required, None) => {
                anyhow::bail!("Missing feedback for the configured gripper")
            }
            (GripperFeedback::Absent, Some(_)) => anyhow::bail!("Unexpected gripper feedback"),
            (_, Some(angle)) => anyhow::ensure!(angle.is_finite(), "Invalid gripper feedback"),
            (_, None) => {}
        }
        MeasuredPositions::new(positions, self.joint_count)
    }

    pub fn validate<'a>(
        self,
        positions: &'a [f64],
        velocities: &[f64],
        efforts: &[f64],
        gripper_angle: Option<f64>,
    ) -> anyhow::Result<MeasuredPositions<'a>> {
        let positions = self.validate_positions(positions, gripper_angle)?;
        for (name, values) in [("velocity", velocities), ("effort", efforts)] {
            anyhow::ensure!(
                crate::numeric::is_finite_joint_vector(values, self.joint_count),
                "Invalid joint {name} feedback: expected {} finite values, got {} values",
                self.joint_count,
                values.len()
            );
        }
        Ok(positions)
    }
}

pub(crate) struct TrustedFeedback<'a> {
    pub(crate) feedback: &'a Feedback,
    pub(crate) positions: MeasuredPositions<'a>,
}

impl Feedback {
    /// Start a new measurement while retaining the allocated buffers.
    pub fn clear(&mut self) {
        self.positions.clear();
        self.velocities.clear();
        self.efforts.clear();
        self.contacts.clear();
        self.temperatures_celsius.clear();
        self.voltages_volts.clear();
        self.environment_confirmations.clear();
        self.source_frame_id = None;
        self.gripper_angle = None;
        self.fault = None;
    }

    pub(crate) fn validate_for_cycle(
        &self,
        config: &crate::config::ControllerConfig,
    ) -> anyhow::Result<TrustedFeedback<'_>> {
        let positions = FeedbackLayout::for_controller(config).validate(
            &self.positions,
            &self.velocities,
            &self.efforts,
            self.gripper_angle,
        )?;
        Ok(TrustedFeedback {
            feedback: self,
            positions,
        })
    }

    pub(crate) fn measured_positions(
        &self,
        config: &crate::config::ControllerConfig,
    ) -> anyhow::Result<MeasuredPositions<'_>> {
        FeedbackLayout::for_controller(config)
            .validate_positions(&self.positions, self.gripper_angle)
    }
}

pub struct RecoveryObservation {
    pub feedback: Feedback,
    pub motor_torque: Vec<(u8, bool)>,
    pub health_issue: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pacing {
    Clock,
    // CONSTRAINT: Reply-paced simulation advances by the nominal period and waits out wall time so server timeouts remain meaningful.
    RepliesAtClockSpeed,
    RepliesAsFastAsPossible,
}

impl Pacing {
    #[must_use]
    pub fn simulator(real_time: bool) -> Self {
        if real_time {
            Self::RepliesAtClockSpeed
        } else {
            Self::RepliesAsFastAsPossible
        }
    }

    #[must_use]
    pub(crate) fn is_set_by_replies(self) -> bool {
        self != Self::Clock
    }
}

pub enum Reconnection {
    Waiting,
    Failed(anyhow::Error),
    Restored,
}

// ROBOT-SAFETY: A plant that cannot be read or commanded leaves the loop unable to keep the
// control group under control. An enabled control group is released first as well as the plant
// allows; one that cannot be released keeps holding its last goal. A simulator
// that is gone ends the loop; a bus can reconnect and verify its hold.
pub trait Plant {
    /// Unit declared by a feedback source independently of the server profile.
    fn effort_unit(&self) -> Option<hebbian_contracts::EffortUnit> {
        None
    }

    fn inspect_startup(&mut self) -> anyhow::Result<RecoveryObservation> {
        self.observe_recovery()
    }

    fn observe_recovery(&mut self) -> anyhow::Result<RecoveryObservation> {
        anyhow::bail!("Recovery inspection is not supported by this plant")
    }

    fn hold_recovery(&mut self, _permit: &PlantWritePermit) -> anyhow::Result<RecoveryObservation> {
        anyhow::bail!("Energized recovery is not supported by this plant")
    }
    // ROBOT-SAFETY: Recovery may re-enable lost torque only after the operator supports the control group and configuration, health and stability checks pass.
    fn enable_recovery(
        &mut self,
        _permit: &PlantWritePermit,
        _drift_limit_radians: f64,
    ) -> anyhow::Result<RecoveryObservation> {
        anyhow::bail!("Approved recovery is not supported by this plant")
    }
    // CONSTRAINT: Replace every feedback field and reuse its buffers to avoid allocations in the control cycle. Failed reads leave feedback unspecified.
    fn read_feedback_into(&mut self, feedback: &mut Feedback) -> anyhow::Result<()>;

    fn read_feedback(&mut self) -> anyhow::Result<Feedback> {
        let mut feedback = Feedback::default();
        self.read_feedback_into(&mut feedback)?;
        Ok(feedback)
    }
    fn command(
        &mut self,
        _permit: &PlantWritePermit,
        positions: &[f64],
        seconds: f64,
    ) -> anyhow::Result<()>;
    fn command_gripper(&mut self, _permit: &PlantWritePermit, angle: f64) -> anyhow::Result<()>;
    fn preflight(&mut self) -> anyhow::Result<()>;
    fn enable(&mut self, _permit: &PlantWritePermit) -> anyhow::Result<()>;
    fn release(&mut self, _permit: &PlantWritePermit) -> anyhow::Result<()>;

    // ROBOT-SAFETY: Poll getting a plant back after it stopped answering, without blocking the
    // cycle. Torque is never turned on by it. A plant with no connection to
    // reopen is back once it can be read.
    fn reconnect(&mut self) -> Reconnection {
        match self.read_feedback() {
            Ok(_) => Reconnection::Restored,
            Err(failure) => Reconnection::Failed(failure),
        }
    }

    fn pacing(&self) -> Pacing {
        Pacing::Clock
    }

    fn advance(&mut self, _permit: &PlantWritePermit, _seconds: f64) -> anyhow::Result<()> {
        Ok(())
    }

    // ROBOT-SAFETY: Start the guard before enabling torque so it can take over if this process stops.
    fn start_guard(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn start_guard_with_keepalive(
        &mut self,
        _keepalive: &mut dyn FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        self.start_guard()
    }

    // ROBOT-SAFETY: An enabled control group requires a heartbeat every cycle; losing the guard leaves it unwatched.
    fn heartbeat(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    // ROBOT-SAFETY: Stop the guard only after the motors are off.
    fn stop_guard(&mut self) -> Vec<String> {
        Vec::new()
    }
}

/// Feedback source for a backend that never writes actuator commands.
pub trait ObservationSource {
    fn effort_unit(&self) -> Option<hebbian_contracts::EffortUnit> {
        None
    }

    fn read_feedback_into(&mut self, feedback: &mut Feedback) -> anyhow::Result<()>;
}

pub struct ObservationOnlyPlant {
    source: Box<dyn ObservationSource>,
}

impl ObservationOnlyPlant {
    #[must_use]
    pub fn new(source: Box<dyn ObservationSource>) -> Self {
        Self { source }
    }
}

impl Plant for ObservationOnlyPlant {
    fn effort_unit(&self) -> Option<hebbian_contracts::EffortUnit> {
        self.source.effort_unit()
    }

    fn read_feedback_into(&mut self, feedback: &mut Feedback) -> anyhow::Result<()> {
        self.source.read_feedback_into(feedback)
    }

    fn command(
        &mut self,
        _permit: &PlantWritePermit,
        _positions: &[f64],
        _seconds: f64,
    ) -> anyhow::Result<()> {
        anyhow::bail!("This control group is observation-only")
    }

    fn command_gripper(&mut self, _permit: &PlantWritePermit, _angle: f64) -> anyhow::Result<()> {
        anyhow::bail!("This control group is observation-only")
    }

    fn preflight(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn enable(&mut self, _permit: &PlantWritePermit) -> anyhow::Result<()> {
        anyhow::bail!("This control group is observation-only")
    }

    // ROBOT-SAFETY: The controller has no actuator write path for an observation source.
    fn release(&mut self, _permit: &PlantWritePermit) -> anyhow::Result<()> {
        Ok(())
    }
}

impl<P: Plant + ?Sized> Plant for Box<P> {
    fn effort_unit(&self) -> Option<hebbian_contracts::EffortUnit> {
        (**self).effort_unit()
    }

    fn inspect_startup(&mut self) -> anyhow::Result<RecoveryObservation> {
        (**self).inspect_startup()
    }

    fn observe_recovery(&mut self) -> anyhow::Result<RecoveryObservation> {
        (**self).observe_recovery()
    }

    fn hold_recovery(&mut self, permit: &PlantWritePermit) -> anyhow::Result<RecoveryObservation> {
        (**self).hold_recovery(permit)
    }

    fn enable_recovery(
        &mut self,
        permit: &PlantWritePermit,
        drift_limit_radians: f64,
    ) -> anyhow::Result<RecoveryObservation> {
        (**self).enable_recovery(permit, drift_limit_radians)
    }

    fn read_feedback_into(&mut self, feedback: &mut Feedback) -> anyhow::Result<()> {
        (**self).read_feedback_into(feedback)
    }

    fn read_feedback(&mut self) -> anyhow::Result<Feedback> {
        (**self).read_feedback()
    }

    fn command(
        &mut self,
        permit: &PlantWritePermit,
        positions: &[f64],
        seconds: f64,
    ) -> anyhow::Result<()> {
        (**self).command(permit, positions, seconds)
    }

    fn command_gripper(&mut self, permit: &PlantWritePermit, angle: f64) -> anyhow::Result<()> {
        (**self).command_gripper(permit, angle)
    }

    fn preflight(&mut self) -> anyhow::Result<()> {
        (**self).preflight()
    }

    fn enable(&mut self, permit: &PlantWritePermit) -> anyhow::Result<()> {
        (**self).enable(permit)
    }

    fn release(&mut self, permit: &PlantWritePermit) -> anyhow::Result<()> {
        (**self).release(permit)
    }

    fn reconnect(&mut self) -> Reconnection {
        (**self).reconnect()
    }

    fn pacing(&self) -> Pacing {
        (**self).pacing()
    }

    fn advance(&mut self, permit: &PlantWritePermit, seconds: f64) -> anyhow::Result<()> {
        (**self).advance(permit, seconds)
    }

    fn start_guard(&mut self) -> anyhow::Result<()> {
        (**self).start_guard()
    }

    fn start_guard_with_keepalive(
        &mut self,
        keepalive: &mut dyn FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        (**self).start_guard_with_keepalive(keepalive)
    }

    fn heartbeat(&mut self) -> anyhow::Result<()> {
        (**self).heartbeat()
    }

    fn stop_guard(&mut self) -> Vec<String> {
        (**self).stop_guard()
    }
}

// WHY: Stands in for a control group where physics does not matter: tests, the viewer's reach preview and
// `stand_in` server deployments. Joints ease toward their commands with a time constant; nothing
// models contacts, the table, gravity, loads or the real servos' delay, so it cannot judge motion.
pub struct NoPhysicsStandIn {
    positions: Vec<f64>,
    gripper_angle: Option<f64>,
    velocities: Vec<f64>,
    time_constant_seconds: f64,
}

impl NoPhysicsStandIn {
    #[must_use]
    pub fn at(positions: Vec<f64>, time_constant_seconds: f64) -> Self {
        let velocities = vec![0.0; positions.len()];
        Self {
            positions,
            gripper_angle: None,
            velocities,
            time_constant_seconds,
        }
    }

    #[must_use]
    pub fn with_gripper(mut self, angle: f64) -> Self {
        self.gripper_angle = Some(angle);
        self
    }
    pub(crate) fn step(&mut self, positions: &[f64], seconds: f64) {
        let blend = 1.0 - (-seconds / self.time_constant_seconds).exp();
        for (index, target) in positions.iter().enumerate() {
            let step = (target - self.positions[index]) * blend;
            self.positions[index] += step;
            self.velocities[index] = step / seconds;
        }
    }
}

impl Plant for NoPhysicsStandIn {
    // CONSTRAINT: Physics advances by the configured timestep, as with the socket simulator.
    // OS scheduling jitter is not physical servo lag and must not alter the plant.
    fn pacing(&self) -> Pacing {
        Pacing::RepliesAtClockSpeed
    }

    fn read_feedback_into(&mut self, feedback: &mut Feedback) -> anyhow::Result<()> {
        feedback.clear();
        feedback.positions.clone_from(&self.positions);
        feedback.velocities.clone_from(&self.velocities);
        feedback.efforts.resize(self.positions.len(), 0.0);
        feedback.gripper_angle = self.gripper_angle;
        Ok(())
    }

    fn command(
        &mut self,
        _permit: &PlantWritePermit,
        positions: &[f64],
        seconds: f64,
    ) -> anyhow::Result<()> {
        self.step(positions, seconds);
        Ok(())
    }

    fn command_gripper(&mut self, _permit: &PlantWritePermit, angle: f64) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.gripper_angle.is_some(),
            "This control group has no gripper"
        );
        self.gripper_angle = Some(angle);
        Ok(())
    }

    fn preflight(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn enable(&mut self, _permit: &PlantWritePermit) -> anyhow::Result<()> {
        Ok(())
    }

    fn release(&mut self, _permit: &PlantWritePermit) -> anyhow::Result<()> {
        Ok(())
    }
}

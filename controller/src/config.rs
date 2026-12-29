use std::time::Duration;

use anyhow::{Context, bail};
use hebbian_robot_geometry::joint_limits::JointRecoveryLimits;
use serde::Serialize;

use crate::numeric::positive_clock_duration;

pub use hebbian_contracts::default_trace_directory;
pub use hebbian_contracts::{
    BackendConfig, BasePose, CommandSpace, ControllerConfigInput, EnableChecks, GripperLimits,
    GuardConfig, MotionLimits, PolicyConfig, RobotSetupDescription, SelfCollisionConfig,
    SimPlantConfig,
};

#[derive(Debug, Clone, Copy)]
pub struct SimTimeouts {
    pub connect: Duration,
    pub reply: Duration,
    pub real_time: bool,
}

impl TryFrom<&SimPlantConfig> for SimTimeouts {
    type Error = anyhow::Error;

    fn try_from(config: &SimPlantConfig) -> anyhow::Result<Self> {
        Ok(Self {
            connect: positive_clock_duration(
                config.connect_timeout_seconds,
                "Simulator connect timeout",
            )?,
            reply: positive_clock_duration(
                config.reply_timeout_seconds,
                "Simulator reply timeout",
            )?,
            real_time: config.real_time,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ControlTiming {
    pub period: Duration,
    pub maximum_step_seconds: f64,
    pub deadline: Duration,
    pub stream_goal_timeout: Duration,
}

#[derive(Debug, Clone, Copy)]
#[cfg(feature = "host")]
pub(crate) struct GuardTiming {
    pub heartbeat_timeout: Duration,
    pub poll: Duration,
    pub hold_limit: Duration,
}

#[cfg(feature = "host")]
impl TryFrom<&GuardConfig> for GuardTiming {
    type Error = anyhow::Error;

    fn try_from(config: &GuardConfig) -> anyhow::Result<Self> {
        Ok(Self {
            heartbeat_timeout: positive_clock_duration(
                config.heartbeat_timeout_seconds,
                "Guard heartbeat timeout",
            )?,
            poll: positive_clock_duration(config.poll_seconds, "Guard poll interval")?,
            hold_limit: positive_clock_duration(config.hold_limit_seconds, "Guard hold limit")?,
        })
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct ControllerConfig {
    input: ControllerConfigInput,
    #[serde(skip)]
    recovery_limits: JointRecoveryLimits,
    #[serde(skip)]
    jaw_yaw_roll_index: Option<usize>,
    #[serde(skip)]
    simulator_timeouts: Option<SimTimeouts>,
    #[serde(skip)]
    pub(crate) control_timing: ControlTiming,
    #[serde(skip)]
    #[cfg(feature = "host")]
    pub(crate) guard_timing: Option<GuardTiming>,
}

impl std::ops::Deref for ControllerConfig {
    type Target = ControllerConfigInput;

    fn deref(&self) -> &Self::Target {
        &self.input
    }
}

impl TryFrom<ControllerConfigInput> for ControllerConfig {
    type Error = anyhow::Error;

    fn try_from(input: ControllerConfigInput) -> anyhow::Result<Self> {
        let recovery_limits = validated_recovery_limits(&input)?;
        anyhow::ensure!(
            (input.tool_link.is_none() && input.policy.is_none())
                || input.jaw_closing_axis.is_some(),
            "Pose control requires a jaw_closing_axis"
        );
        let jaw_yaw_roll_index = input
            .jaw_yaw_roll_joint
            .as_ref()
            .map(|joint| {
                anyhow::ensure!(
                    input.tool_link.is_some(),
                    "jaw_yaw_roll_joint requires a tool_link"
                );
                input
                    .driven_joints
                    .iter()
                    .take(input.joint_count)
                    .position(|name| name == joint)
                    .with_context(|| {
                        format!("jaw_yaw_roll_joint {joint:?} must name a driven arm joint")
                    })
            })
            .transpose()?;
        let control_timing = ControlTiming {
            period: positive_clock_duration(
                1.0 / input.frequency_hertz,
                "Control period (from frequency_hertz)",
            )?,
            maximum_step_seconds: 2.0 / input.frequency_hertz,
            deadline: positive_clock_duration(
                input.loop_deadline_seconds,
                "Control loop deadline",
            )?,
            stream_goal_timeout: positive_clock_duration(
                input.stream_goal_timeout_seconds,
                "Stream goal timeout",
            )?,
        };
        #[cfg(not(feature = "host"))]
        anyhow::ensure!(
            input.guard.is_none(),
            "The independent safety guard is unavailable in this build"
        );
        #[cfg(feature = "host")]
        let guard_timing = input
            .guard
            .as_ref()
            .map(GuardTiming::try_from)
            .transpose()?;
        let simulator_timeouts = input
            .sim_plant
            .as_ref()
            .map(SimTimeouts::try_from)
            .transpose()?;
        Ok(Self {
            input,
            recovery_limits,
            jaw_yaw_roll_index,
            simulator_timeouts,
            control_timing,
            #[cfg(feature = "host")]
            guard_timing,
        })
    }
}

impl ControllerConfig {
    pub(crate) fn driven_motor_count(&self) -> usize {
        self.joint_count + usize::from(self.gripper.is_some())
    }

    pub(crate) fn policy_lead_law(&self) -> crate::policy::TargetLeadLaw {
        let mut load_limited_radians = vec![f64::INFINITY; self.joint_count];
        if let Some(slopes) = &self.reported_load_percent_per_radian_of_lead {
            for ((limit, effort_limit), slope) in load_limited_radians
                .iter_mut()
                .zip(&self.joint_effort_limits)
                .zip(slopes)
            {
                *limit = effort_limit / slope;
            }
        }
        crate::policy::TargetLeadLaw {
            static_radians: self.tracking_static_margin_radians,
            following_seconds: self.tracking_following_lag_seconds,
            max_joint_speed: self.max_joint_speed,
            load_limited_radians,
        }
    }

    #[must_use]
    pub fn control_group_trace_directory(
        &self,
        control_group: &str,
        control_group_count: usize,
    ) -> std::path::PathBuf {
        let directory = std::path::PathBuf::from(&self.trace_directory);
        if control_group_count > 1 {
            directory.join(control_group)
        } else {
            directory
        }
    }

    #[must_use]
    pub fn recovery_limits(&self) -> &JointRecoveryLimits {
        &self.recovery_limits
    }

    #[must_use]
    pub fn jaw_yaw_roll_index(&self) -> Option<usize> {
        self.jaw_yaw_roll_index
    }

    #[must_use]
    pub fn simulator_timeouts(&self) -> Option<SimTimeouts> {
        self.simulator_timeouts
    }

    #[must_use]
    #[cfg(feature = "host")]
    pub fn server_profile(&self) -> (Option<String>, Option<String>) {
        self.server
            .as_ref()
            .map(|setup| (setup.robot.clone(), setup.description.clone()))
            .unzip()
    }

    #[must_use]
    #[cfg(feature = "host")]
    pub fn cycle_budget(&self) -> Duration {
        self.control_timing.period.min(self.control_timing.deadline)
    }

    #[must_use]
    pub fn effort_unit(&self) -> Option<hebbian_contracts::EffortUnit> {
        self.server
            .as_ref()
            .and_then(|setup| setup.effort_unit)
            .or_else(|| {
                self.simulation_model
                    .as_ref()
                    .filter(|_| self.backend.is_none())
                    .map(|model| model.effort_unit)
            })
    }

    #[must_use]
    pub fn server_joint_names(&self) -> &[String] {
        self.server.as_ref().map_or_else(
            || {
                self.driven_joints
                    .get(..self.joint_count)
                    .unwrap_or_default()
            },
            |server| server.joint_names.as_slice(),
        )
    }

    pub fn set_trace_directory(&mut self, directory: String) {
        self.input.trace_directory = directory;
    }

    #[must_use]
    pub fn into_input(self) -> ControllerConfigInput {
        self.input
    }
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let config: ControllerConfigInput = serde_json::from_str(text)
            .context("The controller config is not valid JSON for its schema")?;
        Self::try_from(config)
    }
}

fn validate_policy_settings(input: &ControllerConfigInput) -> anyhow::Result<()> {
    if let Some(policy) = &input.policy
        && [
            policy.reach_deadline_seconds,
            policy.settle_dwell_seconds,
            policy.settled_velocity_radians_per_second,
            policy.preview_lag_seconds,
            policy.stall_seconds,
            policy.position_tolerance_meters,
            policy.orientation_tolerance_radians,
        ]
        .iter()
        .any(|value| !value.is_finite() || *value <= 0.0)
    {
        bail!("Policy timings, settling speed and arrival tolerances must be positive and finite");
    }
    Ok(())
}

fn validate_joint_limits(input: &ControllerConfigInput) -> anyhow::Result<JointRecoveryLimits> {
    let n = input.joint_count;
    if n == 0 {
        bail!("A control group needs at least one joint");
    }
    if input.lower_limits.len() != n
        || input.upper_limits.len() != n
        || input.joint_effort_limits.len() != n
    {
        bail!("Per-joint limits must have one value per joint");
    }
    if input
        .joint_effort_limits
        .iter()
        .any(|limit| !limit.is_finite() || *limit <= 0.0)
    {
        bail!("Joint effort limits must be positive and finite");
    }
    validate_load_calibration(
        input
            .simulation_model
            .as_ref()
            .map(|model| model.effort_unit),
        input.reported_load_percent_per_radian_of_lead.as_deref(),
        n,
    )?;
    JointRecoveryLimits::new(
        &input.lower_limits,
        &input.upper_limits,
        input.joint_limit_recovery_tolerance_radians,
    )
}

pub fn validate_load_calibration(
    unit: Option<hebbian_contracts::EffortUnit>,
    slopes: Option<&[f64]>,
    joint_count: usize,
) -> anyhow::Result<()> {
    let Some(slopes) = slopes else {
        return Ok(());
    };
    // WHY: Bare hardware configurations can carry servo calibration without
    // declaring an effort unit. The calibration alone cannot establish a unit.
    anyhow::ensure!(
        unit.is_none_or(|declared| declared == hebbian_contracts::EffortUnit::PercentOfRatedLoad),
        "reported_load_percent_per_radian_of_lead requires percent_of_rated_load effort units"
    );
    anyhow::ensure!(
        slopes.len() == joint_count && slopes.iter().all(|slope| slope.is_finite() && *slope > 0.0),
        "The reported load per radian of lead needs one positive, finite value per joint"
    );
    Ok(())
}

pub fn validate_command_space_axes(space: CommandSpace, joints: &[String]) -> anyhow::Result<()> {
    anyhow::ensure!(
        joints.len() == space.coordinate_count(),
        "The command_space requires {} driven joints",
        space.coordinate_count()
    );
    if space.is_planar() {
        // WHY: Profile URDFs may prefix each axis with the same control group name.
        let prefix = joints[0]
            .strip_suffix('x')
            .filter(|prefix| prefix.is_empty() || prefix.ends_with('_'));
        anyhow::ensure!(
            prefix.is_some_and(|prefix| joints
                .iter()
                .zip(["x", "y", "yaw"])
                .all(|(name, axis)| name.strip_prefix(prefix) == Some(axis))),
            "A planar command_space requires the axes x, y, yaw in that order"
        );
    }
    Ok(())
}

fn validate_command_space(
    input: &ControllerConfigInput,
    space: CommandSpace,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        input.tool_link.is_none()
            && input.policy.is_none()
            && input.gripper.is_none()
            && input.jaw_closing_axis.is_none()
            && input.jaw_yaw_roll_joint.is_none(),
        "A command_space requires joint-only control without a tool, jaw, gripper or policy"
    );
    validate_command_space_axes(space, &input.driven_joints)?;
    if let Some(server) = &input.server {
        validate_command_space_axes(space, &server.joint_names)?;
    }
    match space {
        CommandSpace::Planar {
            meters_per_radian,
            max_translation_meters,
            max_yaw_radians,
            ..
        } => {
            anyhow::ensure!(
                input
                    .base_pose
                    .is_none_or(|pose| pose == BasePose::IDENTITY),
                "A planar base must be at the chassis origin with zero yaw"
            );
            anyhow::ensure!(
                [meters_per_radian, max_translation_meters, max_yaw_radians]
                    .into_iter()
                    .all(|value| value.is_finite() && value > 0.0)
                    && input
                        .joint_limits()
                        .iter()
                        .take(2)
                        .flatten()
                        .all(|limit| (limit * meters_per_radian).is_finite()),
                "Planar scale and displacement limits must be positive with finite travel"
            );
        }
        CommandSpace::Scalar {
            zero_radians: start,
            one_radians: end,
        }
        | CommandSpace::Binary {
            off_radians: start,
            on_radians: end,
        } => {
            let travel = input.lower_limits[0]..=input.upper_limits[0];
            let separation = (end - start).abs();
            anyhow::ensure!(
                separation.is_finite()
                    && separation > f64::EPSILON
                    && travel.contains(&start)
                    && travel.contains(&end),
                "Actuator endpoints must be distinct and within joint limits"
            );
            if matches!(space, CommandSpace::Binary { .. }) {
                anyhow::ensure!(
                    separation > 2.0 * input.motion.settled_error_radians,
                    "Binary positions must have non-overlapping settling tolerances"
                );
            }
        }
    }
    Ok(())
}

fn validated_recovery_limits(input: &ControllerConfigInput) -> anyhow::Result<JointRecoveryLimits> {
    let recovery_limits = validate_joint_limits(input)?;
    if let Some(space) = input.command_space {
        validate_command_space(input, space)?;
    }
    let n = input.joint_count;
    let positive = [
        input.tracking_following_lag_seconds,
        input.tracking_static_margin_radians,
        input.max_joint_speed,
        input.default_joint_speed,
        input.motion.acceleration_limit,
        input.motion.jerk_limit,
        input.motion.settled_error_radians,
        input.motion.settle_dwell_seconds,
        input.motion.settle_timeout_seconds,
    ];
    if positive
        .iter()
        .any(|value| !(value.is_finite() && *value > 0.0))
    {
        bail!("Rates, deadlines and caps must be positive and finite");
    }
    if input.default_joint_speed > input.max_joint_speed {
        bail!("The default joint speed exceeds the maximum");
    }
    if let Some(gripper) = &input.gripper {
        if input.driven_joints.len() != n + 1 {
            bail!("A gripper needs one more driven joint than the control group's");
        }
        gripper.validate().map_err(anyhow::Error::msg)?;
    }
    #[cfg(not(feature = "host"))]
    anyhow::ensure!(
        input.policy.is_none(),
        "Learned policy inference is unavailable in this build"
    );
    #[cfg(feature = "host")]
    if let Some(policy) = &input.policy {
        let definition = crate::policy::definition(&policy.kind)?;
        definition.validate_control_group(&crate::policy::ControlGroupLayout {
            joint_count: input.joint_count,
            frequency_hertz: input.frequency_hertz,
            driven_joints: &input.driven_joints,
            has_base_pose: input.base_pose.is_some(),
        })?;
        let expected = definition.control_frequency_hertz();
        anyhow::ensure!(
            (input.frequency_hertz - expected).abs() <= 1e-9,
            "Policy {} requires {expected} Hz",
            policy.kind
        );
    }
    validate_policy_settings(input)?;
    if input.sim_plant.is_some() && input.backend.is_some() {
        bail!("A control group cannot configure both sim_plant and backend");
    }
    Ok(recovery_limits)
}

#[cfg(test)]
pub(crate) const TEST_CONFIG: &str = include_str!("../tests/support/minimal_controller.json");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opaque_backend_properties_do_not_declare_joint_effort_units() {
        let mut input: ControllerConfigInput = serde_json::from_str(TEST_CONFIG).unwrap();
        input.backend = Some(BackendConfig {
            name: "vendor".into(),
            settings: serde_json::json!({"effort_unit": "newton_metres"}),
        });
        assert_eq!(
            ControllerConfig::try_from(input).unwrap().effort_unit(),
            None
        );
    }

    #[test]
    fn a_raw_simulator_configuration_cannot_label_load_percent_as_torque() {
        let mut input: ControllerConfigInput = serde_json::from_str(TEST_CONFIG).unwrap();
        input.simulation_model = Some(hebbian_contracts::SimulationModelConfig {
            effort_unit: hebbian_contracts::EffortUnit::NewtonMetres,
            initial_joint_positions_radians: None,
            gripper_force_fraction: None,
        });
        input.reported_load_percent_per_radian_of_lead = Some(vec![245.0, 298.0]);
        let error = ControllerConfig::try_from(input).unwrap_err();
        assert!(error.to_string().contains("requires percent_of_rated_load"));
    }

    #[test]
    fn jaw_yaw_roll_references_must_name_an_arm_joint() {
        let mut input: ControllerConfigInput = serde_json::from_str(TEST_CONFIG).unwrap();
        input.tool_link = Some("tool".to_owned());
        input.driven_joints.push("gripper".to_owned());
        input.jaw_yaw_roll_joint = Some("a".to_owned());
        assert!(ControllerConfig::try_from(input.clone()).is_ok());
        for invalid_joint in ["missing", "gripper"] {
            input.jaw_yaw_roll_joint = Some(invalid_joint.to_owned());
            let error = ControllerConfig::try_from(input.clone()).unwrap_err();
            assert!(error.to_string().contains("must name a driven arm joint"));
        }
    }

    #[test]
    fn unsafe_motion_limits_and_recovery_margins_are_refused() {
        for field in ["acceleration_limit", "jerk_limit", "settle_timeout_seconds"] {
            let mut config = serde_json::from_str::<serde_json::Value>(TEST_CONFIG).unwrap();
            config["motion"][field] = serde_json::json!(0.0);
            assert!(
                ControllerConfig::parse(&config.to_string()).is_err(),
                "{field}"
            );
        }
        let mut config: ControllerConfigInput = serde_json::from_str(TEST_CONFIG).unwrap();
        config.joint_limit_recovery_tolerance_radians = -0.01;
        assert!(ControllerConfig::try_from(config.clone()).is_err());
        config.joint_limit_recovery_tolerance_radians = 0.0;
        assert!(ControllerConfig::try_from(config.clone()).is_ok());
    }

    #[test]
    fn raw_controller_configs_require_reachable_gripper_thresholds() {
        let mut input: ControllerConfigInput = serde_json::from_str(TEST_CONFIG).unwrap();
        input.driven_joints.push("gripper".into());
        let mut limits = GripperLimits {
            closed_radians: 1.0,
            open_radians: 0.0,
            position_tolerance_radians: 0.02,
            contact_dwell_seconds: 0.2,
        };
        input.gripper = Some(limits.clone());
        assert!(ControllerConfig::try_from(input.clone()).is_ok());
        limits.position_tolerance_radians = -0.02;
        input.gripper = Some(limits.clone());
        assert!(ControllerConfig::try_from(input.clone()).is_err());
        limits.position_tolerance_radians = 0.02;
        limits.contact_dwell_seconds = 0.0;
        input.gripper = Some(limits);
        assert!(ControllerConfig::try_from(input).is_err());
    }

    #[test]
    fn controller_json_rejects_top_level_feetech_even_when_null() {
        let config = ControllerConfig::parse(TEST_CONFIG).unwrap();
        let mut input = serde_json::to_value(config).unwrap();
        assert!(input.get("feetech").is_none());
        for settings in [
            serde_json::Value::Null,
            serde_json::json!({"port": "/dev/arm"}),
        ] {
            input["feetech"] = settings;
            let error = ControllerConfig::parse(&input.to_string()).unwrap_err();
            assert!(format!("{error:#}").contains("unknown field `feetech`"));
        }
    }

    #[test]
    fn simulator_timeouts_must_fit_nonzero_durations() {
        let mut input: ControllerConfigInput = serde_json::from_str(TEST_CONFIG).unwrap();
        input.sim_plant = Some(SimPlantConfig {
            connect_timeout_seconds: 30.0,
            reply_timeout_seconds: 5.0,
            real_time: true,
        });
        assert!(ControllerConfig::try_from(input.clone()).is_ok());

        let mut too_long = input.clone();
        too_long.sim_plant.as_mut().unwrap().connect_timeout_seconds = 1e30;
        let error = ControllerConfig::try_from(too_long).unwrap_err();
        assert!(error.to_string().contains("connect timeout"));

        input.sim_plant.as_mut().unwrap().reply_timeout_seconds = 1e-12;
        let error = ControllerConfig::try_from(input).unwrap_err();
        assert!(error.to_string().contains("reply timeout"));
    }

    #[test]
    fn invalid_control_and_guard_timings_are_rejected_before_running() {
        let input: ControllerConfigInput = serde_json::from_str(TEST_CONFIG).unwrap();
        let mut zero_period = input.clone();
        zero_period.frequency_hertz = 1e30;
        assert!(
            ControllerConfig::try_from(zero_period)
                .unwrap_err()
                .to_string()
                .contains("Control period")
        );

        #[cfg(feature = "host")]
        {
            let mut invalid_guard = input;
            invalid_guard.guard = Some(GuardConfig {
                heartbeat_timeout_seconds: 1e30,
                poll_seconds: 0.05,
                hold_limit_seconds: 30.0,
            });
            assert!(
                ControllerConfig::try_from(invalid_guard)
                    .unwrap_err()
                    .to_string()
                    .contains("Guard heartbeat timeout")
            );
        }
    }

    #[cfg(not(feature = "host"))]
    #[test]
    fn controller_only_build_rejects_a_configured_independent_guard() {
        let mut input: ControllerConfigInput = serde_json::from_str(TEST_CONFIG).unwrap();
        input.guard = Some(GuardConfig {
            heartbeat_timeout_seconds: 0.2,
            poll_seconds: 0.05,
            hold_limit_seconds: 30.0,
        });
        let error = ControllerConfig::try_from(input).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("The independent safety guard is unavailable in this build")
        );
    }

    #[test]
    fn a_mobile_controller_requires_one_planar_origin_and_explicit_mounts() -> anyhow::Result<()> {
        use crate::control_loop::validate_control_group_configs;

        let mut input: ControllerConfigInput = serde_json::from_str(TEST_CONFIG)?;
        input.self_collision = Some(SelfCollisionConfig {
            penetration_tolerance_meters: 0.0,
            allowed_collision_pairs: Vec::new(),
        });
        let missing_pose = ControllerConfig::try_from(input.clone())?;
        input.base_pose = Some(BasePose::IDENTITY);
        let arm = ControllerConfig::try_from(input.clone())?;
        input.jaw_closing_axis = None;
        input.joint_count = 3;
        input.driven_joints = vec!["base_x".into(), "base_y".into(), "base_yaw".into()];
        input.lower_limits = vec![-2.0; 3];
        input.upper_limits = vec![2.0; 3];
        input.joint_effort_limits = vec![1.0; 3];
        input.command_space = Some(CommandSpace::Planar {
            motion: hebbian_contracts::PlanarMotion::Holonomic,
            meters_per_radian: 0.5,
            max_translation_meters: 1.0,
            max_yaw_radians: 1.0,
        });

        let base = ControllerConfig::try_from(input.clone())?;
        validate_control_group_configs([("arm", &arm), ("base", &base)])?;
        for other in [&base, &missing_pose] {
            assert!(validate_control_group_configs([("other", other), ("base", &base)]).is_err());
        }
        input.driven_joints.swap(0, 1);
        assert!(ControllerConfig::try_from(input.clone()).is_err());
        input.driven_joints.swap(0, 1);
        input.base_pose = Some(BasePose {
            yaw_radians: 0.5,
            ..BasePose::IDENTITY
        });
        assert!(ControllerConfig::try_from(input).is_err());
        Ok(())
    }

    #[test]
    fn invalid_joint_limits_cannot_become_controller_configuration() {
        let valid: ControllerConfigInput = serde_json::from_str(TEST_CONFIG).unwrap();
        let mut empty = valid.clone();
        empty.joint_count = 0;
        empty.lower_limits.clear();
        empty.upper_limits.clear();
        empty.joint_effort_limits.clear();
        assert!(ControllerConfig::try_from(empty).is_err());

        let mut nonfinite = valid.clone();
        nonfinite.lower_limits[0] = f64::NAN;
        assert!(ControllerConfig::try_from(nonfinite).is_err());

        let mut no_effort = valid;
        no_effort.joint_effort_limits[0] = 0.0;
        assert!(ControllerConfig::try_from(no_effort).is_err());
    }

    #[test]
    fn an_unknown_field_is_refused_so_the_two_sides_cannot_drift() {
        let drifted = TEST_CONFIG.replace("\"joint_count\": 2,", "\"joint_count\": 2, \"new\": 1,");
        assert!(ControllerConfig::parse(&drifted).is_err());
    }

    #[test]
    fn inconsistent_limits_are_refused() {
        let swapped = TEST_CONFIG.replace("[-2.0, -2.0]", "[3.0, 3.0]");
        assert!(ControllerConfig::parse(&swapped).is_err());
        let short = TEST_CONFIG.replace("[10.0, 10.0]", "[10.0]");
        assert!(ControllerConfig::parse(&short).is_err());
    }
}

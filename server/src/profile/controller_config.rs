use std::path::Path;

use anyhow::{Context, ensure};

use super::{Driver, GripperSettings, PolicySettings, RobotProfile};
use hebbian_contracts::{BackendConfig, SimulationModelConfig, SurfaceGuardConfig};
use hebbian_rua_controller::config::{
    ControllerConfig, ControllerConfigInput, GripperLimits, MotionLimits, PolicyConfig,
    SelfCollisionConfig,
};
use hebbian_rua_controller::hardware::profile::ProfileGroup;

const STREAM_GOAL_TIMEOUT_SECONDS: f64 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JointLimitSource {
    Calibration,
    Urdf,
}

pub fn urdf_joint_limits(urdf: &Path, joint_names: &[String]) -> anyhow::Result<Vec<(f64, f64)>> {
    let robot = urdf_rs::read_file(urdf)
        .with_context(|| format!("Cannot read the URDF {}", urdf.display()))?;
    joint_names
        .iter()
        .map(|name| {
            let joint = robot
                .joints
                .iter()
                .find(|joint| &joint.name == name)
                .with_context(|| format!("{} has no joint {name}", urdf.display()))?;
            Ok((joint.limit.lower, joint.limit.upper))
        })
        .collect()
}

fn policy_config(
    profile: &RobotProfile,
    policy: &PolicySettings,
    control_group: &str,
) -> anyhow::Result<PolicyConfig> {
    let onnx = policy
        .onnx
        .as_ref()
        .filter(|onnx| onnx.is_file())
        .with_context(|| {
            format!(
                "Profile {} requires an ONNX model for learned control. \
             Provide a compatible model and set [policy] onnx",
                profile.name
            )
        })?;
    Ok(PolicyConfig {
        kind: policy.kind.clone(),
        reach_deadline_seconds: policy.reach_deadline_seconds,
        settle_dwell_seconds: policy.settle_dwell_seconds,
        settled_velocity_radians_per_second: policy.settled_velocity_radians_per_second,
        preview_lag_seconds: policy.preview_lag_seconds,
        stall_seconds: policy.stall_seconds,
        onnx: std::fs::canonicalize(onnx)?.display().to_string(),
        tool_link: profile
            .tool_frame_for_group(control_group)
            .context("Learned control requires a tool frame")?,
        position_tolerance_meters: policy.position_tolerance_meters,
        orientation_tolerance_radians: policy.orientation_tolerance_radians,
    })
}

fn simulation_model_config(profile: &RobotProfile) -> Option<SimulationModelConfig> {
    matches!(&profile.driver, Driver::Simulator).then(|| SimulationModelConfig {
        effort_unit: profile.effort.unit,
        initial_joint_positions_radians: profile
            .rest_reference
            .as_ref()
            .map(|reference| reference.joint_positions_radians.clone()),
        gripper_force_fraction: profile
            .gripper
            .as_ref()
            .map(|gripper| gripper.force_fraction),
    })
}

pub fn controller_config(
    profile: &RobotProfile,
    control_group: &str,
    joint_limits: JointLimitSource,
    calibration_root: Option<&Path>,
) -> anyhow::Result<ControllerConfig> {
    ControllerConfig::try_from(controller_config_input(
        profile,
        control_group,
        joint_limits,
        calibration_root,
    )?)
    .with_context(|| {
        format!(
            "The config for control group {control_group} of {}",
            profile.name
        )
    })
}

struct ResolvedDriver {
    backend: Option<BackendConfig>,
    limits: Vec<(f64, f64)>,
}

impl GripperSettings {
    pub(super) fn limits(&self) -> GripperLimits {
        GripperLimits {
            closed_radians: self.closed_position_radians,
            open_radians: self.open_position_radians,
            position_tolerance_radians: self.position_tolerance_radians,
            contact_dwell_seconds: self.contact_dwell_seconds,
        }
    }
}

impl RobotProfile {
    pub(crate) fn profile_group<'a>(
        &'a self,
        name: &'a str,
        calibration_root: Option<&'a Path>,
    ) -> ProfileGroup<'a> {
        ProfileGroup {
            name,
            joint_names: &self.joint_names,
            gripper_force_fraction: self.gripper.as_ref().map(|gripper| gripper.force_fraction),
            calibration_root,
        }
    }
}

fn resolve_driver(
    profile: &RobotProfile,
    control_group: &str,
    joint_limits: JointLimitSource,
    calibration_root: Option<&Path>,
) -> anyhow::Result<ResolvedDriver> {
    ensure!(
        profile
            .control_groups
            .iter()
            .any(|known| known == control_group),
        "Profile {} has no control group {control_group}",
        profile.name
    );
    let model_limits =
        || urdf_joint_limits(&profile.urdf, &profile.motion_joint_names(control_group));
    let (backend, limits) = match &profile.driver {
        Driver::Simulator => (None, model_limits()?),
        Driver::Backend(backends) => {
            let backend = backends
                .get(control_group)
                .context("Missing control group backend")?;
            let backend = crate::controller_backend::profile_backend(backend, profile.effort.unit)?;
            (Some(backend), model_limits()?)
        }
        Driver::Hardware(settings) => {
            let resolved =
                settings.resolve(&profile.profile_group(control_group, calibration_root))?;
            let limits = match (joint_limits, resolved.calibrated_limits) {
                (JointLimitSource::Calibration, Some(limits)) => limits,
                (JointLimitSource::Urdf, _) | (JointLimitSource::Calibration, None) => {
                    model_limits()?
                }
            };
            (Some(resolved.settings), limits)
        }
    };
    Ok(ResolvedDriver { backend, limits })
}

pub fn controller_config_input(
    profile: &RobotProfile,
    control_group: &str,
    joint_limits: JointLimitSource,
    calibration_root: Option<&Path>,
) -> anyhow::Result<ControllerConfigInput> {
    let ResolvedDriver { backend, limits } =
        resolve_driver(profile, control_group, joint_limits, calibration_root)?;
    let power_settings = match backend.as_ref() {
        Some(backend) if crate::controller_backend::needs_power_settings(backend) => {
            let settings = profile.power_settings.as_ref();
            Some(settings.context("Backend requires [enable] and [guard]")?)
        }
        Some(_) | None => None,
    };
    let config = ControllerConfigInput {
        urdf: std::fs::canonicalize(&profile.urdf)
            .with_context(|| format!("Cannot find the URDF {}", profile.urdf.display()))?
            .display()
            .to_string(),
        driven_joints: profile
            .motion_joint_names(control_group)
            .into_iter()
            .chain(
                profile
                    .gripper
                    .as_ref()
                    .map(|jaw| profile.urdf_name(control_group, &jaw.joint_name)),
            )
            .collect(),
        surface_guard: profile.surface_guard.enabled.then_some(SurfaceGuardConfig {
            surface_height_meters: profile.surface_guard.surface_height_meters,
            leeway_meters: profile.surface_guard.leeway_meters,
        }),
        self_collision: profile.self_collision_penetration_tolerance_meters.map(
            |penetration_tolerance_meters| SelfCollisionConfig {
                penetration_tolerance_meters,
                allowed_collision_pairs: profile.allowed_collision_pairs.clone(),
            },
        ),
        backend,
        sim_plant: None,
        simulation_model: simulation_model_config(profile),
        enable_checks: power_settings.map(|settings| settings.enable.clone()),
        guard: power_settings.map(|settings| settings.guard.clone()),
        tool_link: profile.tool_frame_for_group(control_group),
        jaw_yaw_roll_joint: profile
            .tool_frame
            .as_ref()
            .and_then(|tool| tool.jaw_yaw_roll_joint.as_ref())
            .map(|joint| profile.urdf_name(control_group, joint)),
        command_space: profile.command_space,
        base_pose: profile.base_poses.get(control_group).copied(),
        policy: profile
            .policy
            .as_ref()
            .map(|policy| policy_config(profile, policy, control_group))
            .transpose()?,
        gripper: profile.gripper.as_ref().map(GripperSettings::limits),
        trace_directory: hebbian_rua_controller::config::default_trace_directory(),
        motion: MotionLimits {
            acceleration_limit: profile.trajectory.acceleration_limit,
            jerk_limit: profile.trajectory.jerk_limit,
            settled_error_radians: profile.tracking.settled_error_radians,
            settle_dwell_seconds: profile.tracking.settle_dwell_seconds,
            settle_timeout_seconds: profile.tracking.settle_timeout_seconds,
        },
        joint_count: profile.joint_count(),
        frequency_hertz: profile.control.frequency_hertz,
        loop_deadline_seconds: profile.control.loop_deadline_seconds,
        lower_limits: limits.iter().map(|(lower, _)| *lower).collect(),
        upper_limits: limits.iter().map(|(_, upper)| *upper).collect(),
        joint_effort_limits: profile.effort.joint_effort_limits.clone(),
        reported_load_percent_per_radian_of_lead: profile
            .effort
            .reported_load_percent_per_radian_of_lead
            .clone(),
        tracking_following_lag_seconds: profile.tracking.following_lag_seconds,
        tracking_static_margin_radians: profile.tracking.static_margin_radians,
        max_joint_speed: profile.motion.max_joint_speed,
        default_joint_speed: profile.motion.default_joint_speed,
        stream_goal_timeout_seconds: STREAM_GOAL_TIMEOUT_SECONDS,
        joint_limit_recovery_tolerance_radians: profile.joint_limit_recovery_tolerance_radians,
        jaw_closing_axis: profile
            .tool_frame
            .as_ref()
            .map(|tool| tool.jaw_closing_axis),
        server: Some(hebbian_rua_controller::config::RobotSetupDescription {
            robot: profile.name.clone(),
            description: profile.description.clone(),
            joint_names: profile.joint_names.clone(),
            effort_unit: Some(profile.effort.unit),
        }),
    };
    Ok(config)
}

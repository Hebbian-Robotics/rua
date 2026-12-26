use crate::numeric;
use hebbian_robot_geometry::robot::Robot as GeometryRobot;
use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;

pub struct Robot {
    geometry: Arc<GeometryRobot>,
    closed_gripper_angle: f64,
}

impl Robot {
    pub fn load(urdf: &Path, driven_joints: &[String]) -> anyhow::Result<Self> {
        Ok(Self {
            geometry: Arc::new(GeometryRobot::load(urdf, driven_joints)?),
            closed_gripper_angle: 0.0,
        })
    }

    pub(crate) fn with_closed_gripper_angle(mut self, closed_gripper_angle: f64) -> Self {
        self.closed_gripper_angle = closed_gripper_angle;
        self
    }

    pub(crate) fn geometry(&self) -> Arc<GeometryRobot> {
        Arc::clone(&self.geometry)
    }

    // CONSTRAINT: The extra driven joint is the gripper; a missing jaw angle is treated as closed.
    #[must_use]
    pub(crate) fn driven_values(
        &self,
        control_group: &[f64],
        gripper_angle: Option<f64>,
    ) -> Vec<f64> {
        let has_gripper = self.geometry.driven_joint_count() == control_group.len() + 1;
        let mut joints = Vec::with_capacity(control_group.len() + usize::from(has_gripper));
        joints.extend_from_slice(control_group);
        if has_gripper {
            joints.push(gripper_angle.unwrap_or(self.closed_gripper_angle));
        }
        joints
    }

    #[cfg(feature = "host")]
    pub(crate) fn server_fixed_joint_origins(
        config: &crate::config::ControllerConfig,
        robot: Option<&Self>,
    ) -> Vec<hebbian_contracts::FixedJointOrigin> {
        let urdf = Path::new(&config.urdf);
        let origins = match robot {
            Some(robot) => robot.geometry.fixed_joint_origins(),
            None if urdf.is_file() => {
                match GeometryRobot::read_fixed_joint_origins(urdf, &config.driven_joints) {
                    Ok(origins) => origins,
                    Err(error) => {
                        tracing::warn!(urdf = %urdf.display(), %error, "Fixed joint origins unavailable");
                        return Vec::new();
                    }
                }
            }
            None => return Vec::new(),
        };
        let base = config.base_pose.as_ref().map_or_else(
            nalgebra::Isometry3::identity,
            crate::kinematics::base_pose_isometry,
        );
        let joint_names = config.server_joint_names();
        origins
            .into_iter()
            .filter(|(slot, _)| *slot < config.joint_count)
            .filter_map(|(slot, origin)| {
                let joint = joint_names.get(slot)?.clone();
                Some(hebbian_contracts::FixedJointOrigin {
                    joint,
                    origin_meters: base.transform_point(&nalgebra::Point3::from(origin)).into(),
                })
            })
            .collect()
    }

    pub(crate) fn pose_at(
        &self,
        link: &str,
        control_group: &[f64],
        gripper_angle: Option<f64>,
    ) -> anyhow::Result<nalgebra::Isometry3<f64>> {
        self.link_pose(link, &self.driven_values(control_group, gripper_angle))
    }
}

impl Deref for Robot {
    type Target = GeometryRobot;
    fn deref(&self) -> &Self::Target {
        &self.geometry
    }
}

const PATH_STEP_RADIANS: f64 = 0.02;

pub(crate) fn path_sample_fractions(start: &[f64], goal: &[f64]) -> impl Iterator<Item = f64> {
    let largest = start
        .iter()
        .zip(goal)
        .map(|(a, b)| (b - a).abs())
        .fold(0.0, f64::max);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let samples = ((largest / PATH_STEP_RADIANS).ceil() as usize).max(1);
    (1..=samples).map(move |index| numeric::count(index) / numeric::count(samples))
}

pub(crate) fn interpolate_path_sample(
    start: &[f64],
    goal: &[f64],
    fraction: f64,
    output: &mut [f64],
) {
    for ((start, goal), joint) in start.iter().zip(goal).zip(output) {
        *joint = start + (goal - start) * fraction;
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PathCheck {
    Clear,
    #[cfg(any(test, feature = "host"))]
    StartRefused {
        reason: String,
    },
    StopsAt {
        last_safe: Vec<f64>,
        reason: String,
    },
}

impl PathCheck {
    pub(crate) fn refusal(self) -> Option<String> {
        match self {
            Self::Clear => None,
            #[cfg(any(test, feature = "host"))]
            Self::StartRefused { reason } => Some(reason),
            Self::StopsAt { reason, .. } => Some(reason),
        }
    }
}

#[cfg(any(test, feature = "host"))]
use crate::robot::PathCheck;
use crate::robot::{Robot, interpolate_path_sample, path_sample_fractions};
use hebbian_robot_geometry::self_collision::{CollisionWorkspace, SelfCollisionModel};
use std::sync::Arc;

pub(crate) const INTER_GROUP_PENETRATION_METERS: f64 = 0.003;

pub struct SelfCollisionGuard {
    robot: Arc<Robot>,
    model: SelfCollisionModel,
    pub(crate) surface_floor: Option<f64>,
}

impl SelfCollisionGuard {
    pub fn new(
        robot: Arc<Robot>,
        penetration_tolerance_meters: f64,
        allowed_collision_pairs: &[[String; 2]],
    ) -> anyhow::Result<Self> {
        let model = SelfCollisionModel::new(robot.geometry(), penetration_tolerance_meters)?
            .with_allowed_collisions(allowed_collision_pairs)?;
        Ok(Self {
            robot,
            model,
            surface_floor: None,
        })
    }

    pub fn collision(
        &self,
        control_group: &[f64],
        gripper_angle: Option<f64>,
    ) -> anyhow::Result<Option<String>> {
        let joints = self.robot.driven_values(control_group, gripper_angle);
        self.model.collision(&joints)
    }

    pub(crate) fn path_reason(
        &self,
        start: &[f64],
        goal: &[f64],
        gripper_angle: Option<f64>,
    ) -> anyhow::Result<Option<String>> {
        let mut workspace = CollisionWorkspace::default();
        let mut candidate = self.robot.driven_values(start, gripper_angle);
        let fractions = std::iter::once(0.0).chain(path_sample_fractions(start, goal));
        for fraction in fractions {
            interpolate_path_sample(start, goal, fraction, &mut candidate[..start.len()]);
            if let Some(reason) = self
                .model
                .collision_with_workspace(&candidate, &mut workspace)?
            {
                return Ok(Some(reason));
            }
            if start == goal {
                break;
            }
        }
        Ok(None)
    }

    #[cfg(any(test, feature = "host"))]
    pub(crate) fn safe_prefix(
        &self,
        start: &[f64],
        goal: &[f64],
        gripper_angle: Option<f64>,
    ) -> anyhow::Result<PathCheck> {
        if let Some(reason) = self.collision(start, gripper_angle)? {
            return Ok(PathCheck::StartRefused { reason });
        }
        if start == goal {
            return Ok(PathCheck::Clear);
        }
        anyhow::ensure!(start.len() == goal.len(), "Mismatched joint dimensions");
        let joint_speeds: Vec<_> = start
            .iter()
            .zip(goal)
            .map(|(start, goal)| (goal - start).abs())
            .collect();
        let Some((fraction, reason)) =
            self.swept_prefix(&joint_speeds, gripper_angle, |fraction, candidate| {
                interpolate_path_sample(start, goal, fraction, candidate);
            })?
        else {
            return Ok(PathCheck::Clear);
        };
        let mut last_safe = start.to_vec();
        interpolate_path_sample(start, goal, fraction, &mut last_safe);
        Ok(PathCheck::StopsAt { last_safe, reason })
    }

    #[cfg(any(test, feature = "host"))]
    pub(crate) fn swept_prefix(
        &self,
        control_group_speeds: &[f64],
        gripper_angle: Option<f64>,
        mut sample: impl FnMut(f64, &mut [f64]),
    ) -> anyhow::Result<Option<(f64, String)>> {
        let mut speeds = self
            .robot
            .driven_values(control_group_speeds, gripper_angle);
        let fixed_jaw = speeds
            .get_mut(control_group_speeds.len())
            .map(std::mem::take);
        self.model.swept_prefix(&speeds, |fraction, joints| {
            sample(fraction, &mut joints[..control_group_speeds.len()]);
            if let Some(angle) = fixed_jaw {
                joints[control_group_speeds.len()] = angle;
            }
        })
    }
}

#[derive(Clone)]
pub(crate) struct CollisionParticipant {
    pub(crate) guard: Arc<SelfCollisionGuard>,
    pub(crate) base: nalgebra::Isometry3<f64>,
    pub(crate) gripper_angle: Option<f64>,
}

impl CollisionParticipant {
    pub(crate) fn joints_with_gripper(
        &self,
        joints: &[f64],
        gripper_angle: Option<f64>,
    ) -> Vec<f64> {
        self.guard.robot.driven_values(joints, gripper_angle)
    }

    pub(crate) fn has_gripper(&self, motion_joint_count: usize) -> bool {
        self.guard.robot.driven_joint_count() == motion_joint_count + 1
    }

    pub(crate) fn body<'a>(
        &'a self,
        joints: &'a [f64],
    ) -> hebbian_robot_geometry::self_collision::CollisionBody<'a> {
        hebbian_robot_geometry::self_collision::CollisionBody {
            model: &self.guard.model,
            joints,
            base: self.base,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const QUARTER_TURN_DOWN: f64 = -std::f64::consts::FRAC_PI_2;
    const CUBES_URDF: &str = r#"<robot name="cubes">
      <link name="world"><collision><geometry><box size="0.2 0.2 0.2"/></geometry></collision></link>
      <link name="swinger"><collision><origin xyz="-0.3 0 0"/><geometry><box size="0.2 0.2 0.2"/></geometry></collision></link>
      <link name="mid"/>
      <joint name="base_mount" type="fixed"><parent link="world"/><child link="mid"/>
        <origin xyz="0.3 0 0"/></joint>
      <joint name="pivot" type="revolute"><parent link="mid"/><child link="swinger"/>
        <axis xyz="0 1 0"/><limit lower="-3" upper="3" effort="1" velocity="1"/></joint>
      <link name="far"><collision><origin xyz="0 0 0.3"/><geometry><box size="0.2 0.2 0.2"/></geometry></collision></link>
      <joint name="far_pivot" type="revolute"><parent link="swinger"/><child link="far"/>
        <axis xyz="0 1 0"/><limit lower="-3" upper="3" effort="1" velocity="1"/></joint>
    </robot>"#;

    fn guard(name: &str, tolerance: f64) -> SelfCollisionGuard {
        guard_from_urdf(name, tolerance, CUBES_URDF)
    }

    fn guard_from_urdf(name: &str, tolerance: f64, urdf: &str) -> SelfCollisionGuard {
        let path: PathBuf =
            std::env::temp_dir().join(format!("{name}-{}.urdf", std::process::id()));
        std::fs::write(&path, urdf).unwrap();
        let robot = Robot::load(&path, &["pivot".to_owned(), "far_pivot".to_owned()]).unwrap();
        let _ = std::fs::remove_file(path);
        SelfCollisionGuard::new(Arc::new(robot), tolerance, &[]).unwrap()
    }

    #[test]
    fn a_path_is_refused_when_it_reaches_a_collision_and_an_allowance_forgives_overlap() {
        let strict = guard("strict", 0.0);
        let refused = strict
            .path_reason(&[0.0, 0.0], &[QUARTER_TURN_DOWN, 0.0], None)
            .unwrap();
        assert!(refused.is_some());
        let generous = guard("generous", 5.0);
        let allowed = generous
            .path_reason(&[0.0, 0.0], &[QUARTER_TURN_DOWN, 0.0], None)
            .unwrap();
        assert!(allowed.is_none());
    }

    #[test]
    fn a_start_already_in_collision_is_refused_whatever_the_goal() {
        let guard = guard("start", 0.0);
        let reason = guard
            .path_reason(&[QUARTER_TURN_DOWN, 0.0], &[0.0, 0.0], None)
            .unwrap();
        assert!(reason.is_some());
        assert!(matches!(
            guard
                .safe_prefix(&[QUARTER_TURN_DOWN, 0.0], &[QUARTER_TURN_DOWN, 0.0], None,)
                .unwrap(),
            PathCheck::StartRefused { .. }
        ));
    }
}

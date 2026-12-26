use std::f64::consts::TAU;
use std::time::Instant;

use nalgebra::{UnitQuaternion, Vector3};

use super::orientation::{from_xyzw, pose_orientation_rotation, tool_orientation, xyzw};
use super::{Planner, PoseSolver};
use crate::preview::{PreviewOutcome, ReachPreview};
use crate::robot::PathCheck;
use hebbian_contracts::{
    JawClosingAxis, JawYawRange, PoseOrientation, PoseProjection, ProjectedPose, ProjectionOutcome,
    RequestedOrientation,
};

fn pieces_in_full_turn(start: f64, end: f64) -> Vec<(f64, f64)> {
    let (start, end) = if start >= TAU {
        (start - TAU, end - TAU)
    } else {
        (start, end)
    };
    let pieces = if end <= TAU {
        vec![(start, end)]
    } else {
        vec![(start, TAU), (0.0, end - TAU)]
    };
    pieces.into_iter().filter(|(from, to)| to > from).collect()
}

impl PoseSolver {
    fn requested(
        &self,
        orientation: Option<PoseOrientation>,
    ) -> Result<Option<UnitQuaternion<f64>>, String> {
        orientation
            .map(|orientation| pose_orientation_rotation(orientation, self.jaw_axis))
            .transpose()
            .map_err(|why| why.to_string())
    }

    fn described(&self, rotation: &UnitQuaternion<f64>) -> RequestedOrientation {
        RequestedOrientation {
            orientation: tool_orientation(rotation, self.jaw_axis),
            quaternion: xyzw(rotation),
        }
    }

    // CONSTRAINT: Only wrist roll changes jaw yaw: its limit arc uses positive roll toward positive yaw while other joints stay fixed.
    pub(super) fn jaw_yaw_ranges(&self, joints: &[f64]) -> Vec<JawYawRange> {
        let Some(roll) = &self.jaw_yaw_roll_joint else {
            return Vec::new();
        };
        let (lower, upper) = (roll.lower, roll.upper);
        let mut at_lower = joints.to_vec();
        at_lower[roll.index] = lower;
        let start = tool_orientation(&self.tool_rotation(&at_lower), self.jaw_axis).jaw_yaw_radians;
        let arc = (upper - lower).min(TAU);
        let reason = format!(
            "Needs a wrist roll outside its calibrated range of {:.0} to {:.0} degrees",
            lower.to_degrees(),
            upper.to_degrees()
        );
        let mut arcs = vec![(start, start + arc, true)];
        if arc < TAU {
            arcs.push((start + arc, start + TAU, false));
        }
        let mut ranges: Vec<JawYawRange> = arcs
            .into_iter()
            .flat_map(|(from, to, reachable)| {
                pieces_in_full_turn(from, to)
                    .into_iter()
                    .map(move |(from_radians, to_radians)| (from_radians, to_radians, reachable))
            })
            .map(|(from_radians, to_radians, reachable)| JawYawRange {
                from_radians,
                to_radians,
                reachable,
                reason: (!reachable).then(|| reason.clone()),
            })
            .collect();
        ranges.sort_by(|a, b| a.from_radians.total_cmp(&b.from_radians));
        ranges
    }
}

impl Planner {
    #[must_use]
    pub fn project(
        &self,
        joints: &[f64],
        position: [f64; 3],
        orientation: Option<PoseOrientation>,
        gripper_angle: Option<f64>,
    ) -> PoseProjection {
        let started = Instant::now();
        let finish = |outcome, requested: Option<RequestedOrientation>, ranges| PoseProjection {
            effective_motion_limits: None,
            outcome,
            requested,
            jaw_yaw_ranges: ranges,
            calculation_milliseconds: started.elapsed().as_secs_f64() * 1000.0,
        };
        let Some(solver) = &self.pose else {
            return finish(
                ProjectionOutcome::Unavailable {
                    reason: "This control group has no tool frame".into(),
                },
                None,
                Vec::new(),
            );
        };
        let requested = match solver.requested(orientation) {
            Ok(requested) => requested,
            Err(reason) => {
                return finish(ProjectionOutcome::Unavailable { reason }, None, Vec::new());
            }
        };
        let described = requested
            .as_ref()
            .map(|rotation| solver.described(rotation));
        let outcome = solver.solve_toward(joints, position, requested.as_ref());
        let solved_joints = match &outcome {
            ProjectionOutcome::Unavailable { .. } => return finish(outcome, described, Vec::new()),
            ProjectionOutcome::Projected { pose, .. } => pose.joints.clone(),
        };
        let path = self.path_check(joints, &solved_joints, gripper_angle);
        if matches!(path, Ok(PathCheck::StopsAt { .. }))
            && let ProjectionOutcome::Projected {
                within_tolerance: true,
                ..
            } = &outcome
            && let Some(rotation) = &requested
            && let Some(refined) = self.refine_clear_pose(
                joints,
                &solved_joints,
                position,
                xyzw(rotation),
                gripper_angle,
            )
        {
            let ranges = solver.jaw_yaw_ranges(&refined);
            return finish(
                ProjectionOutcome::Projected {
                    pose: solver.projected(refined, position, requested.as_ref()),
                    within_tolerance: true,
                    reason: None,
                },
                described,
                ranges,
            );
        }
        let ranges = solver.jaw_yaw_ranges(&solved_joints);
        let outcome = match path {
            Ok(PathCheck::Clear) => outcome,
            Ok(PathCheck::StartRefused { reason }) => ProjectionOutcome::Unavailable {
                reason: format!(
                    "{reason}; the measured pose needs its geometry or calibration reviewed \
                     before the control group can move from it"
                ),
            },
            Ok(PathCheck::StopsAt { last_safe, reason }) => ProjectionOutcome::Projected {
                pose: solver.projected(last_safe, position, requested.as_ref()),
                within_tolerance: false,
                reason: Some(format!(
                    "{reason}; limited to the last collision-free sample on the joint path"
                )),
            },
            Err(error) => ProjectionOutcome::Unavailable {
                reason: format!("{error:#}"),
            },
        };
        finish(outcome, described, ranges)
    }

    // INVARIANT: The ghost rehearses the same controller and goal as live motion.
    pub fn project_by_policy(
        &self,
        joints: &[f64],
        position: [f64; 3],
        orientation: Option<PoseOrientation>,
        rehearse: impl FnOnce([f64; 3], [f64; 4]) -> Result<ReachPreview, String>,
    ) -> PoseProjection {
        let started = Instant::now();
        let finish = |outcome, requested, ranges| PoseProjection {
            effective_motion_limits: None,
            outcome,
            requested,
            jaw_yaw_ranges: ranges,
            calculation_milliseconds: started.elapsed().as_secs_f64() * 1000.0,
        };
        let Some(solver) = &self.pose else {
            return finish(
                ProjectionOutcome::Unavailable {
                    reason: "This control group has no tool frame".into(),
                },
                None,
                Vec::new(),
            );
        };
        let requested = match solver.requested(orientation) {
            Ok(requested) => requested,
            Err(reason) => {
                return finish(ProjectionOutcome::Unavailable { reason }, None, Vec::new());
            }
        };
        // WHY: A requested orientation is the goal as given; only a free one needs the
        // solver to pick it. The jaw yaw ranges are then read where the policy
        // ends, which is the pose the ghost shows.
        let goal = match requested {
            Some(rotation) => rotation,
            None => match solver.solve_toward(joints, position, None) {
                ProjectionOutcome::Unavailable { .. } => solver.tool_rotation(joints),
                ProjectionOutcome::Projected { pose, .. } => from_xyzw(pose.quaternion),
            },
        };
        let described = Some(solver.described(&goal));
        let (outcome, ranges) = match rehearse(position, xyzw(&goal)) {
            Err(reason) => (ProjectionOutcome::Unavailable { reason }, Vec::new()),
            Ok(rehearsal) => {
                let ranges = solver.jaw_yaw_ranges(&rehearsal.joints);
                (policy_outcome(rehearsal, position, solver.jaw_axis), ranges)
            }
        };
        finish(outcome, described, ranges)
    }
}

fn policy_outcome(
    rehearsal: ReachPreview,
    goal_position: [f64; 3],
    axis: JawClosingAxis,
) -> ProjectionOutcome {
    let position_error = (Vector3::from(rehearsal.position) - Vector3::from(goal_position)).norm();
    let orientation = tool_orientation(&from_xyzw(rehearsal.quaternion), axis);
    let pose = |rehearsal: ReachPreview| ProjectedPose {
        joints: rehearsal.joints,
        position: rehearsal.position,
        quaternion: rehearsal.quaternion,
        orientation,
        position_error_meters: position_error,
        orientation_error_radians: Some(rehearsal.orientation_error_radians),
    };
    match rehearsal.outcome {
        PreviewOutcome::Blocked => ProjectionOutcome::Unavailable {
            reason: rehearsal
                .reason
                .unwrap_or_else(|| "A guard stopped the policy".to_owned()),
        },
        PreviewOutcome::Settled => ProjectionOutcome::Projected {
            pose: pose(rehearsal),
            within_tolerance: true,
            reason: None,
        },
        PreviewOutcome::TimedOut => {
            let reason = format!(
                "{}; the policy would stop about {:.1} mm short of the goal, shown here",
                rehearsal
                    .reason
                    .as_deref()
                    .unwrap_or("The policy did not settle"),
                position_error * 1000.0
            );
            ProjectionOutcome::Projected {
                pose: pose(rehearsal),
                within_tolerance: false,
                reason: Some(reason),
            }
        }
    }
}

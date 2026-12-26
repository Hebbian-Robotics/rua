use std::collections::BTreeMap;

use hebbian_contracts::{JointSpeed, PoseProjection, PreviewPose, RejectionReason};
use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller::control_group::{Rejection, rejection};
use hebbian_rua_controller::control_link::LinkHandle;

use super::JobRuntime;
use super::step_preparation::fresh_sample;

const PREVIEW_WORKERS: usize = 4;

#[derive(Debug)]
pub enum PosePreviewBatchError {
    Empty,
    InvalidIdentifiers,
    ServerUnavailable,
    WorkerFailed,
}

impl std::fmt::Display for PosePreviewBatchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Empty => "Provide at least one pose",
            Self::InvalidIdentifiers => "Pose identifiers must be unique UUID v4 values",
            Self::ServerUnavailable => "Robot control groups are not ready",
            Self::WorkerFailed => "Pose preview worker failed",
        })
    }
}

impl JobRuntime {
    pub async fn preview_poses(
        &self,
        request: hebbian_contracts::PosePreviewBatchRequest,
    ) -> Result<hebbian_contracts::PosePreviewBatchResponse, PosePreviewBatchError> {
        let mut identifiers = std::collections::HashSet::new();
        if request.poses.is_empty() {
            return Err(PosePreviewBatchError::Empty);
        }
        for candidate in &request.poses {
            let identifier = uuid::Uuid::parse_str(&candidate.id)
                .map_err(|_| PosePreviewBatchError::InvalidIdentifiers)?;
            if identifier.get_version_num() != 4
                || identifier.get_variant() != uuid::Variant::RFC4122
                || !identifiers.insert(identifier)
            {
                return Err(PosePreviewBatchError::InvalidIdentifiers);
            }
        }
        let control_groups = self
            .control_groups()
            .ok_or(PosePreviewBatchError::ServerUnavailable)?
            .clone();
        let mut pending = request.poses.into_iter().enumerate();
        let mut workers = tokio::task::JoinSet::new();
        let mut results = Vec::new();
        loop {
            while workers.len() < PREVIEW_WORKERS {
                let Some((index, candidate)) = pending.next() else {
                    break;
                };
                let control_groups = control_groups.clone();
                let control_group = request.control_group.clone();
                workers.spawn_blocking(move || {
                    let answer = preview_answer(&control_groups, &control_group, &candidate.pose);
                    (
                        index,
                        hebbian_contracts::PosePreviewCandidateResult {
                            id: candidate.id,
                            label: candidate.label,
                            answer,
                        },
                    )
                });
            }
            let Some(result) = workers.join_next().await else {
                break;
            };
            results.push(result.map_err(|_| PosePreviewBatchError::WorkerFailed)?);
        }
        results.sort_unstable_by_key(|(index, _)| *index);
        Ok(hebbian_contracts::PosePreviewBatchResponse {
            results: results.into_iter().map(|(_, result)| result).collect(),
        })
    }
}

fn resolve_trajectory_limits(
    config: &ControllerConfig,
    acceleration: Option<f64>,
    jerk: Option<f64>,
) -> Result<hebbian_contracts::TrajectoryLimits, Rejection> {
    hebbian_rua_controller::motion_values::resolve_trajectory_limits(
        config.motion.trajectory_limits(),
        acceleration,
        jerk,
    )
    .map_err(|error| rejection(RejectionReason::InvalidTarget, error.to_string()))
}

fn answer_preview(
    links: &BTreeMap<String, LinkHandle>,
    control_group: &str,
    pose: &PreviewPose,
) -> Result<PoseProjection, Rejection> {
    let link = links.get(control_group).ok_or_else(|| {
        rejection(
            RejectionReason::InvalidTarget,
            format!("No control group named {control_group}"),
        )
    })?;
    let config = link.config();
    let effective = if link.has_policy() {
        if pose.max_joint_acceleration.is_some() || pose.max_joint_jerk.is_some() {
            return Err(rejection(
                RejectionReason::InvalidTarget,
                "Per-move acceleration and jerk require an IK move",
            ));
        }
        None
    } else {
        let speed = JointSpeed::for_request(
            pose.max_joint_speed,
            config.default_joint_speed,
            config.max_joint_speed,
        )
        .map_err(|error| rejection(RejectionReason::InvalidTarget, error.to_string()))?;
        let trajectory =
            resolve_trajectory_limits(config, pose.max_joint_acceleration, pose.max_joint_jerk)?;
        Some(hebbian_contracts::EffectiveMotionLimits::new(
            speed.radians_per_second(),
            trajectory,
        ))
    };
    let sample = fresh_sample(link)?;
    let mut projection = link.project(
        pose.position,
        pose.orientation,
        &sample.positions,
        sample.gripper_angle,
    )?;
    projection.effective_motion_limits = effective;
    Ok(projection)
}

fn preview_answer(
    links: &BTreeMap<String, LinkHandle>,
    control_group: &str,
    pose: &PreviewPose,
) -> hebbian_contracts::PreviewAnswer {
    match answer_preview(links, control_group, pose) {
        Ok(projection) => hebbian_contracts::PreviewAnswer::Projected {
            projection: Box::new(projection),
        },
        Err(Rejection { reason, detail }) => {
            hebbian_contracts::PreviewAnswer::Refused { reason, detail }
        }
    }
}

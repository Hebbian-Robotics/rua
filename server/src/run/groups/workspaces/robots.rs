use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use hebbian_contracts::{
    ArmMode, ControllerStatus, MAX_LIVE_FEEDBACK_AGE, RobotReadiness, RobotReservation,
    SetRobotAliasRequest, WorkspaceRobot, WorkspaceRobotArm,
};
use hebbian_rua_core::runtime::JobRuntime;
use tokio::task::JoinSet;
use uuid::Uuid;

use super::super::Group;
use super::{Actor, Workspaces, catalog_failure, participant_error};

// WHY: A stalled media source must not prevent selection of a different robot.
const OBSERVATION_BUDGET: Duration = Duration::from_millis(350);

pub(super) async fn list(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    Path(workspace_id): Path<Uuid>,
) -> Response {
    let controllers = state.directory.workspace_topology();
    let can_control = actor.can_control();
    let view = match state
        .catalog
        .view(actor, &controllers, Some(workspace_id))
        .await
    {
        Ok(view) => view,
        Err(error) => return catalog_failure(&error),
    };
    let workspace = workspace_id.to_string();
    if !view
        .workspaces
        .iter()
        .any(|member| member.workspace.id == workspace)
    {
        return participant_error(StatusCode::NOT_FOUND, "Workspace unavailable");
    }
    let mut observations = JoinSet::new();
    for controller in controllers {
        if view.controller_workspace(&controller) != Some(&workspace) {
            continue;
        }
        let Some(identity) = view
            .robots
            .iter()
            .find(|robot| robot.controller_id == controller.id && robot.workspace_id == workspace)
        else {
            continue;
        };
        let Some(group) = state.directory.0.iter().find(|group| {
            group
                .provisioned
                .iter()
                .any(|item| item.id == controller.id)
        }) else {
            continue;
        };
        let arms = view
            .arms
            .iter()
            .filter(|arm| {
                arm.assignment.controller_id.as_ref() == Some(&controller.id)
                    && arm.assignment.workspace_id == workspace
            })
            .map(|arm| WorkspaceRobotArm {
                id: arm.assignment.id.clone(),
                name: arm.assignment.name.clone(),
                role: arm.server_arm.clone(),
                mode: None,
                feedback_age_ms: None,
                feedback_fresh: false,
                capabilities: None,
            })
            .collect();
        let robot = WorkspaceRobot {
            id: identity.id.clone(),
            controller_id: controller.id,
            shared_runtime: group.provisioned.len() > 1,
            alias: identity.alias.clone(),
            location_name: identity.location_name.clone(),
            workspace_id: workspace.clone(),
            arms,
            can_control,
            cameras: None,
            readiness: RobotReadiness::Offline,
            reservation: RobotReservation::Unknown,
        };
        observations.spawn(observe(Arc::clone(group), robot));
    }
    let mut robots = Vec::new();
    while let Some(observation) = observations.join_next().await {
        match observation {
            Ok(robot) => robots.push(robot),
            Err(error) => return catalog_failure(&error.into()),
        }
    }
    robots.sort_unstable_by(|left, right| left.controller_id.cmp(&right.controller_id));
    Json(robots).into_response()
}

async fn observe(group: Arc<Group>, mut robot: WorkspaceRobot) -> WorkspaceRobot {
    // INVARIANT: Copy the current assignment before waiting for feedback or media.
    // Discovery must not hold a read lock that prevents a deployment.
    let (runtime, online, authority) = {
        let Ok(current) = group.current.try_read() else {
            robot.readiness = RobotReadiness::Maintenance;
            return robot;
        };
        let Some(installed) = current.as_ref() else {
            return robot;
        };
        let controllers = &installed.api.controllers;
        let online = controllers
            .supervisors
            .get(&robot.controller_id)
            .is_some_and(|supervisor| {
                matches!(
                    supervisor.status(),
                    ControllerStatus::Online | ControllerStatus::Unmanaged
                )
            });
        robot.reservation = if controllers.motion_authority.has_reservations() {
            RobotReservation::Reserved
        } else {
            RobotReservation::Available
        };
        (
            Arc::clone(&installed.job_runtime),
            online,
            Arc::clone(&installed.authority),
        )
    };
    let (feedback, cameras) = tokio::join!(
        observe_arms(&runtime, &mut robot.arms),
        tokio::time::timeout(OBSERVATION_BUDGET, runtime.camera_inventory())
    );
    robot.cameras = cameras.unwrap_or_default();
    robot.readiness = if group.maintenance.remaining().is_some()
        || runtime.is_shutting_down()
        || !authority.current()
    {
        RobotReadiness::Maintenance
    } else if !online || robot.arms.iter().any(|arm| !arm.feedback_fresh) {
        RobotReadiness::Offline
    } else if feedback.blocked {
        RobotReadiness::Blocked
    } else if feedback.busy || robot.reservation == RobotReservation::Reserved {
        RobotReadiness::Busy
    } else if robot
        .arms
        .iter()
        .any(|arm| arm.mode.is_some_and(ArmMode::accepts_enable))
    {
        RobotReadiness::Disabled
    } else {
        RobotReadiness::Ready
    };
    robot
}

#[derive(Default)]
struct Feedback {
    blocked: bool,
    busy: bool,
}

async fn observe_arms(runtime: &JobRuntime, arms: &mut [WorkspaceRobotArm]) -> Feedback {
    let mut feedback = Feedback::default();
    let Some(links) = runtime.arms() else {
        return feedback;
    };
    let mut capabilities = runtime.arm_capabilities().unwrap_or_default();
    // INVARIANT: Start every observation before waiting on a stalled arm.
    let observations = arms.iter_mut().map(|arm| {
        arm.capabilities = capabilities.remove(&arm.role);
        let link = links.get(&arm.role);
        async move {
            let link = link?;
            let observation = tokio::time::timeout(OBSERVATION_BUDGET, link.view())
                .await
                .ok()??;
            let sample = observation.sample?;
            arm.mode = Some(sample.mode);
            arm.feedback_age_ms = observation
                .sample_age
                .map(|age| u64::try_from(age.as_nanos().div_ceil(1_000_000)).unwrap_or(u64::MAX));
            arm.feedback_fresh = sample.mode != ArmMode::Disconnected
                && observation
                    .sample_age
                    .is_some_and(|age| age <= MAX_LIVE_FEEDBACK_AGE);
            Some(Feedback {
                blocked: sample.mode == ArmMode::Faulted
                    || sample.active_trip.is_some()
                    || sample.fault.is_some()
                    || sample.recovery_issue.is_some()
                    || !link.interlocks().0.is_empty()
                    || arm.capabilities.is_none(),
                busy: sample.mode == ArmMode::Moving
                    || sample.active_command.is_some()
                    || observation.active_record.is_some(),
            })
        }
    });
    for observed in futures_util::future::join_all(observations)
        .await
        .into_iter()
        .flatten()
    {
        feedback.blocked |= observed.blocked;
        feedback.busy |= observed.busy;
    }
    feedback
}

pub(super) async fn set_alias(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    Path((workspace, robot)): Path<(Uuid, Uuid)>,
    Json(input): Json<SetRobotAliasRequest>,
) -> Response {
    if !actor.can_control() || matches!(&actor, Actor::ApiToken { arm: Some(_), .. }) {
        return participant_error(
            StatusCode::FORBIDDEN,
            "Use a signed-in account or an account token with control permission to set an alias",
        );
    }
    let alias = input.alias;
    if alias.is_empty()
        || alias.len() > 64
        || !alias.bytes().enumerate().all(|(index, byte)| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || (index > 0 && matches!(byte, b'_' | b'-'))
        })
    {
        return participant_error(
            StatusCode::BAD_REQUEST,
            "Use 1–64 lowercase letters, digits, underscores or dashes, starting with a letter or digit",
        );
    }
    state
        .catalog
        .set_alias(
            actor,
            state.directory.workspace_topology(),
            workspace,
            robot,
            alias,
        )
        .await
}

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Extension, Json, Router};
use hebbian_contracts::{
    ControlGroupMode, ControllerStatus, Robot, RobotAlias, RobotControlGroup,
    RobotControlGroupCapabilities, RobotReadiness, RobotReservation, SetRobotAliasRequest,
};
use hebbian_rua_controller::control_link::FeedbackStatus;
use hebbian_rua_core::runtime::JobRuntime;
use tokio::task::JoinSet;
use uuid::Uuid;

use super::super::Group;
use super::{
    Actor, CatalogView, ControllerDescriptor, Workspaces, catalog_failure, participant_error,
};

// WHY: A stalled media source must not prevent selection of a different robot.
const OBSERVATION_BUDGET: Duration = Duration::from_millis(350);

pub(super) fn routes() -> Router<Workspaces> {
    Router::new()
        .route("/v1/robots", get(list))
        .route("/v1/robots/{robot_id}", get(read))
        .route("/v1/robots/{robot_id}/alias", put(set_alias))
}

async fn list(State(state): State<Workspaces>, Extension(actor): Extension<Actor>) -> Response {
    match observe_robots(&state, actor, None).await {
        Ok(robots) => Json(robots).into_response(),
        Err(response) => response,
    }
}

async fn read(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    Path(robot_id): Path<Uuid>,
) -> Response {
    let controllers = state.directory.workspace_topology();
    let can_control = actor.can_control();
    let view = match state.catalog.view(&actor, &controllers).await {
        Ok(view) => view,
        Err(error) => return catalog_failure(&error),
    };
    match observe_visible(&state, &view, can_control, Some(robot_id)).await {
        Ok(mut robots) => match robots.pop() {
            Some(robot) => Json(robot).into_response(),
            None => retired_robot(&state, &controllers, robot_id, async { Ok(view) }).await,
        },
        Err(response) => response,
    }
}

// INVARIANT: A robot whose setup changed answers 410 with its record and no
// successor, to anyone who can reach its controller. Moving on to the new robot
// is a deliberate choice.
pub(super) async fn retired_robot(
    state: &Workspaces,
    controllers: &[ControllerDescriptor],
    robot_id: Uuid,
    catalog: impl Future<Output = anyhow::Result<CatalogView>>,
) -> Response {
    let Ok(id) = hebbian_contracts::RobotId::try_from(robot_id.to_string()) else {
        return robot_unavailable();
    };
    let Some(group) = state.directory.any_group() else {
        return robot_unavailable();
    };
    let record = match tokio::task::spawn_blocking(move || group.read_robot(&id)).await {
        Ok(Ok(Some(record))) if record.retired_unix_millis.is_some() => record,
        Ok(Ok(_)) => return robot_unavailable(),
        _ => {
            return participant_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Robot records are unavailable",
            );
        }
    };
    let view = match catalog.await {
        Ok(view) => view,
        Err(error) => return catalog_failure(&error),
    };
    let reachable = controllers
        .iter()
        .find(|controller| controller.id == record.controller)
        .is_some_and(|controller| view.controller_workspace(controller).is_some());
    if !reachable {
        return robot_unavailable();
    }
    (StatusCode::GONE, Json(record)).into_response()
}

pub(super) fn robot_unavailable() -> Response {
    participant_error(StatusCode::NOT_FOUND, "Robot unavailable")
}

pub(super) async fn observe_robots(
    state: &Workspaces,
    actor: Actor,
    only: Option<Uuid>,
) -> Result<Vec<Robot>, Response> {
    let controllers = state.directory.workspace_topology();
    let can_control = actor.can_control();
    let view = state
        .catalog
        .view(&actor, &controllers)
        .await
        .map_err(|error| catalog_failure(&error))?;
    observe_visible(state, &view, can_control, only).await
}

async fn observe_visible(
    state: &Workspaces,
    view: &CatalogView,
    can_control: bool,
    only: Option<Uuid>,
) -> Result<Vec<Robot>, Response> {
    let only = only.map(|id| id.to_string());
    let mut observations = JoinSet::new();
    for identity in &view.robots {
        if only.as_ref().is_some_and(|id| *id != identity.id) {
            continue;
        }
        let Some(group) = state.directory.group(&identity.controller_id) else {
            continue;
        };
        let control_groups = view
            .control_groups
            .iter()
            .filter(|control_group| {
                control_group.controller_id == identity.controller_id
                    && control_group.workspace_id == identity.workspace_id
            })
            .map(|control_group| RobotControlGroup {
                id: control_group.id.clone(),
                name: control_group.name.clone(),
                role: control_group.server_control_group.clone(),
                mode: None,
                feedback_age_ms: None,
                feedback_fresh: false,
                capabilities: None,
            })
            .collect();
        let robot = Robot {
            id: identity.id.clone(),
            alias: identity.alias.clone(),
            location_name: identity.location_name.clone(),
            workspace_id: identity.workspace_id.clone(),
            control_groups,
            can_control,
            cameras: None,
            readiness: RobotReadiness::Offline,
            reservation: RobotReservation::Unknown,
        };
        observations.spawn(observe(group, robot));
    }
    let mut robots = Vec::new();
    while let Some(observation) = observations.join_next().await {
        robots.push(observation.map_err(|error| catalog_failure(&error.into()))?);
    }
    // WHY: Robots the caller has named come first, by name.
    robots.sort_unstable_by(|left, right| {
        let order = |robot: &Robot| {
            (
                robot.workspace_id.clone(),
                robot.alias.is_none(),
                robot.alias.clone(),
                robot.id.clone(),
            )
        };
        order(left).cmp(&order(right))
    });
    Ok(robots)
}

async fn observe(group: Arc<Group>, mut robot: Robot) -> Robot {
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
            .get(&group.provisioned.id)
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
        observe_control_groups(&runtime, &mut robot.control_groups),
        tokio::time::timeout(OBSERVATION_BUDGET, runtime.camera_inventory())
    );
    robot.cameras = cameras.unwrap_or_default();
    robot.readiness = if group.maintenance.remaining().is_some()
        || runtime.is_shutting_down()
        || !authority.current()
    {
        RobotReadiness::Maintenance
    } else if !online
        || robot
            .control_groups
            .iter()
            .any(|control_group| !control_group.feedback_fresh)
    {
        RobotReadiness::Offline
    } else if feedback.blocked {
        RobotReadiness::Blocked
    } else if feedback.busy || robot.reservation == RobotReservation::Reserved {
        RobotReadiness::Busy
    } else if robot.control_groups.iter().any(|control_group| {
        control_group
            .mode
            .is_some_and(ControlGroupMode::accepts_enable)
            && control_group
                .capabilities
                .as_ref()
                .is_some_and(RobotControlGroupCapabilities::supports_motion)
    }) {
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

async fn observe_control_groups(
    runtime: &JobRuntime,
    control_groups: &mut [RobotControlGroup],
) -> Feedback {
    let mut feedback = Feedback::default();
    let Some(links) = runtime.control_groups() else {
        return feedback;
    };
    let mut capabilities = runtime.control_group_capabilities().unwrap_or_default();
    // INVARIANT: Start every observation before waiting on a stalled control group.
    let observations = control_groups.iter_mut().map(|control_group| {
        control_group.capabilities = capabilities.remove(&control_group.role);
        let link = links.get(&control_group.role);
        async move {
            let link = link?;
            let observation = tokio::time::timeout(OBSERVATION_BUDGET, link.view())
                .await
                .ok()??;
            let (fresh, age) = match observation.feedback_status() {
                FeedbackStatus::Waiting | FeedbackStatus::Disconnected => (false, None),
                FeedbackStatus::Expired { age } => (false, Some(age)),
                FeedbackStatus::Live { age, .. } => (true, Some(age)),
            };
            control_group.feedback_fresh = fresh;
            let sample = observation.sample?;
            control_group.mode = Some(sample.mode);
            control_group.feedback_age_ms = age
                .map(|age| u64::try_from(age.as_nanos().div_ceil(1_000_000)).unwrap_or(u64::MAX));
            Some(Feedback {
                blocked: sample.mode == ControlGroupMode::Faulted
                    || sample.active_trip.is_some()
                    || sample.fault.is_some()
                    || sample.recovery_issue.is_some()
                    || !link.interlocks().0.is_empty()
                    || control_group.capabilities.is_none(),
                busy: sample.mode == ControlGroupMode::Moving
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

async fn set_alias(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    Path(robot_id): Path<Uuid>,
    Json(input): Json<SetRobotAliasRequest>,
) -> Response {
    if !actor.can_control() {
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
    let controllers = state.directory.workspace_topology();
    let workspace = match state.catalog.view(&actor, &controllers).await {
        Ok(view) => match view.robot(robot_id) {
            Some(robot) => robot.workspace_id.clone(),
            None => return robot_unavailable(),
        },
        Err(error) => return catalog_failure(&error),
    };
    let Ok(workspace) = Uuid::parse_str(&workspace) else {
        return robot_unavailable();
    };
    state
        .catalog
        .set_alias(&actor, workspace, robot_id, &alias, &controllers)
        .await
        .map(|()| {
            Json(RobotAlias {
                robot_id: robot_id.to_string(),
                alias,
            })
        })
        .into_response()
}

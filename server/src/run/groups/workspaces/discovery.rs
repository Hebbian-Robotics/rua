use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use hebbian_contracts::ArmDescriptor;

use super::{Actor, Directory, Workspaces, catalog_failure, maintenance, participant_error};

pub(super) fn routes() -> Router<Workspaces> {
    Router::new()
        .route("/v1/controllers", get(controllers))
        .route("/v1/arms", get(arms))
        .route("/v1/arms/{arm_id}/state", get(feedback))
}

async fn controllers(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
) -> Response {
    let Some((controllers, _)) = state.directory.workspace_topology() else {
        return maintenance();
    };
    let view = match state.catalog(actor, &controllers).await {
        Ok(view) => view,
        Err(error) => return catalog_failure(&error),
    };
    // INVARIANT: Controller-wide discovery requires access to the entire arm set.
    let visible: Vec<_> = controllers
        .into_iter()
        .filter(|controller| view.includes_controller(controller))
        .map(|mut controller| {
            controller.arm_ids = view
                .arms
                .iter()
                .filter(|arm| {
                    arm.assignment.controller_id.as_deref() == Some(controller.id.as_str())
                })
                .map(|arm| arm.assignment.id.clone())
                .collect();
            controller.arm_ids.sort_unstable();
            controller
        })
        .collect();
    Json(visible).into_response()
}

async fn arms(State(state): State<Workspaces>, Extension(actor): Extension<Actor>) -> Response {
    let Some((controllers, _)) = state.directory.workspace_topology() else {
        return maintenance();
    };
    let view = match state.catalog(actor, &controllers).await {
        Ok(view) => view,
        Err(error) => return catalog_failure(&error),
    };
    let arms: Vec<_> = view
        .arms
        .into_iter()
        .map(|arm| arm.assignment)
        .filter_map(|arm| {
            arm.controller_id.map(|controller_id| ArmDescriptor {
                id: arm.id,
                controller_id,
            })
        })
        .collect();
    Json(arms).into_response()
}

async fn feedback(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    Path(arm): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some((controllers, _)) = state.directory.workspace_topology() else {
        return maintenance();
    };
    let view = match state.catalog(actor, &controllers).await {
        Ok(view) => view,
        Err(error) => return catalog_failure(&error),
    };
    let Some(arm) = view
        .arms
        .into_iter()
        .find(|visible| visible.assignment.id == arm)
    else {
        return participant_error(StatusCode::NOT_FOUND, "Arm unavailable");
    };
    let Some(controller) = arm.assignment.controller_id else {
        return participant_error(StatusCode::NOT_FOUND, "Arm unavailable");
    };
    let group = match state.directory.workspace_controller(&controller) {
        Ok(Some((group, _))) => group,
        Ok(None) => return participant_error(StatusCode::NOT_FOUND, "Arm unavailable"),
        Err(response) => return response,
    };
    super::super::scoped_arm_state(
        Directory(vec![group]),
        &arm.server_arm,
        &arm.assignment.id,
        &headers,
    )
    .await
}

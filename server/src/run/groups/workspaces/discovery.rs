use std::collections::HashSet;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use hebbian_contracts::ArmDescriptor;

use super::{Actor, Workspaces, catalog_failure, maintenance, participant_error};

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
    let Some((mut controllers, _)) = state.directory.workspace_topology() else {
        return maintenance();
    };
    let view = match state.catalog(actor, &controllers).await {
        Ok(view) => view,
        Err(error) => return catalog_failure(&error),
    };
    let visible: HashSet<_> = view.arms.into_iter().map(|arm| arm.id).collect();
    // INVARIANT: Controller-wide discovery requires access to the entire arm set.
    controllers.retain(|controller| {
        !controller.arm_ids.is_empty() && controller.arm_ids.iter().all(|id| visible.contains(id))
    });
    Json(controllers).into_response()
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
    if view.arms.iter().any(|visible| visible.id == arm) {
        super::super::arm_state(State(state.directory), Path(arm), headers).await
    } else {
        participant_error(StatusCode::NOT_FOUND, "Arm unavailable")
    }
}

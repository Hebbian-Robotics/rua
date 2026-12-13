use std::collections::HashSet;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use hebbian_contracts::ArmDescriptor;

use super::{
    Actor, Workspaces, maintenance, participant_error, run_database_operation, use_database,
    visible_arm_assignments, workspace_unavailable,
};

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
    use_database(state.database, move |database| {
        let visible: HashSet<_> = visible_arm_assignments(database, &actor, &controllers)?
            .into_iter()
            .map(|arm| arm.id)
            .collect();
        // INVARIANT: Controller-wide discovery requires access to the entire arm set.
        controllers.retain(|controller| {
            !controller.arm_ids.is_empty()
                && controller.arm_ids.iter().all(|id| visible.contains(id))
        });
        Ok(Json(controllers).into_response())
    })
    .await
}

async fn arms(State(state): State<Workspaces>, Extension(actor): Extension<Actor>) -> Response {
    let Some((controllers, _)) = state.directory.workspace_topology() else {
        return maintenance();
    };
    use_database(state.database, move |database| {
        let arms: Vec<_> = visible_arm_assignments(database, &actor, &controllers)?
            .into_iter()
            .filter_map(|arm| {
                arm.controller_id.map(|controller_id| ArmDescriptor {
                    id: arm.id,
                    controller_id,
                })
            })
            .collect();
        Ok(Json(arms).into_response())
    })
    .await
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
    let requested = arm.clone();
    let permission = run_database_operation(state.database, move |database| {
        Ok(visible_arm_assignments(database, &actor, &controllers)?
            .iter()
            .any(|visible| visible.id == requested))
    })
    .await;
    match permission {
        Ok(true) => super::super::arm_state(State(state.directory), Path(arm), headers).await,
        Ok(false) => participant_error(StatusCode::NOT_FOUND, "Arm unavailable"),
        Err(error) => {
            tracing::error!(%error, "Could not check shared arm feedback access");
            workspace_unavailable()
        }
    }
}

use std::sync::Arc;

use axum::response::Response;

use super::robots::robot_unavailable;
use super::{Actor, Workspaces, catalog_failure};
use crate::run::groups::Group;
use crate::workspace_catalog::RobotLookup;

pub(super) async fn authorized_robot(
    state: &Workspaces,
    actor: &Actor,
    robot_id: uuid::Uuid,
) -> Result<(Arc<Group>, String), Response> {
    let controllers = state.directory.workspace_topology();
    let route = state
        .catalog
        .robot_route(actor, &controllers, robot_id)
        .await
        .map_err(|error| catalog_failure(&error))?;
    let robot = match route {
        RobotLookup::Found(robot) => robot,
        RobotLookup::Missing(view) => {
            return Err(
                super::robots::retired_robot(state, &controllers, robot_id, async {
                    match view {
                        Some(view) => Ok(view),
                        None => state.catalog(actor.clone(), &controllers).await,
                    }
                })
                .await,
            );
        }
    };
    let group = state
        .directory
        .group(&robot.controller_id)
        .ok_or_else(robot_unavailable)?;
    Ok((group, robot.workspace_id))
}

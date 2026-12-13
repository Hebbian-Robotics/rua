use std::fmt::Write;

use axum::Router;
use axum::extract::{Form, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use hebbian_contracts::{
    AssignWorkspaceArmRequest, CreateWorkspaceRequest, WorkspaceArmAssignment, WorkspaceSummary,
};
use serde::Deserialize;
use uuid::Uuid;

use super::{
    Workspaces, assign_arm, create_workspace, maintenance, participant_error, read_assignments,
    read_workspaces, use_database,
};

const PAGE: &str = "/workspaces";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveArm {
    arm_id: String,
    workspace_id: Uuid,
}

pub(super) fn routes() -> Router<Workspaces> {
    Router::new()
        .route(PAGE, get(page).post(create))
        .route("/workspaces/move", post(move_arm))
        .route("/workspaces/styles.css", get(styles))
}

async fn page(State(state): State<Workspaces>) -> Response {
    render_page(state, StatusCode::OK, None).await
}

async fn render_page(
    state: Workspaces,
    status: StatusCode,
    error: Option<&'static str>,
) -> Response {
    let Some((controllers, _)) = state.directory.topology() else {
        return maintenance();
    };
    use_database(state.database, move |database| {
        let workspaces = read_workspaces(database)?;
        let arms = read_assignments(database, &controllers)?;
        Ok((
            status,
            [(
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'",
            )],
            Html(render(&workspaces, &arms, error)?),
        )
            .into_response())
    })
    .await
}

async fn styles() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        concat!(
            include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../ui/theme.css")),
            include_str!("dashboard.css")
        ),
    )
}

async fn form_response(state: Workspaces, response: Response, message: &'static str) -> Response {
    if response.status().is_success() {
        Redirect::to(PAGE).into_response()
    } else if response.status().is_client_error() {
        render_page(state, response.status(), Some(message)).await
    } else {
        response
    }
}

fn reject_missing_origin(headers: &HeaderMap) -> Option<Response> {
    // INVARIANT: The enclosing workspace middleware compares this origin with the loopback Host.
    (!headers.contains_key(header::ORIGIN)).then(|| {
        participant_error(
            StatusCode::FORBIDDEN,
            "Open Workspaces from its local address",
        )
    })
}

async fn create(
    State(state): State<Workspaces>,
    headers: HeaderMap,
    Form(input): Form<CreateWorkspaceRequest>,
) -> Response {
    if let Some(refusal) = reject_missing_origin(&headers) {
        return refusal;
    }
    let response = create_workspace(state.clone(), input).await;
    form_response(
        state,
        response,
        "Enter a workspace name of 1 to 80 characters.",
    )
    .await
}

async fn move_arm(
    State(state): State<Workspaces>,
    headers: HeaderMap,
    Form(input): Form<MoveArm>,
) -> Response {
    if let Some(refusal) = reject_missing_origin(&headers) {
        return refusal;
    }
    let response = assign_arm(
        state.clone(),
        input.workspace_id,
        AssignWorkspaceArmRequest {
            arm_id: input.arm_id,
        },
    )
    .await;
    form_response(
        state,
        response,
        "The arm or destination workspace is unavailable. Check the list and try again.",
    )
    .await
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn render(
    workspaces: &[WorkspaceSummary],
    arms: &[WorkspaceArmAssignment],
    error: Option<&str>,
) -> Result<String, std::fmt::Error> {
    let mut html = String::from(
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Workspaces · Rua</title>
  <link rel="stylesheet" href="/workspaces/styles.css">
</head>
<body>
  <div class="dashboard-shell">
    <header class="dashboard-navigation">
      <span class="dashboard-brand">Rua</span>
      <nav aria-label="Rua">
        <a href="/workspaces" aria-current="page">Workspaces</a>
      </nav>
    </header>
    <main>
    <div class="heading">
      <h1>Workspaces</h1>
      <form method="post" action="/workspaces" class="create" aria-labelledby="workspace-name-label">
        <label id="workspace-name-label" for="workspace-name">Workspace name</label>
        <div class="controls">
          <input id="workspace-name" name="name" required maxlength="80" pattern=".*\S.*">
          <button type="submit">Create workspace</button>
        </div>
      </form>
    </div>"#,
    );
    if let Some(error) = error {
        let error = escape(error);
        write!(
            html,
            r#"<p class="form-error" role="alert" tabindex="-1" autofocus>{error}</p>"#
        )?;
    }
    for workspace in workspaces {
        let name = escape(&workspace.name);
        write!(html, "<section><h2>{name}</h2><ul role=\"list\">")?;
        let mut assigned = arms
            .iter()
            .filter(|arm| arm.workspace_id == workspace.id)
            .peekable();
        if assigned.peek().is_none() {
            html.push_str(r#"<li class="empty">No arms assigned.</li>"#);
        }
        for arm in assigned {
            let arm_name = escape(&arm.name);
            let arm_id = escape(&arm.id);
            let controller = escape(arm.controller_id.as_deref().unwrap_or_default());
            write!(
                html,
                r#"<li class="arm"><div><strong>{arm_name}</strong><span>Controller {controller}</span></div>"#,
            )?;
            if workspaces.len() > 1 {
                write!(
                    html,
                    r#"<form method="post" action="/workspaces/move" class="move-arm" aria-label="Move {arm_name}">
                     <input type="hidden" name="arm_id" value="{arm_id}">
                     <div class="move-destination">
                     <label for="destination-{arm_id}">Destination workspace</label>
                     <select id="destination-{arm_id}" name="workspace_id" required>
                     <option value="" selected disabled>Choose a workspace</option>"#,
                )?;
                for destination in workspaces
                    .iter()
                    .filter(|candidate| candidate.id != workspace.id)
                {
                    let id = escape(&destination.id);
                    let name = escape(&destination.name);
                    write!(html, r#"<option value="{id}">{name}</option>"#)?;
                }
                html.push_str(r#"</select></div><button type="submit">Move arm</button></form>"#);
            }
            html.push_str("</li>");
        }
        html.push_str("</ul></section>");
    }
    html.push_str("</main></div></body></html>");
    Ok(html)
}

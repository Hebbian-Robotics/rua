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
    let Some((controllers, _)) = state.directory.topology() else {
        return maintenance();
    };
    use_database(state.database, move |database| {
        let workspaces = read_workspaces(database)?;
        let arms = read_assignments(database, &controllers)?;
        Ok((
            [(
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'",
            )],
            Html(render(&workspaces, &arms)?),
        )
            .into_response())
    })
    .await
}

async fn styles() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("dashboard.css"),
    )
}

fn form_response(response: Response) -> Response {
    if response.status().is_success() {
        Redirect::to(PAGE).into_response()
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
    form_response(create_workspace(state, input).await)
}

async fn move_arm(
    State(state): State<Workspaces>,
    headers: HeaderMap,
    Form(input): Form<MoveArm>,
) -> Response {
    if let Some(refusal) = reject_missing_origin(&headers) {
        return refusal;
    }
    form_response(
        assign_arm(
            state,
            input.workspace_id,
            AssignWorkspaceArmRequest {
                arm_id: input.arm_id,
            },
        )
        .await,
    )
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
      <form method="post" action="/workspaces" class="create">
        <label for="workspace-name">Workspace name</label>
        <div class="controls">
          <input id="workspace-name" name="name" required maxlength="80">
          <button>Create workspace</button>
        </div>
      </form>
    </div>"#,
    );
    for workspace in workspaces {
        let name = escape(&workspace.name);
        write!(html, "<section><h2>{name}</h2><ul>")?;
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
                    r#"<form method="post" action="/workspaces/move" class="controls">
                     <input type="hidden" name="arm_id" value="{arm_id}">
                     <select name="workspace_id" aria-label="Destination workspace for {arm_name}">"#,
                )?;
                for destination in workspaces
                    .iter()
                    .filter(|candidate| candidate.id != workspace.id)
                {
                    let id = escape(&destination.id);
                    let name = escape(&destination.name);
                    write!(html, r#"<option value="{id}">{name}</option>"#)?;
                }
                html.push_str("</select><button>Move arm</button></form>");
            }
            html.push_str("</li>");
        }
        html.push_str("</ul></section>");
    }
    html.push_str("</main></div></body></html>");
    Ok(html)
}

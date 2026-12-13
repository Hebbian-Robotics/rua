use std::fmt::Write;

use axum::extract::{Form, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Extension, Router};
use hebbian_contracts::{
    AssignWorkspaceArmRequest, CreateWorkspaceRequest, WorkspaceArmAssignment, WorkspaceMembership,
    WorkspaceRole,
};
use serde::Deserialize;
use uuid::Uuid;

use super::{
    Actor, CatalogView, MembershipChange, UpdateMember, Workspaces, assign_arm, catalog_failure,
    change_member, create_workspace, maintenance, participant_error,
};

const PAGE: &str = "/workspaces";
pub(super) const CSP: &str = "default-src 'none'; style-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveArm {
    arm_id: String,
    workspace_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangeMemberForm {
    workspace_id: Uuid,
    subject: String,
    role: MembershipChange,
}

pub(super) fn routes() -> Router<Workspaces> {
    actions(true).route("/workspaces/styles.css", get(styles))
}

pub(super) fn actions(workspace_management_enabled: bool) -> Router<Workspaces> {
    if !workspace_management_enabled {
        return Router::new().route(PAGE, get(page));
    }
    Router::new()
        .route(PAGE, get(page).post(create))
        .route("/workspaces/move", post(move_arm))
        .route("/workspaces/members", post(member))
}

async fn page(State(state): State<Workspaces>, Extension(actor): Extension<Actor>) -> Response {
    render_page(state, actor, StatusCode::OK, None).await
}

async fn render_page(
    state: Workspaces,
    actor: Actor,
    status: StatusCode,
    error: Option<&'static str>,
) -> Response {
    let Some((controllers, _)) = state.directory.workspace_topology() else {
        return maintenance();
    };
    let view = match state.catalog(actor.clone(), &controllers).await {
        Ok(view) => view,
        Err(error) => return catalog_failure(&error),
    };
    let html = match render(
        &view,
        &actor,
        state.postgres.is_none() && state.can_create(&actor),
        state.postgres.is_none(),
        error,
    ) {
        Ok(html) => html,
        Err(error) => return catalog_failure(&error.into()),
    };
    (status, [(header::CONTENT_SECURITY_POLICY, CSP)], Html(html)).into_response()
}

pub(super) async fn styles() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        concat!(
            include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../ui/theme.css")),
            include_str!("dashboard.css")
        ),
    )
}

async fn form_response(
    state: Workspaces,
    actor: Actor,
    response: Response,
    message: &'static str,
) -> Response {
    if response.status().is_success() {
        Redirect::to(PAGE).into_response()
    } else if response.status().is_client_error() {
        render_page(state, actor, response.status(), Some(message)).await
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
    Extension(actor): Extension<Actor>,
    headers: HeaderMap,
    Form(input): Form<CreateWorkspaceRequest>,
) -> Response {
    if let Some(refusal) = reject_missing_origin(&headers) {
        return refusal;
    }
    let response = create_workspace(state.clone(), actor.clone(), input).await;
    form_response(
        state,
        actor,
        response,
        "Enter a workspace name of 1 to 80 characters.",
    )
    .await
}

async fn move_arm(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    headers: HeaderMap,
    Form(input): Form<MoveArm>,
) -> Response {
    if let Some(refusal) = reject_missing_origin(&headers) {
        return refusal;
    }
    if !actor.is_operator() {
        return participant_error(
            StatusCode::FORBIDDEN,
            "Instance operator permission required",
        );
    }
    let response = assign_arm(
        state.clone(),
        actor.clone(),
        input.workspace_id,
        AssignWorkspaceArmRequest {
            arm_id: input.arm_id,
        },
    )
    .await;
    form_response(
        state,
        actor,
        response,
        "The arm or destination workspace is unavailable. Check the list and try again.",
    )
    .await
}

async fn member(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    headers: HeaderMap,
    Form(input): Form<ChangeMemberForm>,
) -> Response {
    if let Some(refusal) = reject_missing_origin(&headers) {
        return refusal;
    }
    let response = change_member(
        state.clone(),
        actor.clone(),
        input.workspace_id,
        UpdateMember {
            subject: input.subject,
            role: input.role,
        },
    )
    .await;
    form_response(
        state,
        actor,
        response,
        "Could not update the member. Check the identity subject and your workspace role.",
    )
    .await
}

pub(super) fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn render(
    view: &CatalogView,
    actor: &Actor,
    can_create: bool,
    workspace_management_enabled: bool,
    error: Option<&str>,
) -> Result<String, std::fmt::Error> {
    let CatalogView {
        workspaces,
        arms,
        unassigned,
    } = view;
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
        <a href="https://github.com/Hebbian-Robotics/rua/blob/main/examples/typescript/viewer/README.md#connect-to-an-authenticated-server">Example viewer</a>
      </nav>
    </header>
    <main>
    <div class="heading">
      <h1>Workspaces</h1>"#,
    );
    let signed_in = matches!(actor, Actor::Account { .. });
    if signed_in {
        html.push_str(r#"<a href="/workspaces/api-tokens">API tokens</a><form method="post" action="/workspaces/sign-out"><button type="submit">Sign out</button></form>"#);
    }
    if can_create {
        html.push_str(r#"<form method="post" action="/workspaces" class="create" aria-labelledby="workspace-name-label">
        <label id="workspace-name-label" for="workspace-name">Workspace name</label>
        <div class="controls">
          <input id="workspace-name" name="name" required maxlength="80" pattern=".*\S.*">
          <button type="submit">Create workspace</button>
        </div>
      </form>"#);
    }
    html.push_str("</div>");
    render_form_error(&mut html, error)?;
    if workspaces.is_empty() {
        html.push_str("<p>No workspaces are assigned to your account.</p>");
    }
    for WorkspaceMembership { workspace, role } in workspaces {
        let label = if workspace_management_enabled {
            &workspace.name
        } else {
            &workspace.id
        };
        let name = escape(label);
        write!(html, "<section><h2>{name}</h2><ul role=\"list\">")?;
        let mut assigned = arms
            .iter()
            .filter(|arm| arm.workspace_id == workspace.id)
            .peekable();
        if assigned.peek().is_none() {
            html.push_str(r#"<li class="empty">No arms assigned.</li>"#);
        }
        for arm in assigned {
            let arm_name = escape(display_arm_label(&arm.name, &arm.id));
            let arm_id = escape(&arm.id);
            let controller = escape(arm.controller_id.as_deref().unwrap_or_default());
            write!(
                html,
                r#"<li class="arm"><div><strong>{arm_name}</strong><span>Controller {controller}</span></div>"#,
            )?;
            if workspace_management_enabled && actor.is_operator() && workspaces.len() > 1 {
                render_move_arm(&mut html, &arm_name, &arm_id, &workspace.id, workspaces)?;
            }
            html.push_str("</li>");
        }
        html.push_str("</ul>");
        if workspace_management_enabled && signed_in && matches!(role, WorkspaceRole::Admin) {
            render_members_form(&mut html, &workspace.id)?;
        }
        html.push_str("</section>");
    }
    if workspace_management_enabled {
        render_unassigned_arms(&mut html, unassigned, workspaces)?;
    }
    html.push_str("</main></div></body></html>");
    Ok(html)
}

fn display_arm_label<'a>(name: &'a str, id: &'a str) -> &'a str {
    let name = name.trim();
    if name.is_empty() || name.eq_ignore_ascii_case("undefined") {
        id
    } else {
        name
    }
}

fn render_move_arm(
    html: &mut String,
    arm_name: &str,
    arm_id: &str,
    workspace_id: &str,
    workspaces: &[WorkspaceMembership],
) -> std::fmt::Result {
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
        .map(|membership| &membership.workspace)
        .filter(|candidate| candidate.id != workspace_id)
    {
        let id = escape(&destination.id);
        let name = escape(&destination.name);
        write!(html, r#"<option value="{id}">{name}</option>"#)?;
    }
    html.push_str(r#"</select></div><button type="submit">Move arm</button></form>"#);
    Ok(())
}

fn render_form_error(html: &mut String, error: Option<&str>) -> std::fmt::Result {
    if let Some(error) = error {
        let error = escape(error);
        write!(
            html,
            r#"<p class="form-error" role="alert" tabindex="-1" autofocus>{error}</p>"#
        )?;
    }
    Ok(())
}

fn render_unassigned_arms(
    html: &mut String,
    arms: &[WorkspaceArmAssignment],
    workspaces: &[WorkspaceMembership],
) -> std::fmt::Result {
    if arms.is_empty() || workspaces.is_empty() {
        return Ok(());
    }
    html.push_str(r#"<section><h2>Unassigned arms</h2><ul role="list">"#);
    for arm in arms {
        let arm_id = escape(&arm.id);
        let name = escape(&arm.name);
        write!(
            html,
            r#"<li class="arm"><strong>{name}</strong>
<form method="post" action="/workspaces/move" class="move-arm">
<input type="hidden" name="arm_id" value="{arm_id}">
<label for="destination-{arm_id}">Destination workspace for {name}</label>
<select id="destination-{arm_id}" name="workspace_id" required>
<option value="" selected disabled>Choose a workspace</option>"#
        )?;
        for membership in workspaces {
            let id = escape(&membership.workspace.id);
            let name = escape(&membership.workspace.name);
            write!(html, r#"<option value="{id}">{name}</option>"#)?;
        }
        html.push_str(r#"</select><button type="submit">Assign arm</button></form></li>"#);
    }
    html.push_str("</ul></section>");
    Ok(())
}

fn render_members_form(html: &mut String, workspace_id: &str) -> std::fmt::Result {
    let workspace_id = escape(workspace_id);
    write!(
        html,
        r#"<details class="workspace-members"><summary>Manage members</summary>
              <form method="post" action="/workspaces/members" class="move-arm">
                <input type="hidden" name="workspace_id" value="{workspace_id}">
                <div class="move-destination">
                  <label for="subject-{workspace_id}">Identity provider subject</label>
                  <input id="subject-{workspace_id}" name="subject" required maxlength="255" spellcheck="false" autocapitalize="none">
                </div>
                <div class="move-destination">
                  <label for="role-{workspace_id}">Access</label>
                  <select id="role-{workspace_id}" name="role" required>
                    <option value="" selected disabled>Choose access</option>
                    <option value="member">Member</option>
                    <option value="admin">Administrator</option>
                    <option value="remove">Remove access</option>
                  </select>
                </div>
                <button type="submit">Save member access</button>
              </form>
            </details>"#
    )
}

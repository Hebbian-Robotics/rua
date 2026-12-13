use std::fmt::Write;

use axum::extract::State;
use axum::http::header;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Router};

use super::{Actor, CatalogView, Workspaces, catalog_failure};

pub(super) const CSP: &str = "default-src 'none'; style-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'";

pub(super) fn routes() -> Router<Workspaces> {
    page_routes().route("/workspaces/styles.css", get(styles))
}

pub(super) fn page_routes() -> Router<Workspaces> {
    Router::new().route("/workspaces", get(page))
}

async fn page(State(state): State<Workspaces>, Extension(actor): Extension<Actor>) -> Response {
    let controllers = state.directory.workspace_topology();
    let view = match state.catalog(actor.clone(), &controllers).await {
        Ok(view) => view,
        Err(error) => return catalog_failure(&error),
    };
    let html = match render(&view, &actor) {
        Ok(html) => html,
        Err(error) => return catalog_failure(&error.into()),
    };
    ([(header::CONTENT_SECURITY_POLICY, CSP)], Html(html)).into_response()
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

pub(super) fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn render(view: &CatalogView, actor: &Actor) -> Result<String, std::fmt::Error> {
    let CatalogView {
        workspaces, arms, ..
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
    html.push_str("</div>");
    if workspaces.is_empty() {
        html.push_str("<p>No workspaces are assigned to your account.</p>");
    }
    let mut ordered_workspaces: Vec<_> = workspaces.iter().collect();
    ordered_workspaces.sort_by_cached_key(|membership| {
        let workspace = &membership.workspace;
        (
            display_label(&workspace.name, &workspace.id).to_lowercase(),
            &workspace.id,
        )
    });
    for membership in ordered_workspaces {
        let workspace = &membership.workspace;
        let name = escape(display_label(&workspace.name, &workspace.id));
        write!(html, "<section><h2>{name}</h2><ul role=\"list\">")?;
        let mut assigned = arms
            .iter()
            .map(|arm| &arm.assignment)
            .filter(|arm| arm.workspace_id == workspace.id)
            .collect::<Vec<_>>();
        assigned
            .sort_by_cached_key(|arm| (display_label(&arm.name, &arm.id).to_lowercase(), &arm.id));
        if assigned.is_empty() {
            html.push_str(r#"<li class="empty">No arms assigned.</li>"#);
        }
        for arm in assigned {
            let arm_name = escape(display_label(&arm.name, &arm.id));
            let controller = escape(arm.controller_id.as_deref().unwrap_or_default());
            write!(
                html,
                r#"<li class="arm"><div><strong>{arm_name}</strong><span>Controller {controller}</span></div>"#,
            )?;
            html.push_str("</li>");
        }
        html.push_str("</ul></section>");
    }
    html.push_str("</main></div></body></html>");
    Ok(html)
}

fn display_label<'a>(name: &'a str, id: &'a str) -> &'a str {
    let name = name.trim();
    if name.is_empty() || name.eq_ignore_ascii_case("undefined") {
        id
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::super::CatalogArm;
    use super::*;
    use hebbian_contracts::{
        WorkspaceArmAssignment, WorkspaceMembership, WorkspaceRole, WorkspaceSummary,
    };

    #[test]
    fn orders_workspaces_and_arms_by_display_name() -> Result<(), std::fmt::Error> {
        let workspace = |id: &str, name: &str| WorkspaceMembership {
            workspace: WorkspaceSummary {
                id: id.into(),
                name: name.into(),
            },
            role: WorkspaceRole::Member,
        };
        let arm = |id: &str, name: &str, workspace_id: &str| CatalogArm {
            assignment: WorkspaceArmAssignment {
                id: id.into(),
                name: name.into(),
                workspace_id: workspace_id.into(),
                controller_id: Some(id.into()),
            },
            server_arm: id.into(),
        };
        let catalog = CatalogView {
            workspaces: vec![workspace("tidy", "Tidy"), workspace("artists", "Artists")],
            arms: vec![
                arm("arm-3", "Brush", "artists"),
                arm("arm-2", "Brush", "artists"),
                arm("arm-4", "Broom", "tidy"),
                arm("arm-1", "Airbrush", "artists"),
            ],
            ..CatalogView::default()
        };
        let page = render(&catalog, &Actor::Local)?;
        let markers = [
            "<h2>Artists</h2>",
            "<strong>Airbrush</strong>",
            "Controller arm-2",
            "Controller arm-3",
            "<h2>Tidy</h2>",
            "<strong>Broom</strong>",
        ];
        let mut remaining = page.as_str();
        for marker in markers {
            assert!(
                remaining.contains(marker),
                "Missing or out of order: {marker}"
            );
            remaining = remaining.split_once(marker).map_or("", |(_, tail)| tail);
        }
        Ok(())
    }
}

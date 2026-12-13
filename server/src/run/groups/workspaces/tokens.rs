use std::fmt::Write;

use axum::extract::{Form, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Extension, Router};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{Actor, Workspaces, dashboard, participant_error, use_database};

const INSTANCE_PREFIX: &str = "rua_account_";
const CLOUD_PREFIX: &str = "rua_cloud_account_";

#[derive(Clone, Copy)]
pub(super) enum TokenIssuer {
    Instance,
    Cloud,
}

impl TokenIssuer {
    pub(super) fn for_origin(origin: &reqwest::Url) -> Self {
        if origin.as_str() == "https://api.hebbianrobotics.com/" {
            Self::Cloud
        } else {
            Self::Instance
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Self::Instance => INSTANCE_PREFIX,
            Self::Cloud => CLOUD_PREFIX,
        }
    }
}

pub(super) fn is_api_token(token: &str) -> bool {
    token.starts_with(INSTANCE_PREFIX) || token.starts_with(CLOUD_PREFIX)
}
const PAGE: &str = "/workspaces/api-tokens";
const LIFETIME_SECONDS: i64 = 90 * 24 * 60 * 60;
const ACTIVE_LIMIT: i64 = 20;

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum TokenScope {
    Read,
    Control,
}

impl TokenScope {
    fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Control => "control",
        }
    }
}

pub(super) fn routes(issuer: TokenIssuer) -> Router<Workspaces> {
    Router::new()
        .route(PAGE, get(list).post(create))
        .route("/workspaces/api-tokens/revoke", post(revoke))
        .layer(Extension(issuer))
}

impl TokenIssuer {
    pub(super) fn digest(self, token: &str) -> Option<[u8; 32]> {
        let secret = token.strip_prefix(self.prefix())?;
        (secret.len() == 64 && secret.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then(|| Sha256::digest(token.as_bytes()).into())
    }
}

pub(super) fn identify(database: &Connection, digest: [u8; 32]) -> anyhow::Result<Option<Actor>> {
    Ok(database
        .query_row(
            "SELECT issuer, subject, scope FROM account_api_tokens WHERE digest = ?1 AND expires_at > unixepoch()",
            [digest.as_slice()],
            |row| Ok(Actor::ApiToken {
                issuer: row.get(0)?,
                subject: row.get(1)?,
                arm: None,
                scope: if row.get::<_, String>(2)? == "control" { TokenScope::Control } else { TokenScope::Read },
            }),
        )
        .optional()?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewToken {
    label: String,
    scope: TokenScope,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeToken {
    id: Uuid,
}

fn forbidden() -> Response {
    participant_error(StatusCode::FORBIDDEN, "Sign in to manage your API tokens")
}

async fn list(State(state): State<Workspaces>, Extension(actor): Extension<Actor>) -> Response {
    let Actor::Account {
        issuer, subject, ..
    } = actor
    else {
        return forbidden();
    };
    use_database(state.database, move |database| {
        page(database, &issuer, &subject, TokenPage::Listing)
    })
    .await
}

async fn create(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    Extension(token_issuer): Extension<TokenIssuer>,
    Form(input): Form<NewToken>,
) -> Response {
    let Actor::Account {
        issuer, subject, ..
    } = actor
    else {
        return forbidden();
    };
    let label = input.label.trim().to_owned();
    use_database(state.database, move |database| {
        if !(1..=80).contains(&label.chars().count()) {
            return page(database, &issuer, &subject, TokenPage::InvalidLabel);
        }
        let token = format!(
            "{}{}{}",
            token_issuer.prefix(),
            Uuid::new_v4().simple(),
            Uuid::new_v4().simple()
        );
        let inserted = database.execute(
            "INSERT INTO account_api_tokens (id, issuer, subject, label, digest, scope, expires_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, unixepoch() + ?7
             WHERE (SELECT count(*) FROM account_api_tokens
                    WHERE issuer = ?2 AND subject = ?3 AND expires_at > unixepoch()) < ?8",
            params![
                Uuid::new_v4().to_string(),
                issuer,
                subject,
                label,
                Sha256::digest(token.as_bytes()).as_slice(),
                input.scope.as_str(),
                LIFETIME_SECONDS,
                ACTIVE_LIMIT
            ],
        )?;
        let outcome = if inserted == 0 {
            TokenPage::LimitReached
        } else {
            TokenPage::Issued(&token)
        };
        page(database, &issuer, &subject, outcome)
    })
    .await
}

async fn revoke(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    Form(input): Form<RevokeToken>,
) -> Response {
    let Actor::Account {
        issuer, subject, ..
    } = actor
    else {
        return forbidden();
    };
    use_database(state.database, move |database| {
        database.execute(
            "DELETE FROM account_api_tokens WHERE id = ?1 AND issuer = ?2 AND subject = ?3",
            params![input.id.to_string(), issuer, subject],
        )?;
        Ok(Redirect::to(PAGE).into_response())
    })
    .await
}

#[derive(Clone, Copy)]
enum TokenPage<'a> {
    Listing,
    Issued(&'a str),
    InvalidLabel,
    LimitReached,
}

fn page(
    database: &Connection,
    issuer: &str,
    subject: &str,
    outcome: TokenPage<'_>,
) -> anyhow::Result<Response> {
    let mut html = String::from(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>API tokens · Rua</title><link rel="stylesheet" href="/workspaces/styles.css"></head>
<body><div class="dashboard-shell"><header class="dashboard-navigation"><span class="dashboard-brand">Rua</span>
<nav aria-label="Rua"><a href="/workspaces">Workspaces</a><a href="/workspaces/api-tokens" aria-current="page">API tokens</a></nav></header>
<main><h1>API tokens</h1><p>Tokens follow your current workspaces and expire after 90 days.</p>"#,
    );
    let (status, error) = match outcome {
        TokenPage::Listing => (StatusCode::OK, None),
        TokenPage::Issued(token) => {
            write!(
                html,
                r#"<p role="status">Copy this token now. It is shown once.</p><label for="new-token">New API token</label><input id="new-token" readonly value="{token}">"#,
            )?;
            (StatusCode::OK, None)
        }
        TokenPage::InvalidLabel => (
            StatusCode::BAD_REQUEST,
            Some("Enter a token name of 1 to 80 characters"),
        ),
        TokenPage::LimitReached => (
            StatusCode::CONFLICT,
            Some("Revoke an existing API token before creating another"),
        ),
    };
    if let Some(error) = error {
        write!(
            html,
            r#"<p class="form-error" role="alert" tabindex="-1" autofocus>{error}</p>"#
        )?;
    }
    html.push_str(r#"<form method="post" action="/workspaces/api-tokens"><label for="token-label">Token name</label>
<div class="controls"><input id="token-label" name="label" maxlength="80" required><label for="token-scope">Access</label><select id="token-scope" name="scope"><option value="read">Read only</option><option value="control">Read and control</option></select><button>Create API token</button></div></form><ul role="list">"#);
    let mut tokens = database.prepare(
        "SELECT id, label, date(expires_at, 'unixepoch'), scope FROM account_api_tokens
         WHERE issuer = ?1 AND subject = ?2 AND expires_at > unixepoch() ORDER BY expires_at, id",
    )?;
    let mut rows = tokens.query(params![issuer, subject])?;
    while let Some(row) = rows.next()? {
        let id = dashboard::escape(&row.get::<_, String>(0)?);
        let label = dashboard::escape(&row.get::<_, String>(1)?);
        let expires = dashboard::escape(&row.get::<_, String>(2)?);
        let scope = dashboard::escape(&row.get::<_, String>(3)?);
        write!(
            html,
            r#"<li><form method="post" action="/workspaces/api-tokens/revoke"><input type="hidden" name="id" value="{id}">
<span>{label} · {scope} · Expires {expires} UTC</span><button>Revoke</button></form></li>"#
        )?;
    }
    html.push_str("</ul></main></div></body></html>");
    Ok((
        status,
        [(header::CONTENT_SECURITY_POLICY, dashboard::CSP)],
        Html(html),
    )
        .into_response())
}

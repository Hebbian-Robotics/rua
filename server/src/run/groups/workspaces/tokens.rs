use crate::database::params;
use anyhow::Context;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get};
use axum::{Extension, Json, Router};
use hebbian_contracts::{
    AccountTokenMetadata, AccountTokenScope, AccountTokens, CreateAccountTokenRequest as NewToken,
    CreatedAccountToken, RevokeAccountTokenResponse,
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{
    Actor, WorkspaceDatabase, Workspaces, participant_error, read_database, run_database_operation,
    unix_seconds, workspace_unavailable,
};

const INSTANCE_PREFIX: &str = "rua_account_";
const CLOUD_PREFIX: &str = "rua_cloud_account_";
const LIFETIME_SECONDS: i64 = 90 * 24 * 60 * 60;
const ACTIVE_LIMIT: i64 = 20;

#[derive(Clone, Copy, Default, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum TokenIssuer {
    #[default]
    Instance,
    Cloud,
}

impl TokenIssuer {
    fn prefix(self) -> &'static str {
        match self {
            Self::Instance => INSTANCE_PREFIX,
            Self::Cloud => CLOUD_PREFIX,
        }
    }

    pub(super) fn digest(self, token: &str) -> Option<[u8; 32]> {
        let secret = token.strip_prefix(self.prefix())?;
        (secret.len() == 64 && secret.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then(|| Sha256::digest(token.as_bytes()).into())
    }
}

pub(super) fn is_api_token(token: &str) -> bool {
    token.starts_with(INSTANCE_PREFIX) || token.starts_with(CLOUD_PREFIX)
}

pub(super) async fn identify(
    catalog: &WorkspaceDatabase,
    digest: [u8; 32],
) -> anyhow::Result<Option<Actor>> {
    read_database(catalog.clone(), move |database| {
        database.query_optional(
            "SELECT issuer, subject, scope FROM account_api_tokens
             WHERE digest = $1 AND expires_at > $2",
            params![digest.as_slice(), unix_seconds()?],
            |row| {
                Ok(Actor::ApiToken {
                    issuer: row.get(0)?,
                    subject: row.get(1)?,
                    scope: parse_scope(&row.get::<String>(2)?),
                })
            },
        )
    })
    .await
}

fn forbidden() -> Response {
    participant_error(StatusCode::FORBIDDEN, "Sign in to manage your API tokens")
}

enum IssueOutcome {
    Issued { id: Uuid, token: String },
    InvalidLabel,
    LimitReached,
}

struct TokenOwner {
    issuer: String,
    subject: String,
}

impl TokenOwner {
    fn from_actor(actor: Actor) -> Option<Self> {
        match actor {
            Actor::Account {
                issuer, subject, ..
            } => Some(Self { issuer, subject }),
            Actor::Local | Actor::ApiToken { .. } | Actor::ConnectedApp { .. } => None,
        }
    }

    async fn list(self, catalog: &WorkspaceDatabase) -> anyhow::Result<Vec<AccountTokenMetadata>> {
        read_database(catalog.clone(), move |database| {
            database.query_all(
                "SELECT id, label, scope, expires_at FROM account_api_tokens
                 WHERE issuer = $1 AND subject = $2 AND expires_at > $3
                 ORDER BY expires_at, id",
                params![self.issuer, self.subject, unix_seconds()?],
                |row| {
                    Ok(AccountTokenMetadata {
                        id: row.get(0)?,
                        label: row.get(1)?,
                        scope: parse_scope(&row.get::<String>(2)?),
                        expires_at: row.get(3)?,
                    })
                },
            )
        })
        .await
    }

    async fn issue(
        self,
        catalog: &WorkspaceDatabase,
        token_issuer: TokenIssuer,
        input: NewToken,
    ) -> anyhow::Result<IssueOutcome> {
        let label = input.label.trim();
        if !(1..=80).contains(&label.chars().count()) {
            return Ok(IssueOutcome::InvalidLabel);
        }
        let label = label.to_owned();
        let token = format!(
            "{}{}{}",
            token_issuer.prefix(),
            Uuid::new_v4().simple(),
            Uuid::new_v4().simple()
        );
        let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let id = Uuid::new_v4();
        let inserted = run_database_operation(catalog.clone(), move |database| {
            let now = unix_seconds()?;
            let expires_at = now
                .checked_add(LIFETIME_SECONDS)
                .context("Invalid token lifetime")?;
            database.execute(
                "INSERT INTO account_api_tokens (id, issuer, subject, label, digest, scope, expires_at)
                 SELECT $1, $2, $3, $4, $5, $6, $7
                 WHERE (SELECT count(*) FROM account_api_tokens
                        WHERE issuer = $2 AND subject = $3 AND expires_at > $8) < $9",
                params![
                    id.to_string(),
                    self.issuer,
                    self.subject,
                    label,
                    digest.as_slice(),
                    input.scope.as_str(),
                    expires_at,
                    now,
                    ACTIVE_LIMIT
                ],
            )
        })
        .await?;
        Ok(if inserted == 0 {
            IssueOutcome::LimitReached
        } else {
            IssueOutcome::Issued { id, token }
        })
    }

    async fn revoke(self, catalog: &WorkspaceDatabase, id: Uuid) -> anyhow::Result<()> {
        run_database_operation(catalog.clone(), move |database| {
            database.execute(
                "DELETE FROM account_api_tokens WHERE id = $1 AND issuer = $2 AND subject = $3",
                params![id.to_string(), self.issuer, self.subject],
            )?;
            Ok(())
        })
        .await
    }
}

pub(super) fn api_routes(issuer: TokenIssuer) -> Router<Workspaces> {
    Router::new()
        .route("/v1/account/api-tokens", get(list_api).post(create_api))
        .route("/v1/account/api-tokens/{token_id}", delete(revoke_api))
        .layer(Extension(issuer))
}

fn unavailable(error: &anyhow::Error) -> Response {
    tracing::error!(%error, "Account token store operation failed");
    workspace_unavailable()
}

pub(super) async fn account_status(Extension(actor): Extension<Actor>) -> Response {
    use hebbian_contracts::AccountStatus;
    let status = match actor {
        Actor::Account {
            issuer,
            subject,
            expires_at,
            ..
        }
        | Actor::ConnectedApp {
            issuer,
            subject,
            expires_at,
            app: _,
        } => AccountStatus::Session {
            issuer,
            subject,
            expires_at,
        },
        Actor::ApiToken {
            issuer,
            subject,
            scope,
        } => AccountStatus::ApiToken {
            issuer,
            subject,
            scope,
        },
        Actor::Local => {
            return participant_error(StatusCode::UNAUTHORIZED, "No authenticated account");
        }
    };
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(status),
    )
        .into_response()
}

async fn list_api(State(state): State<Workspaces>, Extension(actor): Extension<Actor>) -> Response {
    let Some(owner) = TokenOwner::from_actor(actor) else {
        return forbidden();
    };
    match owner.list(&state.catalog).await {
        Ok(tokens) => Json(AccountTokens { tokens }).into_response(),
        Err(error) => unavailable(&error),
    }
}

async fn create_api(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    Extension(token_issuer): Extension<TokenIssuer>,
    Json(input): Json<NewToken>,
) -> Response {
    let Some(owner) = TokenOwner::from_actor(actor) else {
        return forbidden();
    };
    match owner.issue(&state.catalog, token_issuer, input).await {
        Ok(IssueOutcome::Issued { id, token }) => (
            StatusCode::CREATED,
            Json(CreatedAccountToken {
                id: id.to_string(),
                token,
            }),
        )
            .into_response(),
        Ok(IssueOutcome::InvalidLabel) => participant_error(
            StatusCode::BAD_REQUEST,
            "Enter a token name of 1 to 80 characters",
        ),
        Ok(IssueOutcome::LimitReached) => participant_error(
            StatusCode::CONFLICT,
            "Revoke an existing API token before creating another",
        ),
        Err(error) => unavailable(&error),
    }
}

async fn revoke_api(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<Uuid>,
) -> Response {
    let Some(owner) = TokenOwner::from_actor(actor) else {
        return forbidden();
    };
    match owner.revoke(&state.catalog, id).await {
        Ok(()) => Json(RevokeAccountTokenResponse { revoked: true }).into_response(),
        Err(error) => unavailable(&error),
    }
}

fn parse_scope(name: &str) -> AccountTokenScope {
    if name == AccountTokenScope::Control.as_str() {
        AccountTokenScope::Control
    } else {
        AccountTokenScope::Read
    }
}

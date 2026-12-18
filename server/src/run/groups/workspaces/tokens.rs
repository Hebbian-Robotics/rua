use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get};
use axum::{Extension, Json, Router};
pub(super) use hebbian_contracts::AccountTokenScope as TokenScope;
use hebbian_contracts::{
    AccountTokenMetadata, AccountTokens, CreateAccountTokenRequest as NewToken,
    CreatedAccountToken, RevokeAccountTokenResponse,
};
use hebbian_rua_server::workspace_catalog::{
    AccountTokenStore, IssuedAccountToken, NewAccountToken, TokenInsertion, TokenOwner,
};
use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{
    Actor, WorkspaceDatabase, Workspaces, participant_error, run_database_operation,
    workspace_unavailable,
};

const INSTANCE_PREFIX: &str = "rua_account_";
const CLOUD_PREFIX: &str = "rua_cloud_account_";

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
}

pub(super) fn is_api_token(token: &str) -> bool {
    token.starts_with(INSTANCE_PREFIX) || token.starts_with(CLOUD_PREFIX)
}
const LIFETIME_SECONDS: i64 = 90 * 24 * 60 * 60;
const ACTIVE_LIMIT: i64 = 20;

impl TokenIssuer {
    pub(super) fn digest(self, token: &str) -> Option<[u8; 32]> {
        let secret = token.strip_prefix(self.prefix())?;
        (secret.len() == 64 && secret.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then(|| Sha256::digest(token.as_bytes()).into())
    }
}

pub(super) async fn identify(
    store: &dyn AccountTokenStore,
    digest: [u8; 32],
) -> anyhow::Result<Option<Actor>> {
    Ok(store
        .identify(digest)
        .await?
        .map(|(owner, scope)| Actor::ApiToken {
            issuer: owner.issuer,
            subject: owner.subject,
            scope,
        }))
}

fn forbidden() -> Response {
    participant_error(StatusCode::FORBIDDEN, "Sign in to manage your API tokens")
}

fn owner(actor: Actor) -> Option<TokenOwner> {
    match actor {
        Actor::Account {
            issuer, subject, ..
        } => Some(TokenOwner { issuer, subject }),
        Actor::Local | Actor::ApiToken { .. } | Actor::ConnectedApp { .. } => None,
    }
}

enum IssueOutcome {
    Issued { id: Uuid, token: String },
    InvalidLabel,
    LimitReached,
}

// INVARIANT: Every token store receives the same checked label, lifetime and
// limit, and only the token's digest.
async fn issue(
    store: &dyn AccountTokenStore,
    owner: TokenOwner,
    token_issuer: TokenIssuer,
    input: &NewToken,
) -> anyhow::Result<IssueOutcome> {
    let label = input.label.trim();
    if !(1..=80).contains(&label.chars().count()) {
        return Ok(IssueOutcome::InvalidLabel);
    }
    let token = format!(
        "{}{}{}",
        token_issuer.prefix(),
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple()
    );
    let id = Uuid::new_v4();
    let insertion = store
        .insert(NewAccountToken {
            id,
            owner,
            label: label.to_owned(),
            digest: Sha256::digest(token.as_bytes()).into(),
            scope: input.scope,
            lifetime_seconds: LIFETIME_SECONDS,
            active_limit: ACTIVE_LIMIT,
        })
        .await?;
    Ok(match insertion {
        TokenInsertion::Inserted => IssueOutcome::Issued { id, token },
        TokenInsertion::LimitReached => IssueOutcome::LimitReached,
    })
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
    let Some(owner) = owner(actor) else {
        return forbidden();
    };
    match state.tokens.list(owner).await {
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
    let Some(owner) = owner(actor) else {
        return forbidden();
    };
    match issue(state.tokens.as_ref(), owner, token_issuer, &input).await {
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
    let Some(owner) = owner(actor) else {
        return forbidden();
    };
    match state.tokens.delete(owner, id).await {
        Ok(()) => Json(RevokeAccountTokenResponse { revoked: true }).into_response(),
        Err(error) => unavailable(&error),
    }
}

fn scope_name(scope: TokenScope) -> &'static str {
    match scope {
        TokenScope::Read => "read",
        TokenScope::Control => "control",
    }
}

fn parse_scope(name: &str) -> TokenScope {
    if name == "control" {
        TokenScope::Control
    } else {
        TokenScope::Read
    }
}

// WHY: A self-hosted server keeps account tokens in its local workspace database.
pub(super) struct BuiltInAccountTokens(pub(super) WorkspaceDatabase);

#[async_trait]
impl AccountTokenStore for BuiltInAccountTokens {
    async fn identify(&self, digest: [u8; 32]) -> anyhow::Result<Option<(TokenOwner, TokenScope)>> {
        run_database_operation(self.0.clone(), move |database| {
            Ok(database
                .query_row(
                    "SELECT issuer, subject, scope FROM account_api_tokens
                     WHERE digest = ?1 AND expires_at > unixepoch()",
                    [digest.as_slice()],
                    |row| {
                        Ok((
                            TokenOwner {
                                issuer: row.get(0)?,
                                subject: row.get(1)?,
                            },
                            parse_scope(&row.get::<_, String>(2)?),
                        ))
                    },
                )
                .optional()?)
        })
        .await
    }

    async fn list(&self, owner: TokenOwner) -> anyhow::Result<Vec<AccountTokenMetadata>> {
        run_database_operation(self.0.clone(), move |database| {
            let mut query = database.prepare(
                "SELECT id, label, scope, expires_at FROM account_api_tokens
                 WHERE issuer = ?1 AND subject = ?2 AND expires_at > unixepoch()
                 ORDER BY expires_at, id",
            )?;
            let tokens = query
                .query_map(params![owner.issuer, owner.subject], |row| {
                    Ok(AccountTokenMetadata {
                        id: row.get(0)?,
                        label: row.get(1)?,
                        scope: parse_scope(&row.get::<_, String>(2)?),
                        expires_at: row.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(tokens)
        })
        .await
    }

    async fn insert(&self, token: NewAccountToken) -> anyhow::Result<TokenInsertion> {
        run_database_operation(self.0.clone(), move |database| {
            let inserted = database.execute(
                "INSERT INTO account_api_tokens (id, issuer, subject, label, digest, scope, expires_at)
                     SELECT ?1, ?2, ?3, ?4, ?5, ?6, unixepoch() + ?7
                     WHERE (SELECT count(*) FROM account_api_tokens
                            WHERE issuer = ?2 AND subject = ?3 AND expires_at > unixepoch()) < ?8",
                params![
                    token.id.to_string(),
                    token.owner.issuer,
                    token.owner.subject,
                    token.label,
                    token.digest.as_slice(),
                    scope_name(token.scope),
                    token.lifetime_seconds,
                    token.active_limit
                ],
            )?;
            Ok(if inserted == 0 {
                TokenInsertion::LimitReached
            } else {
                TokenInsertion::Inserted
            })
        })
        .await
    }

    async fn delete(&self, owner: TokenOwner, id: Uuid) -> anyhow::Result<()> {
        run_database_operation(self.0.clone(), move |database| {
            database.execute(
                "DELETE FROM account_api_tokens WHERE id = ?1 AND issuer = ?2 AND subject = ?3",
                params![id.to_string(), owner.issuer, owner.subject],
            )?;
            Ok(())
        })
        .await
    }

    async fn import(&self, tokens: Vec<IssuedAccountToken>) -> anyhow::Result<()> {
        run_database_operation(self.0.clone(), move |database| {
            for token in tokens {
                database.execute(
                    "INSERT OR IGNORE INTO account_api_tokens
                         (id, issuer, subject, label, digest, scope, expires_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        token.id.to_string(),
                        token.owner.issuer,
                        token.owner.subject,
                        token.label,
                        token.digest.as_slice(),
                        scope_name(token.scope),
                        token.expires_at
                    ],
                )?;
            }
            Ok(())
        })
        .await
    }
}

// INVARIANT: A server that moves to an external token store keeps every
// unexpired token it issued. Each moved token is deleted locally only after the
// store holds it, so a revocation in the new store is never undone.
pub(super) async fn move_local_tokens(
    local: WorkspaceDatabase,
    store: &dyn AccountTokenStore,
) -> anyhow::Result<usize> {
    let Some(path) = local.path.clone().filter(|path| path.exists()) else {
        return Ok(0);
    };
    let local_tokens = run_database_operation(local.clone(), |database| {
        let mut query = database.prepare(
            "SELECT id, issuer, subject, label, digest, scope, expires_at FROM account_api_tokens
             WHERE expires_at > unixepoch()",
        )?;
        let rows = query.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Vec<u8>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })?;
        let mut local_tokens = Vec::new();
        for row in rows {
            let (id, issuer, subject, label, digest, scope, expires_at) = row?;
            local_tokens.push(IssuedAccountToken {
                id: id.parse()?,
                owner: TokenOwner { issuer, subject },
                label,
                digest: digest
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("Stored token digest is not 32 bytes"))?,
                scope: parse_scope(&scope),
                expires_at,
            });
        }
        Ok(local_tokens)
    })
    .await?;
    if local_tokens.is_empty() {
        return Ok(0);
    }
    let moved: Vec<String> = local_tokens
        .iter()
        .map(|token| token.id.to_string())
        .collect();
    store.import(local_tokens).await?;
    let count = moved.len();
    run_database_operation(local, move |database| {
        for id in moved {
            database.execute("DELETE FROM account_api_tokens WHERE id = ?1", [id])?;
        }
        Ok(())
    })
    .await?;
    tracing::info!(count, path = %path.display(), "Moved account API tokens to the workspace store");
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_at(path: std::path::PathBuf) -> (WorkspaceDatabase, BuiltInAccountTokens) {
        let database = WorkspaceDatabase {
            path: Some(path),
            initialized: std::sync::Arc::default(),
        };
        (database.clone(), BuiltInAccountTokens(database))
    }

    #[tokio::test]
    async fn moving_to_another_store_keeps_tokens_working_and_revocations_final()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let (local, local_tokens) = store_at(directory.path().join("local.sqlite3"));
        let (_, hosted) = store_at(directory.path().join("hosted.sqlite3"));
        let owner = TokenOwner {
            issuer: "issuer".into(),
            subject: "person".into(),
        };
        let input = NewToken {
            label: "laptop".into(),
            scope: TokenScope::Control,
        };
        let IssueOutcome::Issued { id, token } =
            issue(&local_tokens, owner.clone(), TokenIssuer::Cloud, &input).await?
        else {
            anyhow::bail!("The token was not local_tokens");
        };
        let digest = TokenIssuer::Cloud.digest(&token).expect("A cloud token");

        assert_eq!(move_local_tokens(local.clone(), &hosted).await?, 1);
        assert_eq!(
            hosted.identify(digest).await?,
            Some((owner.clone(), TokenScope::Control))
        );
        assert_eq!(local_tokens.identify(digest).await?, None);

        hosted.delete(owner, id).await?;
        assert_eq!(move_local_tokens(local, &hosted).await?, 0);
        assert_eq!(
            hosted.identify(digest).await?,
            None,
            "A revoked token stays revoked"
        );
        Ok(())
    }
}

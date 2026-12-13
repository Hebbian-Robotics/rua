use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Semaphore;

use super::{Directory, api_routes, participant_error, update_member};

#[derive(Clone)]
pub(super) enum Actor {
    Local,
    Account {
        issuer: String,
        subject: String,
        operator: bool,
    },
}

impl Actor {
    pub(super) fn is_operator(&self) -> bool {
        matches!(self, Self::Local | Self::Account { operator: true, .. })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Configuration {
    api_url: String,
    issuer: String,
    audience: String,
    cli_client_id: String,
    scopes: Option<Vec<String>>,
    introspection_url: String,
    introspection_client_id: String,
    operator_subject: String,
}

#[derive(Clone)]
pub(in super::super) struct Provider {
    public_profile: serde_json::Value,
    issuer: String,
    audience: String,
    introspection_url: Url,
    introspection_client_id: String,
    introspection_secret: String,
    operator_subject: String,
    client: Client,
    introspection_slots: Arc<Semaphore>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audiences {
    One(String),
    Many(Vec<String>),
}

impl Audiences {
    fn includes(&self, required: &str) -> bool {
        match self {
            Self::One(value) => value == required,
            Self::Many(values) => values.iter().any(|value| value == required),
        }
    }
}

#[derive(Deserialize)]
struct TokenStatus {
    active: bool,
    iss: Option<String>,
    aud: Option<Audiences>,
    sub: Option<String>,
    exp: Option<u64>,
    token_type: Option<String>,
}

fn provider_url(value: &str) -> Result<Url> {
    let url = Url::parse(value)?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    ensure!(
        url.host().is_some()
            && (url.scheme() == "https" || (url.scheme() == "http" && loopback))
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "Identity URLs require HTTPS or loopback HTTP and must not contain credentials, a query, or a fragment"
    );
    Ok(url)
}

impl Provider {
    pub(in super::super) fn from_environment(address: SocketAddr) -> Result<Option<Self>> {
        let Some(path) = std::env::var_os("RUA_WORKSPACE_OIDC_CONFIG") else {
            return Ok(None);
        };
        ensure!(
            address.ip().to_canonical().is_loopback(),
            "Bind the shared workspace server to loopback behind an HTTPS reverse proxy"
        );
        let secret = std::env::var("RUA_WORKSPACE_INTROSPECTION_SECRET")
            .context("Set RUA_WORKSPACE_INTROSPECTION_SECRET")?;
        Self::load(Path::new(&path), secret).map(Some)
    }

    fn load(path: &Path, introspection_secret: String) -> Result<Self> {
        let config: Configuration = serde_json::from_slice(&std::fs::read(path)?)
            .context("Invalid RUA workspace OIDC configuration")?;
        let api_url = provider_url(&config.api_url)?;
        ensure!(
            api_url.path() == "/",
            "The shared API URL must be a bare origin"
        );
        provider_url(&config.issuer)?;
        let introspection_url = provider_url(&config.introspection_url)?;
        ensure!(
            [
                &config.audience,
                &config.operator_subject,
                &config.cli_client_id,
                &config.introspection_client_id,
                &introspection_secret,
            ]
            .into_iter()
            .all(|value| !value.trim().is_empty()),
            "Shared Workspaces requires an audience, an operator subject, and both client registrations"
        );
        let scopes = config
            .scopes
            .unwrap_or_else(|| vec!["openid".into(), "offline_access".into()]);
        ensure!(
            scopes.iter().any(|scope| scope == "openid")
                && scopes.iter().all(|scope| !scope.is_empty()
                    && scope
                        .bytes()
                        .all(|byte| matches!(byte, 0x21 | 0x23..=0x5b | 0x5d..=0x7e))),
            "OIDC scopes must include openid and use valid OAuth scope characters"
        );
        Ok(Self {
            public_profile: json!({
                "apiUrl": api_url.origin().ascii_serialization(),
                "oidcIssuer": config.issuer,
                "clientId": config.cli_client_id,
                "scopes": scopes,
            }),
            issuer: config.issuer,
            audience: config.audience,
            introspection_url,
            introspection_client_id: config.introspection_client_id,
            introspection_secret,
            operator_subject: config.operator_subject,
            introspection_slots: Arc::new(Semaphore::new(8)),
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(5))
                .build()?,
        })
    }

    async fn identify(&self, token: &str) -> Result<Option<Actor>> {
        let status: TokenStatus = self
            .client
            .post(self.introspection_url.clone())
            .basic_auth(
                &self.introspection_client_id,
                Some(&self.introspection_secret),
            )
            .form(&[("token", token), ("token_type_hint", "access_token")])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let current_time = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        if !status.active
            || status.iss.as_deref() != Some(&self.issuer)
            || !status.aud.is_some_and(|aud| aud.includes(&self.audience))
            || status.exp.is_none_or(|expiry| expiry <= current_time)
            || !status
                .token_type
                .is_some_and(|kind| kind.eq_ignore_ascii_case("bearer"))
        {
            return Ok(None);
        }
        Ok(status
            .sub
            .filter(|subject| !subject.is_empty())
            .map(|subject| Actor::Account {
                operator: subject == self.operator_subject,
                issuer: self.issuer.clone(),
                subject,
            }))
    }
}

pub(super) async fn profile(State(provider): State<Provider>) -> impl IntoResponse {
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(provider.public_profile),
    )
}

fn valid_bearer(token: &str) -> bool {
    let value = token.trim_end_matches('=');
    !value.is_empty()
        && token.len() <= 8192
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'+' | b'/')
        })
}

pub(super) async fn authenticate(
    State(provider): State<Provider>,
    mut request: Request,
    next: Next,
) -> Response {
    let mut authorization = request.headers().get_all(header::AUTHORIZATION).iter();
    let bearer = authorization
        .next()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, token)| scheme.eq_ignore_ascii_case("bearer") && valid_bearer(token))
        .map(|(_, token)| token);
    if let Some(token) = bearer.filter(|_| authorization.next().is_none()) {
        let Ok(permit) = provider.introspection_slots.try_acquire() else {
            return participant_error(
                StatusCode::TOO_MANY_REQUESTS,
                "Identity provider is busy. Try again.",
            );
        };
        let identity = provider.identify(token).await;
        drop(permit);
        match identity {
            Ok(Some(actor)) => {
                request.extensions_mut().insert(actor);
                return next.run(request).await;
            }
            Ok(None) => {}
            Err(error) => {
                // INVARIANT: Only log status and error categories, never credentials or the provider response body.
                if let Some(error) = error.downcast_ref::<reqwest::Error>() {
                    tracing::warn!(
                        status = error.status().map(|status| status.as_u16()),
                        timeout = error.is_timeout(),
                        connect = error.is_connect(),
                        decode = error.is_decode(),
                        "Workspace token introspection failed"
                    );
                } else {
                    tracing::warn!("Cannot check the workspace access token expiration");
                }
                return participant_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Identity provider is unavailable",
                );
            }
        }
    }
    let mut response = participant_error(
        StatusCode::UNAUTHORIZED,
        "Sign in to access shared Workspaces",
    );
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        header::HeaderValue::from_static("Bearer"),
    );
    response
}

pub(in super::super) fn routes(directory: Directory, provider: Provider) -> Router {
    api_routes()
        .route("/v1/workspaces/{workspace_id}/members", post(update_member))
        .with_state(super::state(directory))
        .layer(DefaultBodyLimit::max(4096))
        .route_layer(middleware::from_fn_with_state(
            provider.clone(),
            authenticate,
        ))
        .route("/rua-cloud.json", get(profile).with_state(provider))
        .layer(axum::middleware::from_fn(
            |request: Request, next: Next| async move {
                let mut response = next.run(request).await;
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    header::HeaderValue::from_static("no-store"),
                );
                response
            },
        ))
}

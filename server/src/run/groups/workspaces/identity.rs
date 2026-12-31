use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderName, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::{OnceCell, OwnedSemaphorePermit, Semaphore};

use crate::workspace_catalog::userinfo::{Audiences, UserInfoToken};
use crate::workspace_catalog::{
    IdentityVerifierConfiguration, SignInClient, WorkspaceIdentityFactory, WorkspaceIdentityKind,
    WorkspaceIdentityVerifier, WorkspaceLoginProfile,
};

use super::session_limits::ConcurrencyLimits;
use super::{Actor, Workspaces, mcp, participant_error, tokens, workspace_unavailable};

#[derive(Deserialize)]
struct Configuration {
    api_url: String,
    issuer: String,
    audience: String,
    cli_client_id: String,
    client_ip_header: Option<String>,
    scopes: Option<Vec<String>>,
    introspection_url: Option<String>,
    introspection_client_id: Option<String>,
    verifier: Option<String>,
    #[serde(default)]
    concurrency_limits: ConcurrencyLimits,
    #[serde(flatten)]
    verifier_options: serde_json::Map<String, serde_json::Value>,
    operator_subject: String,
    #[serde(default)]
    account_token_namespace: tokens::TokenIssuer,
}

#[derive(Clone)]
enum Verifier {
    Introspection {
        url: Url,
        client_id: String,
        secret: String,
    },
    JwtUserInfo(Url),
    Extension(Arc<dyn WorkspaceIdentityVerifier>),
}

impl Configuration {
    fn load_verifier(&self, factory: Option<WorkspaceIdentityFactory>) -> Result<Verifier> {
        let config = self;
        Ok(match config.verifier.as_deref() {
            None | Some("introspection") => {
                ensure!(
                    !config.verifier_options.contains_key("userinfo_url"),
                    "Set verifier to jwt_userinfo to use userinfo_url"
                );
                let url = provider_url(
                    config
                        .introspection_url
                        .as_deref()
                        .context("Set introspection_url")?,
                )?;
                let client_id = config
                    .introspection_client_id
                    .clone()
                    .context("Set introspection_client_id")?;
                let secret = std::env::var("RUA_WORKSPACE_INTROSPECTION_SECRET")
                    .context("Set RUA_WORKSPACE_INTROSPECTION_SECRET")?;
                ensure!(
                    !client_id.trim().is_empty() && !secret.trim().is_empty(),
                    "Configure the introspection client and secret"
                );
                Verifier::Introspection {
                    url,
                    client_id,
                    secret,
                }
            }
            Some("jwt_userinfo") => {
                ensure!(
                    config.introspection_url.is_none() && config.introspection_client_id.is_none(),
                    "Configure either token introspection or JWT UserInfo"
                );
                let url = config
                    .verifier_options
                    .get("userinfo_url")
                    .and_then(serde_json::Value::as_str)
                    .context("Set userinfo_url")?;
                Verifier::JwtUserInfo(provider_url(url)?)
            }
            Some(name) => {
                ensure!(
                    config.introspection_url.is_none() && config.introspection_client_id.is_none(),
                    "An identity extension owns its verification endpoint"
                );
                Verifier::Extension(factory
                    .context("The configured identity verifier requires a server extension")?(
                    &IdentityVerifierConfiguration {
                        name,
                        issuer: &config.issuer,
                        audience: &config.audience,
                        cli_client_id: &config.cli_client_id,
                        options: &config.verifier_options,
                    },
                )?)
            }
        })
    }
}

type CredentialDigest = (IpAddr, [u8; 32]);

#[derive(Clone)]
pub(in super::super) struct Provider {
    recent: moka::future::Cache<CredentialDigest, Arc<OnceCell<Actor>>>,
    public_profile: serde_json::Value,
    api_origin: String,
    issuer: String,
    audience: String,
    verifier: Verifier,
    token_issuer: tokens::TokenIssuer,
    operator_subject: String,
    client: Client,
    introspection: Arc<Semaphore>,
    rejected: moka::future::Cache<CredentialDigest, ()>,
    failures: moka::future::Cache<IpAddr, Arc<AtomicUsize>>,
    public_requests: Arc<Admission>,
    cli_client_id: String,
    client_ip_header: Option<HeaderName>,
    concurrency_limits: ConcurrencyLimits,
}

#[derive(Deserialize)]
struct TokenStatus {
    active: bool,
    iss: Option<String>,
    aud: Option<Audiences>,
    sub: Option<String>,
    exp: Option<u64>,
    token_type: Option<String>,
    client_id: Option<String>,
}

const PEER_WINDOW: Duration = Duration::from_secs(5);
const MAX_PEERS: usize = 4096;
const MAX_AUTH_FAILURES: usize = 32;

struct PeerBudget {
    window_start: Instant,
    requests: usize,
    slots: Arc<Semaphore>,
}

struct Admission {
    slots: Arc<Semaphore>,
    peers: Mutex<PeerBudgets>,
}

impl Admission {
    fn new(total: usize, parallel: usize, per_window: usize) -> Arc<Self> {
        Arc::new(Self {
            slots: Arc::new(Semaphore::new(total)),
            peers: Mutex::new(PeerBudgets {
                parallel,
                per_window,
                entries: HashMap::new(),
                next_cleanup: Instant::now() + PEER_WINDOW,
            }),
        })
    }

    fn reserve(&self, peer: IpAddr) -> Option<[OwnedSemaphorePermit; 2]> {
        let global = self.slots.clone().try_acquire_owned().ok()?;
        let local = self.peers.lock().ok()?.reserve(peer, Instant::now())?;
        Some([global, local])
    }
}

struct PeerBudgets {
    parallel: usize,
    per_window: usize,
    entries: HashMap<IpAddr, PeerBudget>,
    next_cleanup: Instant,
}

impl PeerBudgets {
    fn reserve(&mut self, peer: IpAddr, now: Instant) -> Option<OwnedSemaphorePermit> {
        if now >= self.next_cleanup {
            self.entries.retain(|_, budget| {
                now.duration_since(budget.window_start) < PEER_WINDOW
                    || budget.slots.available_permits() != self.parallel
            });
            self.next_cleanup = now + PEER_WINDOW;
        }
        if self.entries.len() >= MAX_PEERS && !self.entries.contains_key(&peer) {
            return None;
        }
        let budget = self.entries.entry(peer).or_insert_with(|| PeerBudget {
            window_start: now,
            requests: 0,
            slots: Arc::new(Semaphore::new(self.parallel)),
        });
        if now.duration_since(budget.window_start) >= PEER_WINDOW {
            budget.window_start = now;
            budget.requests = 0;
        }
        if budget.requests >= self.per_window {
            return None;
        }
        let permit = Arc::clone(&budget.slots).try_acquire_owned().ok()?;
        budget.requests += 1;
        Some(permit)
    }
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
    pub(super) fn from_environment(
        address: SocketAddr,
        factory: Option<WorkspaceIdentityFactory>,
    ) -> Result<Option<Self>> {
        let Some(path) = std::env::var_os("RUA_WORKSPACE_OIDC_CONFIG") else {
            return Ok(None);
        };
        ensure!(
            address.ip().to_canonical().is_loopback(),
            "Bind the shared workspace server to loopback behind an HTTPS reverse proxy"
        );
        Self::load(Path::new(&path), factory).map(Some)
    }

    fn load(path: &Path, factory: Option<WorkspaceIdentityFactory>) -> Result<Self> {
        let config: Configuration = serde_json::from_slice(&std::fs::read(path)?)
            .context("Invalid RUA workspace OIDC configuration")?;
        let api_url = provider_url(&config.api_url)?;
        ensure!(
            api_url.path() == "/",
            "The shared API URL must be a bare origin"
        );
        let client_ip_header = config
            .client_ip_header
            .as_deref()
            .map(str::parse::<HeaderName>)
            .transpose()
            .context("Invalid proxy client IP header name")?;
        ensure!(
            api_url.scheme() != "https" || client_ip_header.is_some(),
            "Set client_ip_header to the single client IP field overwritten by your HTTPS proxy"
        );
        provider_url(&config.issuer)?;
        let verifier = config.load_verifier(factory)?;
        ensure!(
            [
                &config.audience,
                &config.operator_subject,
                &config.cli_client_id
            ]
            .into_iter()
            .all(|value| !value.trim().is_empty()),
            "Shared Workspaces requires an audience, an operator subject, and a CLI client"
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
        let login_profile = match &verifier {
            Verifier::Introspection { .. } | Verifier::JwtUserInfo(_) => {
                WorkspaceLoginProfile::OpenIdConnect
            }
            Verifier::Extension(verifier) => verifier.login_profile(),
        };
        let public_profile = match login_profile {
            WorkspaceLoginProfile::OpenIdConnect => json!({
                "apiUrl": api_url.origin().ascii_serialization(),
                "oidcIssuer": config.issuer,
                "clientId": config.cli_client_id,
                "scopes": scopes,
            }),
            WorkspaceLoginProfile::OAuthAuthorizationOrigin(origin) => json!({
                "apiUrl": api_url.origin().ascii_serialization(),
                "authUrl": provider_url(origin.as_str())?.origin().ascii_serialization(),
                "clientId": config.cli_client_id,
            }),
        };
        Ok(Self {
            public_profile,
            api_origin: api_url.origin().ascii_serialization(),
            recent: moka::future::Cache::builder()
                .max_capacity(4096)
                .time_to_live(Duration::from_secs(1))
                .build(),
            issuer: config.issuer,
            audience: config.audience,
            verifier,
            token_issuer: config.account_token_namespace,
            operator_subject: config.operator_subject,
            introspection: Arc::new(Semaphore::new(8)),
            rejected: moka::future::Cache::builder()
                .max_capacity(8192)
                .time_to_live(PEER_WINDOW)
                .build(),
            failures: moka::future::Cache::builder()
                .max_capacity(MAX_PEERS as u64)
                .time_to_live(PEER_WINDOW)
                .build(),
            public_requests: Admission::new(128, 16, 512),
            cli_client_id: config.cli_client_id,
            client_ip_header,
            concurrency_limits: config.concurrency_limits,
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(5))
                .build()?,
        })
    }

    fn client_ip(&self, socket_peer: SocketAddr, headers: &HeaderMap) -> Option<IpAddr> {
        match &self.client_ip_header {
            None => Some(socket_peer.ip().to_canonical()),
            Some(name) if socket_peer.ip().to_canonical().is_loopback() => {
                let mut values = headers.get_all(name).iter();
                let ip = values.next()?.to_str().ok()?.parse::<IpAddr>().ok()?;
                values.next().is_none().then(|| ip.to_canonical())
            }
            Some(_) => None,
        }
    }

    pub(super) fn kind(&self) -> WorkspaceIdentityKind {
        match self.verifier {
            Verifier::Introspection { .. } | Verifier::JwtUserInfo(_) => {
                WorkspaceIdentityKind::Oidc
            }
            Verifier::Extension(_) => WorkspaceIdentityKind::Extension,
        }
    }

    async fn identify(&self, token: &str, client_id: &str) -> Result<Option<Actor>> {
        let (url, verifier_client, secret) = match &self.verifier {
            Verifier::Introspection {
                url,
                client_id,
                secret,
            } => (url, client_id, secret),
            Verifier::JwtUserInfo(url) => {
                let Some(candidate) = UserInfoToken::<serde::de::IgnoredAny>::parse(
                    token,
                    &self.issuer,
                    &self.audience,
                ) else {
                    return Ok(None);
                };
                return Ok(candidate
                    .verify(self.client.get(url.clone()), "sub")
                    .await?
                    .filter(|claims| claims.client_id.as_deref() == Some(client_id))
                    .map(|claims| self.account_actor(claims.subject, claims.expires_at)));
            }
            Verifier::Extension(verifier) => {
                let credential_identity = verifier
                    .verify(
                        &self.client,
                        token,
                        client_id,
                        client_id == self.cli_client_id,
                    )
                    .await?;
                let Some(identity) = credential_identity else {
                    return Ok(None);
                };
                let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
                return Ok(
                    (identity.expires_at > now && !identity.subject.trim().is_empty()).then(|| {
                        match identity.client {
                            SignInClient::FirstParty => {
                                self.account_actor(identity.subject, identity.expires_at)
                            }
                            SignInClient::ConnectedApp(app) => Actor::ConnectedApp {
                                issuer: self.issuer.clone(),
                                subject: identity.subject,
                                app,
                                expires_at: identity.expires_at,
                            },
                        }
                    }),
                );
            }
        };
        let status: TokenStatus = self
            .client
            .post(url.clone())
            .basic_auth(verifier_client, Some(secret))
            .form(&[("token", token), ("token_type_hint", "access_token")])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let current_time = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let Some(expires_at) = status.exp else {
            return Ok(None);
        };
        if !status.active
            || status.iss.as_deref() != Some(&self.issuer)
            || status.client_id.as_deref() != Some(client_id)
            || !status.aud.is_some_and(|aud| aud.includes(&self.audience))
            || expires_at <= current_time
            || !status
                .token_type
                .is_some_and(|kind| kind.eq_ignore_ascii_case("bearer"))
        {
            return Ok(None);
        }
        Ok(status
            .sub
            .filter(|subject| !subject.is_empty())
            .map(|subject| self.account_actor(subject, expires_at)))
    }

    pub(super) fn accepts_connected_apps(&self) -> bool {
        match &self.verifier {
            Verifier::Introspection { .. } | Verifier::JwtUserInfo(_) => false,
            Verifier::Extension(verifier) => verifier.accepts_connected_apps(),
        }
    }

    pub(super) const fn token_issuer(&self) -> tokens::TokenIssuer {
        self.token_issuer
    }

    pub(super) const fn concurrency_limits(&self) -> ConcurrencyLimits {
        self.concurrency_limits
    }

    fn account_actor(&self, subject: String, expires_at: u64) -> Actor {
        Actor::Account {
            operator: subject == self.operator_subject,
            expires_at,
            issuer: self.issuer.clone(),
            subject,
        }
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

pub(super) enum ApiCredentials {
    SignIn,
    SignInOrApiToken(Workspaces),
}

pub(super) fn request_bearer(headers: &HeaderMap) -> Option<&str> {
    let mut authorization = headers.get_all(header::AUTHORIZATION).iter();
    let token = authorization
        .next()?
        .to_str()
        .ok()?
        .split_once(' ')
        .filter(|(scheme, token)| scheme.eq_ignore_ascii_case("bearer") && valid_bearer(token))
        .map(|(_, token)| token)?;
    authorization.next().is_none().then_some(token)
}

impl Provider {
    pub(super) async fn identify_api_credential(
        &self,
        peer: SocketAddr,
        headers: &HeaderMap,
        token: &str,
        workspaces: Option<&Workspaces>,
    ) -> std::result::Result<Option<Actor>, Response> {
        let ip = self.client_ip(peer, headers).ok_or_else(invalid_peer)?;
        if workspaces.is_none() && tokens::is_api_token(token) {
            return Ok(None);
        }
        let key = (ip, Sha256::digest(token.as_bytes()).into());
        // WHY: A viewer fetches model assets, state and history together. Charge
        // the peer for one identity lookup per burst. Never cache catalog grants.
        let recent = self
            .recent
            .get_with(key, async { Arc::new(OnceCell::new()) })
            .await;
        let mut checked_here = false;
        let actor = recent
            .get_or_try_init(|| async {
                // WHY: Repeated stale credentials must not exhaust a shared gateway’s budget.
                if self.rejected.contains_key(&key) {
                    return Err(unauthorized());
                }
                let _verification = self
                    .introspection
                    .acquire()
                    .await
                    .map_err(|_| workspace_unavailable())?;
                if self
                    .failures
                    .get(&ip)
                    .await
                    .is_some_and(|count| count.load(Ordering::Relaxed) >= MAX_AUTH_FAILURES)
                {
                    return Err(too_many_requests());
                }
                let Some(verified) = self.verify_api_credential(token, workspaces).await? else {
                    self.rejected.insert(key, ()).await;
                    self.failures
                        .get_with(ip, async { Arc::new(AtomicUsize::new(0)) })
                        .await
                        .fetch_add(1, Ordering::Relaxed);
                    return Err(unauthorized());
                };
                checked_here = true;
                Ok::<_, Response>(verified)
            })
            .await?;
        match actor {
            Actor::Account { expires_at, .. } | Actor::ConnectedApp { expires_at, .. } => {
                let unexpired = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .is_ok_and(|now| now.as_secs() < *expires_at);
                Ok(unexpired.then(|| actor.clone()))
            }
            // INVARIANT: Recheck token revocation on every cache hit.
            Actor::ApiToken { .. } if checked_here => Ok(Some(actor.clone())),
            Actor::ApiToken { .. } => self.verify_api_credential(token, workspaces).await,
            Actor::Local => Ok(None),
        }
    }

    pub(super) async fn revalidate_api_credential(
        &self,
        token: &str,
        workspaces: &Workspaces,
    ) -> std::result::Result<Option<Actor>, Response> {
        // INVARIANT: A live session already holds a bounded admission slot. Incoming
        // requests cannot consume that slot or queue the session behind new traffic.
        self.verify_api_credential(token, Some(workspaces)).await
    }

    async fn verify_api_credential(
        &self,
        token: &str,
        workspaces: Option<&Workspaces>,
    ) -> std::result::Result<Option<Actor>, Response> {
        if !tokens::is_api_token(token) {
            return self
                .identify(token, &self.cli_client_id)
                .await
                .map_err(|_| {
                    participant_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Identity provider is unavailable",
                    )
                });
        }
        let Some((workspaces, digest)) = workspaces.zip(self.token_issuer.digest(token)) else {
            return Ok(None);
        };
        tokens::identify(workspaces.tokens.as_ref(), digest)
            .await
            .map_err(|error| {
                tracing::error!(%error, "Could not identify account API token");
                workspace_unavailable()
            })
    }
}

pub(super) async fn authenticate(
    State((provider, credentials)): State<(Provider, Arc<ApiCredentials>)>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut request: Request,
    next: Next,
) -> Response {
    if let Some(token) = request_bearer(request.headers()) {
        let workspaces = match credentials.as_ref() {
            ApiCredentials::SignIn => None,
            ApiCredentials::SignInOrApiToken(workspaces) => Some(workspaces),
        };
        let authentication = provider
            .identify_api_credential(peer, request.headers(), token, workspaces)
            .await;
        match authentication {
            Ok(Some(actor)) => {
                request.extensions_mut().insert(actor);
                return next.run(request).await;
            }
            Ok(None) => {}
            Err(refusal) => return refusal,
        }
    }
    unauthorized()
}

pub(super) async fn limit_public_requests(
    State(provider): State<Provider>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    let Some(ip) = provider.client_ip(peer, request.headers()) else {
        return invalid_peer();
    };
    let Some(_request) = provider.public_requests.reserve(ip) else {
        return too_many_requests();
    };
    next.run(request).await
}

fn too_many_requests() -> Response {
    participant_error(
        StatusCode::TOO_MANY_REQUESTS,
        "Too many requests from this client. Try again.",
    )
}

fn invalid_peer() -> Response {
    participant_error(
        StatusCode::BAD_REQUEST,
        "Missing or invalid client IP from the configured proxy",
    )
}

fn unauthorized() -> Response {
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

const MCP_RESOURCE_METADATA_PATH: &str = "/.well-known/oauth-protected-resource/mcp";

// INVARIANT: An identity provider compares `resource` exactly with the address
// it allows apps to connect to.
async fn mcp_resource_metadata(State(provider): State<Provider>) -> Json<serde_json::Value> {
    Json(json!({
        "resource": format!("{}{}", provider.api_origin, mcp::PATH),
        "authorization_servers": [provider.issuer],
        "bearer_methods_supported": ["header"],
        "resource_name": "Hebbian RUA",
    }))
}

// WHY: An MCP app finds where to sign in from this challenge.
async fn advertise_mcp_sign_in(
    State(provider): State<Provider>,
    request: Request,
    next: Next,
) -> Response {
    let mut response = next.run(request).await;
    if response.status() == StatusCode::UNAUTHORIZED
        && let Ok(challenge) = header::HeaderValue::from_str(&format!(
            "Bearer resource_metadata=\"{}{MCP_RESOURCE_METADATA_PATH}\"",
            provider.api_origin
        ))
    {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, challenge);
    }
    response
}

pub(super) fn with_sign_in_discovery<S: Clone + Send + Sync + 'static>(
    endpoint: Router<S>,
    provider: &Provider,
) -> Router<S> {
    endpoint
        .route_layer(middleware::from_fn_with_state(
            provider.clone(),
            advertise_mcp_sign_in,
        ))
        .merge(
            Router::new()
                .route(
                    MCP_RESOURCE_METADATA_PATH,
                    get(mcp_resource_metadata).with_state(provider.clone()),
                )
                .route_layer(middleware::from_fn_with_state(
                    provider.clone(),
                    limit_public_requests,
                )),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestVerifier(std::sync::atomic::AtomicUsize);

    #[async_trait::async_trait]
    impl WorkspaceIdentityVerifier for TestVerifier {
        fn login_profile(&self) -> WorkspaceLoginProfile {
            WorkspaceLoginProfile::OpenIdConnect
        }

        async fn verify(
            &self,
            _client: &Client,
            token: &str,
            client_id: &str,
            _allow_account_session: bool,
        ) -> Result<Option<crate::workspace_catalog::VerifiedWorkspaceIdentity>> {
            tokio::task::yield_now().await;
            ensure!(client_id == "native-cli");
            let attempt = self.0.fetch_add(1, Ordering::Relaxed);
            let (subject, expires_at) = match token {
                credential if credential.starts_with("participant-") => (credential, u64::MAX),
                "revocable" if attempt == 0 => ("operator", u64::MAX),
                "connected-app" => ("operator", u64::MAX),
                "empty-subject" => (" ", u64::MAX),
                "expired" => ("operator", 0),
                "unavailable" => anyhow::bail!("Provider is unavailable"),
                _ => return Ok(None),
            };
            Ok(Some(crate::workspace_catalog::VerifiedWorkspaceIdentity {
                subject: subject.into(),
                expires_at,
                client: if token == "connected-app" {
                    SignInClient::ConnectedApp(crate::workspace_catalog::ConnectedApp {
                        client_id: "connected-app".into(),
                        name: "Claude".into(),
                    })
                } else {
                    SignInClient::FirstParty
                },
            }))
        }
    }

    fn test_verifier_factory(
        configuration: &IdentityVerifierConfiguration<'_>,
    ) -> Result<Arc<dyn WorkspaceIdentityVerifier>> {
        ensure!(configuration.name == "test-provider");
        ensure!(configuration.audience == "workspace");
        ensure!(configuration.issuer == "https://id.example");
        ensure!(configuration.options["project"] == "fixture");
        Ok(Arc::new(TestVerifier(0.into())))
    }

    fn test_provider() -> Result<Provider> {
        let directory = tempfile::tempdir()?;
        let configuration = directory.path().join("provider.json");
        std::fs::write(
            &configuration,
            json!({
                "api_url": "http://127.0.0.1:8000",
                "issuer": "https://id.example",
                "operator_subject": "operator",
                "audience": "workspace",
                "cli_client_id": "native-cli",
                "verifier": "test-provider",
                "project": "fixture",
            })
            .to_string(),
        )?;
        Provider::load(&configuration, Some(test_verifier_factory))
    }

    #[tokio::test]
    async fn jwt_userinfo_requires_the_issuer_to_confirm_the_exact_access_token() -> Result<()> {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let issuer = format!("http://{}", listener.local_addr()?);
        let directory = tempfile::tempdir()?;
        let configuration = directory.path().join("provider.json");
        let mut config = json!({
            "api_url": "http://127.0.0.1:8000",
            "issuer": issuer,
            "operator_subject": "operator",
            "audience": "workspace",
            "cli_client_id": "native-cli",
            "verifier": "jwt_userinfo",
            "userinfo_url": format!("{issuer}/userinfo"),
        });
        std::fs::write(&configuration, config.to_string())?;
        let provider = Provider::load(&configuration, None)?;
        assert!(!provider.accepts_connected_apps());
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let claims = json!({
            "iss": issuer, "aud": ["another", "workspace"], "sub": "operator",
            "client_id": "native-cli", "exp": now + 60, "other": true,
        });
        let token = |claims: &serde_json::Value, signature: &str| {
            let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
            format!("header.{payload}.{signature}")
        };
        let other_tokens = [
            ("client_id", json!("connected-app")),
            ("client_id", json!(null)),
            ("iss", json!("https://another.example")),
            ("aud", json!("another")),
            ("sub", json!("different")),
            ("exp", json!(now)),
            ("nbf", json!(now + 60)),
        ]
        .map(|(field, value)| {
            let mut changed = claims.clone();
            changed[field] = value;
            (field, token(&changed, "valid"))
        });
        let valid = token(&claims, "valid");
        let mut status_by_token = HashMap::from([
            (valid.clone(), StatusCode::OK),
            (token(&claims, "offline"), StatusCode::SERVICE_UNAVAILABLE),
            (token(&claims, "redirect"), StatusCode::FOUND),
        ]);
        for (_, credential) in &other_tokens {
            status_by_token.insert(credential.clone(), StatusCode::OK);
        }
        let router = Router::new().route(
            "/userinfo",
            get(move |headers: HeaderMap| async move {
                let status = request_bearer(&headers)
                    .and_then(|bearer| status_by_token.get(bearer).copied())
                    .unwrap_or(StatusCode::UNAUTHORIZED);
                (status, Json(json!({"sub":"operator"})))
            }),
        );
        let fixture = tokio::spawn(async move { axum::serve(listener, router).await });
        let identify =
            async |credential: String| provider.identify(&credential, "native-cli").await;
        assert!(matches!(
            identify(valid).await?,
            Some(Actor::Account { operator: true, .. })
        ));
        for (field, credential) in other_tokens {
            assert!(identify(credential).await?.is_none(), "{field}");
        }
        assert!(identify(token(&claims, "forged")).await?.is_none());
        assert!(identify(token(&claims, "offline")).await.is_err());
        assert!(identify(token(&claims, "redirect")).await.is_err());
        config["introspection_url"] = json!(format!("{issuer}/introspect"));
        std::fs::write(&configuration, config.to_string())?;
        assert!(Provider::load(&configuration, None).is_err());
        fixture.abort();
        Ok(())
    }

    #[tokio::test]
    async fn an_mcp_app_can_find_where_to_sign_in() -> Result<()> {
        use tower::ServiceExt as _;

        let provider = test_provider()?;
        let endpoint = Router::new().route(mcp::PATH, get(|| async { unauthorized() }));
        let routes = with_sign_in_discovery(endpoint, &provider);
        let send = async |path: &str| -> Result<Response> {
            let mut request = Request::get(path).body(axum::body::Body::empty())?;
            let address: SocketAddr = "192.0.2.8:40000".parse()?;
            request.extensions_mut().insert(ConnectInfo(address));
            let Ok(response) = routes.clone().oneshot(request).await;
            Ok(response)
        };

        let refused = send("/mcp").await?;
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            refused.headers()[header::WWW_AUTHENTICATE],
            "Bearer resource_metadata=\"http://127.0.0.1:8000/.well-known/oauth-protected-resource/mcp\""
        );
        let metadata = send("/.well-known/oauth-protected-resource/mcp").await?;
        let metadata = axum::body::to_bytes(metadata.into_body(), 4096).await?;
        let metadata: serde_json::Value = serde_json::from_slice(&metadata)?;
        assert_eq!(metadata["resource"], "http://127.0.0.1:8000/mcp");
        assert_eq!(
            metadata["authorization_servers"],
            json!(["https://id.example"])
        );
        Ok(())
    }

    #[tokio::test]
    async fn one_client_or_many_can_submit_concurrent_robot_requests_behind_one_gateway()
    -> Result<()> {
        use tower::ServiceExt as _;
        let routes = Router::new()
            .route(
                "/robots/{robot}/jobs",
                axum::routing::post(tokio::task::yield_now),
            )
            .route_layer(middleware::from_fn_with_state(
                (test_provider()?, Arc::new(ApiCredentials::SignIn)),
                authenticate,
            ));
        for round in 0..60 {
            let requests = (0..20).map(|robot| {
                let participant = if round < 30 { 0 } else { robot };
                let request = Request::post(format!("/robots/{robot}/jobs"))
                    .header(
                        header::AUTHORIZATION,
                        format!("Bearer participant-{participant}"),
                    )
                    .extension(ConnectInfo(SocketAddr::from((
                        [192, 0, 2, 1],
                        1000 + participant,
                    ))))
                    .body(axum::body::Body::empty())
                    .unwrap();
                routes.clone().oneshot(request)
            });
            for response in futures_util::future::join_all(requests).await {
                assert_eq!(response?.status(), StatusCode::OK);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn requests_without_a_credential_are_limited_for_each_peer() -> Result<()> {
        use tower::ServiceExt as _;

        let routes =
            Router::new()
                .route("/", get(|| async {}))
                .route_layer(middleware::from_fn_with_state(
                    test_provider()?,
                    limit_public_requests,
                ));
        let send = async |peer: &str| -> Result<StatusCode> {
            let mut request = Request::new(axum::body::Body::empty());
            let address: SocketAddr = peer.parse()?;
            request.extensions_mut().insert(ConnectInfo(address));
            Ok(routes.clone().oneshot(request).await?.status())
        };
        let mut refused = false;
        for _ in 0..1000 {
            refused |= send("192.0.2.1:1").await? == StatusCode::TOO_MANY_REQUESTS;
        }
        assert!(refused);
        assert_eq!(send("192.0.2.2:1").await?, StatusCode::OK);
        Ok(())
    }

    #[tokio::test]
    async fn external_oidc_verification_rechecks_revocation_and_validates_gateway_identity()
    -> Result<()> {
        let provider = test_provider()?;
        assert_eq!(provider.public_profile["oidcIssuer"], "https://id.example");
        assert!(provider.public_profile.get("authUrl").is_none());
        assert!(matches!(
            provider.verify_api_credential("revocable", None).await,
            Ok(Some(Actor::Account { operator: true, .. }))
        ));
        // INVARIANT: The operator's own app still gets no operator access.
        let app = provider.verify_api_credential("connected-app", None).await;
        assert!(
            matches!(&app, Ok(Some(actor @ Actor::ConnectedApp { subject, .. }))
            if subject == "operator" && !actor.is_operator())
        );
        for token in ["revocable", "empty-subject", "expired"] {
            assert!(matches!(
                provider.verify_api_credential(token, None).await,
                Ok(None)
            ));
        }
        assert!(
            matches!(provider.verify_api_credential("unavailable", None).await,
            Err(response) if response.status() == StatusCode::SERVICE_UNAVAILABLE)
        );
        Ok(())
    }

    #[test]
    fn one_peer_cannot_take_another_peers_public_request_budget() -> Result<()> {
        const PUBLIC_TEST_BUDGET: usize = 32;
        let now = Instant::now();
        let first = "192.0.2.1".parse()?;
        let second = "192.0.2.2".parse()?;
        let mut limits = PeerBudgets {
            parallel: 2,
            per_window: PUBLIC_TEST_BUDGET,
            entries: HashMap::new(),
            next_cleanup: now + PEER_WINDOW,
        };
        let first_request = limits.reserve(first, now).context("first request")?;
        let second_request = limits.reserve(first, now).context("second request")?;
        assert!(limits.reserve(first, now).is_none());
        assert!(limits.reserve(second, now).is_some());
        drop((first_request, second_request));

        for _ in 2..PUBLIC_TEST_BUDGET {
            assert!(limits.reserve(first, now).is_some());
        }
        assert!(limits.reserve(first, now).is_none());
        assert!(limits.reserve(second, now).is_some());
        assert!(limits.reserve(first, now + PEER_WINDOW).is_some());
        Ok(())
    }
}

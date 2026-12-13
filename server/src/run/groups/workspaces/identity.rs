mod browser;
mod supabase;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Request, State};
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

use super::{
    Directory, Workspaces, api_routes, inventory_routes, participant_error, run_database_operation,
    tokens, workspace_unavailable,
};

#[derive(Clone, Deserialize)]
pub(super) struct ArmGrant {
    pub workspace_id: String,
    pub arm_id: String,
}

#[derive(Clone)]
pub(super) enum Actor {
    Local,
    ApiToken {
        issuer: String,
        subject: String,
        scope: tokens::TokenScope,
        arm: Option<ArmGrant>,
    },
    Account {
        issuer: String,
        subject: String,
        operator: bool,
        expires_at: u64,
    },
}

impl Actor {
    pub(super) fn is_operator(&self) -> bool {
        matches!(self, Self::Local | Self::Account { operator: true, .. })
    }
    pub(super) fn can_control(&self) -> bool {
        match self {
            Self::Local | Self::Account { .. } => true,
            Self::ApiToken { scope, .. } => *scope == tokens::TokenScope::Control,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Configuration {
    api_url: String,
    issuer: String,
    audience: String,
    cli_client_id: String,
    client_ip_header: Option<String>,
    scopes: Option<Vec<String>>,
    introspection_url: Option<String>,
    introspection_client_id: Option<String>,
    #[serde(default)]
    verifier: VerifierKind,
    supabase_publishable_key: Option<String>,
    operator_subject: String,
    browser_client_id: Option<String>,
    browser_url: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum VerifierKind {
    #[default]
    Introspection,
    Supabase,
}

#[derive(Clone)]
enum Verifier {
    Introspection {
        url: Url,
        client_id: String,
        secret: String,
    },
    Supabase(supabase::Supabase),
}

impl Configuration {
    fn load_verifier(&self) -> Result<Verifier> {
        let config = self;
        Ok(match config.verifier {
            VerifierKind::Introspection => {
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
            VerifierKind::Supabase => {
                ensure!(
                    config.introspection_url.is_none() && config.introspection_client_id.is_none(),
                    "Supabase verification uses the OAuth UserInfo endpoint"
                );
                uuid::Uuid::parse_str(&config.cli_client_id)
                    .context("Supabase CLI client ID must be a UUID")?;
                Verifier::Supabase(supabase::Supabase::new(
                    &config.issuer,
                    config.supabase_publishable_key.clone(),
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
    issuer: String,
    audience: String,
    verifier: Verifier,
    token_issuer: tokens::TokenIssuer,
    operator_subject: String,
    client: Client,
    introspection: Arc<Admission>,
    requests: Arc<Admission>,
    cli_client_id: String,
    client_ip_header: Option<HeaderName>,
    browser: Option<Arc<browser::Browser>>,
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
    client_id: Option<String>,
}

const PEER_WINDOW: Duration = Duration::from_secs(5);
const MAX_PEERS: usize = 4096;
const MAX_PEER_REQUESTS: usize = 32;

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
    pub(in super::super) fn from_environment(address: SocketAddr) -> Result<Option<Self>> {
        let Some(path) = std::env::var_os("RUA_WORKSPACE_OIDC_CONFIG") else {
            return Ok(None);
        };
        ensure!(
            address.ip().to_canonical().is_loopback(),
            "Bind the shared workspace server to loopback behind an HTTPS reverse proxy"
        );
        Self::load(Path::new(&path)).map(Some)
    }

    fn load(path: &Path) -> Result<Self> {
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
            (api_url.scheme() != "https" && config.browser_url.is_none())
                || client_ip_header.is_some(),
            "Set client_ip_header to the single client IP field overwritten by your HTTPS proxy"
        );
        provider_url(&config.issuer)?;
        let verifier = config.load_verifier()?;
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
        let browser = config
            .browser_client_id
            .map(|client_id| {
                ensure!(
                    client_id != config.cli_client_id
                        && !matches!(&verifier, Verifier::Introspection { client_id: verifier_client, .. } if client_id == *verifier_client),
                    "Register a separate confidential client for browser sign-in"
                );
                let secret = std::env::var("RUA_WORKSPACE_BROWSER_SECRET")
                    .context("Set RUA_WORKSPACE_BROWSER_SECRET")?;
                let browser_url = config.browser_url.as_deref().map(provider_url).transpose()?;
                if let Some(url) = &browser_url {
                    ensure!(url.path() == "/", "Set browser_url to an HTTPS origin without a path");
                }
                browser::Browser::new(
                    browser_url.as_ref().unwrap_or(&api_url),
                    client_id,
                    secret,
                    &scopes,
                    &config.issuer,
                )
                .map(Arc::new)
            })
            .transpose()?;
        let public_profile = match &verifier {
            Verifier::Introspection { .. } => json!({
                "apiUrl": api_url.origin().ascii_serialization(),
                "oidcIssuer": config.issuer,
                "clientId": config.cli_client_id,
                "scopes": scopes,
            }),
            Verifier::Supabase(supabase) => json!({
                "apiUrl": api_url.origin().ascii_serialization(),
                "authUrl": supabase.origin.origin().ascii_serialization(),
                "clientId": config.cli_client_id,
            }),
        };
        Ok(Self {
            public_profile,
            recent: moka::future::Cache::builder()
                .max_capacity(4096)
                .time_to_live(Duration::from_secs(1))
                .build(),
            issuer: config.issuer,
            audience: config.audience,
            verifier,
            token_issuer: tokens::TokenIssuer::for_origin(&api_url),
            operator_subject: config.operator_subject,
            introspection: Admission::new(8, 2, MAX_PEER_REQUESTS),
            // WHY: A viewer submits frequent reads and loads model files in
            // parallel. Keep these bounded independently of remote introspection.
            requests: Admission::new(128, 16, 512),
            cli_client_id: config.cli_client_id,
            client_ip_header,
            browser,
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

    pub(in super::super) fn uses_supabase(&self) -> bool {
        matches!(self.verifier, Verifier::Supabase(_))
    }

    fn requires_callback_issuer(&self) -> bool {
        matches!(self.verifier, Verifier::Introspection { .. })
    }

    async fn identify(&self, token: &str, client_id: &str) -> Result<Option<Actor>> {
        let (url, verifier_client, secret) = match &self.verifier {
            Verifier::Introspection {
                url,
                client_id,
                secret,
            } => (url, client_id, secret),
            Verifier::Supabase(supabase) => {
                return Ok(supabase
                    .verify(
                        &self.client,
                        token,
                        &self.issuer,
                        &self.audience,
                        client_id,
                        client_id == self.cli_client_id,
                    )
                    .await?
                    .map(|(subject, expires_at)| self.account_actor(subject, expires_at)));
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

    fn account_actor(&self, subject: String, expires_at: u64) -> Actor {
        Actor::Account {
            operator: subject == self.operator_subject,
            expires_at,
            issuer: self.issuer.clone(),
            subject,
        }
    }
    async fn check_token(
        &self,
        socket_peer: SocketAddr,
        headers: &HeaderMap,
        token: &str,
        client_id: &str,
    ) -> std::result::Result<Option<Actor>, Response> {
        let _verification = self.reserve(socket_peer, headers)?;
        self.identify(token, client_id).await.map_err(|error| {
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
            participant_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Identity provider is unavailable",
            )
        })
    }

    fn reserve(
        &self,
        socket_peer: SocketAddr,
        headers: &HeaderMap,
    ) -> std::result::Result<[OwnedSemaphorePermit; 2], Response> {
        let peer = self
            .client_ip(socket_peer, headers)
            .ok_or_else(invalid_peer)?;
        self.introspection
            .reserve(peer)
            .ok_or_else(too_many_requests)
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

enum ApiCredentials {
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
    async fn identify_api_credential(
        &self,
        peer: SocketAddr,
        headers: &HeaderMap,
        token: &str,
        workspaces: Option<&Workspaces>,
    ) -> std::result::Result<Option<Actor>, Response> {
        let ip = self.client_ip(peer, headers).ok_or_else(invalid_peer)?;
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
                let _verification = self.reserve(peer, headers)?;
                let verified = self
                    .verify_api_credential(token, workspaces)
                    .await?
                    .ok_or_else(unauthorized)?;
                checked_here = true;
                Ok::<_, Response>(verified)
            })
            .await?;
        match actor {
            Actor::Account { expires_at, .. } => {
                let unexpired = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .is_ok_and(|now| now.as_secs() < *expires_at);
                Ok(unexpired.then(|| actor.clone()))
            }
            // INVARIANT: A cache hit for a scoped key saves only the new-credential
            // budget. Request admission still bounds every live revocation check.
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
        if let Some(secret) = token.strip_prefix("rua_key_") {
            let Some(workspaces) = workspaces else {
                return Ok(None);
            };
            if secret.len() != 64
                || !secret
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
            {
                return Ok(None);
            }
            return workspaces
                .catalog
                .verify_arm_key(token, &self.issuer)
                .await
                .map_err(|error| super::catalog_failure(&error));
        }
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
        run_database_operation(workspaces.database.clone(), move |database| {
            tokens::identify(database, digest)
        })
        .await
        .map_err(|error| {
            tracing::error!(%error, "Could not identify account API token");
            workspace_unavailable()
        })
    }
}

async fn authenticate(
    State((provider, credentials)): State<(Provider, Arc<ApiCredentials>)>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut request: Request,
    next: Next,
) -> Response {
    if let Some(token) = request_bearer(request.headers()) {
        let Some(ip) = provider.client_ip(peer, request.headers()) else {
            return invalid_peer();
        };
        // INVARIANT: Bound catalog work on all credentials, including cache hits.
        let Some(_request) = provider.requests.reserve(ip) else {
            return too_many_requests();
        };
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

pub(in super::super) fn routes(
    directory: Directory,
    provider: Provider,
    stores: super::WorkspaceStores,
    camera_journal: Option<Arc<hebbian_rua_server::web::SharedCameraJournal>>,
) -> Router {
    let mut state = super::state(directory, stores);
    state.camera_journal = camera_journal;
    let dashboard = provider
        .browser
        .as_ref()
        .map(|_| browser::routes(state.clone(), provider.clone()));
    let discovery = super::discovery::routes()
        .merge(super::live::routes(provider.clone()))
        .merge(inventory_routes())
        .route_layer(middleware::from_fn_with_state(
            (
                provider.clone(),
                Arc::new(ApiCredentials::SignInOrApiToken(state.clone())),
            ),
            authenticate,
        ));
    let api = api_routes()
        .layer(DefaultBodyLimit::max(4096))
        .route_layer(middleware::from_fn_with_state(
            (provider.clone(), Arc::new(ApiCredentials::SignIn)),
            authenticate,
        ))
        .merge(discovery)
        .with_state(state)
        .route("/rua-cloud.json", get(profile).with_state(provider));
    api.merge(dashboard.unwrap_or_default())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_peer_cannot_take_another_peers_introspection_budget() -> Result<()> {
        let now = Instant::now();
        let first = "192.0.2.1".parse()?;
        let second = "192.0.2.2".parse()?;
        let mut limits = PeerBudgets {
            parallel: 2,
            per_window: MAX_PEER_REQUESTS,
            entries: HashMap::new(),
            next_cleanup: now + PEER_WINDOW,
        };
        let first_request = limits.reserve(first, now).context("first request")?;
        let second_request = limits.reserve(first, now).context("second request")?;
        assert!(limits.reserve(first, now).is_none());
        assert!(limits.reserve(second, now).is_some());
        drop((first_request, second_request));

        for _ in 2..MAX_PEER_REQUESTS {
            assert!(limits.reserve(first, now).is_some());
        }
        assert!(limits.reserve(first, now).is_none());
        assert!(limits.reserve(second, now).is_some());
        assert!(limits.reserve(first, now + PEER_WINDOW).is_some());
        Ok(())
    }
}

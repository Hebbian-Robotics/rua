use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hebbian_rua::hosted::parse_origin;
use hebbian_rua::{Error, Result};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::oauth::{self, OidcProvider, Provider, SessionTokens};

#[derive(Serialize, Deserialize)]
struct Session {
    api_origin: HostedOrigin,
    #[serde(default)]
    discovery_origin: Option<HostedOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auth_origin: Option<HostedOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    oidc: Option<OidcProvider>,
    client_id: String,
    access_token: String,
    refresh_token: String,
    expires_at: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
#[derive(Clone)]
struct HostedOrigin(Url);

impl TryFrom<String> for HostedOrigin {
    type Error = Error;
    fn try_from(value: String) -> Result<Self> {
        parse_origin(&value).map(Self)
    }
}

impl From<HostedOrigin> for String {
    fn from(value: HostedOrigin) -> Self {
        value.0.into()
    }
}

impl Session {
    fn update(&mut self, tokens: SessionTokens) -> Result<()> {
        self.access_token = tokens.access_token;
        self.refresh_token = tokens.refresh_token;
        self.expires_at = now()?.saturating_add(tokens.expires_in);
        Ok(())
    }
}

fn now() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::Connection("invalid system clock".into()))?
        .as_secs())
}

/// Where the CLI keeps its sign-in and saved robot.
pub(super) fn configuration_directory() -> Result<PathBuf> {
    session_directory()
}

fn session_directory() -> Result<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .map(|path| path.join("rua"))
        .ok_or_else(|| Error::Connection("RUA needs a home directory to store the sign-in".into()))
}

// WHY: Without a home directory nothing can have been saved, so lookups find
// nothing instead of failing. Only saving a sign-in needs the directory.
fn saved_session_directory() -> Option<PathBuf> {
    session_directory().ok()
}

fn io_error(error: &std::io::Error) -> Error {
    Error::Connection(format!("RUA sign-in storage: {error}"))
}

struct SessionStore {
    path: PathBuf,
    _lock: File,
}

impl SessionStore {
    fn lock(directory: &Path) -> Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::OpenOptionsExt as _;

        std::fs::create_dir_all(directory).map_err(|error| io_error(&error))?;
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(false);
        #[cfg(unix)]
        options.mode(0o600);
        let lock = options
            .open(directory.join("cloud-session.lock"))
            .map_err(|error| io_error(&error))?;
        lock.lock().map_err(|error| io_error(&error))?;
        Ok(Self {
            path: directory.join("cloud-session.json"),
            _lock: lock,
        })
    }

    fn read(path: &Path) -> Result<Option<Session>> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_error(&error)),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            if file
                .metadata()
                .map_err(|error| io_error(&error))?
                .permissions()
                .mode()
                .trailing_zeros()
                < 6
            {
                return Err(Error::Connection("RUA sign-in file must be private".into()));
            }
        }
        serde_json::from_reader(file).map(Some).map_err(|_| {
            Error::Connection("RUA sign-in file is invalid. Run rua auth login again.".into())
        })
    }

    fn write(&self, session: &Session) -> Result<()> {
        let directory = self
            .path
            .parent()
            .ok_or_else(|| Error::Connection("RUA sign-in file must have a directory".into()))?;
        let mut file =
            tempfile::NamedTempFile::new_in(directory).map_err(|error| io_error(&error))?;
        serde_json::to_writer(file.as_file_mut(), session)
            .map_err(|error| Error::Connection(format!("could not save RUA sign-in: {error}")))?;
        file.as_file()
            .sync_all()
            .map_err(|error| io_error(&error))?;
        file.persist(&self.path)
            .map_err(|error| io_error(&error.error))?;
        Ok(())
    }

    fn clear(&self) -> Result<()> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(io_error(&error)),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CloudLoginProfile {
    api_url: HostedOrigin,
    auth_url: Option<HostedOrigin>,
    oidc_issuer: Option<String>,
    #[serde(default = "default_oidc_scopes")]
    scopes: Vec<String>,
    client_id: String,
}

fn default_oidc_scopes() -> Vec<String> {
    vec!["openid".into(), "offline_access".into()]
}

fn provider<'a>(
    auth_origin: Option<&'a HostedOrigin>,
    oidc: Option<&'a OidcProvider>,
) -> Result<Provider<'a>> {
    match (auth_origin, oidc) {
        (Some(origin), None) => Ok(Provider::Supabase(&origin.0)),
        (None, Some(oidc)) => Ok(Provider::Oidc(oidc)),
        _ => Err(Error::Connection(
            "RUA sign-in requires exactly one identity provider".into(),
        )),
    }
}

async fn discover_login_profile(origin: &Url) -> Result<CloudLoginProfile> {
    let mut profile_url = origin.clone();
    profile_url.set_path("/rua-cloud.json");
    let profile_error = |error: reqwest::Error| {
        Error::Connection(format!(
            "could not load RUA sign-in configuration from {profile_url}: {error}"
        ))
    };
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(profile_error)?
        .get(profile_url.clone())
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(profile_error)?
        .json()
        .await
        .map_err(profile_error)
}

pub(super) async fn login(discovery_origin: &str) -> Result<Url> {
    let discovery_origin = parse_origin(discovery_origin)?;
    let CloudLoginProfile {
        api_url: api_origin,
        auth_url: auth_origin,
        oidc_issuer,
        scopes,
        client_id,
    } = discover_login_profile(&discovery_origin).await?;
    let oidc = match (auth_origin.as_ref(), oidc_issuer) {
        (Some(_), None) if uuid::Uuid::parse_str(&client_id).is_ok() => None,
        (None, Some(issuer)) if scopes.iter().any(|scope| scope == "openid") => {
            Some(oauth::discover_oidc(issuer, scopes).await?)
        }
        _ => {
            return Err(Error::Connection(
                "Invalid RUA sign-in provider configuration".into(),
            ));
        }
    };
    let directory = session_directory()?;
    let tokens = oauth::sign_in(provider(auth_origin.as_ref(), oidc.as_ref())?, &client_id).await?;
    let expires_at = now()?.saturating_add(tokens.expires_in);
    SessionStore::lock(&directory)?.write(&Session {
        api_origin: api_origin.clone(),
        discovery_origin: Some(HostedOrigin(discovery_origin)),
        auth_origin,
        oidc,
        client_id,
        access_token: tokens.access_token,
        refresh_token: tokens.refresh_token,
        expires_at,
    })?;
    Ok(api_origin.0)
}

pub(super) fn logout() -> Result<()> {
    SessionStore::lock(&session_directory()?)?.clear()
}

pub(super) async fn resolve_account(api_origin: Option<&str>) -> Result<(Url, String)> {
    let requested_origin = api_origin.map(parse_origin).transpose()?;
    if let Some(token) = crate::read_bearer_token()? {
        let origin = match requested_origin {
            Some(origin) => origin,
            None => default_api_origin_for_token(&token)?,
        };
        return Ok((origin, token));
    }
    resolve_saved_account(requested_origin.as_ref()).await
}

fn default_api_origin_for_token(token: &str) -> Result<Url> {
    if token
        .strip_prefix("rua_cloud_account_")
        .is_some_and(|secret| {
            secret.len() == 64 && secret.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
    {
        return parse_origin("https://api.hebbianrobotics.com");
    }
    Err(Error::Connection(
        "Set --api-url or RUA_API_URL for this token. For a saved sign-in, leave RUA_API_TOKEN unset.".into(),
    ))
}

pub(super) async fn resolve_saved_account(required_origin: Option<&Url>) -> Result<(Url, String)> {
    let session = saved_bearer(session_directory()?, required_origin, true)
        .await?
        .ok_or_else(sign_in_required)?;
    Ok((session.origin, session.access_token))
}

/// The API a command uses when none is named: the one an account token
/// belongs to, else the saved sign-in's.
pub(super) async fn default_api_origin() -> Result<Option<String>> {
    if let Some(token) = crate::read_bearer_token()? {
        return Ok(default_api_origin_for_token(&token).ok().map(String::from));
    }
    let Some(directory) = saved_session_directory() else {
        return Ok(None);
    };
    Ok(saved_bearer(directory, None, false)
        .await?
        .map(|session| session.origin.into()))
}

/// The saved sign-in's API origin, when it is the origin of `api_url`.
pub(super) async fn signed_in_api_origin(api_url: &str) -> Result<Option<Url>> {
    let Ok(mut url) = Url::parse(api_url) else {
        return Ok(None);
    };
    if !matches!(url.path(), "" | "/")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Ok(None);
    }
    url.set_path("/");
    let Some(directory) = saved_session_directory() else {
        return Ok(None);
    };
    Ok(saved_bearer(directory, Some(&url), false)
        .await?
        .map(|session| session.origin))
}

const REFRESH_WINDOW_SECONDS: u64 = 60;

struct SavedBearer {
    origin: Url,
    access_token: String,
    expires_at: u64,
}

impl From<Session> for SavedBearer {
    fn from(session: Session) -> Self {
        Self {
            origin: session.api_origin.0,
            access_token: session.access_token,
            expires_at: session.expires_at,
        }
    }
}

pub(super) async fn account_token(api_origin: &str) -> Result<(String, u64)> {
    let origin = parse_origin(api_origin)?;
    let session = saved_bearer(session_directory()?, Some(&origin), true)
        .await?
        .ok_or_else(sign_in_required)?;
    Ok((session.access_token, session.expires_at))
}

pub(super) struct RobotSession {
    origin: Url,
    directory: PathBuf,
    refresh: Mutex<Option<JoinHandle<Result<Option<SavedBearer>>>>>,
}

impl RobotSession {
    pub(super) fn new(origin: Url) -> Result<Self> {
        Ok(Self {
            origin,
            directory: session_directory()?,
            refresh: Mutex::new(None),
        })
    }

    pub(super) async fn bearer(&self) -> Result<String> {
        let session = SessionStore::read(&self.directory.join("cloud-session.json"))?
            .filter(|session| session.api_origin.0 == self.origin)
            .ok_or_else(sign_in_required)?;
        let remaining_seconds = session.expires_at.saturating_sub(now()?);
        if remaining_seconds > REFRESH_WINDOW_SECONDS {
            return Ok(session.access_token);
        }

        let mut refresh = self.refresh.lock().await;
        if refresh.as_ref().is_some_and(JoinHandle::is_finished) {
            refresh.take();
        }
        let task = refresh.get_or_insert_with(|| {
            tokio::spawn(refresh_saved_bearer(
                self.directory.clone(),
                self.origin.clone(),
            ))
        });
        // WHY: Arm requests can use the current token while it is valid.
        if remaining_seconds > 0 {
            return Ok(session.access_token);
        }

        let result = task.await;
        refresh.take();
        result
            .map_err(|error| Error::Connection(format!("RUA sign-in refresh: {error}")))??
            .map(|session| session.access_token)
            .ok_or_else(sign_in_required)
    }

    pub(super) async fn finish_refresh(&self) {
        if let Some(task) = self.refresh.lock().await.take() {
            let _ = task.await;
        }
    }
}

fn sign_in_required() -> Error {
    Error::Connection("Run rua auth login to use this hosted RUA API".into())
}

async fn saved_bearer(
    directory: PathBuf,
    required_origin: Option<&Url>,
    allow_discovery_origin: bool,
) -> Result<Option<SavedBearer>> {
    let Some(session) = SessionStore::read(&directory.join("cloud-session.json"))? else {
        return Ok(None);
    };
    if required_origin.is_some_and(|origin| {
        origin != &session.api_origin.0
            && !(allow_discovery_origin
                && session
                    .discovery_origin
                    .as_ref()
                    .is_some_and(|discovery| origin == &discovery.0))
    }) {
        return Ok(None);
    }
    if session.expires_at > now()?.saturating_add(REFRESH_WINDOW_SECONDS) {
        return Ok(Some(session.into()));
    }
    tokio::spawn(refresh_saved_bearer(directory, session.api_origin.0))
        .await
        .map_err(|error| Error::Connection(format!("RUA sign-in refresh: {error}")))?
}

async fn refresh_saved_bearer(
    directory: PathBuf,
    required_origin: Url,
) -> Result<Option<SavedBearer>> {
    let store = tokio::task::spawn_blocking(move || SessionStore::lock(&directory))
        .await
        .map_err(|error| Error::Connection(format!("RUA sign-in storage: {error}")))??;
    let Some(mut session) = SessionStore::read(&store.path)? else {
        return Ok(None);
    };
    if required_origin != session.api_origin.0 {
        return Ok(None);
    }
    if session.expires_at <= now()?.saturating_add(REFRESH_WINDOW_SECONDS) {
        let tokens = oauth::refresh(
            provider(session.auth_origin.as_ref(), session.oidc.as_ref())?,
            &session.client_id,
            &session.refresh_token,
        )
        .await?;
        session.update(tokens)?;
        store.write(&session)?;
    }
    Ok(Some(session.into()))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use axum::{Json, Router, routing};
    use tokio::{net::TcpListener, sync::Notify, time::timeout};

    use super::*;

    #[test]
    fn only_well_formed_cloud_account_tokens_select_an_implicit_origin() -> Result<()> {
        let production_token = format!("rua_cloud_account_{}", "a".repeat(64));
        assert_eq!(
            default_api_origin_for_token(&production_token)?,
            parse_origin("https://api.hebbianrobotics.com")?,
        );
        let oauth_token = "eyJhbGciOiJIUzI1NiJ9.eyJpc3MiOiJodHRwczovL2lkLmV4YW1wbGUifQ.signature";
        for standalone in [oauth_token, "opaque-oauth-token", "rua_cloud_account_short"] {
            assert!(default_api_origin_for_token(standalone).is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn discovery_origin_selects_the_saved_api_for_account_commands() -> Result<()> {
        let directory = tempfile::tempdir().map_err(|error| io_error(&error))?;
        let api_origin = parse_origin("https://api.example.com")?;
        let dashboard_origin = parse_origin("https://dashboard.example.com")?;
        SessionStore::lock(directory.path())?.write(&Session {
            api_origin: HostedOrigin(api_origin.clone()),
            discovery_origin: Some(HostedOrigin(dashboard_origin.clone())),
            auth_origin: Some(HostedOrigin(parse_origin("https://auth.example.com")?)),
            oidc: None,
            client_id: uuid::Uuid::new_v4().to_string(),
            access_token: "account-token".into(),
            refresh_token: "refresh-token".into(),
            expires_at: now()? + 3600,
        })?;
        let saved = saved_bearer(directory.path().into(), Some(&dashboard_origin), true)
            .await?
            .expect("the discovery origin selects the signed-in account");
        assert_eq!(saved.origin, api_origin);
        assert_eq!(saved.access_token, "account-token");
        assert!(
            saved_bearer(directory.path().into(), Some(&dashboard_origin), false)
                .await?
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn discovery_requires_an_allowed_profile_from_the_requested_origin() -> Result<()> {
        use axum::http::StatusCode;
        use axum::response::{IntoResponse, Redirect};

        let valid_profile = serde_json::json!({
            "apiUrl": "https://api.example.com",
            "authUrl": "https://auth.example.com",
            "clientId": "36aab30b-eb3f-4e3d-b1ed-67c85cce6618"
        });
        let redirect_profile = valid_profile.clone();
        let mut invalid_origin = valid_profile.clone();
        invalid_origin["apiUrl"] = serde_json::json!("https://api.example.com/path");
        for (response, expected_api) in [
            (
                Json(valid_profile).into_response(),
                Some("https://api.example.com/"),
            ),
            (Json(invalid_origin).into_response(), None),
            (Json(serde_json::json!({})).into_response(), None),
            (StatusCode::SERVICE_UNAVAILABLE.into_response(), None),
            (
                Redirect::temporary("/redirected-profile").into_response(),
                None,
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .map_err(|error| io_error(&error))?;
            let origin = parse_origin(&format!(
                "http://{}",
                listener.local_addr().map_err(|error| io_error(&error))?
            ))?;
            let response = Arc::new(Mutex::new(Some(response)));
            let redirect_profile = redirect_profile.clone();
            let app = Router::new()
                .route(
                    "/rua-cloud.json",
                    routing::get(move || async move {
                        response.lock().await.take().expect("one discovery request")
                    }),
                )
                .route(
                    "/redirected-profile",
                    routing::get(move || async move { Json(redirect_profile) }),
                );
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let result = discover_login_profile(&origin).await;
            server.abort();
            if let Some(expected_api) = expected_api {
                let profile = result?;
                assert_eq!(profile.api_url.0.as_str(), expected_api);
                assert_eq!(
                    profile
                        .auth_url
                        .expect("legacy identity provider")
                        .0
                        .as_str(),
                    "https://auth.example.com/"
                );
                assert_eq!(profile.client_id, "36aab30b-eb3f-4e3d-b1ed-67c85cce6618");
            } else {
                assert!(result.is_err());
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn saved_oidc_sessions_refresh_with_the_discovered_provider() -> Result<()> {
        use axum::Form;
        use std::collections::HashMap;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|error| Error::Connection(error.to_string()))?;
        let origin = format!(
            "http://{}",
            listener
                .local_addr()
                .map_err(|error| Error::Connection(error.to_string()))?
        );
        let issuer = format!("{origin}/realms/rua");
        let metadata = serde_json::json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{origin}/authorize"),
            "token_endpoint": format!("{origin}/token"),
            "code_challenge_methods_supported": ["S256"],
            "authorization_response_iss_parameter_supported": true,
            "token_endpoint_auth_methods_supported": ["none"]
        });
        let mut wrong_issuer = metadata.clone();
        wrong_issuer["issuer"] = serde_json::json!("https://wrong.example");
        let router = Router::new()
            .route(
                "/realms/rua/.well-known/openid-configuration",
                routing::get(move || async move { Json(metadata) }),
            )
            .route(
                "/mismatch/.well-known/openid-configuration",
                routing::get(move || async move { Json(wrong_issuer) }),
            )
            .route(
                "/token",
                routing::post(|Form(fields): Form<HashMap<String, String>>| async move {
                    assert_eq!(
                        fields.get("client_id").map(String::as_str),
                        Some("rua-native")
                    );
                    assert_eq!(
                        fields.get("grant_type").map(String::as_str),
                        Some("refresh_token")
                    );
                    assert_eq!(
                        fields.get("refresh_token").map(String::as_str),
                        Some("previous")
                    );
                    Json(serde_json::json!({
                        "access_token": "updated",
                        "token_type": "bearer",
                        "expires_in": 3600
                    }))
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let wrong_slash = oauth::discover_oidc(format!("{issuer}/"), vec!["openid".into()]).await;
        assert!(
            wrong_slash
                .is_err_and(|error| error.to_string().contains("including any trailing slash"))
        );
        let provider = oauth::discover_oidc(issuer, vec!["openid".into()]).await?;
        let directory = tempfile::tempdir().map_err(|error| io_error(&error))?;
        let api_origin = parse_origin("https://api.example.com")?;
        SessionStore::lock(directory.path())?.write(&Session {
            api_origin: HostedOrigin(api_origin.clone()),
            discovery_origin: None,
            auth_origin: None,
            oidc: Some(provider),
            client_id: "rua-native".into(),
            access_token: "expired".into(),
            refresh_token: "previous".into(),
            expires_at: 1,
        })?;

        let bearer = saved_bearer(directory.path().into(), Some(&api_origin), false)
            .await?
            .expect("the saved OIDC session refreshes successfully");
        assert_eq!(bearer.access_token, "updated");
        let saved = SessionStore::read(&directory.path().join("cloud-session.json"))?
            .expect("the refreshed session is saved");
        assert_eq!(saved.access_token, "updated");
        assert_eq!(saved.refresh_token, "previous");
        assert!(saved.oidc.is_some());
        let mismatch =
            oauth::discover_oidc(format!("{origin}/mismatch"), vec!["openid".into()]).await;
        server.abort();
        assert!(mismatch.is_err_and(|error| error.to_string().contains("issuer does not match")));
        Ok(())
    }

    #[tokio::test]
    async fn active_arm_requests_use_the_valid_token_during_refresh() -> Result<()> {
        let directory = tempfile::tempdir().map_err(|error| io_error(&error))?;
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|error| io_error(&error))?;
        let origin = parse_origin(&format!(
            "http://{}/",
            listener.local_addr().map_err(|error| io_error(&error))?
        ))?;
        SessionStore::lock(directory.path())?.write(&Session {
            api_origin: HostedOrigin(origin.clone()),
            discovery_origin: None,
            auth_origin: Some(HostedOrigin(origin.clone())),
            oidc: None,
            client_id: uuid::Uuid::new_v4().to_string(),
            access_token: "current".into(),
            refresh_token: "refresh".into(),
            expires_at: now()? + 30,
        })?;

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let handler_started = Arc::clone(&started);
        let handler_release = Arc::clone(&release);
        let app = Router::new().route(
            "/auth/v1/oauth/token",
            routing::post(move || async move {
                handler_started.notify_one();
                handler_release.notified().await;
                Json(serde_json::json!({
                    "access_token": "updated",
                    "refresh_token": "rotated",
                    "token_type": "bearer",
                    "expires_in": 3600
                }))
            }),
        );
        let oauth = tokio::spawn(async move { axum::serve(listener, app).await });
        let credentials = RobotSession {
            origin,
            directory: directory.path().to_path_buf(),
            refresh: Mutex::new(None),
        };
        let request_timeout = Duration::from_secs(2);
        assert_eq!(
            timeout(request_timeout, credentials.bearer())
                .await
                .unwrap()?,
            "current"
        );
        timeout(request_timeout, started.notified()).await.unwrap();
        assert_eq!(
            timeout(request_timeout, credentials.bearer())
                .await
                .unwrap()?,
            "current"
        );
        release.notify_one();
        timeout(request_timeout, credentials.finish_refresh())
            .await
            .unwrap();
        assert_eq!(credentials.bearer().await?, "updated");
        oauth.abort();
        Ok(())
    }
}

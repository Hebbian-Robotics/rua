mod prompt;
#[cfg(all(test, unix))]
mod terminal_tests;

use std::future::IntoFuture as _;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{RawQuery, State};
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::{Router, routing};
use hebbian_rua::{Error, Result};
use oauth2::basic::{BasicClient, BasicErrorResponse, BasicTokenResponse};
use oauth2::{
    AuthType, AuthUrl, AuthorizationCode, ClientId, CsrfToken, EndpointNotSet, EndpointSet,
    HttpRequest, HttpResponse, PkceCodeChallenge, RedirectUrl, RefreshToken, RequestTokenError,
    Scope, TokenResponse as _, TokenUrl,
};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, oneshot};

const CALLBACK_ADDRESS: &str = "127.0.0.1:8764";
const CALLBACK_PATH: &str = "/oauth/callback";
const CALLBACK_URL: &str = "http://127.0.0.1:8764/oauth/callback";
const CALLBACK_TIMEOUT: Duration = Duration::from_mins(5);
const INVALID_CALLBACK: (StatusCode, &str) = (
    StatusCode::BAD_REQUEST,
    "This request does not match the current RUA sign-in.",
);

type OAuthClient =
    BasicClient<EndpointSet, EndpointNotSet, EndpointNotSet, EndpointNotSet, EndpointSet>;

pub(super) struct SessionTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_in: u64,
}

#[derive(Deserialize, Serialize)]
pub(super) struct OidcProvider {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    scopes: Vec<String>,
}

#[derive(Deserialize)]
struct OidcMetadata {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    code_challenge_methods_supported: Vec<String>,
    authorization_response_iss_parameter_supported: bool,
    token_endpoint_auth_methods_supported: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct OAuthEndpoints {
    authorization_endpoint: String,
    token_endpoint: String,
}

impl OAuthEndpoints {
    pub fn origin(&self) -> Result<Url> {
        let authorization = provider_url(&self.authorization_endpoint)?;
        let token = provider_url(&self.token_endpoint)?;
        if authorization.origin() != token.origin() {
            return Err(Error::Connection(
                "OAuth endpoints must share an origin".into(),
            ));
        }
        hebbian_rua::origin::parse_origin(&token.origin().ascii_serialization())
    }
}

pub(super) enum Provider<'a> {
    OAuth(&'a OAuthEndpoints),
    Oidc(&'a OidcProvider),
}

fn provider_url(value: &str) -> Result<Url> {
    let url = Url::parse(value)
        .map_err(|_| Error::Connection("invalid RUA identity provider URL".into()))?;
    hebbian_rua::origin::parse_origin(&url.origin().ascii_serialization())?;
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err(Error::Connection(
            "invalid RUA identity provider URL".into(),
        ));
    }
    Ok(url)
}

pub(super) async fn discover_oidc(issuer: String, scopes: Vec<String>) -> Result<OidcProvider> {
    let mut metadata_url = provider_url(&issuer)?;
    if metadata_url.query().is_some() {
        return Err(Error::Connection(
            "OIDC issuer must not contain a query".into(),
        ));
    }
    metadata_url
        .path_segments_mut()
        .map_err(|()| Error::Connection("invalid OIDC issuer path".into()))?
        .pop_if_empty()
        .extend([".well-known", "openid-configuration"]);
    let metadata: OidcMetadata = token_http_client()?
        .get(metadata_url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    if metadata.issuer != issuer {
        return Err(Error::Connection(format!(
            "OIDC metadata issuer does not match configured oidcIssuer {issuer}. Copy the issuer value exactly from the provider metadata, including any trailing slash."
        )));
    }
    if !metadata
        .code_challenge_methods_supported
        .iter()
        .any(|method| method == "S256")
        || !metadata.authorization_response_iss_parameter_supported
        || !metadata
            .token_endpoint_auth_methods_supported
            .iter()
            .any(|method| method == "none")
    {
        return Err(Error::Connection(
            "OIDC provider must support public clients, S256 PKCE, and issuer identification in the callback".into()
        ));
    }
    provider_url(&metadata.authorization_endpoint)?;
    provider_url(&metadata.token_endpoint)?;
    Ok(OidcProvider {
        issuer,
        authorization_endpoint: metadata.authorization_endpoint,
        token_endpoint: metadata.token_endpoint,
        scopes,
    })
}

fn oauth_client(provider: &Provider<'_>, client_id: &str) -> Result<OAuthClient> {
    if client_id.trim().is_empty() {
        return Err(Error::Connection("RUA sign-in requires a client ID".into()));
    }
    let (authorization_endpoint, token_endpoint) = match provider {
        Provider::OAuth(endpoints) => (
            provider_url(&endpoints.authorization_endpoint)?,
            provider_url(&endpoints.token_endpoint)?,
        ),
        Provider::Oidc(provider) => (
            provider_url(&provider.authorization_endpoint)?,
            provider_url(&provider.token_endpoint)?,
        ),
    };
    let redirect = Url::parse(CALLBACK_URL)
        .map_err(|_| Error::Connection("invalid RUA sign-in callback URL".into()))?;
    Ok(BasicClient::new(ClientId::new(client_id.to_owned()))
        .set_auth_type(AuthType::RequestBody)
        .set_auth_uri(AuthUrl::from_url(authorization_endpoint))
        .set_token_uri(TokenUrl::from_url(token_endpoint))
        .set_redirect_uri(RedirectUrl::from_url(redirect)))
}

fn token_http_client() -> Result<Client> {
    Ok(Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

async fn send_token_request(client: Client, request: HttpRequest) -> Result<HttpResponse> {
    // WHY: Preserve the HTTP status even when an upstream gateway returns a non-OAuth error.
    let response = client.execute(request.try_into()?).await?;
    if !response.status().is_success() {
        return Err(Error::Http {
            status: response.status().as_u16(),
            body: "RUA authorization was declined or expired. Run rua auth login again.".into(),
        });
    }
    let status = response.status();
    let headers = response.headers().clone();
    let mut token_response = HttpResponse::new(response.bytes().await?.to_vec());
    *token_response.status_mut() = status;
    *token_response.headers_mut() = headers;
    Ok(token_response)
}

fn session_tokens(
    response: std::result::Result<BasicTokenResponse, RequestTokenError<Error, BasicErrorResponse>>,
    previous_refresh_token: Option<&str>,
) -> Result<SessionTokens> {
    let tokens = response.map_err(|error| match error {
        RequestTokenError::Request(error) => error,
        RequestTokenError::ServerResponse(_)
        | RequestTokenError::Parse(..)
        | RequestTokenError::Other(_) => {
            Error::Connection("RUA authorization server returned an invalid token response".into())
        }
    })?;
    let refresh_token = tokens
        .refresh_token()
        .map(RefreshToken::secret)
        .map(String::as_str)
        .or(previous_refresh_token)
        .ok_or_else(|| {
            Error::Connection("RUA authorization server omitted the refresh token".into())
        })?;
    let expiry = tokens.expires_in().ok_or_else(|| {
        Error::Connection("RUA authorization server omitted the token expiry".into())
    })?;
    Ok(SessionTokens {
        access_token: tokens.access_token().secret().clone(),
        refresh_token: refresh_token.to_owned(),
        expires_in: expiry.as_secs(),
    })
}

pub(super) async fn refresh(
    provider: Provider<'_>,
    client_id: &str,
    refresh_token: &str,
) -> Result<SessionTokens> {
    let client = token_http_client()?;
    let token = RefreshToken::new(refresh_token.to_owned());
    session_tokens(
        oauth_client(&provider, client_id)?
            .exchange_refresh_token(&token)
            .request_async(&|request| send_token_request(client.clone(), request))
            .await,
        matches!(provider, Provider::Oidc(_)).then_some(refresh_token),
    )
}

pub(super) async fn sign_in(provider: Provider<'_>, client_id: &str) -> Result<SessionTokens> {
    let listener = TcpListener::bind(CALLBACK_ADDRESS).await.map_err(|error| {
        Error::Connection(format!(
            "could not listen for RUA sign-in on {CALLBACK_ADDRESS}: {error}"
        ))
    })?;
    let oauth = oauth_client(&provider, client_id)?;
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let authorization = oauth
        .authorize_url(CsrfToken::new_random)
        .set_pkce_challenge(challenge);
    let (authorization, expected_issuer) = match provider {
        Provider::OAuth(_) => (authorization, None),
        Provider::Oidc(provider) => (
            authorization.add_scopes(provider.scopes.iter().cloned().map(Scope::new)),
            Some(provider.issuer.clone()),
        ),
    };
    let (authorization_url, state) = authorization.url();
    eprintln!("Open this URL in your browser to sign in:\n{authorization_url}");
    let _ = open::that_detached(authorization_url.as_str());

    let code = wait_for_callback(listener, state, expected_issuer).await?;
    let client = token_http_client()?;
    session_tokens(
        oauth
            .exchange_code(code)
            .set_pkce_verifier(verifier)
            .request_async(&|request| send_token_request(client.clone(), request))
            .await,
        None,
    )
}

enum Callback {
    Code(AuthorizationCode),
    Denied,
}

struct PendingSignIn {
    state: CsrfToken,
    issuer: Option<String>,
    callback: Mutex<Option<oneshot::Sender<Callback>>>,
}

fn parse_callback_query(
    query: &str,
    expected_state: &CsrfToken,
    expected_issuer: Option<&str>,
) -> Option<Callback> {
    let mut state = None;
    let mut outcome = None;
    let mut issuer = None;
    let mut callback = Url::parse(CALLBACK_URL).ok()?;
    callback.set_query(Some(query));
    for (key, value) in callback.query_pairs() {
        match key.as_ref() {
            "state" if state.is_none() => state = Some(value.into_owned()),
            "code" if outcome.is_none() && !value.is_empty() => {
                outcome = Some(Callback::Code(AuthorizationCode::new(value.into_owned())));
            }
            "error" if outcome.is_none() => outcome = Some(Callback::Denied),
            "iss" if issuer.is_none() => issuer = Some(value.into_owned()),
            "state" | "code" | "error" | "iss" => return None,
            _ => {}
        }
    }
    (state.as_ref() == Some(expected_state.secret())
        && expected_issuer.is_none_or(|expected| issuer.as_deref() == Some(expected)))
    .then_some(outcome)
    .flatten()
}

fn parse_pasted_callback(
    input: &str,
    expected_state: &CsrfToken,
    expected_issuer: Option<&str>,
) -> Option<Callback> {
    // WHY: URL parsers normalize alternate host spellings, userinfo and dot segments.
    // Require the literal registered redirect before decoding any response parameters.
    let query = input.strip_prefix(CALLBACK_URL)?.strip_prefix('?')?;
    if query.contains('#') || query.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    parse_callback_query(query, expected_state, expected_issuer)
}

async fn receive_callback(
    State(pending): State<Arc<PendingSignIn>>,
    RawQuery(query): RawQuery,
    method: Method,
) -> Response {
    let reply = if method == Method::GET
        && let Some(outcome) = query.and_then(|query| {
            parse_callback_query(&query, &pending.state, pending.issuer.as_deref())
        })
        && let Some(callback) = pending.callback.lock().await.take()
    {
        let message = match &outcome {
            Callback::Code(_) => "Return to your terminal to finish RUA sign-in.",
            Callback::Denied => "RUA sign-in was canceled.",
        };
        let _ = callback.send(outcome);
        (StatusCode::OK, message)
    } else {
        INVALID_CALLBACK
    };
    (
        reply.0,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::CONNECTION, "close"),
        ],
        reply.1,
    )
        .into_response()
}

async fn wait_for_callback(
    listener: TcpListener,
    state: CsrfToken,
    issuer: Option<String>,
) -> Result<AuthorizationCode> {
    let (callback, outcome) = oneshot::channel();
    let (stop, shutdown) = oneshot::channel::<()>();
    let pending = Arc::new(PendingSignIn {
        state,
        issuer,
        callback: Mutex::new(Some(callback)),
    });
    let app = Router::new()
        .route(CALLBACK_PATH, routing::get(receive_callback))
        .with_state(Arc::clone(&pending));
    let server = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = shutdown.await;
        })
        .into_future();
    tokio::pin!(server);
    let outcome = tokio::select! {
        () = tokio::time::sleep(CALLBACK_TIMEOUT) => return Err(Error::Timeout("browser sign-in")),
        _ = tokio::signal::ctrl_c() => Callback::Denied,
        result = outcome => result
            .map_err(|_| Error::Connection("RUA sign-in callback stopped".into()))?,
        callback = prompt::wait_for_paste(&pending) => callback,
        result = &mut server => {
            return Err(Error::Connection(format!("RUA sign-in callback stopped: {result:?}")));
        }
    };
    // WHY: Give the browser response time to flush without extending the OAuth exchange indefinitely.
    let _ = stop.send(());
    let _ = tokio::time::timeout(Duration::from_secs(1), server).await;
    match outcome {
        Callback::Code(code) => Ok(code),
        Callback::Denied => Err(Error::Connection("RUA sign-in was canceled".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn callbacks_match_only_the_active_sign_in() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|error| Error::Connection(error.to_string()))?;
        let address = listener
            .local_addr()
            .map_err(|error| Error::Connection(error.to_string()))?;
        let callback = tokio::spawn(wait_for_callback(
            listener,
            CsrfToken::new("pending".into()),
            None,
        ));
        let client = token_http_client()?;
        let base = format!("http://{address}{CALLBACK_PATH}");
        let rejected = [
            (Method::GET, "code=ok&state=wrong"),
            (Method::GET, "code=ok&state=pending&state=wrong"),
            (Method::GET, "code=ok&error=access_denied&state=pending"),
            (Method::HEAD, "code=ok&state=pending"),
        ];
        for (method, query) in rejected {
            let response = client
                .request(method, format!("{base}?{query}"))
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        let response = client
            .get(format!("{base}?code=ok&state=pending"))
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let code = callback.await.unwrap()?;
        assert_eq!(code.secret(), "ok");
        Ok(())
    }

    #[test]
    fn pasted_callbacks_require_the_exact_redirect_and_current_authorization() {
        let state = CsrfToken::new("pending".into());
        let issuer = Some("https://issuer.example/realm");
        let parse = |input: &str| parse_pasted_callback(input, &state, issuer);
        let query = "code=secret%2Bvalue&state=pending&iss=https%3A%2F%2Fissuer.example%2Frealm";
        let valid = format!("{CALLBACK_URL}?{query}");
        assert!(
            matches!(parse(&valid), Some(Callback::Code(code)) if code.secret() == "secret+value")
        );
        for redirect in [
            "/oauth/callback",
            "https://127.0.0.1:8764/oauth/callback",
            "http://localhost:8764/oauth/callback",
            "http://127.1:8764/oauth/callback",
            "http://user@127.0.0.1:8764/oauth/callback",
            "http://@127.0.0.1:8764/oauth/callback",
            "http://127.0.0.1:8765/oauth/callback",
            "http://127.0.0.1:8764/other/../oauth/callback",
            "http://127.0.0.1:8764/oauth/callback/",
        ] {
            assert!(parse(&format!("{redirect}?{query}")).is_none());
        }
        for rejected in [
            format!("{valid}#fragment"),
            format!("{valid}&code=other"),
            valid.replace("pending", "expired"),
            valid.replace("issuer.example", "other.example"),
        ] {
            assert!(parse(&rejected).is_none());
        }
    }

    #[test]
    fn oidc_callbacks_require_the_discovered_issuer() {
        let state = CsrfToken::new("pending".into());
        let issuer = Some("https://issuer.example/realm");
        for query in [
            "code=ok&state=pending",
            "code=ok&state=pending&iss=https%3A%2F%2Fother.example",
            "code=ok&state=pending&iss=https%3A%2F%2Fissuer.example%2Frealm&iss=https%3A%2F%2Fother.example",
        ] {
            assert!(parse_callback_query(query, &state, issuer).is_none());
        }
        assert!(matches!(
            parse_callback_query(
                "code=ok&state=pending&iss=https%3A%2F%2Fissuer.example%2Frealm",
                &state,
                issuer,
            ),
            Some(Callback::Code(_))
        ));
    }

    #[test]
    fn a_denied_callback_with_the_active_state_can_end_sign_in() {
        let state = CsrfToken::new("pending".into());
        assert!(matches!(
            parse_callback_query("error=access_denied&state=pending", &state, None),
            Some(Callback::Denied)
        ));
    }
}

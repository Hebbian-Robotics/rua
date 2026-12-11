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
    TokenResponse as _, TokenUrl,
};
use reqwest::{Client, Url};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, oneshot};
use uuid::Uuid;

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

fn oauth_client(issuer: &Url, client_id: Uuid) -> Result<OAuthClient> {
    let endpoint = |path| {
        issuer
            .join(path)
            .map_err(|_| Error::Connection("invalid RUA authorization server URL".into()))
    };
    let redirect = Url::parse(CALLBACK_URL)
        .map_err(|_| Error::Connection("invalid RUA sign-in callback URL".into()))?;
    Ok(BasicClient::new(ClientId::new(client_id.to_string()))
        .set_auth_type(AuthType::RequestBody)
        .set_auth_uri(AuthUrl::from_url(endpoint("/auth/v1/oauth/authorize")?))
        .set_token_uri(TokenUrl::from_url(endpoint("/auth/v1/oauth/token")?))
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
) -> Result<SessionTokens> {
    let tokens = response.map_err(|error| match error {
        RequestTokenError::Request(error) => error,
        _ => {
            Error::Connection("RUA authorization server returned an invalid token response".into())
        }
    })?;
    let refresh_token = tokens.refresh_token().ok_or_else(|| {
        Error::Connection("RUA authorization server omitted the refresh token".into())
    })?;
    let expiry = tokens.expires_in().ok_or_else(|| {
        Error::Connection("RUA authorization server omitted the token expiry".into())
    })?;
    Ok(SessionTokens {
        access_token: tokens.access_token().secret().clone(),
        refresh_token: refresh_token.secret().clone(),
        expires_in: expiry.as_secs(),
    })
}

pub(super) async fn refresh(
    issuer: &Url,
    client_id: Uuid,
    refresh_token: &str,
) -> Result<SessionTokens> {
    let client = token_http_client()?;
    let refresh_token = RefreshToken::new(refresh_token.to_owned());
    session_tokens(
        oauth_client(issuer, client_id)?
            .exchange_refresh_token(&refresh_token)
            .request_async(&|request| send_token_request(client.clone(), request))
            .await,
    )
}

fn https_callback(redirect_uri: &str) -> Result<RedirectUrl> {
    let url = Url::parse(redirect_uri)
        .map_err(|_| Error::Connection("invalid RUA sign-in callback URL".into()))?;
    if url.scheme() != "https"
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != CALLBACK_PATH
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::Connection(
            "the sign-in redirect must be an HTTPS URL ending in /oauth/callback".into(),
        ));
    }
    Ok(RedirectUrl::from_url(url))
}

pub(super) async fn sign_in(
    issuer: &Url,
    client_id: Uuid,
    redirect_uri: Option<&str>,
) -> Result<SessionTokens> {
    let oauth = oauth_client(issuer, client_id)?;
    let oauth = match redirect_uri {
        Some(redirect_uri) => oauth.set_redirect_uri(https_callback(redirect_uri)?),
        None => oauth,
    };
    let listener = TcpListener::bind(CALLBACK_ADDRESS).await.map_err(|error| {
        Error::Connection(format!(
            "could not listen for RUA sign-in on {CALLBACK_ADDRESS}: {error}"
        ))
    })?;
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let (authorization_url, state) = oauth
        .authorize_url(CsrfToken::new_random)
        .set_pkce_challenge(challenge)
        .url();
    eprintln!("Open this URL in your browser to sign in:\n{authorization_url}");
    let _ = open::that_detached(authorization_url.as_str());

    let code = wait_for_callback(listener, state).await?;
    let client = token_http_client()?;
    session_tokens(
        oauth
            .exchange_code(code)
            .set_pkce_verifier(verifier)
            .request_async(&|request| send_token_request(client.clone(), request))
            .await,
    )
}

enum Callback {
    Code(AuthorizationCode),
    Denied,
}

struct PendingSignIn {
    state: CsrfToken,
    callback: Mutex<Option<oneshot::Sender<Callback>>>,
}

fn parse_callback_query(query: &str, expected_state: &CsrfToken) -> Option<Callback> {
    let mut state = None;
    let mut outcome = None;
    let mut callback = Url::parse(CALLBACK_URL).ok()?;
    callback.set_query(Some(query));
    for (key, value) in callback.query_pairs() {
        match key.as_ref() {
            "state" if state.is_none() => state = Some(value.into_owned()),
            "code" if outcome.is_none() && !value.is_empty() => {
                outcome = Some(Callback::Code(AuthorizationCode::new(value.into_owned())));
            }
            "error" if outcome.is_none() => outcome = Some(Callback::Denied),
            "state" | "code" | "error" => return None,
            _ => {}
        }
    }
    (state.as_ref() == Some(expected_state.secret()))
        .then_some(outcome)
        .flatten()
}

async fn receive_callback(
    State(pending): State<Arc<PendingSignIn>>,
    RawQuery(query): RawQuery,
    method: Method,
) -> Response {
    let reply = if method == Method::GET
        && let Some(outcome) = query.and_then(|query| parse_callback_query(&query, &pending.state))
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

async fn wait_for_callback(listener: TcpListener, state: CsrfToken) -> Result<AuthorizationCode> {
    let (callback, outcome) = oneshot::channel();
    let (stop, shutdown) = oneshot::channel::<()>();
    let app = Router::new()
        .route(CALLBACK_PATH, routing::get(receive_callback))
        .with_state(Arc::new(PendingSignIn {
            state,
            callback: Mutex::new(Some(callback)),
        }));
    let server = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = shutdown.await;
        })
        .into_future();
    tokio::pin!(server);
    let outcome = tokio::select! {
        result = tokio::time::timeout(CALLBACK_TIMEOUT, outcome) => result
            .map_err(|_| Error::Timeout("browser sign-in"))?
            .map_err(|_| Error::Connection("RUA sign-in callback stopped".into()))?,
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
    fn a_denied_callback_with_the_active_state_can_end_sign_in() {
        let state = CsrfToken::new("pending".into());
        assert!(matches!(
            parse_callback_query("error=access_denied&state=pending", &state),
            Some(Callback::Denied)
        ));
    }
}

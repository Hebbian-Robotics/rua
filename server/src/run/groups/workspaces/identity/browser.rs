use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use axum::Router;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::Url;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;
use uuid::Uuid;

use super::{Actor, Provider, provider_url, valid_bearer};
use crate::run::groups::participant_error;
use crate::run::groups::workspaces::{Workspaces, dashboard, tokens};

const SIGN_IN: &str = "/workspaces/sign-in";
const CALLBACK: &str = "/workspaces/callback";
const PENDING_COOKIE: &str = "__Host-rua-sign-in";
const SESSION_COOKIE: &str = "__Host-rua-session";
const PENDING_TTL: Duration = Duration::from_mins(5);
const RECORDS_PER_OWNER: usize = 8;
const SESSION_TTL: Duration = Duration::from_hours(1);

pub(super) struct Browser {
    origin: String,
    callback: String,
    client_id: String,
    client_secret: String,
    scopes: String,
    endpoints: OnceCell<Endpoints>,
    sign_in_csp: String,
    pending: Mutex<HashMap<Uuid, Expiring<IpAddr>>>,
    sessions: Mutex<HashMap<Uuid, Expiring<String>>>,
}

struct Expiring<Owner> {
    owner: Owner,
    value: String,
    until: Instant,
}

struct Endpoints {
    authorization: Url,
    token: Url,
}

#[derive(Deserialize)]
struct Metadata {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    code_challenge_methods_supported: Vec<String>,
    token_endpoint_auth_methods_supported: Vec<String>,
    #[serde(default)]
    authorization_response_iss_parameter_supported: bool,
}

#[derive(Deserialize)]
struct Callback {
    state: Uuid,
    iss: Option<String>,
    code: Option<String>,
}

#[derive(Deserialize)]
struct CodeExchange {
    access_token: String,
    expires_in: u64,
    token_type: String,
}

impl Browser {
    pub(super) fn new(
        origin: &Url,
        client_id: String,
        client_secret: String,
        scopes: &[String],
        issuer: &str,
    ) -> Result<Self> {
        ensure!(
            origin.scheme() == "https",
            "Browser sign-in requires an HTTPS public API origin"
        );
        ensure!(
            !client_id.trim().is_empty() && !client_secret.trim().is_empty(),
            "Browser sign-in requires a confidential client registration"
        );
        Ok(Self {
            origin: origin.origin().ascii_serialization(),
            callback: origin.join(CALLBACK)?.to_string(),
            client_id,
            client_secret,
            scopes: scopes
                .iter()
                .map(String::as_str)
                .filter(|scope| *scope != "offline_access")
                .collect::<Vec<_>>()
                .join(" "),
            endpoints: OnceCell::new(),
            sign_in_csp: format!(
                "default-src 'none'; style-src 'self'; form-action 'self' {}; frame-ancestors 'none'; base-uri 'none'",
                provider_url(issuer)?.origin().ascii_serialization()
            ),
            pending: Mutex::default(),
            sessions: Mutex::default(),
        })
    }

    async fn endpoints(&self, provider: &Provider) -> Result<&Endpoints> {
        self.endpoints.get_or_try_init(|| async {
            let mut url = provider_url(&provider.issuer)?;
            let issuer_origin = url.origin();
            url.path_segments_mut().map_err(|()| anyhow::anyhow!("Invalid OIDC issuer path"))?
                .pop_if_empty().extend([".well-known", "openid-configuration"]);
            let metadata: Metadata = provider.client.get(url).send().await?
                .error_for_status()?.json().await?;
            ensure!(
                metadata.issuer == provider.issuer
                    && (!provider.requires_callback_issuer() || metadata.authorization_response_iss_parameter_supported)
                    && metadata.code_challenge_methods_supported.iter().any(|method| method == "S256")
                    && metadata.token_endpoint_auth_methods_supported.iter().any(|method| method == "client_secret_post"),
                "Browser OIDC requires exact issuer matching, issuer identification, S256 PKCE, and client_secret_post"
            );
            let authorization = provider_url(&metadata.authorization_endpoint)?;
            ensure!(authorization.origin() == issuer_origin, "The authorization endpoint must share the issuer origin");
            let token = provider_url(&metadata.token_endpoint)?;
            ensure!(provider.requires_callback_issuer() || token.origin() == issuer_origin,
                "The Supabase token endpoint must share the issuer origin");
            Ok(Endpoints { authorization, token })
        }).await
    }

    fn same_origin(&self, headers: &HeaderMap) -> bool {
        let mut origins = headers.get_all(header::ORIGIN).iter();
        origins
            .next()
            .is_some_and(|origin| origin.as_bytes() == self.origin.as_bytes())
            && origins.next().is_none()
            && headers
                .get("sec-fetch-site")
                .is_none_or(|value| value != "cross-site")
    }
}

fn remember<Owner: Eq>(
    records: &Mutex<HashMap<Uuid, Expiring<Owner>>>,
    owner: Owner,
    value: String,
    ttl: Duration,
    capacity: usize,
) -> Option<Uuid> {
    let now = Instant::now();
    let mut records = records.lock().ok()?;
    records.retain(|_, record| record.until > now);
    let owned_records = records.iter().filter(|(_, record)| record.owner == owner);
    if owned_records.clone().count() >= RECORDS_PER_OWNER
        && let Some(oldest) = owned_records
            .min_by_key(|(_, record)| record.until)
            .map(|(id, _)| *id)
    {
        records.remove(&oldest);
    }
    if records.len() >= capacity {
        return None;
    }
    let id = Uuid::new_v4();
    records.insert(
        id,
        Expiring {
            owner,
            value,
            until: now + ttl,
        },
    );
    Some(id)
}

fn cookie_id(headers: &HeaderMap, name: &str) -> Option<Uuid> {
    let mut matches = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|header| header.to_str().ok())
        .flat_map(|header| header.split(';'))
        .filter_map(|part| part.trim().split_once('='))
        .filter_map(|(cookie, value)| (cookie == name).then_some(value));
    let id = Uuid::parse_str(matches.next()?).ok()?;
    matches.next().is_none().then_some(id)
}

fn set_cookie(response: &mut Response, name: &str, id: Option<Uuid>, lifetime: Duration) {
    let value = id.map_or_else(String::new, |id| id.to_string());
    if let Ok(cookie) = HeaderValue::from_str(&format!(
        "{name}={value}; Path=/; Max-Age={}; Secure; HttpOnly; SameSite=Lax",
        lifetime.as_secs()
    )) {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
}

fn unavailable() -> Response {
    participant_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "Workspace sign-in is temporarily unavailable",
    )
}

fn sign_in_page(csp: String) -> Response {
    (
        [(header::CONTENT_SECURITY_POLICY, csp)],
        Html(
            r#"<!doctype html><html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Sign in · Rua Workspaces</title><link rel="stylesheet" href="/workspaces/styles.css">
</head><body><main><h1>Sign in to Rua Workspaces</h1>
<form method="post" action="/workspaces/sign-in"><button type="submit">Sign in</button></form>
</main></body></html>"#,
        ),
    )
        .into_response()
}

async fn show_sign_in(State(provider): State<Provider>) -> Response {
    provider
        .browser
        .as_ref()
        .map_or_else(unavailable, |browser| {
            sign_in_page(browser.sign_in_csp.clone())
        })
}

async fn begin(
    State(provider): State<Provider>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let Some(browser) = provider.browser.as_deref() else {
        return unavailable();
    };
    if !browser.same_origin(&headers) {
        return participant_error(StatusCode::FORBIDDEN, "Open sign-in from your Rua instance");
    }
    let Ok((_global, _peer)) = provider.reserve(peer, &headers) else {
        return participant_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many sign-in attempts. Try again.",
        );
    };
    let endpoints = match browser.endpoints(&provider).await {
        Ok(endpoints) => endpoints,
        Err(error) => {
            // INVARIANT: The token endpoint always receives credentials by POST, not in the request URL.
            tracing::warn!(%error, "Could not load browser OIDC metadata");
            return unavailable();
        }
    };
    let verifier = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let Some(client_ip) = provider.client_ip(peer, &headers) else {
        return unavailable();
    };
    let Some(state) = remember(&browser.pending, client_ip, verifier, PENDING_TTL, 512) else {
        return unavailable();
    };
    let mut authorization = endpoints.authorization.clone();
    authorization.query_pairs_mut().extend_pairs([
        ("client_id", browser.client_id.as_str()),
        ("redirect_uri", browser.callback.as_str()),
        ("response_type", "code"),
        ("scope", browser.scopes.as_str()),
        ("state", &state.to_string()),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
    ]);
    let mut response = Redirect::to(authorization.as_str()).into_response();
    set_cookie(&mut response, PENDING_COOKIE, Some(state), PENDING_TTL);
    response
}

async fn exchange(
    provider: &Provider,
    browser: &Browser,
    code: &str,
    verifier: &str,
) -> Result<CodeExchange> {
    let endpoints = browser.endpoints(provider).await?;
    Ok(provider
        .client
        .post(endpoints.token.clone())
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", browser.callback.as_str()),
            ("client_id", browser.client_id.as_str()),
            ("client_secret", browser.client_secret.as_str()),
            ("code_verifier", verifier),
        ])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

async fn callback(
    State(provider): State<Provider>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(input): Query<Callback>,
) -> Response {
    let Some(browser) = provider.browser.as_deref() else {
        return unavailable();
    };
    let issuer_matches = input.iss.as_deref().map_or_else(
        || !provider.requires_callback_issuer(),
        |issuer| issuer == provider.issuer,
    );
    if !issuer_matches || cookie_id(&headers, PENDING_COOKIE) != Some(input.state) {
        return participant_error(
            StatusCode::BAD_REQUEST,
            "This callback does not match your Rua sign-in",
        );
    }
    let pending = browser
        .pending
        .lock()
        .ok()
        .and_then(|mut pending| pending.remove(&input.state));
    let Some(pending) = pending.filter(|pending| pending.until > Instant::now()) else {
        return participant_error(
            StatusCode::BAD_REQUEST,
            "This sign-in expired. Start again from Workspaces.",
        );
    };
    let Some(code) = input
        .code
        .filter(|code| !code.is_empty() && code.len() <= 4096)
    else {
        return Redirect::to(SIGN_IN).into_response();
    };
    let reservation = provider.reserve(peer, &headers);
    let Ok((global, peer_permit)) = reservation else {
        return participant_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many sign-in attempts. Try again.",
        );
    };
    let token = exchange(&provider, browser, &code, &pending.value).await;
    drop((global, peer_permit));
    let Ok(token) = token else {
        tracing::warn!("OIDC browser code exchange failed");
        return unavailable();
    };
    if !token.token_type.eq_ignore_ascii_case("bearer")
        || !valid_bearer(&token.access_token)
        || token.expires_in == 0
    {
        return unavailable();
    }
    let subject = match provider
        .check_token(peer, &headers, &token.access_token, &browser.client_id)
        .await
    {
        Ok(Some(Actor::Account { subject, .. })) => subject,
        Ok(_) => {
            return participant_error(
                StatusCode::FORBIDDEN,
                "The provider did not grant access to Rua Workspaces",
            );
        }
        Err(response) => return response,
    };
    let lifetime = Duration::from_secs(token.expires_in).min(SESSION_TTL);
    let Some(session) = remember(
        &browser.sessions,
        subject,
        token.access_token,
        lifetime,
        2048,
    ) else {
        return unavailable();
    };
    if let Some(previous) = cookie_id(&headers, SESSION_COOKIE)
        && let Ok(mut sessions) = browser.sessions.lock()
    {
        sessions.remove(&previous);
    }
    let mut response = Redirect::to("/workspaces").into_response();
    set_cookie(&mut response, SESSION_COOKIE, Some(session), lifetime);
    set_cookie(&mut response, PENDING_COOKIE, None, Duration::ZERO);
    response
}

async fn browser_actor(
    State(provider): State<Provider>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(browser) = provider.browser.as_deref() else {
        return unavailable();
    };
    if !request.method().is_safe() && !browser.same_origin(request.headers()) {
        return participant_error(
            StatusCode::FORBIDDEN,
            "Open Workspaces from its configured address",
        );
    }
    let session = cookie_id(request.headers(), SESSION_COOKIE);
    let token = session.and_then(|session| {
        browser
            .sessions
            .lock()
            .ok()?
            .get(&session)
            .filter(|entry| entry.until > Instant::now())
            .map(|entry| entry.value.clone())
    });
    if let Some(token) = token {
        match provider
            .check_token(peer, request.headers(), &token, &browser.client_id)
            .await
        {
            Ok(Some(actor)) => {
                request.extensions_mut().insert(actor);
                return next.run(request).await;
            }
            Ok(None) => {}
            Err(response) => return response,
        }
    }
    if let Some(session) = session
        && let Ok(mut sessions) = browser.sessions.lock()
    {
        sessions.remove(&session);
    }
    let mut response = Redirect::to(SIGN_IN).into_response();
    set_cookie(&mut response, SESSION_COOKIE, None, Duration::ZERO);
    response
}

async fn sign_out(State(provider): State<Provider>, headers: HeaderMap) -> Response {
    let Some(browser) = provider.browser.as_deref() else {
        return unavailable();
    };
    if !browser.same_origin(&headers) {
        return participant_error(
            StatusCode::FORBIDDEN,
            "Open Workspaces from its configured address",
        );
    }
    if let Ok(mut sessions) = browser.sessions.lock()
        && let Some(session) = cookie_id(&headers, SESSION_COOKIE)
    {
        sessions.remove(&session);
    }
    let mut response = Redirect::to(SIGN_IN).into_response();
    set_cookie(&mut response, SESSION_COOKIE, None, Duration::ZERO);
    response
}

pub(super) fn routes(state: Workspaces, provider: Provider) -> Router {
    dashboard::actions(state.postgres.is_none())
        .merge(tokens::routes(provider.token_issuer))
        .with_state(state)
        .layer(DefaultBodyLimit::max(4096))
        .route_layer(middleware::from_fn_with_state(
            provider.clone(),
            browser_actor,
        ))
        .route("/workspaces/styles.css", get(dashboard::styles))
        .route(
            SIGN_IN,
            get(show_sign_in).post(begin).with_state(provider.clone()),
        )
        .route(CALLBACK, get(callback).with_state(provider.clone()))
        .route("/workspaces/sign-out", post(sign_out).with_state(provider))
        .layer(middleware::from_fn(|request: Request, next: Next| async {
            let is_callback = request.uri().path() == CALLBACK;
            let mut response = next.run(request).await;
            response.headers_mut().insert(
                header::REFERRER_POLICY,
                HeaderValue::from_static(if is_callback {
                    "no-referrer"
                } else {
                    "strict-origin-when-cross-origin"
                }),
            );
            response
        }))
}

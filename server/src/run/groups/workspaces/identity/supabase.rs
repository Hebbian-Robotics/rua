use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, StatusCode, Url};
use serde::Deserialize;
use uuid::Uuid;

use super::{Audiences, provider_url};

#[derive(Clone)]
pub(super) struct Supabase {
    pub(super) origin: Url,
    user_url: Url,
    publishable_key: Option<String>,
}

#[derive(Deserialize)]
struct AccountClaims {
    iss: String,
    sub: Uuid,
    aud: Audiences,
    role: String,
    exp: u64,
    client_id: Option<String>,
}

#[derive(Deserialize)]
struct User {
    #[serde(alias = "id")]
    sub: Uuid,
}

impl Supabase {
    pub(super) fn new(issuer: &str, publishable_key: Option<String>) -> Result<Self> {
        let origin = provider_url(issuer)?;
        ensure!(
            origin.path() == "/auth/v1",
            "A Supabase issuer must end in /auth/v1"
        );
        ensure!(
            publishable_key
                .as_ref()
                .is_none_or(|key| key.starts_with("sb_publishable_")),
            "Expected a Supabase publishable key"
        );
        Ok(Self {
            publishable_key,
            user_url: origin.join("/auth/v1/oauth/userinfo")?,
            origin: origin.join("/")?,
        })
    }

    pub(super) async fn verify(
        &self,
        client: &Client,
        token: &str,
        issuer: &str,
        audience: &str,
        client_id: &str,
        allow_account_session: bool,
    ) -> Result<Option<(String, u64)>> {
        let mut segments = token.split('.');
        let claims = segments
            .by_ref()
            .nth(1)
            .filter(|_| segments.next().is_some() && segments.next().is_none())
            .and_then(|payload| URL_SAFE_NO_PAD.decode(payload).ok())
            .and_then(|payload| serde_json::from_slice::<AccountClaims>(&payload).ok());
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let Some(claims) = claims.filter(|claims| {
            claims.iss == issuer
                && claims.aud.includes(audience)
                && claims.role == "authenticated"
                && claims.exp > now
        }) else {
            return Ok(None);
        };

        // INVARIANT: JWT claims only filter candidates. Supabase authenticates the original token.
        let destination = match claims.client_id.as_deref() {
            Some(received) if received == client_id => self.user_url.clone(),
            None if allow_account_session && self.publishable_key.is_some() => {
                self.origin.join("/auth/v1/user")?
            }
            _ => return Ok(None),
        };
        let mut request = client.get(destination).bearer_auth(token);
        if let Some(key) = &self.publishable_key {
            request = request.header("apikey", key);
        }
        let response = request.send().await?;
        if matches!(
            response.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ) {
            return Ok(None);
        }
        let user: User = response.error_for_status()?.json().await?;
        Ok((user.sub == claims.sub).then(|| (user.sub.to_string(), claims.exp)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, header};
    use axum::response::IntoResponse;
    use axum::{Json, Router, routing::get};
    use serde_json::json;

    #[tokio::test]
    async fn only_supabase_verified_credentials_become_workspace_accounts() -> Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = Url::parse(&format!("http://{}", listener.local_addr()?))?;
        let issuer = origin.join("/auth/v1")?;
        let user_id = Uuid::new_v4();
        let expiration = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 60;
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json!({
            "iss": issuer.as_str(),
            "sub": user_id,
            "aud": "authenticated",
            "role": "authenticated",
            "client_id": "cli",
            "exp": expiration,
        }))?);
        let valid = format!("header.{payload}.verified");
        let expected = format!("Bearer {valid}");
        let router = Router::new().route(
            "/auth/v1/oauth/userinfo",
            get(move |headers: HeaderMap| async move {
                if headers
                    .get(header::AUTHORIZATION)
                    .is_some_and(|provided| provided == &expected)
                {
                    return Json(json!({ "sub": user_id })).into_response();
                }
                StatusCode::UNAUTHORIZED.into_response()
            }),
        );
        let fixture = tokio::spawn(async move { axum::serve(listener, router).await });
        let provider = Supabase {
            publishable_key: None,
            user_url: origin.join("/auth/v1/oauth/userinfo")?,
            origin,
        };
        let client = Client::new();
        let verify = |token, client_id| {
            provider.verify(
                &client,
                token,
                issuer.as_str(),
                "authenticated",
                client_id,
                true,
            )
        };
        assert_eq!(
            verify(&valid, "cli").await?,
            Some((user_id.to_string(), expiration))
        );
        assert_eq!(verify(&valid, "browser").await?, None);
        let forged = format!("header.{payload}.forged");
        assert_eq!(verify(&forged, "cli").await?, None);
        fixture.abort();
        Ok(())
    }
}

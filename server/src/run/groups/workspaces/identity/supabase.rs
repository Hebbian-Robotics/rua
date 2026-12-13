use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, StatusCode, Url};
use serde::Deserialize;
use uuid::Uuid;

use super::{Audiences, provider_url};

#[derive(Clone)]
pub(super) struct Supabase {
    pub(super) origin: Url,
    user_url: Url,
    publishable_key: String,
}

#[derive(Deserialize)]
struct AccountClaims {
    iss: String,
    sub: Uuid,
    aud: Audiences,
    role: String,
    exp: u64,
    client_id: String,
}

#[derive(Deserialize)]
struct User {
    id: Uuid,
}

impl Supabase {
    pub(super) fn from_environment(issuer: &str) -> Result<Self> {
        let origin = provider_url(issuer)?;
        ensure!(
            origin.path() == "/auth/v1",
            "A Supabase issuer must end in /auth/v1"
        );
        let publishable_key = std::env::var("RUA_WORKSPACE_SUPABASE_PUBLISHABLE_KEY")
            .context("Set RUA_WORKSPACE_SUPABASE_PUBLISHABLE_KEY")?;
        ensure!(
            publishable_key.starts_with("sb_publishable_"),
            "Use a Supabase publishable API key"
        );
        Ok(Self {
            user_url: origin.join("/auth/v1/user")?,
            origin: origin.join("/")?,
            publishable_key,
        })
    }

    pub(super) async fn verify(
        &self,
        client: &Client,
        token: &str,
        issuer: &str,
        audience: &str,
        client_id: &str,
    ) -> Result<Option<String>> {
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
                && claims.client_id == client_id
                && claims.exp > now
        }) else {
            return Ok(None);
        };

        // INVARIANT: JWT claims only filter candidates. Supabase authenticates the original token.
        let response = client
            .get(self.user_url.clone())
            .header("apikey", &self.publishable_key)
            .bearer_auth(token)
            .send()
            .await?;
        if matches!(
            response.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ) {
            return Ok(None);
        }
        let user: User = response.error_for_status()?.json().await?;
        Ok((user.id == claims.sub).then(|| user.id.to_string()))
    }
}

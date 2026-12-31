use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{RequestBuilder, StatusCode};
use serde::{Deserialize, de::DeserializeOwned};

#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum Audiences {
    One(String),
    Many(Vec<String>),
}

impl Audiences {
    pub(crate) fn includes(&self, required: &str) -> bool {
        match self {
            Self::One(value) => value == required,
            Self::Many(values) => values.iter().any(|value| value == required),
        }
    }
}

#[derive(Deserialize)]
pub struct UserInfoClaims<Additional> {
    iss: String,
    aud: Audiences,
    nbf: Option<u64>,
    #[serde(rename = "sub")]
    pub subject: String,
    #[serde(rename = "exp")]
    pub expires_at: u64,
    pub client_id: Option<String>,
    #[serde(flatten)]
    pub additional: Additional,
}

pub struct UserInfoToken<'a, Additional> {
    bearer: &'a str,
    claims: UserInfoClaims<Additional>,
}

impl<'a, Additional: DeserializeOwned> UserInfoToken<'a, Additional> {
    #[must_use]
    pub fn parse(bearer: &'a str, issuer: &str, audience: &str) -> Option<Self> {
        let (header, signed) = bearer.split_once('.')?;
        let (payload, signature) = signed.split_once('.')?;
        if header.is_empty() || signature.is_empty() || signature.contains('.') {
            return None;
        }
        let decoded = URL_SAFE_NO_PAD.decode(payload).ok()?;
        let claims: UserInfoClaims<Additional> = serde_json::from_slice(&decoded).ok()?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        (claims.iss == issuer
            && claims.aud.includes(audience)
            && !claims.subject.trim().is_empty()
            && claims.expires_at > now
            && claims.nbf.is_none_or(|start| start <= now))
        .then_some(Self { bearer, claims })
    }

    // INVARIANT: Only for routing to a configured endpoint. The claims are untrusted.
    pub fn has_client_id(&self) -> bool {
        self.claims.client_id.is_some()
    }

    // INVARIANT: The issuer must validate the entire signed JWT as an access token
    // before returning the authenticated subject for this exact bearer.
    pub async fn verify(
        self,
        request: RequestBuilder,
        subject_field: &str,
    ) -> Result<Option<UserInfoClaims<Additional>>> {
        let response = request.bearer_auth(self.bearer).send().await?;
        match response.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Ok(None),
            status => ensure!(status == StatusCode::OK, "UserInfo returned {status}"),
        }
        let user: serde_json::Value = response.json().await?;
        let subject = user.get(subject_field).and_then(serde_json::Value::as_str);
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        Ok(
            (subject == Some(self.claims.subject.as_str()) && self.claims.expires_at > now)
                .then_some(self.claims),
        )
    }
}

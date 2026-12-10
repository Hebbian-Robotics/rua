//! Account-scoped discovery through a hosted RUA gateway.

use std::time::Duration;

use reqwest::{Method, Url};
use serde::{Deserialize, Serialize};

use crate::authentication::ServerAuthentication;
use crate::error::{Error, Result};
use crate::transport::endpoint;

/// An arm assigned to one of the signed-in user's workspaces.
#[derive(Debug, Deserialize, Serialize)]
pub struct AssignedArm {
    pub id: String,
    pub workspace_id: uuid::Uuid,
    pub name: String,
}

#[derive(Deserialize)]
struct ArmList {
    arms: Vec<AssignedArm>,
}

/// List the arms the bearer credential can access on the hosted gateway.
///
/// Loopback HTTP is available for local development.
///
/// # Errors
///
/// Returns an error if the origin or credential is invalid, the gateway
/// rejects the request, or the assignment response cannot be read.
pub async fn list_assigned_arms(api_origin: &str, bearer: &str) -> Result<Vec<AssignedArm>> {
    let origin = parse_origin(api_origin)?;
    let auth = ServerAuthentication::new(&origin, Some(bearer))?;
    let client = auth
        .configure(reqwest::Client::builder().timeout(Duration::from_secs(10)))
        .build()?;
    let url = endpoint(origin.as_str(), &["v1", "arm-assignments"])?;
    let response = auth
        .request(&client, Method::GET, url)
        .await?
        .send()
        .await?;
    if !response.status().is_success() {
        return Err(Error::Http {
            status: response.status().as_u16(),
            body: if response.status() == reqwest::StatusCode::UNAUTHORIZED {
                "Sign in to RUA to list assigned arms".into()
            } else {
                "The hosted gateway could not list assigned arms".into()
            },
        });
    }
    Ok(response.json::<ArmList>().await?.arms)
}

/// Validate a hosted HTTPS origin. Loopback HTTP is accepted for development.
///
/// # Errors
///
/// Returns an error if the origin contains credentials, a non-root path, a
/// query, a fragment, or an unsupported scheme.
pub fn parse_origin(value: &str) -> Result<Url> {
    let origin =
        Url::parse(value).map_err(|_| Error::Connection("invalid hosted RUA API origin".into()))?;
    let supported_scheme = match origin.scheme() {
        "https" => origin.host().is_some(),
        "http" => origin
            .host_str()
            .is_some_and(|host| matches!(host, "localhost" | "127.0.0.1" | "[::1]")),
        _ => false,
    };
    if !supported_scheme || origin.as_str() != format!("{}/", origin.origin().ascii_serialization())
    {
        return Err(Error::Connection(
            "hosted RUA API origin must use HTTPS or loopback HTTP without a path".into(),
        ));
    }
    Ok(origin)
}

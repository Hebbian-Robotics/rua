//! Validate login and discovery endpoints.

use reqwest::Url;

use crate::error::{Error, Result};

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

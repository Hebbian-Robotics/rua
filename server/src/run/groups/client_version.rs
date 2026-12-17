use super::participant_error;
use anyhow::{Context, Result};
use axum::{
    Router,
    extract::{Request, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::Response,
};
use semver::Version;

pub(super) fn minimum() -> Result<Option<Version>> {
    std::env::var_os("RUA_MIN_CLIENT_VERSION")
        .map(|value| Version::parse(&value.to_string_lossy()))
        .transpose()
        .context("RUA_MIN_CLIENT_VERSION must be a semantic version such as 1.2.3")
}

pub(super) fn protect<S: Clone + Send + Sync + 'static>(
    routes: Router<S>,
    minimum: Option<Version>,
) -> Router<S> {
    match minimum {
        Some(version) => routes.route_layer(middleware::from_fn_with_state(version, enforce)),
        None => routes,
    }
}

fn supported(headers: &HeaderMap, minimum: &Version) -> bool {
    headers
        .get("x-rua-client-version")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| Version::parse(value).ok())
        .is_some_and(|client| !client.cmp_precedence(minimum).is_lt())
}

async fn enforce(State(minimum): State<Version>, request: Request, next: Next) -> Response {
    if supported(request.headers(), &minimum) {
        return next.run(request).await;
    }
    participant_error(
        StatusCode::BAD_REQUEST,
        &format!(
            "This server requires RUA client {minimum} or newer. Run rua update or upgrade your SDK. Custom clients must send X-Rua-Client-Version."
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_a_supported_release_including_for_unversioned_clients() {
        let minimum = Version::new(0, 10, 0);
        let mut headers = HeaderMap::new();
        assert!(!supported(&headers, &minimum));
        for (version, allowed) in [
            ("invalid", false),
            ("0.9.99", false),
            ("0.10.0-rc.1", false),
            ("0.10.0", true),
            ("0.10.0+local", true),
            ("0.11.0", true),
        ] {
            headers.insert(
                "x-rua-client-version",
                axum::http::HeaderValue::from_static(version),
            );
            assert_eq!(supported(&headers, &minimum), allowed, "{version}");
        }
    }
}

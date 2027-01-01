use std::sync::Arc;

use axum::Router;
use axum::extract::Request;
use axum::http::header;
use axum::middleware::{self, Next};
use axum::routing::get;

use super::Workspaces;
use super::identity::{
    ApiCredentials, Provider, authenticate, limit_public_requests, profile, with_sign_in_discovery,
};

fn mcp_routes(provider: &Provider, state: &Workspaces) -> Router<Workspaces> {
    let endpoint = super::mcp::routes(state, Some(provider.clone())).route_layer(
        middleware::from_fn_with_state(
            (
                provider.clone(),
                Arc::new(ApiCredentials::SignInOrApiToken(state.clone())),
            ),
            authenticate,
        ),
    );
    if provider.accepts_connected_apps() {
        with_sign_in_discovery(endpoint, provider)
    } else {
        endpoint
    }
}

pub(super) fn routes(
    provider: Provider,
    state: Workspaces,
    minimum: Option<semver::Version>,
    enrollment: Option<Arc<crate::run::enrollment::EnrollmentPool>>,
) -> Router {
    let robots = super::robot_routes(Some(provider.clone()), minimum).route_layer(
        middleware::from_fn_with_state(
            (
                provider.clone(),
                Arc::new(ApiCredentials::SignInOrApiToken(state.clone())),
            ),
            authenticate,
        ),
    );
    let api =
        super::account_routes(provider.token_issuer(), enrollment)
            .route_layer(middleware::from_fn_with_state(
                (provider.clone(), Arc::new(ApiCredentials::SignIn)),
                authenticate,
            ))
            .merge(robots)
            .merge(mcp_routes(&provider, &state))
            .merge(super::recordings::download_routes().route_layer(
                middleware::from_fn_with_state(provider.clone(), limit_public_requests),
            ))
            .with_state(state)
            .route("/rua-cloud.json", get(profile).with_state(provider));
    api.layer(middleware::from_fn(
        |request: Request, next: Next| async move {
            let mut response = next.run(request).await;
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            response
        },
    ))
}

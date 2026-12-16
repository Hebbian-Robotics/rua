use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router, middleware};
use hebbian_contracts::{
    ControllerFleetStatus, ControllerProvisioning, ControllerProvisioningRevision, Identifier,
};

use super::{Problem, Result, authorize, management_token, single};
use crate::run::Management;
use crate::run::fleet::FleetStatus;

struct ProvisioningApi {
    store: Arc<dyn Management>,
    status: Arc<FleetStatus>,
}

// WHY: Provisioning is a fleet record, apart from /v1/controllers/{id}, which
// serves only a controller that is running.
pub(in crate::run) fn routes(
    store: &Arc<dyn Management>,
    status: Arc<FleetStatus>,
) -> anyhow::Result<Router> {
    let api = Arc::new(ProvisioningApi {
        store: Arc::clone(store),
        status,
    });
    Ok(Router::new()
        .route("/v1/fleet/controllers", get(list))
        .route(
            "/v1/fleet/controllers/{controller_id}",
            get(read).put(replace).delete(retire),
        )
        .with_state(api)
        .route_layer(middleware::from_fn_with_state(
            management_token()?,
            authorize,
        )))
}

fn controller_id(raw: String) -> Result<Identifier> {
    Identifier::try_from(raw).map_err(|detail| Problem(StatusCode::BAD_REQUEST, detail))
}

fn stored(error: &anyhow::Error) -> Problem {
    use crate::serve::ConfigurationDenial;
    match error.downcast_ref::<ConfigurationDenial>() {
        Some(ConfigurationDenial::Stale) => Problem::stale(),
        Some(ConfigurationDenial::Forbidden) => Problem(
            StatusCode::FORBIDDEN,
            "The operator cannot provision this controller".into(),
        ),
        Some(ConfigurationDenial::Occupied) => {
            Problem::blocked("A retired controller never runs again. Provision a new name.")
        }
        Some(ConfigurationDenial::InvalidBinding) => Problem::blocked(error.to_string()),
        None => Problem::unavailable(),
    }
}

fn tagged(record: &ControllerProvisioningRevision) -> Response {
    let mut response = Json(record).into_response();
    if let Ok(etag) = HeaderValue::try_from(format!("\"{}\"", record.revision)) {
        response.headers_mut().insert(header::ETAG, etag);
    }
    response
}

async fn blocking<Value: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<Value> + Send + 'static,
) -> Result<Value> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| Problem::unavailable())?
        .map_err(|error| stored(&error))
}

async fn list(State(api): State<Arc<ProvisioningApi>>) -> Result<Json<ControllerFleetStatus>> {
    let store = Arc::clone(&api.store);
    let fleet = blocking(move || store.list_controllers()).await?;
    Ok(Json(api.status.report(fleet)))
}

async fn read(
    State(api): State<Arc<ProvisioningApi>>,
    Path(raw): Path<String>,
) -> Result<Response> {
    let controller = controller_id(raw)?;
    let store = Arc::clone(&api.store);
    blocking(move || store.read_controller(&controller))
        .await?
        .map(|record| tagged(&record))
        .ok_or_else(|| Problem(StatusCode::NOT_FOUND, "No such controller".into()))
}

// WHY: If-None-Match: * provisions a new controller; If-Match replaces the
// revision the operator read, so two edits never overwrite each other.
async fn replace(
    State(api): State<Arc<ProvisioningApi>>,
    Path(raw): Path<String>,
    headers: HeaderMap,
    Json(provisioning): Json<ControllerProvisioning>,
) -> Result<Response> {
    let controller = controller_id(raw)?;
    provisioning.validate().map_err(Problem::blocked)?;
    let expected = if single(&headers, "if-none-match")? == Some("*") {
        0
    } else {
        super::Conditions::revision(&headers)?
    };
    let proof = single(&headers, "x-rua-operator-proof")?.map(str::to_owned);
    let store = Arc::clone(&api.store);
    let saved = blocking(move || {
        store.commit_controller(&controller, expected, &provisioning, proof.as_deref())
    })
    .await?;
    let status = if expected == 0 {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, tagged(&saved)).into_response())
}

async fn retire(
    State(api): State<Arc<ProvisioningApi>>,
    Path(raw): Path<String>,
    headers: HeaderMap,
) -> Result<Response> {
    let controller = controller_id(raw)?;
    let expected = super::Conditions::revision(&headers)?;
    let proof = single(&headers, "x-rua-operator-proof")?.map(str::to_owned);
    let store = Arc::clone(&api.store);
    let retired =
        blocking(move || store.retire_controller(&controller, expected, proof.as_deref())).await?;
    Ok(tagged(&retired))
}

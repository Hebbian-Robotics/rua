use std::collections::BTreeSet;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router, middleware};
use hebbian_contracts::{CameraId, CameraRecord, CameraRevision};

use super::{Problem, Result, authorize, management_token, single};
use crate::run::Management;

struct CameraApi {
    store: Arc<dyn Management>,
    // INVARIANT: Publishers and robot links may name only controllers this
    // server provisions; robot = controller.
    controllers: BTreeSet<String>,
}

pub(in crate::run) fn routes(
    store: &Arc<dyn Management>,
    controllers: BTreeSet<String>,
) -> anyhow::Result<Router> {
    let cameras = Arc::new(CameraApi {
        store: Arc::clone(store),
        controllers,
    });
    Ok(Router::new()
        .route("/v1/cameras", get(list).post(create))
        .route("/v1/cameras/{camera_id}", get(read).put(replace))
        .route(
            "/v1/cameras/{camera_id}/revisions/{revision}",
            get(read_revision),
        )
        .with_state(cameras)
        .route_layer(middleware::from_fn_with_state(
            management_token()?,
            authorize,
        )))
}

fn camera_id(raw: String) -> Result<CameraId> {
    CameraId::try_from(raw).map_err(|detail| Problem(StatusCode::BAD_REQUEST, detail))
}

fn stored(error: &anyhow::Error) -> Problem {
    use crate::serve::ConfigurationDenial;
    match error.downcast_ref::<ConfigurationDenial>() {
        Some(ConfigurationDenial::Stale) => Problem::stale(),
        Some(ConfigurationDenial::Forbidden) => Problem(
            StatusCode::FORBIDDEN,
            "The operator cannot modify this camera".into(),
        ),
        Some(ConfigurationDenial::InvalidBinding | ConfigurationDenial::Occupied) => {
            Problem::blocked(error.to_string())
        }
        None => Problem(StatusCode::NOT_FOUND, "Camera unavailable".into()),
    }
}

fn tagged(revision: &CameraRevision) -> Response {
    let mut response = Json(revision).into_response();
    if let Ok(etag) = HeaderValue::try_from(format!("\"{}\"", revision.revision)) {
        response.headers_mut().insert(header::ETAG, etag);
    }
    response
}

impl CameraApi {
    fn check(&self, camera: &CameraRecord) -> Result<()> {
        let unknown = camera
            .publisher
            .iter()
            .map(hebbian_contracts::CameraPublisher::controller)
            .chain(camera.robots.keys().map(String::as_str))
            .find(|controller| !self.controllers.contains(*controller));
        match unknown {
            Some(controller) => Err(Problem::blocked(format!(
                "{controller} is not a controller on this server"
            ))),
            None => Ok(()),
        }
    }
}

async fn list(State(cameras): State<Arc<CameraApi>>) -> Result<Json<Vec<CameraRevision>>> {
    let store = Arc::clone(&cameras.store);
    tokio::task::spawn_blocking(move || store.list_cameras())
        .await
        .map_err(|_| Problem::unavailable())?
        .map(Json)
        .map_err(|_| Problem::unavailable())
}

async fn create(
    State(cameras): State<Arc<CameraApi>>,
    headers: HeaderMap,
    Json(camera): Json<CameraRecord>,
) -> Result<Response> {
    cameras.check(&camera)?;
    let id = camera_id(uuid::Uuid::new_v4().to_string())?;
    let proof = single(&headers, "x-rua-operator-proof")?.map(str::to_owned);
    let store = Arc::clone(&cameras.store);
    let created =
        tokio::task::spawn_blocking(move || store.commit_camera(&id, 0, &camera, proof.as_deref()))
            .await
            .map_err(|_| Problem::unavailable())?
            .map_err(|error| stored(&error))?;
    Ok((StatusCode::CREATED, tagged(&created)).into_response())
}

async fn read(State(cameras): State<Arc<CameraApi>>, Path(raw): Path<String>) -> Result<Response> {
    let id = camera_id(raw)?;
    let store = Arc::clone(&cameras.store);
    let camera = tokio::task::spawn_blocking(move || store.read_camera(&id))
        .await
        .map_err(|_| Problem::unavailable())?
        .map_err(|error| stored(&error))?;
    Ok(tagged(&camera))
}

async fn read_revision(
    State(cameras): State<Arc<CameraApi>>,
    Path((raw, revision)): Path<(String, u64)>,
) -> Result<Json<CameraRevision>> {
    let id = camera_id(raw)?;
    let store = Arc::clone(&cameras.store);
    tokio::task::spawn_blocking(move || store.read_camera_revision(&id, revision))
        .await
        .map_err(|_| Problem::unavailable())?
        .map(Json)
        .map_err(|error| stored(&error))
}

async fn replace(
    State(cameras): State<Arc<CameraApi>>,
    Path(raw): Path<String>,
    headers: HeaderMap,
    Json(camera): Json<CameraRecord>,
) -> Result<Response> {
    let id = camera_id(raw)?;
    cameras.check(&camera)?;
    let expected = super::Conditions::revision(&headers)?;
    let proof = single(&headers, "x-rua-operator-proof")?.map(str::to_owned);
    let store = Arc::clone(&cameras.store);
    let saved = tokio::task::spawn_blocking(move || {
        store.commit_camera(&id, expected, &camera, proof.as_deref())
    })
    .await
    .map_err(|_| Problem::unavailable())?
    .map_err(|error| stored(&error))?;
    Ok(tagged(&saved))
}

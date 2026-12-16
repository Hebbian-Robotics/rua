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
use crate::run::groups::{CameraRefresh, Group};

struct CameraApi {
    store: Arc<dyn Management>,
    groups: Vec<Arc<Group>>,
    // INVARIANT: Publishers and robot links may name only controllers this
    // server provisions; robot = controller.
    controllers: BTreeSet<String>,
}

pub(in crate::run) fn routes(
    store: &Arc<dyn Management>,
    groups: Vec<Arc<Group>>,
) -> anyhow::Result<Router> {
    let controllers = groups.iter().map(|group| group.id().to_owned()).collect();
    let cameras = Arc::new(CameraApi {
        store: Arc::clone(store),
        groups,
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

// WHY: A saved camera reaches some controllers later. Name them so the
// operator knows which ones still run the previous camera setup.
fn written((revision, deferred): (CameraRevision, Vec<String>)) -> Response {
    let mut response = tagged(&revision);
    if !deferred.is_empty()
        && let Ok(value) = HeaderValue::try_from(deferred.join(","))
    {
        response
            .headers_mut()
            .insert("x-rua-deferred-controllers", value);
    }
    response
}

impl CameraApi {
    fn commit_and_apply(
        &self,
        id: &CameraId,
        expected: u64,
        camera: &CameraRecord,
        proof: Option<&str>,
    ) -> anyhow::Result<(CameraRevision, Vec<String>)> {
        // INVARIANT: Camera names are unique: they name the track and the media room.
        let taken = self
            .store
            .list_cameras()?
            .iter()
            .any(|other| other.id != *id && other.camera.name == camera.name);
        if taken {
            return Err(anyhow::Error::new(
                crate::serve::ConfigurationDenial::Occupied,
            ));
        }
        let previous_publisher = self
            .store
            .read_camera(id)
            .ok()
            .and_then(|previous| previous.camera.publisher)
            .map(|publisher| publisher.controller().to_owned());
        let saved = self.store.commit_camera(id, expected, camera, proof)?;
        // INVARIANT: The previous publisher's controller applies the change first.
        // It revokes the old publisher before another controller can grant the
        // same camera identity to a new one.
        let mut groups: Vec<_> = self.groups.iter().collect();
        groups.sort_by_key(|group| Some(group.id()) != previous_publisher.as_deref());
        // WHY: The camera is saved even when a controller cannot take the change
        // now; the response names those controllers.
        let deferred = groups
            .into_iter()
            .filter(|group| match group.refresh_cameras() {
                Ok(outcome) => outcome == CameraRefresh::Deferred,
                Err(error) => {
                    tracing::warn!(group = group.id(), %error, "Could not apply a camera change");
                    true
                }
            })
            .map(|group| group.id().to_owned())
            .collect();
        Ok((saved, deferred))
    }

    fn check(&self, camera: &CameraRecord) -> Result<()> {
        let unknown = camera
            .publisher
            .iter()
            .map(hebbian_contracts::CameraPublisher::controller)
            .chain(camera.robots.iter().map(String::as_str))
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
    let api = Arc::clone(&cameras);
    let created = tokio::task::spawn_blocking(move || {
        api.commit_and_apply(&id, 0, &camera, proof.as_deref())
    })
    .await
    .map_err(|_| Problem::unavailable())?
    .map_err(|error| stored(&error))?;
    Ok((StatusCode::CREATED, written(created)).into_response())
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
    // WHY: A gateway that binds an operator proof to a camera's ID must choose
    // that ID itself, so creation at a known ID uses the standard precondition.
    let expected = if single(&headers, "if-none-match")? == Some("*") {
        0
    } else {
        super::Conditions::revision(&headers)?
    };
    let proof = single(&headers, "x-rua-operator-proof")?.map(str::to_owned);
    let api = Arc::clone(&cameras);
    let saved = tokio::task::spawn_blocking(move || {
        api.commit_and_apply(&id, expected, &camera, proof.as_deref())
    })
    .await
    .map_err(|_| Problem::unavailable())?
    .map_err(|error| stored(&error))?;
    Ok(written(saved))
}

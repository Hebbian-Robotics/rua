mod workspaces;

use crate::workspace_catalog::{
    WorkspaceCatalogFactory, WorkspaceIdentityFactory, participant_error,
};

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use hebbian_contracts::{ArmDescriptor, ConfigurationRevision, ControllerDescriptor};
use hebbian_rua_core::runtime::{self, AssignmentCheck, JobRuntime};
use hebbian_rua_core::server_api::health_routes;
use hebbian_rua_server::web;
use tokio::runtime::Handle;
use tokio::sync::{RwLock, RwLockWriteGuard, watch};
use tower::ServiceExt;

use super::{ApiDeployment, ControllerActivation, Management, RunningApi, management};
use crate::media::{MediaPlan, MediaSupervisor};

pub(super) struct Group {
    provisioned: Vec<ControllerDescriptor>,
    pub(super) current: RwLock<Option<Installed>>,
    pub(super) maintenance: Arc<management::Maintenance>,
    pub(super) shutdown_requested: Arc<AtomicBool>,
    pub(super) runtime: Handle,
    source: Option<(Arc<dyn Management>, String)>,
    draining: tokio::sync::watch::Sender<()>,
    telemetry: web::TelemetrySource,
    capabilities: web::MediaCapabilities,
    recording_archive: Option<crate::RecordingArchiveFactory>,
}

pub(super) struct Installed {
    pub(super) revision: Option<ConfigurationRevision>,
    pub(super) api: RunningApi,
    pub(super) mounted: web::Mounted,
    pub(super) job_runtime: Arc<JobRuntime>,
    pub(super) authority: Arc<Authority>,
    media: Option<MediaSupervisor>,
    routes: Router,
}

struct PendingInstallation {
    installed: Installed,
    publication: watch::Sender<bool>,
}

impl PendingInstallation {
    fn publish(self, mut current: RwLockWriteGuard<'_, Option<Installed>>) {
        *current = Some(self.installed);
        // INVARIANT: The assignment check must be able to read the published
        // installation before the first waiting controller is released.
        drop(current);
        self.publication.send_replace(true);
    }
}

#[derive(Default, PartialEq)]
enum Assignment {
    #[default]
    Current,
    Unconfirmed,
    Superseded,
}

#[derive(Default)]
pub(super) struct Authority(std::sync::Mutex<Assignment>);

impl Authority {
    fn state(&self) -> std::sync::MutexGuard<'_, Assignment> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn current(&self) -> bool {
        *self.state() == Assignment::Current
    }

    pub(super) fn lose_confirmation(&self) {
        let mut state = self.state();
        if *state == Assignment::Current {
            *state = Assignment::Unconfirmed;
        }
    }

    // INVARIANT: Reads can complete out of order. Once superseded, this
    // assignment cannot regain authority from an earlier matching response.
    fn observe(&self, matches: bool) -> bool {
        let mut state = self.state();
        if !matches && *state != Assignment::Superseded {
            *state = Assignment::Superseded;
            return true;
        } else if *state == Assignment::Unconfirmed {
            *state = Assignment::Current;
        }
        false
    }
}

#[cfg(test)]
#[test]
fn earlier_observations_cannot_restore_a_superseded_assignment() {
    let authority = Authority::default();
    authority.lose_confirmation();
    assert!(!authority.current());
    authority.observe(true);
    assert!(authority.current());
    authority.observe(false);
    authority.lose_confirmation();
    authority.observe(true);
    assert!(!authority.current());
}

impl Installed {
    pub(super) fn can_retain_controller(
        &self,
        previous: &ConfigurationRevision,
        target: &hebbian_contracts::GroupConfiguration,
    ) -> bool {
        self.authority.current()
            && management::installed_matches(self, previous)
            && previous.configuration.same_controller(target)
    }

    pub(super) fn observe_assignment(&self, matches: bool) {
        if self.authority.observe(matches) {
            self.job_runtime.invalidate_assignment();
            self.mounted.recording.close_admission();
            self.mounted.recording.mark_controller_interruption();
            self.mounted.recording.stop_recording();
        }
    }

    fn start(
        group: &Arc<Group>,
        mut deployment: ApiDeployment,
        revision: Option<ConfigurationRevision>,
        retained: Option<(
            MediaSupervisor,
            hebbian_rua_server::media_status::MediaStatus,
        )>,
    ) -> Result<PendingInstallation> {
        if let Some((_, status)) = &retained {
            deployment.web.media_status = status.clone();
        }
        let authority = Arc::new(Authority::default());
        let (publication, published) = watch::channel(false);
        let parked = revision
            .as_ref()
            .is_some_and(|current| current.configuration.parked);
        let activation = revision.as_ref().map(|current| {
            let assigned = Arc::clone(&authority);
            let group = Arc::downgrade(group);
            ControllerActivation {
                revision: current.revision,
                published,
                check: Arc::new(move || {
                    if parked {
                        return Err("The controller is intentionally parked");
                    }
                    group
                        .upgrade()
                        .ok_or(ASSIGNMENT_UNAVAILABLE)?
                        .confirm(&assigned)
                }),
            }
        });
        let api = RunningApi::start(
            deployment,
            parked,
            activation.as_ref(),
            group.recording_archive.as_ref(),
        )?;
        let (routes, mounted, job_runtime) = api.mount(
            &group.runtime,
            group.telemetry.clone(),
            group.capabilities.clone(),
            activation.as_ref().map(|active| &active.check),
        )?;
        if let Some(activation) = activation {
            let check = activation.check;
            let maintenance = Arc::clone(&group.maintenance);
            let admitting: AssignmentCheck = Arc::new(move || {
                check()?;
                if maintenance.remaining().is_some() {
                    return Err("The controller is reserved for maintenance");
                }
                Ok(())
            });
            mounted
                .recording
                .require_authorization(Arc::clone(&admitting));
            let supervisor = api
                .controllers
                .supervisors
                .values()
                .next()
                .context("Missing managed controller")?;
            let online = supervisor.availability_reader();
            job_runtime.require_live_assignment(Arc::new(move || {
                admitting()?;
                online()
                    .then_some(())
                    .ok_or("Waiting for the assigned controller to connect")
            }));
        }
        let mut installed = Self {
            revision,
            api,
            mounted,
            job_runtime,
            authority,
            media: retained.map(|(media, _)| media),
            routes,
        };
        installed.ensure_media(group);
        Ok(PendingInstallation {
            installed,
            publication,
        })
    }

    fn ensure_media(&mut self, group: &Group) {
        if self.media.is_none()
            && !self
                .revision
                .as_ref()
                .is_some_and(|active| active.configuration.parked)
        {
            self.media = Some(MediaSupervisor::start(
                &group.runtime,
                &self.api.media,
                &group.telemetry,
                &self.api.web.media_status,
                group.capabilities.remote_cameras(),
            ));
        }
    }

    fn stop_media(&mut self, runtime: &Handle) {
        if let Some(media) = self.media.take() {
            runtime.block_on(media.shutdown());
        }
    }

    fn retire(
        mut self,
        runtime: &Handle,
        replacing_until_shutdown: Option<&AtomicBool>,
    ) -> Result<()> {
        self.authority.observe(false);
        self.mounted.revoke_shared_camera_grants();
        self.job_runtime.retire();
        let retired = self.api.controllers.join(replacing_until_shutdown);
        runtime.block_on(self.mounted.recording.shutdown());
        self.stop_media(runtime);
        retired
    }
}

const ASSIGNMENT_UNAVAILABLE: &str = "Waiting for the current controller configuration";

impl Group {
    pub(super) fn same_media_service(&self, current: &MediaPlan, target: &MediaPlan) -> bool {
        current.same_service(target, self.capabilities.remote_cameras())
    }

    fn provisioned_controller(&self) -> Option<ControllerDescriptor> {
        let [controller] = self.provisioned.as_slice() else {
            return None;
        };
        let mut controller = controller.clone();
        if let Some((management, id)) = &self.source {
            controller.arm_ids = management.provisioned_arms(id);
            controller.arm_ids.sort_unstable();
        }
        Some(controller)
    }

    // INVARIANT: A store lookup can outlive a replacement or a camera-only edit.
    // Compare the exact installation and revision on both sides of the read.
    fn confirm(&self, authority: &Arc<Authority>) -> Result<(), &'static str> {
        if self.shutdown_requested.load(Ordering::Acquire) {
            return Err(ASSIGNMENT_UNAVAILABLE);
        }
        let (store, id) = self.source.as_ref().ok_or(ASSIGNMENT_UNAVAILABLE)?;
        let expected = {
            let current = self
                .current
                .try_read()
                .map_err(|_| ASSIGNMENT_UNAVAILABLE)?;
            current
                .as_ref()
                .filter(|active| Arc::ptr_eq(&active.authority, authority))
                .and_then(|active| active.revision.as_ref())
                .map(|applied| applied.revision)
                .ok_or(ASSIGNMENT_UNAVAILABLE)?
        };
        let desired = store.read(id).map_err(|_| ASSIGNMENT_UNAVAILABLE)?;
        let current = self
            .current
            .try_read()
            .map_err(|_| ASSIGNMENT_UNAVAILABLE)?;
        let active = current
            .as_ref()
            .filter(|active| Arc::ptr_eq(&active.authority, authority))
            .filter(|active| {
                active
                    .revision
                    .as_ref()
                    .is_some_and(|applied| applied.revision == expected)
            })
            .ok_or(ASSIGNMENT_UNAVAILABLE)?;
        active.observe_assignment(management::installed_matches(active, &desired));
        authority
            .current()
            .then_some(())
            .ok_or(ASSIGNMENT_UNAVAILABLE)
    }

    // WHY: Admissions read the authority directly. A low-frequency check also
    // invalidates a quiet peer's existing streams, jobs and recording sessions.
    fn watch_assignment(self: &Arc<Self>) {
        if self.source.is_none() {
            return;
        }
        let group = Arc::downgrade(self);
        let mut draining = self.draining.subscribe();
        self.runtime.spawn(async move {
            loop {
                tokio::select! {
                    _ = draining.changed() => return,
                    () = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
                let Some(group) = group.upgrade() else {
                    return;
                };
                let authority = group.current.try_read().ok().and_then(|current| {
                    current
                        .as_ref()
                        .filter(|active| active.authority.current())
                        .map(|active| Arc::clone(&active.authority))
                });
                if let Some(authority) = authority {
                    let _ = tokio::task::spawn_blocking(move || group.confirm(&authority)).await;
                }
            }
        });
    }

    // INVARIANT: Called off the async workers with exclusive admission and only
    // after the desired revision has been durably committed.
    pub(super) fn install(
        self: &Arc<Self>,
        mut current: RwLockWriteGuard<'_, Option<Installed>>,
        deployment: ApiDeployment,
        previous: &ConfigurationRevision,
        target: ConfigurationRevision,
    ) -> Result<()> {
        let mut retained = None;
        if let Some(mut old) = current.take() {
            let keep_media = !target.configuration.parked
                && self.same_media_service(&old.api.media, &deployment.media);
            // INVARIANT: A missed transition can restore identical bindings at a
            // later revision. Only an uninterrupted camera edit can keep a session.
            if old.can_retain_controller(previous, &target.configuration) {
                if !keep_media
                    || old.media.as_ref().is_some_and(|media| {
                        media
                            .update_subscriptions(&deployment.media)
                            .is_err_and(|error| {
                                tracing::warn!(%error, "Could not update media subscriptions");
                                true
                            })
                    })
                {
                    old.stop_media(&self.runtime);
                }
                old.mounted
                    .replace_shared_camera_grants(deployment.web.shared_cameras);
                old.api.media = deployment.media;
                old.revision = Some(target);
                old.ensure_media(self);
                *current = Some(old);
                return Ok(());
            }
            if keep_media
                && old
                    .media
                    .as_ref()
                    .is_some_and(|media| media.update_subscriptions(&deployment.media).is_ok())
            {
                retained = old
                    .media
                    .take()
                    .map(|media| (media, old.api.web.media_status.clone()));
            }
            old.retire(&self.runtime, Some(&self.shutdown_requested))?;
        }
        anyhow::ensure!(
            !self.shutdown_requested.load(Ordering::Acquire),
            "Server shutdown cancelled controller activation"
        );
        Installed::start(self, deployment, Some(target), retained)?.publish(current);
        Ok(())
    }

    pub(super) fn begin_shutdown(&self) {
        if let Some(active) = self.current.blocking_read().as_ref() {
            active
                .api
                .controllers
                .shutdown
                .store(true, Ordering::Release);
            active.authority.observe(false);
            active.mounted.recording.close_admission();
            active.job_runtime.retire();
        }
        self.draining.send_replace(());
    }

    pub(super) fn shutdown(&self) {
        // WHY: Keep the current HTTP scope mounted while controllers drain.
        // The admission layer rejects new work but can replay prior outcomes.
        let workers = self
            .current
            .blocking_write()
            .as_mut()
            .map_or_default(|active| std::mem::take(&mut active.api.controllers.threads));
        for worker in workers {
            if let Err(error) = worker.join(None) {
                tracing::error!(%error, "Controller shutdown failed");
            }
        }
        if let Some(active) = self.current.blocking_write().take()
            && let Err(error) = active.retire(&self.runtime, None)
        {
            tracing::error!(%error, "Controller shutdown failed");
        }
    }

    pub(super) fn operator_runtime_routes(self: &Arc<Self>) -> Router {
        Router::new()
            .route("/state", get(service_request))
            .route("/instance", get(service_request))
            .route("/controllers/{group}", get(service_request))
            .route(
                "/controllers/{group}/deployment-readiness",
                get(service_request),
            )
            .route("/history/tasks/{id}/events/{after}", get(service_request))
            .route("/recordings", get(service_request))
            .route("/recordings/{*path}", get(service_request))
            .route("/media/camera-publish-token", post(service_request))
            .with_state(Arc::clone(self))
    }

    fn internal_routes(self: &Arc<Self>, credential: Arc<str>) -> Router {
        let telemetry = Router::new()
            .route("/events", get(service_request))
            .route_layer(axum::middleware::from_fn_with_state(
                credential,
                management::authorize,
            ));
        Router::new()
            .nest("/internal/telemetry", telemetry)
            .route("/controllers/{group}/pairing-code", post(service_request))
            .with_state(Arc::clone(self))
    }

    fn routes(self: &Arc<Self>) -> Router {
        Router::new()
            .fallback(dispatch)
            .with_state(Arc::clone(self))
    }
}

fn reset_request_scope(request: &mut Request, peer: SocketAddr) {
    // INVARIANT: The scoped router re-extracts its own parameters. Trace context
    // is transport metadata and remains valid across internal HTTP dispatch.
    let trace = request
        .extensions_mut()
        .remove::<hebbian_rua_core::server_api::RequestTraceContext>();
    request.extensions_mut().clear();
    request.extensions_mut().insert(ConnectInfo(peer));
    if let Some(trace) = trace {
        request.extensions_mut().insert(trace);
    }
}

#[tokio::test]
async fn dispatcher_preserves_new_and_parented_http_trace_ids() -> Result<()> {
    use axum::{Extension, body::Body, middleware};
    use hebbian_rua_core::server_api::RequestTraceContext;
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::trace::SdkTracerProvider;
    use tracing::instrument::WithSubscriber as _;
    use tracing_subscriber::layer::SubscriberExt as _;

    let provider = SdkTracerProvider::builder().build();
    let subscriber = tracing_subscriber::registry()
        .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("request-test")));
    let dispatch_target =
        Router::new().route(
            "/",
            get(
                |Extension(context): Extension<RequestTraceContext>| async move {
                    context.0.traceparent
                },
            ),
        );
    let router = Router::new()
        .fallback(move |mut request: Request| async move {
            reset_request_scope(&mut request, SocketAddr::from(([127, 0, 0, 1], 8000)));
            dispatch_target.oneshot(request).await
        })
        .layer(middleware::from_fn(crate::telemetry::trace_request));

    async move {
        let incoming_trace_id = "123456789abcdef0123456789abcdef0";
        let incoming_parent = format!("00-{incoming_trace_id}-123456789abcdef0-01");
        for expected_parent in [None, Some(incoming_parent.as_str())] {
            let mut request = Request::builder().uri("/");
            if let Some(parent) = expected_parent {
                request = request.header("traceparent", parent);
            }
            let response = router.clone().oneshot(request.body(Body::empty())?).await?;
            let trace_id = response.headers()["x-rua-trace-id"].to_str()?.to_owned();
            assert_eq!(trace_id.len(), 32);
            let forwarded = axum::body::to_bytes(response.into_body(), 128).await?;
            let forwarded = std::str::from_utf8(&forwarded)?;
            assert!(forwarded.starts_with(&format!("00-{trace_id}-")));
            if let Some(parent) = expected_parent {
                assert_eq!(trace_id, incoming_trace_id);
                assert_ne!(forwarded, parent);
            }
        }
        Ok(())
    }
    .with_subscriber(subscriber)
    .await
}

async fn service_request(
    State(group): State<Arc<Group>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut request: Request,
) -> Response {
    reset_request_scope(&mut request, peer);
    if request.uri().path() == "/media/camera-publish-token" {
        request
            .extensions_mut()
            .insert(web::AuthorizedCameraPublisher);
    }
    dispatch(State(group), request).await
}

fn maintenance() -> Response {
    participant_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "Controller configuration is changing. Refresh the controller state.",
    )
}

fn expected_revision_matches(headers: &HeaderMap, active: Option<u64>) -> bool {
    let mut expected = headers.get_all("x-rua-expected-controller-revision").iter();
    let Some(value) = expected.next() else {
        return true;
    };
    expected.next().is_none()
        && active.is_some_and(|revision| value.as_bytes() == revision.to_string().as_bytes())
}

async fn dispatch(State(group): State<Arc<Group>>, request: Request) -> Response {
    let mut draining = group.draining.subscribe();
    let shutting_down = group.shutdown_requested.load(Ordering::Acquire);
    // INVARIANT: Every mutation enters through this read guard, including recovery and
    // recording APIs. An exclusive change never waits behind an active command.
    let current = if shutting_down {
        group.current.read().await
    } else {
        let Ok(current) = group.current.try_read() else {
            return maintenance();
        };
        current
    };
    let Some(active) = current.as_ref() else {
        return maintenance();
    };
    let revision = active.revision.as_ref().map(|applied| applied.revision);
    if !expected_revision_matches(request.headers(), revision) {
        return participant_error(StatusCode::CONFLICT, "Controller revision changed");
    }
    let routes = active.routes.clone();
    if shutting_down {
        active
            .api
            .controllers
            .shutdown
            .store(true, Ordering::Release);
    }
    // WHY: SSE, history downloads and completion polling must not hold up a handoff.
    if shutting_down || request.method().is_safe() || request.uri().path().ends_with("/completion")
    {
        drop(current);
    }
    tokio::select! {
        _ = draining.changed(), if !shutting_down => maintenance(),
        Ok(response) = routes.oneshot(request) => tagged_response(response, revision),
    }
}

fn tagged_response(mut response: Response, revision: Option<u64>) -> Response {
    if let Some(revision) = revision {
        response
            .headers_mut()
            .insert("x-rua-controller-revision", HeaderValue::from(revision));
    }
    response
}

#[derive(Clone)]
struct Directory(Vec<Arc<Group>>);

impl Directory {
    fn routes(self) -> Router {
        Router::new()
            .route("/v1/controllers", get(list_controllers))
            .route("/v1/arms", get(list_arms))
            .route("/v1/arms/{arm_id}/state", get(arm_state))
            .with_state(self)
    }

    fn render(
        &self,
        headers: &HeaderMap,
        render: impl FnOnce(Vec<ControllerDescriptor>) -> Response,
    ) -> Response {
        let Some((controllers, revision)) = self.topology() else {
            return maintenance();
        };
        if !expected_revision_matches(headers, revision) {
            return participant_error(StatusCode::CONFLICT, "Controller revision changed");
        }
        tagged_response(render(controllers), revision)
    }

    fn workspace_controller(
        &self,
        controller_id: &str,
    ) -> Result<Option<(Arc<Group>, ControllerDescriptor)>, Response> {
        let Some(group) = self.scoped_group(controller_id) else {
            return Ok(None);
        };
        let controller = group.provisioned_controller().ok_or_else(maintenance)?;
        Ok(Some((Arc::clone(group), controller)))
    }

    fn scoped_group(&self, controller_id: &str) -> Option<&Arc<Group>> {
        self.0.iter().find(|group| {
            matches!(group.provisioned.as_slice(), [controller] if controller.id == controller_id)
        })
    }

    // INVARIANT: Keep assignments visible during a controller handoff. Never
    // infer a smaller authorization set from whichever arms are online.
    fn workspace_topology(&self) -> Vec<ControllerDescriptor> {
        self.0
            .iter()
            .flat_map(|group| {
                group
                    .provisioned_controller()
                    .map_or_else(|| group.provisioned.clone(), |controller| vec![controller])
            })
            .collect()
    }

    fn topology(&self) -> Option<(Vec<ControllerDescriptor>, Option<u64>)> {
        let mut controllers = Vec::new();
        let mut revision = None;
        for group in &self.0 {
            let current = group.current.try_read().ok()?;
            let active = current.as_ref()?;
            if self.0.len() == 1 {
                revision = active.revision.as_ref().map(|applied| applied.revision);
            }
            controllers.extend_from_slice(&active.api.topology);
        }
        Some((controllers, revision))
    }
}

async fn list_controllers(State(directory): State<Directory>, headers: HeaderMap) -> Response {
    directory.render(&headers, |controllers| Json(controllers).into_response())
}

async fn list_arms(State(directory): State<Directory>, headers: HeaderMap) -> Response {
    directory.render(&headers, |controllers| {
        Json(
            controllers
                .into_iter()
                .flat_map(|controller| {
                    controller.arm_ids.into_iter().map(move |id| ArmDescriptor {
                        id,
                        controller_id: controller.id.clone(),
                    })
                })
                .collect::<Vec<_>>(),
        )
        .into_response()
    })
}

async fn arm_state(
    State(directory): State<Directory>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    scoped_arm_state(directory, &id, &id, &headers).await
}

async fn scoped_arm_state(
    directory: Directory,
    server_arm: &str,
    public_arm: &str,
    headers: &HeaderMap,
) -> Response {
    let mut unavailable = false;
    for group in directory.0 {
        let Ok(current) = group.current.try_read() else {
            unavailable = true;
            continue;
        };
        let Some(active) = current.as_ref() else {
            unavailable = true;
            continue;
        };
        let Some(link) = active.api.controllers.links.get(server_arm) else {
            continue;
        };
        let revision = active.revision.as_ref().map(|applied| applied.revision);
        if !expected_revision_matches(headers, revision) {
            return participant_error(StatusCode::CONFLICT, "Controller revision changed");
        }
        let handle = link.handle();
        drop(current);
        let state = runtime::arm_state(public_arm, &handle).await;
        return tagged_response(Json(state).into_response(), revision);
    }
    if unavailable {
        return maintenance();
    }
    participant_error(StatusCode::NOT_FOUND, "Arm unavailable")
}

fn controller_scope(
    deployment: &ApiDeployment,
    management: Option<&Arc<dyn Management>>,
) -> Option<(String, web::ControllerScope)> {
    match deployment.groups.as_slice() {
        [controller] => {
            let id = &controller.name;
            let arms = management.map_or_else(
                || {
                    controller
                        .arms
                        .iter()
                        .map(|arm| arm.name.as_str().to_owned())
                        .collect()
                },
                |store| store.provisioned_arms(id).into_iter().collect(),
            );
            Some((id.clone(), web::ControllerScope::new(id, Arc::new(arms))))
        }
        _ => None,
    }
}

pub(super) struct MountOptions {
    pub(super) require_gateway_membership: bool,
    pub(super) workspace_catalog: Option<WorkspaceCatalogFactory>,
    pub(super) workspace_identity: Option<WorkspaceIdentityFactory>,
    pub(super) recording_archive: Option<crate::RecordingArchiveFactory>,
}

pub(super) fn mount(
    deployments: Vec<ApiDeployment>,
    runtime: &Handle,
    address: SocketAddr,
    capabilities: &web::MediaCapabilities,
    management: Option<&Arc<dyn Management>>,
    shutdown_requested: &Arc<AtomicBool>,
    options: MountOptions,
) -> Result<(Router, Vec<Arc<Group>>)> {
    let MountOptions {
        require_gateway_membership,
        workspace_catalog,
        workspace_identity,
        recording_archive,
    } = options;
    let identity =
        workspaces::WorkspaceIdentityProvider::from_environment(address, workspace_identity)?;
    anyhow::ensure!(
        identity.is_none()
            || deployments
                .iter()
                .all(|deployment| deployment.groups.len() == 1),
        "Shared Workspaces requires an api_groups entry for each controller when serving multiple controllers"
    );
    let workspace_stores =
        workspaces::configured_catalog(runtime, identity.as_ref(), workspace_catalog)?;
    let mut listener = health_routes();
    let mut groups = Vec::new();
    for deployment in deployments {
        let controller = controller_scope(&deployment, management);
        let scoped_only = deployment.storage_scope.is_some() || require_gateway_membership;
        anyhow::ensure!(
            !scoped_only || controller.is_some(),
            "Controller-scoped access requires one controller per API group"
        );
        let id = controller.as_ref().map(|(id, _)| id.clone());
        let mut telemetry =
            web::TelemetrySource::new(address, controller.as_ref().map(|(_, scope)| scope.clone()));
        let recorder_credential = identity.as_ref().map(|_| telemetry.restrict_to_recorder());
        let group = Arc::new(Group {
            provisioned: deployment
                .groups
                .iter()
                .map(|controller| ControllerDescriptor {
                    id: controller.name.clone(),
                    arm_ids: controller
                        .arms
                        .iter()
                        .map(|arm| arm.name.as_str().to_owned())
                        .collect(),
                })
                .collect(),
            current: RwLock::new(None),
            maintenance: Arc::default(),
            shutdown_requested: Arc::clone(shutdown_requested),
            runtime: runtime.clone(),
            source: management.cloned().zip(id.clone()),
            draining: tokio::sync::watch::Sender::new(()),
            telemetry,
            capabilities: capabilities.clone(),
            recording_archive: recording_archive.clone(),
        });
        let revision = management
            .map(|store| {
                store.initial(
                    id.as_deref()
                        .context("Management requires isolated controllers")?,
                )
            })
            .transpose()?;
        let pending = Installed::start(&group, deployment, revision, None)?;
        let participant_routes = group.routes();
        if let Some((id, scope)) = controller {
            let mut routes = if let Some(credential) = recorder_credential {
                group.internal_routes(credential)
            } else {
                participant_routes
                    .clone()
                    .merge(Directory(vec![group.clone()]).routes())
            };
            if let Some(store) = management {
                routes = routes.merge(management::routes(&group, &id, store, scope.provisioned())?);
            }
            // INVARIANT: Shared mode retains the protected fleet management routes.
            // Participant traffic can only reach the explicit workspace routes.
            if identity.is_none() {
                listener = scope.nest(listener, routes, require_gateway_membership);
            } else {
                listener = scope.nest_management(listener, routes, require_gateway_membership);
            }
        }
        if identity.is_none() && !scoped_only {
            listener = listener.fallback_service(participant_routes);
        }
        pending.publish(group.current.blocking_write());
        group.watch_assignment();
        groups.push(group);
    }
    let listener = mount_workspace_routes(
        listener,
        Directory(groups.clone()),
        address,
        identity,
        workspace_stores,
        require_gateway_membership,
        (runtime, capabilities),
    )?;
    let listener = listener.layer(axum::middleware::from_fn(crate::telemetry::trace_request));
    Ok((listener, groups))
}

fn mount_workspace_routes(
    listener: Router,
    directory: Directory,
    address: SocketAddr,
    identity: Option<workspaces::WorkspaceIdentityProvider>,
    stores: workspaces::WorkspaceStores,
    require_gateway_membership: bool,
    media: (&Handle, &web::MediaCapabilities),
) -> Result<Router> {
    if let Some(identity) = identity {
        // INVARIANT: Shared identity only exposes explicitly authorized runtime routes.
        Ok(listener.merge(workspaces::authenticated_routes(
            directory,
            identity,
            stores,
            recover_shared_camera_journal(media.0, media.1)?,
        )))
    } else if require_gateway_membership {
        Ok(listener)
    } else {
        Ok(mount_local_routes(listener, directory, address, stores))
    }
}

fn mount_local_routes(
    mut listener: Router,
    directory: Directory,
    address: SocketAddr,
    workspace_stores: workspaces::WorkspaceStores,
) -> Router {
    if address.ip().to_canonical().is_loopback() {
        listener = listener.merge(workspaces::routes(
            directory.clone(),
            address,
            workspace_stores,
        ));
    }
    listener.merge(directory.routes())
}

fn recover_shared_camera_journal(
    runtime: &Handle,
    capabilities: &web::MediaCapabilities,
) -> Result<Option<Arc<web::SharedCameraJournal>>> {
    let web::MediaCapabilities::LiveKit { credentials, .. } = capabilities else {
        return Ok(None);
    };
    if !credentials.supports_viewer_revocation() {
        return Ok(None);
    }
    let path = workspaces::database_path()
        .context("Set RUA_WORKSPACE_DATABASE for shared camera recovery")?;
    web::SharedCameraJournal::recover(runtime, &path, credentials.clone()).map(Some)
}

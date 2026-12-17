mod sessions;
mod workspaces;

use crate::workspace_catalog::{
    WorkspaceCatalogFactory, WorkspaceIdentityFactory, participant_error,
};

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Router;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use hebbian_contracts::{CameraName, ConfigurationRevision, ControllerDescriptor, SessionDevice};
use hebbian_rua_core::runtime::{AssignmentCheck, JobRuntime};
use hebbian_rua_core::server_api::health_routes;
use hebbian_rua_server::web;
use tokio::runtime::Handle;
use tokio::sync::{RwLock, RwLockWriteGuard, watch};
use tower::ServiceExt;

use super::{ApiDeployment, ControllerActivation, Management, RunningApi, management};
use crate::media::{MediaPlan, MediaSupervisor};

pub(super) struct Group {
    provisioned: ControllerDescriptor,
    membership: crate::web::Membership,
    robot: std::sync::Mutex<Option<hebbian_contracts::RobotRecord>>,
    recording: std::sync::Mutex<RobotRecording>,
    cameras_deferred: AtomicBool,
    reported_board: Option<tokio::sync::watch::Receiver<Option<hebbian_contracts::BoardSerial>>>,
    pub(super) current: RwLock<Option<Installed>>,
    pub(super) maintenance: Arc<management::Maintenance>,
    pub(super) sessions: hebbian_rua_core::runtime::RobotSessions,
    pub(super) shutdown_requested: Arc<AtomicBool>,
    pub(super) runtime: Handle,
    source: Option<(Arc<dyn Management>, String)>,
    draining: tokio::sync::watch::Sender<()>,
    telemetry: web::TelemetrySource,
    capabilities: web::MediaCapabilities,
    recording_archive: Option<crate::RecordingArchiveFactory>,
}

struct RobotRecording {
    installed: Option<hebbian_contracts::Composition>,
    adopt: Option<hebbian_contracts::RobotId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CameraRefresh {
    Applied,
    NotRunning,
    Deferred,
}

pub(super) struct Installed {
    pub(super) revision: Option<ConfigurationRevision>,
    pub(super) api: RunningApi,
    pub(super) mounted: web::Mounted,
    pub(super) job_runtime: Arc<JobRuntime>,
    pub(super) authority: Arc<Authority>,
    sessions: sessions::SessionService,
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
            self.sessions.end_reassigned();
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
        let robot_of = Arc::downgrade(group);
        let (routes, mounted, job_runtime) = api.mount(
            &group.runtime,
            group.telemetry.clone(),
            group.capabilities.clone(),
            activation.as_ref().map(|active| &active.check),
            Arc::new(move || {
                robot_of
                    .upgrade()
                    .and_then(|group| group.current_robot())
                    .map(|robot| robot.id)
            }),
            Arc::new({
                let sessions = group.sessions.clone();
                move || sessions.open_session_id()
            }),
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
        let sessions = group.attach_sessions(&api, &job_runtime, &mounted);
        let routes = routes.merge(sessions.clone().routes());
        let mut installed = Self {
            revision,
            api,
            mounted,
            job_runtime,
            authority,
            sessions,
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
        runtime.block_on(async {
            self.mounted.recording.shutdown().await;
            self.sessions.close_retired_session().await;
        });
        self.stop_media(runtime);
        retired
    }
}

const ASSIGNMENT_UNAVAILABLE: &str = "Waiting for the current controller configuration";

fn composed_devices(composition: hebbian_contracts::Composition) -> Vec<SessionDevice> {
    let arms = composition
        .arms
        .into_iter()
        .map(|(name, arm)| SessionDevice::Arm {
            name,
            adapter_serial: arm.adapter_serial,
        });
    let cameras = composition
        .cameras
        .into_iter()
        .map(|(name, camera)| SessionDevice::Camera {
            name,
            camera_id: camera.camera,
        });
    arms.chain(cameras).collect()
}

impl Group {
    fn attach_sessions(
        self: &Arc<Self>,
        api: &RunningApi,
        job_runtime: &Arc<JobRuntime>,
        mounted: &web::Mounted,
    ) -> sessions::SessionService {
        job_runtime.require_session(self.sessions.clone());
        let service = sessions::SessionService::new(self, job_runtime, &mounted.recording);
        let availability: Vec<_> = api
            .controllers
            .supervisors
            .values()
            .map(hebbian_rua_server::controller_supervisor::ControllerSupervisor::availability_reader)
            .collect();
        job_runtime.spawn_until_retired(
            service
                .clone()
                .watch_controller(move || availability.iter().all(|available| available())),
        );
        job_runtime.spawn_until_retired(service.clone().close_ended_sessions());
        job_runtime.spawn_until_retired(service.clone().store_sessions());
        job_runtime.spawn_until_retired(service.clone().watch_workspace_access());
        service
    }

    // INVARIANT: Configuration and camera changes wait for the session to end,
    // so what a session starts with is what it uses throughout.
    async fn session_origin(&self) -> hebbian_rua_core::runtime::SessionOrigin {
        let robot = self.current_robot();
        let robot_id = robot.as_ref().map(|robot| robot.id.clone());
        let devices = match robot.and_then(|robot| robot.composition) {
            Some(composition) => composed_devices(composition),
            None => self.unrecorded_devices().await,
        };
        hebbian_rua_core::runtime::SessionOrigin {
            robot_id,
            workspace_id: None,
            devices,
        }
    }

    // WHY: A server without a configuration store never records a composition.
    async fn unrecorded_devices(&self) -> Vec<SessionDevice> {
        let arms = self
            .provisioned
            .arm_ids
            .iter()
            .map(|name| SessionDevice::Arm {
                name: name.clone(),
                adapter_serial: None,
            });
        let current = self.current.read().await;
        let cameras: std::collections::BTreeSet<CameraName> = current
            .iter()
            .flat_map(|installed| {
                let media = &installed.api.media;
                media
                    .cameras
                    .keys()
                    .chain(media.usb_cameras.keys())
                    .filter_map(|name| CameraName::try_from(name.clone()).ok())
                    .chain(media.shared_cameras.keys().cloned())
            })
            .collect();
        arms.chain(cameras.into_iter().map(|name| SessionDevice::Camera {
            name,
            camera_id: None,
        }))
        .collect()
    }

    pub(super) fn same_media_service(&self, current: &MediaPlan, target: &MediaPlan) -> bool {
        current.same_service(target, self.capabilities.remote_cameras())
    }

    // INVARIANT: Media and recorder processes were started with the arm
    // membership they must send. A change to it restarts them, so they never
    // present a stale list.
    pub(super) fn keeps_media(
        &self,
        current: &Installed,
        target_media: &MediaPlan,
        target: &hebbian_contracts::GroupConfiguration,
    ) -> bool {
        let membership = |configuration: Option<&hebbian_contracts::GroupConfiguration>| {
            self.provisioned
                .arm_ids
                .iter()
                .chain(
                    configuration
                        .into_iter()
                        .flat_map(|configuration| configuration.arms.keys()),
                )
                .cloned()
                .collect::<std::collections::BTreeSet<_>>()
        };
        membership(
            current
                .revision
                .as_ref()
                .map(|revision| &revision.configuration),
        ) == membership(Some(target))
            && self.same_media_service(&current.api.media, target_media)
    }

    fn provisioned_controller(&self) -> ControllerDescriptor {
        let mut controller = self.provisioned.clone();
        controller.arm_ids = self
            .membership
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect();
        controller.robot_id = self.current_robot().map(|robot| robot.id.to_string());
        controller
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
        current: RwLockWriteGuard<'_, Option<Installed>>,
        deployment: ApiDeployment,
        previous: &ConfigurationRevision,
        target: ConfigurationRevision,
    ) -> Result<()> {
        let composition = deployment.composition.clone();
        self.install_deployment(current, deployment, previous, target)?;
        self.record_robot(composition);
        Ok(())
    }

    // WHY: The robot is recorded after it runs, so a failed install never mints
    // one. A failed record leaves the controller running; the next install
    // records the robot again.
    // INVARIANT: Installs and board reports record under one lock, always from
    // the latest installed composition, so neither restores an older setup.
    fn record_robot(&self, installed: Option<hebbian_contracts::Composition>) {
        let mut recording = self
            .recording
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if installed.is_some() {
            recording.installed = installed;
        }
        let (Some((store, id)), Some(mut composition)) =
            (&self.source, recording.installed.clone())
        else {
            return;
        };
        // INVARIANT: A remote controller's host is the board it last reported,
        // whatever the installed composition named, so different hardware is
        // always a different robot.
        if let Some(serial) = self
            .reported_board
            .as_ref()
            .and_then(|reported| reported.borrow().clone())
        {
            composition.host = hebbian_contracts::HostIdentity::Board { serial };
        }
        match store.record_robot(id, &composition, recording.adopt.as_ref()) {
            Ok(robot) => {
                // INVARIANT: The catalog's ID is offered until a record exists,
                // even if the controller starts parked.
                recording.adopt = None;
                *self
                    .robot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(robot);
            }
            Err(error) => tracing::warn!(group = id, %error, "Could not record the robot"),
        }
    }

    // WHY: Every group shares one configuration store, so any group can resolve
    // a robot that its controller once ran.
    pub(super) fn read_robot(
        &self,
        id: &hebbian_contracts::RobotId,
    ) -> anyhow::Result<Option<hebbian_contracts::RobotRecord>> {
        self.source
            .as_ref()
            .map_or(Ok(None), |(store, _)| store.read_robot(id))
    }

    // INVARIANT: A remote controller names its board when it attaches. A board other
    // than the recorded host is a different robot.
    fn follow_reported_board(self: &Arc<Self>) {
        let Some(mut reported) = self.reported_board.clone() else {
            return;
        };
        let group = Arc::downgrade(self);
        self.runtime.spawn(async move {
            while reported.changed().await.is_ok() {
                let Some(group) = group.upgrade() else {
                    return;
                };
                let _ = tokio::task::spawn_blocking(move || group.record_robot(None)).await;
            }
        });
    }

    pub(super) fn current_robot(&self) -> Option<hebbian_contracts::RobotRecord> {
        self.robot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn install_deployment(
        self: &Arc<Self>,
        mut current: RwLockWriteGuard<'_, Option<Installed>>,
        deployment: ApiDeployment,
        previous: &ConfigurationRevision,
        target: ConfigurationRevision,
    ) -> Result<()> {
        let mut retained = None;
        if let Some(mut old) = current.take() {
            let keep_media = !target.configuration.parked
                && self.keeps_media(&old, &deployment.media, &target.configuration);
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

    // WHY: Camera relationships live outside the group's own revision. Rebuilding
    // the current revision picks them up through the camera-only install path.
    // ROBOT-SAFETY: Apply only when that path keeps the controller attached, no
    // maintenance is reserved and no session is open. A change saved during a
    // session is applied when it ends, and any other at the next install.
    pub(super) fn refresh_cameras(self: &Arc<Self>) -> Result<CameraRefresh> {
        let Some((store, id)) = &self.source else {
            return Ok(CameraRefresh::NotRunning);
        };
        let current = self.current.blocking_write();
        let Some(installed) = current.as_ref() else {
            return Ok(CameraRefresh::NotRunning);
        };
        let Some(revision) = installed.revision.clone() else {
            return Ok(CameraRefresh::NotRunning);
        };
        if !installed.can_retain_controller(&revision, &revision.configuration) {
            return Ok(CameraRefresh::Deferred);
        }
        if self.maintenance.remaining().is_some() {
            return Ok(CameraRefresh::Deferred);
        }
        if !self.sessions.is_closed() {
            self.cameras_deferred.store(true, Ordering::Release);
            return Ok(CameraRefresh::Deferred);
        }
        let candidate = store.build(id, &revision.configuration, revision.revision)?;
        if !self.keeps_media(installed, &candidate.media, &revision.configuration)
            && !installed.mounted.recording.ready_for_maintenance()
        {
            return Ok(CameraRefresh::Deferred);
        }
        self.install(current, candidate, &revision, revision.clone())?;
        Ok(CameraRefresh::Applied)
    }

    pub(super) fn apply_deferred_cameras(self: &Arc<Self>) {
        if self.cameras_deferred.swap(false, Ordering::AcqRel)
            && let Err(error) = self.refresh_cameras()
        {
            tracing::warn!(group = self.id(), %error, "Could not apply a camera change after the session");
        }
    }

    pub(super) fn id(&self) -> &str {
        &self.provisioned.id
    }

    // WHY: Retiring now would interrupt a maintenance hold, a session or a recording.
    fn begin_retirement(&self) -> bool {
        let Ok(current) = self.current.try_write() else {
            return false;
        };
        if self.maintenance.remaining().is_some()
            || !self.sessions.is_closed()
            || current
                .as_ref()
                .is_some_and(|active| !active.mounted.recording.ready_for_maintenance())
        {
            return false;
        }
        self.close_admission(current.as_ref());
        true
    }

    pub(super) fn begin_shutdown(&self) {
        self.close_admission(self.current.blocking_read().as_ref());
    }

    fn close_admission(&self, active: Option<&Installed>) {
        self.shutdown_requested.store(true, Ordering::Release);
        self.sessions.retire();
        if let Some(active) = active {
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
            .route("/history/tasks/{id}/events/{after}", get(service_request))
            .route("/recordings", get(service_request))
            .route("/recordings/{*path}", get(service_request))
            .route("/media/camera-publish-token", post(service_request))
            .with_state(Arc::clone(self))
    }

    // INVARIANT: These routes serve the fleet and this server's own processes, never robot users.
    fn internal_routes(self: &Arc<Self>, credential: Arc<str>) -> Router {
        let telemetry = Router::new()
            .route("/events", get(service_request))
            .route_layer(axum::middleware::from_fn_with_state(
                credential,
                management::authorize,
            ));
        Router::new()
            .nest("/internal/telemetry", telemetry)
            // WHY: The runtime authenticates the pairing issuer's own bearer credential.
            .route("/pairing-code", post(issue_pairing_code))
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

#[cfg(test)]
mod trace_dispatch_tests;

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

async fn issue_pairing_code(
    State(group): State<Arc<Group>>,
    connection: ConnectInfo<SocketAddr>,
    mut request: Request,
) -> Response {
    let path = format!("/controllers/{}/pairing-code", group.provisioned.id);
    let Ok(uri) = path.parse() else {
        return participant_error(StatusCode::NOT_FOUND, "Controller unavailable");
    };
    *request.uri_mut() = uri;
    service_request(State(group), connection, request).await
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

// WHY: Controllers join and leave while the server runs. Every route that
// serves a controller looks it up here per request, never in a startup list.
#[derive(Default)]
pub(super) struct Fleet {
    members: std::sync::RwLock<BTreeMap<String, Member>>,
}

#[derive(Clone)]
struct Member {
    group: Arc<Group>,
    // INVARIANT: Serves /v1/controllers/{id} with the controller's membership check.
    routes: Router,
}

impl Fleet {
    fn members(&self) -> std::sync::RwLockReadGuard<'_, BTreeMap<String, Member>> {
        self.members
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn groups(&self) -> Vec<Arc<Group>> {
        self.members()
            .values()
            .map(|member| Arc::clone(&member.group))
            .collect()
    }

    pub(super) fn group(&self, controller_id: &str) -> Option<Arc<Group>> {
        self.members()
            .get(controller_id)
            .map(|member| Arc::clone(&member.group))
    }

    pub(super) fn contains(&self, controller_id: &str) -> bool {
        self.members().contains_key(controller_id)
    }

    fn routes(&self, controller_id: &str) -> Option<Router> {
        self.members()
            .get(controller_id)
            .map(|member| member.routes.clone())
    }

    fn insert(&self, member: Member) {
        self.members
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(member.group.id().to_owned(), member);
    }

    fn remove(&self, controller_id: &str) {
        self.members
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(controller_id);
    }
}

#[derive(Clone)]
struct Directory(Arc<Fleet>);

impl Directory {
    fn any_group(&self) -> Option<Arc<Group>> {
        self.0.groups().into_iter().next()
    }

    fn group(&self, controller_id: &str) -> Option<Arc<Group>> {
        self.0.group(controller_id)
    }

    // INVARIANT: Keep assignments visible during a controller handoff. Never
    // infer a smaller authorization set from whichever arms are online.
    fn workspace_topology(&self) -> Vec<ControllerDescriptor> {
        self.0
            .groups()
            .iter()
            .map(|group| group.provisioned_controller())
            .collect()
    }
}

fn controller_scope(
    deployment: &ApiDeployment,
    management: Option<&Arc<dyn Management>>,
) -> web::ControllerScope {
    let controller = &deployment.group;
    let mut arms: std::collections::BTreeSet<String> = controller
        .arms
        .iter()
        .map(|arm| arm.name.as_str().to_owned())
        .collect();
    if let Some(store) = management {
        arms.extend(store.provisioned_arms(&controller.name));
    }
    web::ControllerScope::new(&controller.name, arms)
}

pub(super) struct MountOptions {
    pub(super) require_controller_membership: bool,
    pub(super) workspace_catalog: Option<WorkspaceCatalogFactory>,
    pub(super) workspace_identity: Option<WorkspaceIdentityFactory>,
    pub(super) recording_archive: Option<crate::RecordingArchiveFactory>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Retirement {
    Retired,
    // WHY: Maintenance or a recording is in progress. Retire it once that ends.
    Deferred,
}

// WHY: Holds what starting a controller needs, so the fleet can start one
// while the server runs exactly as it starts one at boot.
pub(super) struct Controllers {
    pub(super) fleet: Arc<Fleet>,
    runtime: Handle,
    address: SocketAddr,
    capabilities: web::MediaCapabilities,
    management: Option<Arc<dyn Management>>,
    require_controller_membership: bool,
    recording_archive: Option<crate::RecordingArchiveFactory>,
    adoption: workspaces::Adoption,
}

impl Controllers {
    pub(super) fn start(
        &self,
        deployment: ApiDeployment,
        revision: Option<ConfigurationRevision>,
    ) -> Result<()> {
        let id = deployment.group.name.clone();
        anyhow::ensure!(
            !self.fleet.contains(&id),
            "Controller {id} is already running"
        );
        let scope = controller_scope(&deployment, self.management.as_ref());
        let mut telemetry = web::TelemetrySource::new(self.address, Some(scope.clone()));
        let recorder_credential = telemetry.restrict_to_recorder();
        let group = Arc::new(Group {
            membership: Arc::clone(scope.membership()),
            provisioned: ControllerDescriptor {
                id: id.clone(),
                arm_ids: deployment
                    .group
                    .arms
                    .iter()
                    .map(|arm| arm.name.as_str().to_owned())
                    .collect(),
                robot_id: None,
            },
            robot: std::sync::Mutex::default(),
            recording: std::sync::Mutex::new(RobotRecording {
                installed: None,
                adopt: self.adoption.existing_robot_id(&id)?,
            }),
            cameras_deferred: AtomicBool::new(false),
            reported_board: match &deployment.group.deployment {
                super::ControllerDeployment::Remote(remote) => {
                    Some(remote.reported_board.subscribe())
                }
                super::ControllerDeployment::Local(_) => None,
            },
            current: RwLock::new(None),
            maintenance: Arc::default(),
            sessions: hebbian_rua_core::runtime::RobotSessions::default(),
            shutdown_requested: Arc::default(),
            runtime: self.runtime.clone(),
            source: self.management.clone().map(|store| (store, id.clone())),
            draining: tokio::sync::watch::Sender::new(()),
            telemetry,
            capabilities: self.capabilities.clone(),
            recording_archive: self.recording_archive.clone(),
        });
        let composition = deployment.composition.clone();
        let pending = Installed::start(&group, deployment, revision, None)?;
        let mut operator_routes = group.internal_routes(recorder_credential);
        if let Some(store) = &self.management {
            operator_routes =
                operator_routes.merge(management::routes(&group, &id, store, scope.membership())?);
        }
        // INVARIANT: /v1/controllers serves only the fleet and this server's own
        // processes. Robot users reach a controller through /v1/robots after
        // workspace authorization.
        let routes = scope
            .nest(
                Router::new(),
                operator_routes,
                self.require_controller_membership,
            )
            .fallback(removed_route);
        pending.publish(group.current.blocking_write());
        group.record_robot(composition);
        group.follow_reported_board();
        group.watch_assignment();
        self.fleet.insert(Member { group, routes });
        Ok(())
    }

    // ROBOT-SAFETY: A retiring controller stops admitting work, then finishes
    // stopping its arms, and only then leaves the fleet and its routes.
    pub(super) fn retire(&self, controller_id: &str) -> Retirement {
        let Some(group) = self.fleet.group(controller_id) else {
            return Retirement::Retired;
        };
        if !group.begin_retirement() {
            return Retirement::Deferred;
        }
        group.shutdown();
        self.fleet.remove(controller_id);
        Retirement::Retired
    }

    pub(super) fn shutdown(&self) {
        let groups = self.fleet.groups();
        for group in &groups {
            group.begin_shutdown();
        }
        for group in groups {
            group.shutdown();
            self.fleet.remove(group.id());
        }
    }
}

async fn dispatch_controller(
    State(fleet): State<Arc<Fleet>>,
    axum::extract::Path(parameters): axum::extract::Path<BTreeMap<String, String>>,
    request: Request,
) -> Response {
    let controller_id = parameters.get("controller_id").map_or("", String::as_str);
    let Some(routes) = fleet.routes(controller_id) else {
        return participant_error(StatusCode::NOT_FOUND, "No such controller on this server");
    };
    match routes.oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    }
}

pub(super) fn mount(
    runtime: &Handle,
    address: SocketAddr,
    capabilities: &web::MediaCapabilities,
    management: Option<&Arc<dyn Management>>,
    options: MountOptions,
) -> Result<(Router, Arc<Controllers>)> {
    let MountOptions {
        require_controller_membership,
        workspace_catalog,
        workspace_identity,
        recording_archive,
    } = options;
    let access = workspaces::Access::from_environment(address, workspace_identity)?;
    let workspace_stores = workspaces::configured_catalog(runtime, &access, workspace_catalog)?;
    let fleet = Arc::new(Fleet::default());
    let controllers = Arc::new(Controllers {
        fleet: Arc::clone(&fleet),
        runtime: runtime.clone(),
        address,
        capabilities: capabilities.clone(),
        management: management.cloned(),
        require_controller_membership,
        recording_archive,
        adoption: workspace_stores.adoption(),
    });
    let listener = health_routes().merge(
        Router::new()
            .route(
                "/v1/controllers/{controller_id}",
                axum::routing::any(dispatch_controller),
            )
            .route(
                "/v1/controllers/{controller_id}/{*rest}",
                axum::routing::any(dispatch_controller),
            )
            .with_state(Arc::clone(&fleet)),
    );
    let camera_journal = match &access {
        workspaces::Access::SharedIdentity(_) => {
            recover_shared_camera_journal(runtime, capabilities, workspace_stores.viewer_grants())?
        }
        workspaces::Access::LocalOperator { .. } => None,
    };
    let listener = match management {
        Some(store) => listener
            .merge(management::cameras::routes(store, Arc::clone(&fleet))?)
            .merge(management::robots::routes(store, Arc::clone(&fleet))?),
        None => listener,
    };
    let listener = listener
        .merge(workspaces::routes(
            Directory(fleet),
            access,
            workspace_stores,
            camera_journal,
        ))
        .fallback(removed_route)
        .layer(axum::middleware::from_fn(crate::telemetry::trace_request));
    Ok((listener, controllers))
}

const REMOVED_ROUTE_MESSAGE: &str = "This RUA API path does not exist. Robot operations are \
served under /v1/robots/{robot_id}. Update your RUA CLI, SDK or app to the latest version.";

async fn removed_route() -> Response {
    (
        StatusCode::GONE,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        REMOVED_ROUTE_MESSAGE,
    )
        .into_response()
}

fn recover_shared_camera_journal(
    runtime: &Handle,
    capabilities: &web::MediaCapabilities,
    stored: Option<Arc<dyn hebbian_rua_server::workspace_catalog::ViewerGrantJournal>>,
) -> Result<Option<Arc<web::SharedCameraJournal>>> {
    let web::MediaCapabilities::LiveKit { credentials, .. } = capabilities else {
        return Ok(None);
    };
    if !credentials.supports_viewer_revocation() {
        return Ok(None);
    }
    let grants = if let Some(grants) = stored {
        // WHY: Earlier servers kept viewer grants in the local workspace
        // database. Moving them lets recovery revoke viewers connected before
        // the server moved to an external catalog.
        if let Some(path) = workspaces::database_path().filter(|path| path.exists()) {
            let local = web::LocalViewerGrants::open(&path)?;
            runtime.block_on(async {
                use hebbian_rua_server::workspace_catalog::ViewerGrantJournal as _;
                for (identity, rooms) in local.pending().await? {
                    grants.record(identity.clone(), rooms).await?;
                    local.finish(identity).await?;
                }
                anyhow::Ok(())
            })?;
        }
        grants
    } else {
        let path = workspaces::database_path()
            .context("Set RUA_WORKSPACE_DATABASE for shared camera recovery")?;
        Arc::new(web::LocalViewerGrants::open(&path)?)
    };
    runtime
        .block_on(web::SharedCameraJournal::recover(
            runtime,
            grants,
            credentials.clone(),
        ))
        .map(Some)
}

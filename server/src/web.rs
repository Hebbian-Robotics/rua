// CONSTRAINT: External services must not block control or local reads. Tokens are signed
// locally; recording announcements use a bounded worker, and unavailable cameras
// report camera availability rather than blocking server request handling.

mod controller;
mod workspace_camera_journal;
pub(crate) use workspace_camera_journal::LocalViewerGrants;
pub use workspace_camera_journal::SharedCameraJournal;
#[cfg(test)]
mod workspace_camera_tests;

pub use controller::{ControllerScope, Membership, TelemetrySource};

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use anyhow::{Context, ensure};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header, uri::Authority};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};

use crate::recording::{RecordingConfiguration, RecordingManager, SharedRecordingNotice};
use crate::web_types::{Refusal, ServedControlGroups, refusal};
use hebbian_contracts::{
    CameraInvite, CameraInviteRequest, CameraName, CameraPublishRequest, ServerCapabilities,
    SharedCameraAccess,
};
use hebbian_rua_controller::control_link::LinkHandle;
use hebbian_rua_core::runtime::{
    AssignmentCheck, JobRuntime, SessionAuthorization, confirm_assignment,
};
use server_access::{
    CameraLifetime, Credentials, SHARED_VIEWER_JOIN_WINDOW, ViewerRemoval, WatcherRole,
    new_room_name,
};
use subtle::ConstantTimeEq;

pub const DEFAULT_CAMERA_PAGE_URL: &str = "https://hebbian-robotics.github.io/livekit-cameras/";

fn connectable_local_address(address: SocketAddr) -> SocketAddr {
    let ip = match address.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
        IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
        ip @ (IpAddr::V4(_) | IpAddr::V6(_)) => ip,
    };
    SocketAddr::new(ip, address.port())
}

pub use hebbian_contracts::CameraPublishIssuer;

#[derive(Debug, Clone)]
pub struct SharedCameraRoom {
    pub room: String,
    pub role: SharedCameraRole,
    pub recording_notice: SharedRecordingNotice,
}

// INVARIANT: Publishing a camera and watching it are separate grants. A robot
// can supply a feed its own users may not see.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharedCameraRole {
    Watch,
    Publish,
    PublishAndWatch,
}

impl SharedCameraRole {
    #[must_use]
    pub fn new(publishes: bool, watches: bool) -> Option<Self> {
        match (publishes, watches) {
            (true, true) => Some(Self::PublishAndWatch),
            (true, false) => Some(Self::Publish),
            (false, true) => Some(Self::Watch),
            (false, false) => None,
        }
    }

    #[must_use]
    pub fn publishes(self) -> bool {
        matches!(self, Self::Publish | Self::PublishAndWatch)
    }

    #[must_use]
    pub fn watches(self) -> bool {
        matches!(self, Self::Watch | Self::PublishAndWatch)
    }
}

#[derive(Debug, Clone)]
pub struct WebSettings {
    pub local_cameras_only: bool,
    pub camera_publish_issuer: CameraPublishIssuer,
    pub recordings_directory: PathBuf,
    pub recording_archive: Option<recordings::RecordingArchive>,
    pub enable_recording: bool,
    pub media_address: Option<SocketAddr>,
    pub disable_camera_forwarding: bool,
    pub media_executable: PathBuf,
    pub room: Option<String>,
    pub shared_cameras: BTreeMap<CameraName, SharedCameraRoom>,
    pub camera_page_url: String,
    pub media_status: crate::media_status::MediaStatus,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RecordingPolicy {
    Optional,
    Required,
}

#[derive(Clone)]
pub enum MediaCapabilities {
    LocalOnly,
    LiveKit {
        credentials: Credentials,
        recording: Option<RecordingPolicy>,
    },
}

impl MediaCapabilities {
    // INVARIANT: Resolve startup requirements once for the server and media companion.
    pub fn resolve(settings: &WebSettings) -> anyhow::Result<Self> {
        let policy = match std::env::var("RUA_RECORDING_POLICY").as_deref() {
            Ok("optional") | Err(std::env::VarError::NotPresent) => RecordingPolicy::Optional,
            Ok("required") => RecordingPolicy::Required,
            _ => anyhow::bail!("RUA_RECORDING_POLICY must be optional or required"),
        };
        ensure!(
            policy != RecordingPolicy::Required
                || (settings.enable_recording && !settings.local_cameras_only),
            "Required session recording needs recording enabled and LiveKit configured"
        );
        if settings.local_cameras_only {
            return Ok(Self::LocalOnly);
        }
        let credentials = Credentials::from_environment().context(
            "LiveKit is required for server startup. Run lk cloud auth or configure the LiveKit environment variables. For local cameras only, pass --local-only-no-remote-cameras",
        )?;
        if settings.enable_recording {
            let requirement =
                "Recording requires FFmpeg on PATH. Install FFmpeg or pass --no-recording";
            let mut ffmpeg = std::process::Command::new("ffmpeg");
            crate::child_process_group::remove_operator_credentials(&mut ffmpeg);
            let version = ffmpeg.arg("-version").output().context(requirement)?;
            ensure!(version.status.success(), "{requirement}");
        }
        Ok(Self::LiveKit {
            credentials,
            recording: settings.enable_recording.then_some(policy),
        })
    }

    #[must_use]
    pub fn recording_required(&self) -> bool {
        matches!(
            self,
            Self::LiveKit {
                recording: Some(RecordingPolicy::Required),
                ..
            }
        )
    }

    #[must_use]
    pub fn remote_cameras(&self) -> bool {
        matches!(self, Self::LiveKit { .. })
    }
}

enum CameraPublisherAccess {
    Local,
    Gateway(uuid::Uuid),
    Disabled,
}

#[derive(Clone)]
struct CameraGrant {
    camera: SharedCameraRoom,
    revoked: Arc<AtomicBool>,
}

#[derive(Default)]
struct SharedCameraGrants(RwLock<BTreeMap<CameraName, CameraGrant>>);

impl SharedCameraGrants {
    fn snapshot(&self) -> BTreeMap<CameraName, CameraGrant> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    // INVARIANT: Returns each feed this robot published and may no longer publish,
    // as (room, camera). Its publisher credentials must be revoked.
    fn replace(
        &self,
        cameras: BTreeMap<CameraName, SharedCameraRoom>,
    ) -> Vec<(String, CameraName)> {
        let mut current = self.0.write().unwrap_or_else(PoisonError::into_inner);
        let mut previous = std::mem::take(&mut *current);
        let lost_publishing = previous
            .iter()
            .filter(|(name, grant)| {
                grant.camera.role.publishes()
                    && !cameras.get(*name).is_some_and(|camera| {
                        camera.role.publishes() && camera.room == grant.camera.room
                    })
            })
            .map(|(name, grant)| (grant.camera.room.clone(), name.clone()))
            .collect();
        for (name, camera) in cameras {
            let revoked = match previous.remove(&name) {
                Some(grant)
                    if grant.camera.room == camera.room
                        && (camera.role.watches() || !grant.camera.role.watches()) =>
                {
                    grant.revoked
                }
                grant => {
                    if let Some(grant) = grant {
                        grant.revoked.store(true, Ordering::Release);
                    }
                    Arc::new(AtomicBool::new(false))
                }
            };
            current.insert(name, CameraGrant { camera, revoked });
        }
        for grant in previous.values() {
            grant.revoked.store(true, Ordering::Release);
        }
        lost_publishing
    }
}

impl From<BTreeMap<CameraName, SharedCameraRoom>> for SharedCameraGrants {
    fn from(cameras: BTreeMap<CameraName, SharedCameraRoom>) -> Self {
        let grants = Self::default();
        let _ = grants.replace(cameras);
        grants
    }
}

struct Access {
    publisher: CameraPublisherAccess,
    cameras: MediaCapabilities,
    room: String,
    shared_cameras: Arc<SharedCameraGrants>,
    camera_page_url: String,
}

fn camera_publisher_access(policy: CameraPublishIssuer) -> CameraPublisherAccess {
    match std::env::var("RUA_CAMERA_PUBLISH_ISSUER_TOKEN") {
        Ok(credential) => uuid::Uuid::parse_str(&credential).map_or(
            CameraPublisherAccess::Disabled,
            CameraPublisherAccess::Gateway,
        ),
        Err(std::env::VarError::NotPresent)
            if matches!(policy, CameraPublishIssuer::AllowLocal) =>
        {
            CameraPublisherAccess::Local
        }
        Err(_) => CameraPublisherAccess::Disabled,
    }
}

// WHY: LiveKit can refuse briefly while it restarts or reconnects. Retrying for a
// few seconds covers that without holding a configuration change for long.
pub(crate) async fn revoke_publisher(
    credentials: &Credentials,
    room: &str,
    camera: &CameraName,
    changed_at: std::time::SystemTime,
) {
    let mut delay = Duration::from_millis(250);
    for attempt in 1..=8 {
        match credentials
            .revoke_issued_before(room, camera.as_str(), changed_at)
            .await
        {
            Ok(_) => return,
            Err(error) if attempt == 8 => {
                tracing::error!(%error, room, camera = camera.as_str(), "Could not revoke a former camera publisher");
            }
            Err(_) => {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(30));
            }
        }
    }
}

fn livekit_credentials(capabilities: &MediaCapabilities) -> Option<Credentials> {
    match capabilities {
        MediaCapabilities::LiveKit { credentials, .. } => Some(credentials.clone()),
        MediaCapabilities::LocalOnly => None,
    }
}

fn credentials(access: &Access) -> Result<&Credentials, Refusal> {
    match &access.cameras {
        MediaCapabilities::LiveKit { credentials, .. } => Ok(credentials),
        MediaCapabilities::LocalOnly => Err(refusal(
            StatusCode::CONFLICT,
            "Local cameras only. Remote cameras require LiveKit.",
        )),
    }
}

#[derive(Clone)]
pub struct SharedCameraSession {
    authorization: SessionAuthorization,
    _capacity: Arc<[tokio::sync::OwnedSemaphorePermit]>,
    journal: Arc<SharedCameraJournal>,
}

impl SharedCameraSession {
    #[must_use]
    pub fn new(
        authorization: SessionAuthorization,
        capacity: Arc<[tokio::sync::OwnedSemaphorePermit]>,
        journal: Arc<SharedCameraJournal>,
    ) -> Self {
        Self {
            authorization,
            _capacity: capacity,
            journal,
        }
    }
}

async fn shared_camera_names(State(access): State<Arc<Access>>) -> impl IntoResponse {
    (
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(
            access
                .shared_cameras
                .snapshot()
                .into_iter()
                .filter(|(_, grant)| grant.camera.role.watches())
                .map(|(name, _)| name)
                .collect::<Vec<_>>(),
        ),
    )
}

async fn create_token(
    State(access): State<Arc<Access>>,
    session: Option<Extension<SharedCameraSession>>,
) -> Result<Response, Refusal> {
    let credentials = credentials(&access)?;
    let viewer = session.map(|Extension(viewer)| viewer);
    if viewer.is_some() && !credentials.supports_viewer_revocation() {
        return Err(refusal(
            StatusCode::CONFLICT,
            "Shared camera previews use HTTP snapshots on this instance",
        ));
    }
    let identity = format!("workspace-viewer-{}", uuid::Uuid::new_v4().simple());
    let subscribe = |room: &str| {
        if viewer.is_some() {
            credentials.revocable_viewer_access(room, &identity)
        } else {
            credentials.watcher_access(room, WatcherRole::Viewer)
        }
        .map_err(|error| refusal(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))
    };
    let mut granted = subscribe(&access.room)?;
    let shared_cameras: BTreeMap<_, _> = access
        .shared_cameras
        .snapshot()
        .into_iter()
        .filter(|(_, grant)| grant.camera.role.watches())
        .collect();
    for (name, grant) in &shared_cameras {
        let subscription = subscribe(&grant.camera.room)?;
        granted.shared_cameras.push(SharedCameraAccess {
            name: name.clone(),
            server_url: subscription.server_url,
            token: subscription.token,
        });
    }
    if let Some(viewer) = viewer {
        let shared_grants = shared_cameras
            .into_values()
            .map(|grant| (grant.camera.room, grant.revoked))
            .collect::<BTreeMap<_, _>>();
        let rooms = std::iter::once(access.room.clone())
            .chain(shared_grants.keys().cloned())
            .collect::<BTreeSet<_>>();
        let (recorded, ready) = tokio::sync::oneshot::channel();
        let credentials = credentials.clone();
        // INVARIANT: The task owns both the durable grant and its cleanup even
        // if the HTTP request is dropped while journaling the grant.
        tokio::spawn(async move {
            let result = viewer.journal.record(identity.clone(), rooms.clone()).await;
            if let Err(error) = &result {
                tracing::error!(%error, "Could not persist the LiveKit viewer grant");
            }
            let saved = result.is_ok();
            let response_waiting = recorded.send(result).is_ok();
            if saved && response_waiting {
                watch_shared_viewer(credentials, viewer, rooms, identity, shared_grants).await;
            } else if saved {
                viewer.journal.finish(identity).await;
            }
        });
        if !matches!(ready.await, Ok(Ok(()))) {
            return Err(refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                "Shared camera session recovery is unavailable",
            ));
        }
    }
    Ok((
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(granted),
    )
        .into_response())
}

async fn watch_shared_viewer(
    credentials: Credentials,
    viewer: SharedCameraSession,
    mut rooms: BTreeSet<String>,
    identity: String,
    mut shared_grants: BTreeMap<String, Arc<AtomicBool>>,
) {
    let now = tokio::time::Instant::now();
    let join_deadline = now + SHARED_VIEWER_JOIN_WINDOW;
    // WHY: Bound orphaned watchers during a room service outage without
    // disconnecting viewers whose presence and access are still confirmed.
    let mut deadline = now + VIEWER_PRESENCE_GRACE;
    let mut next_connection_check = join_deadline;
    let mut recheck_delay = crate::workspace_catalog::first_recheck_delay();
    let mut phase = ViewerActivity::new(&PENDING_VIEWERS);
    let mut confirmed_absent = false;
    let mut revoked_rooms = tokio::task::JoinSet::new();
    while tokio::time::Instant::now() < deadline
        && matches!(
            tokio::time::timeout_at(deadline, viewer.authorization.is_valid()).await,
            Ok(true)
        )
    {
        shared_grants.retain(|room, revoked| {
            if !revoked.load(Ordering::Acquire) {
                return true;
            }
            rooms.remove(room);
            let (credentials, room, identity) =
                (credentials.clone(), room.clone(), identity.clone());
            revoked_rooms.spawn(async move {
                revoke_viewer_rooms(
                    &credentials,
                    &BTreeSet::from([room]),
                    &identity,
                    join_deadline,
                )
                .await;
            });
            false
        });
        let now = tokio::time::Instant::now();
        if now >= next_connection_check {
            let presence = tokio::time::timeout(
                Duration::from_secs(5),
                viewer_present(&credentials, &rooms, &identity),
            )
            .await
            .unwrap_or(ViewerPresence::Unknown);
            if matches!(presence, ViewerPresence::Connected) {
                phase.transition(&ACTIVE_VIEWERS);
            }
            let Some(next_deadline) = presence.deadline(now, deadline) else {
                // INVARIANT: Every room confirmed absence after the last possible join.
                confirmed_absent = true;
                break;
            };
            deadline = next_deadline;
            next_connection_check = now + Duration::from_secs(15);
        }
        tokio::time::sleep_until((tokio::time::Instant::now() + recheck_delay).min(deadline)).await;
        recheck_delay = Duration::from_secs(2);
    }
    phase.transition(&CLOSING_VIEWERS);
    let cleanup_started = tokio::time::Instant::now();
    if !confirmed_absent {
        revoke_viewer_rooms(&credentials, &rooms, &identity, join_deadline).await;
    }
    while let Some(result) = revoked_rooms.join_next().await {
        if let Err(error) = result {
            tracing::error!(%error, "Shared camera revocation failed");
            return;
        }
    }
    viewer.journal.finish(identity).await;
    tracing::info!(
        cleanup_ms = cleanup_started.elapsed().as_millis(),
        confirmed_absent,
        "Camera viewer closed"
    );
}

static PENDING_VIEWERS: AtomicUsize = AtomicUsize::new(0);
static ACTIVE_VIEWERS: AtomicUsize = AtomicUsize::new(0);
static CLOSING_VIEWERS: AtomicUsize = AtomicUsize::new(0);

struct ViewerActivity(&'static AtomicUsize);

impl ViewerActivity {
    fn new(counter: &'static AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self::report();
        Self(counter)
    }

    fn transition(&mut self, next: &'static AtomicUsize) {
        if !std::ptr::eq(self.0, next) {
            self.0.fetch_sub(1, Ordering::Relaxed);
            next.fetch_add(1, Ordering::Relaxed);
            self.0 = next;
            Self::report();
        }
    }

    fn report() {
        tracing::info!(
            pending = PENDING_VIEWERS.load(Ordering::Relaxed),
            active = ACTIVE_VIEWERS.load(Ordering::Relaxed),
            closing = CLOSING_VIEWERS.load(Ordering::Relaxed),
            "Camera viewer counts"
        );
    }
}

impl Drop for ViewerActivity {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
        Self::report();
    }
}

const VIEWER_PRESENCE_GRACE: Duration = Duration::from_mins(10);

enum ViewerPresence {
    Connected,
    Disconnected,
    Unknown,
}

impl ViewerPresence {
    fn deadline(
        self,
        now: tokio::time::Instant,
        previous: tokio::time::Instant,
    ) -> Option<tokio::time::Instant> {
        match self {
            Self::Connected => Some(now + VIEWER_PRESENCE_GRACE),
            Self::Disconnected => None,
            Self::Unknown => Some(previous),
        }
    }
}

async fn viewer_present(
    credentials: &Credentials,
    rooms: &BTreeSet<String>,
    identity: &str,
) -> ViewerPresence {
    let mut presence = ViewerPresence::Disconnected;
    for room in rooms {
        match credentials.viewer_connected(room, identity).await {
            Ok(true) => return ViewerPresence::Connected,
            Ok(false) => {}
            Err(_) => presence = ViewerPresence::Unknown,
        }
    }
    presence
}

async fn revoke_viewer_rooms(
    credentials: &Credentials,
    rooms: &BTreeSet<String>,
    identity: &str,
    join_deadline: tokio::time::Instant,
) {
    loop {
        let mut removals = tokio::task::JoinSet::new();
        for room in rooms {
            let room = room.clone();
            let credentials = credentials.clone();
            let identity = identity.to_owned();
            removals.spawn(async move {
                revoke_shared_viewer(&credentials, &room, &identity, join_deadline).await;
            });
        }
        let mut completed = true;
        while let Some(result) = removals.join_next().await {
            completed &= result.is_ok();
        }
        if completed {
            return;
        }
        tracing::error!("A LiveKit viewer removal task exited unexpectedly. Retrying.");
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

async fn revoke_shared_viewer(
    credentials: &Credentials,
    room: &str,
    identity: &str,
    join_deadline: tokio::time::Instant,
) {
    // WHY: Bound simultaneous cleanup requests during recovery. Release the permit
    // before sleeping so an unavailable room cannot block the rest of the fleet.
    static CLEANUP_REQUESTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
    let mut failures = 0_u32;
    loop {
        let delay = {
            let _permit = CLEANUP_REQUESTS.acquire().await;
            if failures > 0
                && tokio::time::Instant::now() >= join_deadline
                && matches!(
                    tokio::time::timeout(
                        Duration::from_secs(5),
                        credentials.viewer_connected(room, identity)
                    )
                    .await,
                    Ok(Ok(false))
                )
            {
                return;
            }
            match credentials.revoke_viewer(room, identity).await {
                Ok(ViewerRemoval::Revoked) => return,
                Ok(ViewerRemoval::NotConnected) if tokio::time::Instant::now() >= join_deadline => {
                    return;
                }
                Ok(ViewerRemoval::NotConnected) => {
                    failures = 0;
                    Duration::from_secs(2)
                }
                Err(error) => {
                    failures = failures.saturating_add(1);
                    let ceiling = (2_u64 << failures.min(6)).min(120);
                    let retry_seconds =
                        ceiling / 2 + u64::from(uuid::Uuid::new_v4().as_bytes()[0]) % (ceiling / 2);
                    if failures.is_power_of_two() {
                        tracing::warn!(%error, failures, retry_seconds, "Could not confirm LiveKit viewer removal. Retrying.");
                    }
                    Duration::from_secs(retry_seconds)
                }
            }
        };
        tokio::time::sleep(delay).await;
    }
}

// INVARIANT: Only the in-process workspace and fleet routers can grant this authorization.
#[derive(Clone, Copy)]
pub struct AuthorizedCameraPublisher;

fn authorize_camera_publishing(
    publisher: &CameraPublisherAccess,
    peer: SocketAddr,
    headers: &HeaderMap,
) -> Result<(), Refusal> {
    match publisher {
        CameraPublisherAccess::Disabled => {
            return Err(refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                "Camera publishing issuer is not configured",
            ));
        }
        CameraPublisherAccess::Gateway(expected) => {
            let actual = headers
                .get(header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("Bearer "))
                .and_then(|value| uuid::Uuid::parse_str(value).ok());
            if !actual
                .is_some_and(|actual| bool::from(expected.as_bytes().ct_eq(actual.as_bytes())))
            {
                return Err(refusal(
                    StatusCode::UNAUTHORIZED,
                    "Invalid camera publishing issuer credential",
                ));
            }
        }
        CameraPublisherAccess::Local => {
            let local_host = headers
                .get(header::HOST)
                .and_then(|value| value.to_str().ok())
                .and_then(|host| host.parse::<Authority>().ok())
                .is_some_and(|authority| {
                    let host = authority.host();
                    host.eq_ignore_ascii_case("localhost")
                        || host
                            .trim_matches(['[', ']'])
                            .parse::<IpAddr>()
                            .is_ok_and(|address| address.to_canonical().is_loopback())
                });
            if !peer.ip().to_canonical().is_loopback() || !local_host {
                return Err(refusal(
                    StatusCode::FORBIDDEN,
                    "Request camera publishing access over local loopback",
                ));
            }
        }
    }
    Ok(())
}

async fn create_camera_publish_token(
    State(access): State<Arc<Access>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    authorized: Option<axum::Extension<AuthorizedCameraPublisher>>,
    Json(request): Json<CameraPublishRequest>,
) -> Result<Response, Refusal> {
    if authorized.is_none() {
        authorize_camera_publishing(&access.publisher, peer, &headers)?;
    }
    let room = publishing_room(&access, request.name.as_str())?;
    let granted = credentials(&access)?
        .camera_access(&room, request.name.as_str(), CameraLifetime::Publisher)
        .map_err(|error| refusal(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    Ok((
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(granted),
    )
        .into_response())
}

fn publishing_room(access: &Access, name: &str) -> Result<String, Refusal> {
    match access.shared_cameras.snapshot().get(name) {
        Some(grant) if grant.camera.role.publishes() => Ok(grant.camera.room.clone()),
        Some(_) => Err(refusal(
            StatusCode::FORBIDDEN,
            "This control group can only view the shared camera",
        )),
        None => Ok(access.room.clone()),
    }
}

async fn create_camera_invite(
    State(access): State<Arc<Access>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    authorized: Option<axum::Extension<AuthorizedCameraPublisher>>,
    Json(request): Json<CameraInviteRequest>,
) -> Result<Response, Refusal> {
    if authorized.is_none() {
        authorize_camera_publishing(&access.publisher, peer, &headers)?;
    }
    let room = publishing_room(&access, &request.label)?;
    let invite: CameraInvite = credentials(&access)?
        .camera_invite(&room, &request.label, &access.camera_page_url)
        .map_err(|error| {
            let status = match error {
                server_access::AccessError::CameraCannotReachServer(_) => StatusCode::CONFLICT,
                server_access::AccessError::MissingCredentials(_)
                | server_access::AccessError::CliConfigurationRead(_)
                | server_access::AccessError::InvalidCliConfiguration
                | server_access::AccessError::MissingDefaultProject
                | server_access::AccessError::ReservedSimulatorName
                | server_access::AccessError::Camera(_)
                | server_access::AccessError::Token(_)
                | server_access::AccessError::Room(_)
                | server_access::AccessError::Participant(_)
                | server_access::AccessError::Timeout
                | server_access::AccessError::Invite(_) => StatusCode::BAD_REQUEST,
            };
            refusal(status, error.to_string())
        })?;
    Ok((
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(invite),
    )
        .into_response())
}

pub struct Mounted {
    pub recording: RecordingManager,
    pub recording_library: recordings::RecordingLibrary,
    pub control_groups: ServedControlGroups,
    camera_proxy: Option<Arc<crate::camera_proxy::CameraProxy>>,
    shared_camera_grants: Arc<SharedCameraGrants>,
    publisher_revocation: Option<(Credentials, tokio::runtime::Handle)>,
}

impl Mounted {
    pub fn revoke_shared_camera_grants(&self) {
        let lost = self.shared_camera_grants.replace(BTreeMap::new());
        self.revoke_publishers(lost);
    }

    pub fn replace_shared_camera_grants(&self, cameras: BTreeMap<CameraName, SharedCameraRoom>) {
        self.recording.replace_camera_rooms(
            cameras
                .values()
                .filter(|camera| camera.role.watches())
                .map(|camera| (camera.room.clone(), camera.recording_notice.clone()))
                .collect(),
        );
        let lost = self.shared_camera_grants.replace(cameras);
        self.revoke_publishers(lost);
    }

    // WHY: A publisher token outlives the edit that moved or cleared its feed.
    // Publishers join as the camera's name, so removing that participant with a
    // revocation time rejects every token issued before the change. A new
    // publisher requests its token after the change.
    // INVARIANT: Revocation is scoped to access granted before this change, so
    // it can retry in the background without holding the controller and
    // without ever removing the publisher that replaces this one.
    fn revoke_publishers(&self, lost: Vec<(String, CameraName)>) {
        let Some((credentials, runtime)) = self.publisher_revocation.clone() else {
            return;
        };
        let changed_at = std::time::SystemTime::now();
        for (room, camera) in lost {
            let credentials = credentials.clone();
            runtime.spawn(async move {
                revoke_publisher(&credentials, &room, &camera, changed_at).await;
            });
        }
    }

    // WHY: The companion's inventory checks frame age for both local and subscribed tracks.
    // Its lifecycle endpoint only describes locally owned capture devices.
    pub async fn camera_health(
        &self,
        required: &BTreeMap<CameraName, hebbian_contracts::CameraBinding>,
    ) -> BTreeMap<CameraName, hebbian_contracts::CameraStatus> {
        use hebbian_contracts::{CameraPublication, CameraStatus};
        let Some(proxy) = self.camera_proxy.as_ref() else {
            return BTreeMap::new();
        };
        let (inventory, local) = tokio::join!(proxy.inventory(), proxy.camera_status());
        let mut statuses = local.unwrap_or_default();
        let Some(inventory) = inventory else {
            return required
                .keys()
                .map(|name| {
                    (
                        name.clone(),
                        CameraStatus::Failed {
                            detail: "Camera inventory unavailable".into(),
                        },
                    )
                })
                .collect();
        };
        let mut fresh = std::collections::BTreeSet::new();
        for camera in inventory {
            let Ok(name) = CameraName::try_from(camera.name) else {
                continue;
            };
            if camera.available {
                fresh.insert(name.clone());
                statuses.entry(name).or_insert(CameraStatus::Capturing {
                    publication: CameraPublication::Publishing,
                });
            } else {
                statuses.entry(name).or_insert(CameraStatus::Stalled);
            }
        }
        for name in required.keys() {
            if !fresh.contains(name) {
                let status = statuses
                    .entry(name.clone())
                    .or_insert(CameraStatus::Starting);
                if matches!(status, CameraStatus::Capturing { .. }) {
                    *status = CameraStatus::Stalled;
                }
            }
        }
        statuses
    }

    pub fn attach_job_cameras(&self, runtime: &JobRuntime) {
        if let Some(proxy) = &self.camera_proxy {
            let inventory_proxy = Arc::clone(proxy);
            runtime.attach_camera_inventory(Arc::new(move || {
                let proxy = Arc::clone(&inventory_proxy);
                Box::pin(async move { proxy.inventory().await })
            }));
            let proxy = Arc::clone(proxy);
            runtime.attach_job_cameras(Arc::new(move |name, maximum_bytes| {
                let proxy = Arc::clone(&proxy);
                Box::pin(async move {
                    proxy
                        .capture_frame(&name, std::time::Duration::from_millis(500), maximum_bytes)
                        .await
                })
            }));
        }
    }

    pub fn attach_control_groups(&self, control_groups: &BTreeMap<String, LinkHandle>) {
        let _ = self.control_groups.set(control_groups.clone());
    }
}

async fn media_status_response(
    media_status: &crate::media_status::MediaStatus,
    proxy: Option<&crate::camera_proxy::CameraProxy>,
) -> Result<Json<hebbian_contracts::MediaStatusReport>, Refusal> {
    media_status
        .report_with_cameras(proxy)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::debug!(%error, "Camera status unavailable");
            refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                "Camera status could not be refreshed".to_owned(),
            )
        })
}

pub fn mount(
    runtime: &tokio::runtime::Handle,
    address: SocketAddr,
    settings: WebSettings,
    capabilities: MediaCapabilities,
    controller_available: impl Fn() -> bool + Send + Sync + 'static,
) -> (Router, Mounted) {
    mount_with_telemetry(
        runtime,
        TelemetrySource::new(address, None),
        settings,
        capabilities,
        None,
        controller_available,
    )
}

pub fn mount_with_telemetry(
    runtime: &tokio::runtime::Handle,
    telemetry: TelemetrySource,
    settings: WebSettings,
    capabilities: MediaCapabilities,
    assignment: Option<AssignmentCheck>,
    controller_available: impl Fn() -> bool + Send + Sync + 'static,
) -> (Router, Mounted) {
    let room = settings.room.unwrap_or_else(new_room_name);
    let recording_library =
        recordings::RecordingLibrary::new(settings.recordings_directory.clone())
            .with_archive(settings.recording_archive.clone());
    let recording = match &capabilities {
        MediaCapabilities::LiveKit {
            credentials,
            recording: Some(_),
        } => Some(RecordingConfiguration {
            credentials: credentials.clone(),
            room: room.clone(),
            camera_rooms: settings
                .shared_cameras
                .values()
                .filter(|camera| camera.role.watches())
                .map(|camera| (camera.room.clone(), camera.recording_notice.clone()))
                .collect(),
            directory: settings.recordings_directory,
            executable: settings.media_executable,
            archive: settings.recording_archive,
        }),
        MediaCapabilities::LocalOnly | MediaCapabilities::LiveKit { .. } => None,
    };
    let server_capabilities = ServerCapabilities {
        remote_cameras: capabilities.remote_cameras(),
        recording: recording.is_some(),
        recording_required: capabilities.recording_required(),
    };
    let media_connect_address = settings.media_address.map(connectable_local_address);
    // WHY: The manager spawns its recording announcer, so it needs the server's runtime.
    let _runtime = runtime.enter();
    let manager = RecordingManager::new(recording, telemetry, controller_available);
    let control_groups = ServedControlGroups::default();
    let recording_manager = manager.clone();
    let upload_manager = manager.clone();
    let recording_library = recording_library
        .with_active_recording(move || recording_manager.active_recording())
        .with_archive_upload_guard(move |name| upload_manager.archive_upload_pending(name));
    let publisher = camera_publisher_access(settings.camera_publish_issuer);
    let shared_camera_grants = Arc::new(SharedCameraGrants::from(settings.shared_cameras));
    let publisher_revocation =
        livekit_credentials(&capabilities).map(|credentials| (credentials, runtime.clone()));
    let access = Arc::new(Access {
        publisher,
        cameras: capabilities,
        room,
        shared_cameras: Arc::clone(&shared_camera_grants),
        camera_page_url: settings.camera_page_url,
    });
    let media_status = settings.media_status;
    let proxy = crate::camera_proxy::camera_proxy(media_connect_address);
    let status_proxy = proxy.clone();
    let router =
        live_camera_routes(
            access,
            control_groups.clone(),
            proxy.clone(),
            settings.disable_camera_forwarding,
            assignment,
        )
        .route(
            "/capabilities",
            get(move || async move {
                (
                    [(header::CACHE_CONTROL, "no-store")],
                    Json(server_capabilities),
                )
            }),
        )
        .route(
            "/recording/enabled",
            get(move || async move { Json(server_capabilities.recording) }),
        )
        .route(
            "/media/status",
            get(move || async move {
                media_status_response(&media_status, status_proxy.as_deref()).await
            }),
        )
        .merge(crate::recording::router(manager.clone()))
        .merge(recordings::router(recording_library.clone()));
    (
        router,
        Mounted {
            recording: manager,
            recording_library,
            control_groups,
            camera_proxy: proxy,
            shared_camera_grants,
            publisher_revocation,
        },
    )
}

fn live_camera_routes(
    access: Arc<Access>,
    control_groups: ServedControlGroups,
    proxy: Option<Arc<crate::camera_proxy::CameraProxy>>,
    disable_camera_forwarding: bool,
    assignment: Option<AssignmentCheck>,
) -> Router {
    let grants = Router::new()
        .route("/media/access-token", get(create_token))
        .route("/media/shared-cameras", get(shared_camera_names))
        .route("/media/camera-invites", post(create_camera_invite))
        .route(
            "/media/camera-publish-token",
            post(create_camera_publish_token),
        )
        .with_state(access);
    let camera_routes = if disable_camera_forwarding {
        grants.merge(crate::camera_proxy::observation_router(
            control_groups,
            None,
        ))
    } else {
        grants
            .merge(crate::camera_proxy::observation_router(
                control_groups,
                proxy.clone(),
            ))
            .merge(crate::camera_proxy::router(proxy))
    };
    // INVARIANT: Only a current assignment may issue new grants or expose live captures.
    match assignment {
        Some(check) => camera_routes.route_layer(axum::middleware::from_fn_with_state(
            check,
            require_camera_assignment,
        )),
        None => camera_routes,
    }
}

async fn require_camera_assignment(
    State(check): State<AssignmentCheck>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<Response, Refusal> {
    confirm_assignment(&check)
        .await
        .map_err(|reason| refusal(StatusCode::SERVICE_UNAVAILABLE, reason))?;
    Ok(next.run(request).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8792"));
        headers
    }

    #[tokio::test]
    async fn hosted_camera_publishing_refuses_loopback_without_the_issuer_credential()
    -> anyhow::Result<()> {
        let issuer = uuid::Uuid::new_v4();
        let access = Arc::new(Access {
            publisher: CameraPublisherAccess::Gateway(issuer),
            cameras: MediaCapabilities::LocalOnly,
            room: "test-room".to_owned(),
            shared_cameras: Arc::default(),
            camera_page_url: String::new(),
        });
        let mut authenticated_headers = local_headers();
        authenticated_headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {issuer}"))?,
        );
        let mut wrong_issuer_headers = local_headers();
        wrong_issuer_headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", uuid::Uuid::new_v4()))?,
        );
        for (headers, expected_status) in [
            (local_headers(), StatusCode::UNAUTHORIZED),
            (wrong_issuer_headers, StatusCode::UNAUTHORIZED),
            (authenticated_headers, StatusCode::CONFLICT),
        ] {
            let result = create_camera_publish_token(
                State(Arc::clone(&access)),
                ConnectInfo("127.0.0.1:1234".parse()?),
                headers,
                None,
                Json(CameraPublishRequest {
                    name: hebbian_contracts::CameraName::try_from("wrist")?,
                }),
            )
            .await;
            assert_eq!(result.into_response().status(), expected_status);
        }
        Ok(())
    }

    #[tokio::test]
    async fn hosted_camera_invite_requires_camera_issuer_and_signs_a_publish_only_grant()
    -> anyhow::Result<()> {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

        let issuer = uuid::Uuid::new_v4();
        let access = Arc::new(Access {
            publisher: CameraPublisherAccess::Gateway(issuer),
            cameras: MediaCapabilities::LiveKit {
                credentials: Credentials::from_values([
                    Some("wss://camera.example".to_owned()),
                    Some("test-api-key".to_owned()),
                    Some("test-api-secret".to_owned()),
                ])?,
                recording: None,
            },
            room: "assigned-room".into(),
            shared_cameras: Arc::default(),
            camera_page_url: DEFAULT_CAMERA_PAGE_URL.into(),
        });
        let request = || {
            Json(CameraInviteRequest {
                label: "desk".to_owned(),
            })
        };
        let peer = "192.0.2.1:1234".parse()?;
        let refused = create_camera_invite(
            State(Arc::clone(&access)),
            ConnectInfo(peer),
            HeaderMap::new(),
            None,
            request(),
        )
        .await
        .into_response();
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {issuer}"))?,
        );
        let granted =
            create_camera_invite(State(access), ConnectInfo(peer), headers, None, request())
                .await
                .into_response();
        assert_eq!(granted.status(), StatusCode::OK);
        assert_eq!(granted.headers()[header::CACHE_CONTROL], "no-store");
        let body = axum::body::to_bytes(granted.into_body(), 512 * 1024).await?;
        let invite: CameraInvite = serde_json::from_slice(&body)?;
        assert_eq!(invite.camera_name.as_str(), "desk");
        assert_eq!(invite.server_url, "wss://camera.example");
        let encoded = invite
            .token
            .split('.')
            .nth(1)
            .context("Missing token payload")?;
        let claims: serde_json::Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded)?)?;
        assert_eq!(claims["video"]["room"], "assigned-room");
        assert_eq!(claims["video"]["canPublish"], true);
        assert_ne!(claims["video"]["canSubscribe"], true);
        Ok(())
    }

    #[tokio::test]
    async fn loopback_camera_publisher_receives_non_cacheable_access() -> anyhow::Result<()> {
        let livekit_url = "wss://camera.example";
        let access = Arc::new(Access {
            publisher: CameraPublisherAccess::Local,
            cameras: MediaCapabilities::LiveKit {
                credentials: Credentials::from_values([
                    Some(livekit_url.to_owned()),
                    Some("test-api-key".to_owned()),
                    Some("test-api-secret".to_owned()),
                ])?,
                recording: None,
            },
            room: "test-room".to_owned(),
            shared_cameras: Arc::default(),
            camera_page_url: String::new(),
        });
        let response = create_camera_publish_token(
            State(access),
            ConnectInfo("127.0.0.1:1234".parse()?),
            local_headers(),
            None,
            Json(CameraPublishRequest {
                name: hebbian_contracts::CameraName::try_from("wrist")?,
            }),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let body = axum::body::to_bytes(response.into_body(), 8192).await?;
        let access: hebbian_contracts::RoomAccess = serde_json::from_slice(&body)?;
        assert_eq!(access.server_url, livekit_url);
        assert_eq!(access.token.split('.').count(), 3);
        Ok(())
    }

    fn shared_camera_access(
        credentials: &Credentials,
        camera: &CameraName,
        group: &str,
        permission: Option<bool>,
    ) -> Arc<Access> {
        Arc::new(Access {
            publisher: CameraPublisherAccess::Local,
            cameras: MediaCapabilities::LiveKit {
                credentials: credentials.clone(),
                recording: None,
            },
            room: group.to_owned(),
            shared_cameras: Arc::new(SharedCameraGrants::from(
                permission
                    .into_iter()
                    .map(|can_publish| {
                        (
                            camera.clone(),
                            SharedCameraRoom {
                                room: "shared-overview".into(),
                                role: if can_publish {
                                    SharedCameraRole::PublishAndWatch
                                } else {
                                    SharedCameraRole::Watch
                                },
                                recording_notice: SharedRecordingNotice::default(),
                            },
                        )
                    })
                    .collect::<BTreeMap<_, _>>(),
            )),
            camera_page_url: DEFAULT_CAMERA_PAGE_URL.into(),
        })
    }

    #[tokio::test]
    async fn shared_camera_grants_follow_the_groups_read_and_publish_access() -> anyhow::Result<()>
    {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        use hebbian_contracts::RoomAccess;

        fn video_claims(token: &str) -> anyhow::Result<serde_json::Value> {
            let payload = token.split('.').nth(1).context("missing token payload")?;
            Ok(serde_json::from_slice::<serde_json::Value>(&URL_SAFE_NO_PAD.decode(payload)?)?["video"].clone())
        }

        let camera = CameraName::try_from("overview")?;
        let credentials = Credentials::from_values([
            Some("wss://camera.example".into()),
            Some("test-api-key".into()),
            Some("test-api-secret".into()),
        ])?;
        for (group, permission) in [
            ("owner", Some(true)),
            ("viewer", Some(false)),
            ("unassigned", None),
        ] {
            let access = shared_camera_access(&credentials, &camera, group, permission);
            let response = create_token(State(access.clone()), None)
                .await
                .into_response();
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), 8192).await?;
            let grants: RoomAccess = serde_json::from_slice(&body)?;
            assert_eq!(video_claims(&grants.token)?["room"], group);
            assert_eq!(
                grants.shared_cameras.len(),
                usize::from(permission.is_some())
            );
            if let Some(grant) = grants.shared_cameras.first() {
                assert_eq!(grant.name, camera);
                let video = video_claims(&grant.token)?;
                assert_eq!(video["room"], "shared-overview");
                assert_eq!(video["canPublish"], false);
                assert_eq!(video["canSubscribe"], true);
            }

            let invite_response = create_camera_invite(
                State(Arc::clone(&access)),
                ConnectInfo("127.0.0.1:1234".parse()?),
                local_headers(),
                None,
                Json(CameraInviteRequest {
                    label: camera.to_string(),
                }),
            )
            .await
            .into_response();
            let response = create_camera_publish_token(
                State(access),
                ConnectInfo("127.0.0.1:1234".parse()?),
                local_headers(),
                None,
                Json(CameraPublishRequest {
                    name: camera.clone(),
                }),
            )
            .await
            .into_response();
            assert_eq!(invite_response.status(), response.status());
            if permission == Some(false) {
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
            } else {
                assert_eq!(response.status(), StatusCode::OK);
                let body = axum::body::to_bytes(response.into_body(), 8192).await?;
                let grant: RoomAccess = serde_json::from_slice(&body)?;
                let invite_body =
                    axum::body::to_bytes(invite_response.into_body(), 512 * 1024).await?;
                let invite: CameraInvite = serde_json::from_slice(&invite_body)?;
                assert_eq!(invite.camera_name, camera.as_str());
                assert_eq!(
                    video_claims(&invite.token)?["room"],
                    video_claims(&grant.token)?["room"]
                );
                let video = video_claims(&grant.token)?;
                assert_eq!(
                    video["room"],
                    if permission == Some(true) {
                        "shared-overview"
                    } else {
                        group
                    }
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn camera_publish_credentials_require_loopback_and_livekit() -> anyhow::Result<()> {
        let access = Arc::new(Access {
            publisher: CameraPublisherAccess::Local,
            cameras: MediaCapabilities::LocalOnly,
            room: "test-room".to_owned(),
            shared_cameras: Arc::default(),
            camera_page_url: String::new(),
        });
        for (peer, expected_status) in [
            ("192.0.2.1:1234", StatusCode::FORBIDDEN),
            ("127.0.0.1:1234", StatusCode::CONFLICT),
        ] {
            let result = create_camera_publish_token(
                State(Arc::clone(&access)),
                ConnectInfo(peer.parse()?),
                local_headers(),
                None,
                Json(CameraPublishRequest {
                    name: hebbian_contracts::CameraName::try_from("wrist")?,
                }),
            )
            .await;
            assert_eq!(result.into_response().status(), expected_status);
        }
        Ok(())
    }
}

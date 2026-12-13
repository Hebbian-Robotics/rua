// CONSTRAINT: External services must not block control or local reads. Tokens are signed
// locally; recording announcements use a bounded worker, and unavailable cameras
// report camera availability rather than blocking server request handling.

mod controller;

pub use controller::{ControllerScope, TelemetrySource};

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, ensure};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header, uri::Authority};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};

use crate::recording::{RecordingConfiguration, RecordingManager, SharedRecordingNotice};
use crate::web_types::{Refusal, ServedArms, refusal};
use hebbian_contracts::{
    CameraName, CameraPublishRequest, PhoneInvite, PhoneInviteRequest, ServerCapabilities,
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

pub const DEFAULT_PHONE_PAGE_URL: &str = "https://hebbian-robotics.github.io/livekit-cameras/";

fn connectable_local_address(address: SocketAddr) -> SocketAddr {
    let ip = match address.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
        IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    SocketAddr::new(ip, address.port())
}

#[derive(Debug, Clone, Copy, Default, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CameraPublishIssuerPolicy {
    AllowLocal,
    #[default]
    RequireGateway,
}

#[derive(Debug, Clone)]
pub struct SharedCameraRoom {
    pub room: String,
    pub can_publish: bool,
    pub recording_notice: SharedRecordingNotice,
}

#[derive(Debug, Clone)]
pub struct WebSettings {
    pub local_cameras_only: bool,
    pub camera_publish_issuer: CameraPublishIssuerPolicy,
    pub recordings_directory: PathBuf,
    pub recording_archive: Option<recordings::RecordingArchive>,
    pub enable_recording: bool,
    pub media_address: Option<SocketAddr>,
    pub disable_camera_forwarding: bool,
    pub media_executable: PathBuf,
    pub room: Option<String>,
    pub shared_cameras: BTreeMap<CameraName, SharedCameraRoom>,
    pub phone_page_url: String,
    pub media_status: crate::media_status::MediaStatus,
}

#[derive(Clone)]
pub enum MediaCapabilities {
    LocalOnly,
    LiveKit {
        credentials: Credentials,
        recording: bool,
    },
}

impl MediaCapabilities {
    // INVARIANT: Resolve startup requirements once for the server and media companion.
    pub fn resolve(settings: &WebSettings) -> anyhow::Result<Self> {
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
            recording: settings.enable_recording,
        })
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

struct Access {
    publisher: CameraPublisherAccess,
    cameras: MediaCapabilities,
    room: String,
    shared_cameras: BTreeMap<CameraName, SharedCameraRoom>,
    phone_page_url: String,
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
    _capacity: Arc<[tokio::sync::OwnedSemaphorePermit; 2]>,
}

impl SharedCameraSession {
    #[must_use]
    pub fn new(
        authorization: SessionAuthorization,
        capacity: [tokio::sync::OwnedSemaphorePermit; 2],
    ) -> Self {
        Self {
            authorization,
            _capacity: Arc::new(capacity),
        }
    }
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
    for (name, camera) in &access.shared_cameras {
        let subscription = subscribe(&camera.room)?;
        granted.shared_cameras.push(SharedCameraAccess {
            name: name.clone(),
            server_url: subscription.server_url,
            token: subscription.token,
        });
    }
    if let Some(viewer) = viewer {
        let rooms = std::iter::once(access.room.clone())
            .chain(
                access
                    .shared_cameras
                    .values()
                    .map(|camera| camera.room.clone()),
            )
            .collect::<std::collections::BTreeSet<_>>();
        tokio::spawn(watch_shared_viewer(
            credentials.clone(),
            viewer,
            rooms,
            identity,
        ));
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
    rooms: BTreeSet<String>,
    identity: String,
) {
    let now = tokio::time::Instant::now();
    let join_deadline = now + SHARED_VIEWER_JOIN_WINDOW;
    let deadline = now + Duration::from_mins(10);
    while matches!(
        tokio::time::timeout_at(deadline, viewer.authorization.is_valid()).await,
        Ok(true)
    ) {
        tokio::time::sleep_until(
            (tokio::time::Instant::now() + Duration::from_secs(2)).min(deadline),
        )
        .await;
    }
    let mut removals = tokio::task::JoinSet::new();
    for room in rooms {
        let credentials = credentials.clone();
        let identity = identity.clone();
        removals.spawn(async move {
            revoke_shared_viewer(&credentials, &room, &identity, join_deadline).await;
        });
    }
    if tokio::time::timeout(Duration::from_secs(90), async {
        while removals.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        tracing::error!("LiveKit did not confirm viewer revocation before the retry deadline");
    }
    drop(removals);
    drop(viewer);
}

async fn revoke_shared_viewer(
    credentials: &Credentials,
    room: &str,
    identity: &str,
    join_deadline: tokio::time::Instant,
) {
    loop {
        match credentials.revoke_viewer(room, identity).await {
            Ok(ViewerRemoval::Revoked) => return,
            Ok(ViewerRemoval::NotConnected) if tokio::time::Instant::now() >= join_deadline => {
                return;
            }
            Ok(ViewerRemoval::NotConnected) => {
                // WHY: A just-issued viewer can still join until the initial token expires.
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(_) => {
                tracing::warn!("Could not confirm LiveKit viewer removal. Retrying.");
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        }
    }
}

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
    Json(request): Json<CameraPublishRequest>,
) -> Result<Response, Refusal> {
    authorize_camera_publishing(&access.publisher, peer, &headers)?;
    let room = publishing_room(&access, request.name.as_str())?;
    let granted = credentials(&access)?
        .camera_access(room, request.name.as_str(), CameraLifetime::Publisher)
        .map_err(|error| refusal(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    Ok((
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(granted),
    )
        .into_response())
}

fn publishing_room<'a>(access: &'a Access, name: &str) -> Result<&'a str, Refusal> {
    match access.shared_cameras.get(name) {
        Some(camera) if camera.can_publish => Ok(&camera.room),
        Some(_) => Err(refusal(
            StatusCode::FORBIDDEN,
            "This arm can only view the shared camera",
        )),
        None => Ok(&access.room),
    }
}

async fn create_phone_invite(
    State(access): State<Arc<Access>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(request): Json<PhoneInviteRequest>,
) -> Result<Response, Refusal> {
    authorize_camera_publishing(&access.publisher, peer, &headers)?;
    let room = publishing_room(&access, &format!("phone_{}", request.label))?;
    let invite: PhoneInvite = credentials(&access)?
        .phone_invite(room, &request.label, &access.phone_page_url)
        .map_err(|error| {
            let status = match error {
                server_access::AccessError::PhoneCannotReachServer(_) => StatusCode::CONFLICT,
                _ => StatusCode::BAD_REQUEST,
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
    pub arms: ServedArms,
    camera_proxy: Option<Arc<crate::camera_proxy::CameraProxy>>,
}

impl Mounted {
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

    pub fn attach_arms(&self, arms: &BTreeMap<String, LinkHandle>) {
        let _ = self.arms.set(arms.clone());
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
            recording: true,
        } => Some(RecordingConfiguration {
            credentials: credentials.clone(),
            room: room.clone(),
            camera_rooms: settings
                .shared_cameras
                .values()
                .map(|camera| (camera.room.clone(), camera.recording_notice.clone()))
                .collect(),
            directory: settings.recordings_directory,
            executable: settings.media_executable,
            archive: settings.recording_archive,
        }),
        _ => None,
    };
    let server_capabilities = ServerCapabilities {
        remote_cameras: capabilities.remote_cameras(),
        recording: recording.is_some(),
    };
    let media_connect_address = settings.media_address.map(connectable_local_address);
    // WHY: The manager spawns its recording announcer, so it needs the server's runtime.
    let _runtime = runtime.enter();
    let manager = RecordingManager::new(recording, telemetry, controller_available);
    let arms = ServedArms::default();
    let recording_manager = manager.clone();
    let upload_manager = manager.clone();
    let recording_library = recording_library
        .with_active_recording(move || recording_manager.active_recording())
        .with_archive_upload_guard(move |name| upload_manager.archive_upload_pending(name));
    let publisher = match std::env::var("RUA_CAMERA_PUBLISH_ISSUER_TOKEN") {
        Ok(credential) => uuid::Uuid::parse_str(&credential).map_or(
            CameraPublisherAccess::Disabled,
            CameraPublisherAccess::Gateway,
        ),
        Err(std::env::VarError::NotPresent)
            if matches!(
                settings.camera_publish_issuer,
                CameraPublishIssuerPolicy::AllowLocal
            ) =>
        {
            CameraPublisherAccess::Local
        }
        Err(_) => CameraPublisherAccess::Disabled,
    };
    let access = Arc::new(Access {
        publisher,
        cameras: capabilities,
        room,
        shared_cameras: settings.shared_cameras,
        phone_page_url: settings.phone_page_url,
    });
    let media_status = settings.media_status;
    let proxy = crate::camera_proxy::camera_proxy(media_connect_address);
    let status_proxy = proxy.clone();
    let router =
        live_camera_routes(
            access,
            arms.clone(),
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
        .merge(recordings::router(recording_library));
    (
        router,
        Mounted {
            recording: manager,
            arms,
            camera_proxy: proxy,
        },
    )
}

fn live_camera_routes(
    access: Arc<Access>,
    arms: ServedArms,
    proxy: Option<Arc<crate::camera_proxy::CameraProxy>>,
    disable_camera_forwarding: bool,
    assignment: Option<AssignmentCheck>,
) -> Router {
    let grants = Router::new()
        .route("/media/access-token", get(create_token))
        .route("/media/phone-invites", post(create_phone_invite))
        .route(
            "/media/camera-publish-token",
            post(create_camera_publish_token),
        )
        .with_state(access);
    let camera_routes = if disable_camera_forwarding {
        grants.merge(crate::camera_proxy::observation_router(arms, None))
    } else {
        grants
            .merge(crate::camera_proxy::observation_router(arms, proxy.clone()))
            .merge(crate::camera_proxy::router(proxy))
    };
    // WHY: A parked group keeps its room assignment and historical data. Only
    // a current assignment may issue new grants or expose live captures.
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

    #[derive(prost::Message)]
    struct RemoveParticipantRequest {
        #[prost(string, tag = "1")]
        room: String,
        #[prost(string, tag = "2")]
        identity: String,
        #[prost(int64, tag = "3")]
        revoke_token_ts: i64,
    }

    #[tokio::test]
    async fn revoked_workspace_access_removes_a_viewer_from_each_livekit_room() -> anyhow::Result<()>
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let credentials = Credentials::from_values([
            Some(format!("http://{}", listener.local_addr()?)),
            Some("fixture-key".into()),
            Some("fixture-secret".into()),
        ])?;
        let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
        let routes = Router::new().route(
            "/twirp/livekit.RoomService/RemoveParticipant",
            post(move |body: axum::body::Bytes| {
                let sender = sender.clone();
                async move {
                    let _ = sender.send(body);
                    Vec::<u8>::new()
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, routes).await });
        let allowed = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let first_check = Arc::new(tokio::sync::Notify::new());
        let authorization = SessionAuthorization::new({
            let allowed = Arc::clone(&allowed);
            let first_check = Arc::clone(&first_check);
            move || {
                first_check.notify_one();
                std::future::ready(allowed.load(std::sync::atomic::Ordering::Acquire))
            }
        });
        let capacity = Arc::new(tokio::sync::Semaphore::new(2));
        let viewer = SharedCameraSession::new(
            authorization,
            [
                capacity.clone().try_acquire_owned()?,
                capacity.clone().try_acquire_owned()?,
            ],
        );
        let identity = "workspace-viewer-fixture";
        let rooms = BTreeSet::from(["test-controller".to_owned(), "test-shared".to_owned()]);
        let watcher = tokio::spawn(watch_shared_viewer(
            credentials,
            viewer,
            rooms.clone(),
            identity.into(),
        ));
        tokio::time::timeout(Duration::from_secs(3), first_check.notified()).await?;
        assert!(received.try_recv().is_err());
        let revoked_at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
        allowed.store(false, std::sync::atomic::Ordering::Release);
        let mut requests = Vec::new();
        for _ in 0..rooms.len() {
            let body = tokio::time::timeout(Duration::from_secs(5), received.recv())
                .await?
                .context("LiveKit did not receive viewer removal")?;
            let removal: RemoveParticipantRequest = prost::Message::decode(body)?;
            assert_eq!(removal.identity, identity);
            let cutoff = u128::try_from(removal.revoke_token_ts)?;
            assert!(cutoff >= revoked_at.as_millis());
            assert!(
                cutoff
                    <= std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)?
                        .as_millis()
            );
            requests.push(removal.room);
        }
        assert_eq!(requests.into_iter().collect::<BTreeSet<_>>(), rooms);
        tokio::time::timeout(Duration::from_secs(5), watcher).await??;
        assert_eq!(capacity.available_permits(), 2);
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn hosted_camera_publishing_refuses_loopback_without_the_issuer_credential()
    -> anyhow::Result<()> {
        let issuer = uuid::Uuid::new_v4();
        let access = Arc::new(Access {
            publisher: CameraPublisherAccess::Gateway(issuer),
            cameras: MediaCapabilities::LocalOnly,
            room: "test-room".to_owned(),
            shared_cameras: BTreeMap::new(),
            phone_page_url: String::new(),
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
    async fn hosted_phone_invite_requires_camera_issuer_and_signs_a_publish_only_grant()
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
                recording: false,
            },
            room: "assigned-room".into(),
            shared_cameras: BTreeMap::new(),
            phone_page_url: DEFAULT_PHONE_PAGE_URL.into(),
        });
        let request = || {
            Json(PhoneInviteRequest {
                label: "desk".to_owned(),
            })
        };
        let peer = "192.0.2.1:1234".parse()?;
        let refused = create_phone_invite(
            State(Arc::clone(&access)),
            ConnectInfo(peer),
            HeaderMap::new(),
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
        let granted = create_phone_invite(State(access), ConnectInfo(peer), headers, request())
            .await
            .into_response();
        assert_eq!(granted.status(), StatusCode::OK);
        assert_eq!(granted.headers()[header::CACHE_CONTROL], "no-store");
        let body = axum::body::to_bytes(granted.into_body(), 512 * 1024).await?;
        let invite: PhoneInvite = serde_json::from_slice(&body)?;
        assert_eq!(invite.camera_name.as_str(), "phone_desk");
        let token = invite
            .url
            .split_once("token=")
            .context("Missing camera token")?
            .1;
        let encoded = token.split('.').nth(1).context("Missing token payload")?;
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
                recording: false,
            },
            room: "test-room".to_owned(),
            shared_cameras: BTreeMap::new(),
            phone_page_url: String::new(),
        });
        let response = create_camera_publish_token(
            State(access),
            ConnectInfo("127.0.0.1:1234".parse()?),
            local_headers(),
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
            let access = Arc::new(Access {
                publisher: CameraPublisherAccess::Local,
                cameras: MediaCapabilities::LiveKit {
                    credentials: credentials.clone(),
                    recording: false,
                },
                room: group.to_owned(),
                shared_cameras: permission
                    .into_iter()
                    .map(|can_publish| {
                        (
                            camera.clone(),
                            SharedCameraRoom {
                                room: "shared-overview".into(),
                                can_publish,
                                recording_notice: SharedRecordingNotice::default(),
                            },
                        )
                    })
                    .collect(),
                phone_page_url: String::new(),
            });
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

            let response = create_camera_publish_token(
                State(access),
                ConnectInfo("127.0.0.1:1234".parse()?),
                local_headers(),
                Json(CameraPublishRequest {
                    name: camera.clone(),
                }),
            )
            .await
            .into_response();
            if permission == Some(false) {
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
            } else {
                assert_eq!(response.status(), StatusCode::OK);
                let body = axum::body::to_bytes(response.into_body(), 8192).await?;
                let grant: RoomAccess = serde_json::from_slice(&body)?;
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
            shared_cameras: BTreeMap::new(),
            phone_page_url: String::new(),
        });
        for (peer, expected_status) in [
            ("192.0.2.1:1234", StatusCode::FORBIDDEN),
            ("127.0.0.1:1234", StatusCode::CONFLICT),
        ] {
            let result = create_camera_publish_token(
                State(Arc::clone(&access)),
                ConnectInfo(peer.parse()?),
                local_headers(),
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

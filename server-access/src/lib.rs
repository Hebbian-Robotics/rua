mod cli_credentials;

use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use hebbian_contracts::{CameraInvite, RoomAccess};
use livekit_api::{
    access_token::{AccessToken, VideoGrants},
    services::room::{CreateRoomOptions, RoomClient},
};

const VARIABLES: [&str; 3] = ["LIVEKIT_URL", "LIVEKIT_API_KEY", "LIVEKIT_API_SECRET"];

pub const SHARED_VIEWER_JOIN_WINDOW: Duration = Duration::from_secs(30);

pub use livekit_camera_room::Removal as ViewerRemoval;

#[derive(Debug, thiserror::Error)]
pub enum AccessError {
    #[error("Set LiveKit credentials: {}", .0.join(", "))]
    MissingCredentials(Vec<&'static str>),
    #[error("Cannot read LiveKit CLI configuration: {0}")]
    CliConfigurationRead(#[from] std::io::Error),
    #[error("Invalid LiveKit CLI configuration. Run lk cloud auth to configure a project.")]
    InvalidCliConfiguration,
    #[error("Select a default LiveKit CLI project with lk project set-default PROJECT.")]
    MissingDefaultProject,
    #[error("invalid camera configuration: {0}")]
    Camera(#[from] hebbian_contracts::InvalidCameraName),
    #[error("The sim_ prefix is reserved for simulator views. Choose another browser camera name.")]
    ReservedSimulatorName,
    #[error("LiveKit token: {0}")]
    Token(#[from] livekit_api::access_token::AccessTokenError),
    #[error("LiveKit room service: {0}")]
    Room(#[from] livekit_api::services::ServiceError),
    #[error(transparent)]
    Participant(#[from] livekit_camera_room::ParticipantError),
    #[error("LiveKit room metadata update exceeded 10 seconds")]
    Timeout,
    #[error(transparent)]
    Invite(#[from] livekit_camera_invite::InviteError),
    #[error(transparent)]
    CameraCannotReachServer(#[from] UnreachableCameraServer),
}

// WHY: Each variant is a reason a browser could never join the room, so an invite would only fail in the browser.
#[derive(Debug, thiserror::Error)]
pub enum UnreachableCameraServer {
    #[error(
        "Browser cameras cannot reach LIVEKIT_URL {0} because it points at this machine. \
         Use LiveKit Cloud or a LiveKit server the browser can reach over wss://."
    )]
    LoopbackHost(String),
    #[error(
        "Browser cameras need LIVEKIT_URL to use wss://. Browsers block the unencrypted \
         {0} from the camera page. Use LiveKit Cloud or serve your LiveKit server over TLS."
    )]
    UnencryptedConnection(String),
    #[error("Browser cameras need a valid wss:// LIVEKIT_URL, not {0}.")]
    InvalidUrl(String),
}

// WHY: The camera page needs a secure context for camera access, so it can only open wss:// connections.
fn camera_reachability(server_url: &str) -> Result<(), UnreachableCameraServer> {
    let parsed = url::Url::parse(server_url)
        .map_err(|_| UnreachableCameraServer::InvalidUrl(server_url.to_owned()))?;
    let points_at_this_machine = match parsed.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(address)) => address.is_loopback() || address.is_unspecified(),
        Some(url::Host::Ipv6(address)) => address.is_loopback() || address.is_unspecified(),
        None => return Err(UnreachableCameraServer::InvalidUrl(server_url.to_owned())),
    };
    if points_at_this_machine {
        return Err(UnreachableCameraServer::LoopbackHost(server_url.to_owned()));
    }
    if !matches!(parsed.scheme(), "wss" | "https") {
        return Err(UnreachableCameraServer::UnencryptedConnection(
            server_url.to_owned(),
        ));
    }
    Ok(())
}

// INVARIANT: Secrets deliberately do not implement `Debug`, `Serialize` or `JsonSchema`.
#[derive(Clone)]
pub struct Credentials {
    pub url: String,
    api_key: String,
    api_secret: String,
    // WHY: All room checks and revocations for the same credentials share a TLS pool.
    room_client: Arc<OnceLock<RoomClient>>,
}

// WHY: The server can distinguish an intentionally unconfigured server from a partial setup.
pub enum CameraConfiguration {
    Off { reason: AccessError },
    Enabled(Credentials),
}

impl CameraConfiguration {
    pub fn from_environment() -> Result<Self, AccessError> {
        Self::from_credentials(Credentials::from_environment())
    }

    fn from_credentials(
        credentials: Result<Credentials, AccessError>,
    ) -> Result<Self, AccessError> {
        match credentials {
            Err(AccessError::MissingCredentials(missing)) if missing.len() == VARIABLES.len() => {
                Ok(Self::Off {
                    reason: AccessError::MissingCredentials(missing),
                })
            }
            other => other.map(Self::Enabled),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum CameraLifetime {
    CameraInvite,
    Publisher,
    Server,
}
impl CameraLifetime {
    fn duration(self) -> Duration {
        match self {
            Self::CameraInvite => Duration::from_hours(1),
            Self::Publisher => Duration::from_mins(10),
            Self::Server => Duration::from_hours(12),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum WatcherRole {
    Viewer,
    Model,
    Recorder,
}
impl WatcherRole {
    fn name(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Model => "model",
            Self::Recorder => "recorder",
        }
    }
    fn duration(self) -> Duration {
        match self {
            Self::Viewer | Self::Model => Duration::from_hours(1),
            Self::Recorder => Duration::from_hours(12),
        }
    }
}

#[must_use]
pub fn new_room_name() -> String {
    format!(
        "server-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    )
}

impl Credentials {
    pub fn from_environment() -> Result<Self, AccessError> {
        Self::resolve(
            VARIABLES.map(|name| std::env::var(name).ok()),
            std::env::home_dir().as_deref(),
        )
    }

    fn resolve(
        values: [Option<String>; 3],
        home: Option<&std::path::Path>,
    ) -> Result<Self, AccessError> {
        if values
            .iter()
            .flatten()
            .any(|value| !value.trim().is_empty())
        {
            return Self::from_values(values);
        }
        cli_credentials::load(home)?
            .ok_or_else(|| AccessError::MissingCredentials(VARIABLES.to_vec()))
    }

    pub fn from_values(values: [Option<String>; 3]) -> Result<Self, AccessError> {
        let missing: Vec<_> = VARIABLES
            .into_iter()
            .zip(&values)
            .filter_map(|(name, value)| {
                value
                    .as_ref()
                    .is_none_or(|value| value.trim().is_empty())
                    .then_some(name)
            })
            .collect();
        if !missing.is_empty() {
            return Err(AccessError::MissingCredentials(missing));
        }
        let [url, api_key, api_secret] = values.map(Option::unwrap_or_default);
        Ok(Self {
            url,
            api_key,
            api_secret,
            room_client: Arc::default(),
        })
    }

    pub fn camera_access(
        &self,
        room: &str,
        camera_name: &str,
        lifetime: CameraLifetime,
    ) -> Result<RoomAccess, AccessError> {
        let camera_name = hebbian_contracts::CameraName::try_from(camera_name)?;
        self.room_access(
            room,
            camera_name.as_str(),
            lifetime.duration(),
            VideoGrants {
                can_publish: Some(true),
                can_publish_sources: vec!["camera".into()],
                can_subscribe: Some(false),
                can_publish_data: Some(false),
                ..Default::default()
            },
        )
    }

    #[must_use]
    pub fn supports_viewer_revocation(&self) -> bool {
        url::Url::parse(&self.url).is_ok_and(|url| {
            matches!(url.scheme(), "wss" | "https")
                && url
                    .domain()
                    .is_some_and(|domain| domain.ends_with(".livekit.cloud"))
        })
    }

    pub fn revocable_viewer_access(
        &self,
        room: &str,
        identity: &str,
    ) -> Result<RoomAccess, AccessError> {
        self.subscribe(room, identity, SHARED_VIEWER_JOIN_WINDOW)
    }

    fn room_client(&self) -> &RoomClient {
        self.room_client
            .get_or_init(|| RoomClient::with_api_key(&self.url, &self.api_key, &self.api_secret))
    }

    pub async fn participant_identities(
        &self,
        room: &str,
    ) -> Result<std::collections::BTreeSet<String>, AccessError> {
        Ok(livekit_camera_room::participant_identities(self.room_client(), room).await?)
    }

    pub async fn viewer_connected(&self, room: &str, identity: &str) -> Result<bool, AccessError> {
        Ok(livekit_camera_room::participant_connected(self.room_client(), room, identity).await?)
    }

    pub async fn revoke_viewer(
        &self,
        room: &str,
        identity: &str,
    ) -> Result<ViewerRemoval, AccessError> {
        Ok(
            livekit_camera_room::revoke_unique_participant(self.room_client(), room, identity)
                .await?,
        )
    }

    pub async fn revoke_issued_before(
        &self,
        room: &str,
        identity: &str,
        changed_at: SystemTime,
    ) -> Result<ViewerRemoval, AccessError> {
        Ok(
            livekit_camera_room::revoke_before(self.room_client(), room, identity, changed_at)
                .await?,
        )
    }

    pub fn watcher_access(&self, room: &str, role: WatcherRole) -> Result<RoomAccess, AccessError> {
        let identity = format!(
            "{}-{}",
            role.name(),
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        );
        self.subscribe(room, &identity, role.duration())
    }

    fn subscribe(
        &self,
        room: &str,
        identity: &str,
        lifetime: Duration,
    ) -> Result<RoomAccess, AccessError> {
        self.room_access(
            room,
            identity,
            lifetime,
            VideoGrants {
                can_publish: Some(false),
                can_publish_data: Some(false),
                can_subscribe: Some(true),
                hidden: true,
                ..Default::default()
            },
        )
    }

    fn room_access(
        &self,
        room: &str,
        identity: &str,
        lifetime: Duration,
        mut grants: VideoGrants,
    ) -> Result<RoomAccess, AccessError> {
        grants.room_join = true;
        room.clone_into(&mut grants.room);
        let token = AccessToken::with_api_key(&self.api_key, &self.api_secret)
            .with_identity(identity)
            .with_ttl(lifetime)
            .with_grants(grants)
            .to_jwt()?;
        Ok(RoomAccess {
            server_url: self.url.clone(),
            token,
            shared_cameras: Vec::new(),
        })
    }

    pub fn camera_invite(
        &self,
        room: &str,
        label: &str,
        camera_page_url: &str,
    ) -> Result<CameraInvite, AccessError> {
        if label.starts_with("sim_") {
            return Err(AccessError::ReservedSimulatorName);
        }
        camera_reachability(&self.url)?;
        let access = self.camera_access(room, label, CameraLifetime::CameraInvite)?;
        let invite = livekit_camera_invite::camera_invite(
            camera_page_url,
            &access.server_url,
            &access.token,
        )?;
        Ok(CameraInvite {
            camera_name: label.to_owned(),
            url: invite.url,
            qr_code_image: invite.qr_code_image,
            server_url: access.server_url,
            token: access.token,
        })
    }

    // WHY: The room exists before recording state is announced, which also covers browser cameras joining later.
    pub async fn announce_recording(&self, room: &str, recording: bool) -> Result<(), AccessError> {
        let client = self.room_client();
        tokio::time::timeout(Duration::from_secs(10), async {
            client
                .create_room(room, CreateRoomOptions::default())
                .await?;
            client
                .update_room_metadata(
                    room,
                    &serde_json::json!({ "recording": recording }).to_string(),
                )
                .await?;
            Ok::<_, livekit_api::services::ServiceError>(())
        })
        .await
        .map_err(|_| AccessError::Timeout)??;
        Ok(())
    }
}

#[cfg(test)]
mod tests;

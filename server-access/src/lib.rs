mod cli_credentials;

use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hebbian_contracts::{PhoneInvite, RoomAccess};
use livekit_api::{
    access_token::{AccessToken, VideoGrants},
    services::{
        ServerError, ServerErrorCode, ServiceError,
        room::{CreateRoomOptions, RemoveParticipantOptions, RoomClient},
    },
};

const VARIABLES: [&str; 3] = ["LIVEKIT_URL", "LIVEKIT_API_KEY", "LIVEKIT_API_SECRET"];

pub const SHARED_VIEWER_JOIN_WINDOW: Duration = Duration::from_secs(30);

pub enum ViewerRemoval {
    Revoked,
    NotConnected,
}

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
    #[error("LiveKit token: {0}")]
    Token(#[from] livekit_api::access_token::AccessTokenError),
    #[error("LiveKit room service: {0}")]
    Room(#[from] livekit_api::services::ServiceError),
    #[error("LiveKit room metadata update exceeded 10 seconds")]
    Timeout,
    #[error(transparent)]
    Invite(#[from] livekit_camera_invite::InviteError),
    #[error(transparent)]
    PhoneCannotReachServer(#[from] PhoneUnreachableServer),
}

// WHY: Each variant is a reason a phone could never join the room, so an invite would only fail on the phone.
#[derive(Debug, thiserror::Error)]
pub enum PhoneUnreachableServer {
    #[error(
        "Phone cameras cannot reach LIVEKIT_URL {0} because it points at this machine. \
         Use LiveKit Cloud or a LiveKit server the phone can reach over wss://."
    )]
    LoopbackHost(String),
    #[error(
        "Phone cameras need LIVEKIT_URL to use wss://. Phone browsers block the unencrypted \
         {0} from the camera page. Use LiveKit Cloud or serve your LiveKit server over TLS."
    )]
    UnencryptedConnection(String),
    #[error("Phone cameras need a valid wss:// LIVEKIT_URL, not {0}.")]
    InvalidUrl(String),
}

// WHY: The camera page needs a secure context for camera access, so it can only open wss:// connections.
fn phone_reachability(server_url: &str) -> Result<(), PhoneUnreachableServer> {
    let parsed = url::Url::parse(server_url)
        .map_err(|_| PhoneUnreachableServer::InvalidUrl(server_url.to_owned()))?;
    let points_at_this_machine = match parsed.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(address)) => address.is_loopback() || address.is_unspecified(),
        Some(url::Host::Ipv6(address)) => address.is_loopback() || address.is_unspecified(),
        None => return Err(PhoneUnreachableServer::InvalidUrl(server_url.to_owned())),
    };
    if points_at_this_machine {
        return Err(PhoneUnreachableServer::LoopbackHost(server_url.to_owned()));
    }
    if !matches!(parsed.scheme(), "wss" | "https") {
        return Err(PhoneUnreachableServer::UnencryptedConnection(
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
    // All room checks and revocations for the same credentials share a TLS pool.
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
    PhoneInvite,
    Publisher,
    Server,
}
impl CameraLifetime {
    fn duration(self) -> Duration {
        match self {
            Self::PhoneInvite => Duration::from_hours(1),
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

    /// Snapshot a room for recovery of grants issued before a restart.
    pub async fn participant_identities(
        &self,
        room: &str,
    ) -> Result<std::collections::BTreeSet<String>, AccessError> {
        match tokio::time::timeout(
            Duration::from_secs(5),
            self.room_client().list_participants(room),
        )
        .await
        .map_err(|_| AccessError::Timeout)?
        {
            Ok(participants) => Ok(participants
                .into_iter()
                .map(|participant| participant.identity)
                .collect()),
            Err(ServiceError::Twirp(ServerError::Twirp(error)))
                if error.code == ServerErrorCode::NOT_FOUND =>
            {
                Ok(std::collections::BTreeSet::new())
            }
            Err(error) => Err(error.into()),
        }
    }

    pub async fn viewer_connected(&self, room: &str, identity: &str) -> Result<bool, AccessError> {
        let client = self.room_client();
        match client.get_participant(room, identity).await {
            Ok(_) => Ok(true),
            Err(ServiceError::Twirp(ServerError::Twirp(error)))
                if error.code == ServerErrorCode::NOT_FOUND =>
            {
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    pub async fn revoke_viewer(
        &self,
        room: &str,
        identity: &str,
    ) -> Result<ViewerRemoval, AccessError> {
        // Viewer identities are unique. Include tokens minted in this same second.
        self.remove_participant(room, identity, SystemTime::now() + Duration::from_secs(1))
            .await
    }

    // INVARIANT: Only access granted before `changed_at` is revoked. A participant
    // that joined later under the same identity, and tokens issued later, keep
    // working, so a delayed revocation never removes a replacement.
    pub async fn revoke_issued_before(
        &self,
        room: &str,
        identity: &str,
        changed_at: SystemTime,
    ) -> Result<ViewerRemoval, AccessError> {
        let client = self.room_client();
        let changed_at_ms = changed_at
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|time| i64::try_from(time.as_millis()).ok())
            .unwrap_or_default();
        let current = tokio::time::timeout(
            Duration::from_secs(5),
            client.get_participant(room, identity),
        )
        .await
        .map_err(|_| AccessError::Timeout)?;
        match current {
            Ok(participant) if participant.joined_at_ms >= changed_at_ms => {
                return Ok(ViewerRemoval::NotConnected);
            }
            Ok(_) => {}
            Err(ServiceError::Twirp(ServerError::Twirp(code)))
                if code.code == ServerErrorCode::NOT_FOUND =>
            {
                return Ok(ViewerRemoval::NotConnected);
            }
            Err(error) => return Err(error.into()),
        }
        self.remove_participant(room, identity, changed_at).await
    }

    async fn remove_participant(
        &self,
        room: &str,
        identity: &str,
        changed_at: SystemTime,
    ) -> Result<ViewerRemoval, AccessError> {
        let client = self.room_client();
        // LiveKit Cloud validates this field as Unix seconds, despite the
        // Rust SDK's millisecond comment. joined_at_ms above is milliseconds.
        let revoke_token_ts = changed_at
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|time| i64::try_from(time.as_secs()).ok())
            .unwrap_or_default();
        let removed = tokio::time::timeout(
            Duration::from_secs(5),
            client.remove_participant_with_options(
                room,
                identity,
                RemoveParticipantOptions { revoke_token_ts },
            ),
        )
        .await
        .map_err(|_| AccessError::Timeout)?;
        match removed {
            Ok(()) => Ok(ViewerRemoval::Revoked),
            Err(ServiceError::Twirp(ServerError::Twirp(code)))
                if code.code == ServerErrorCode::NOT_FOUND =>
            {
                Ok(ViewerRemoval::NotConnected)
            }
            Err(error) => Err(error.into()),
        }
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

    pub fn phone_invite(
        &self,
        room: &str,
        label: &str,
        phone_page_url: &str,
    ) -> Result<PhoneInvite, AccessError> {
        phone_reachability(&self.url)?;
        let camera_name = format!("phone_{label}");
        let access = self.camera_access(room, &camera_name, CameraLifetime::PhoneInvite)?;
        let invite = livekit_camera_invite::camera_invite(
            phone_page_url,
            &access.server_url,
            &access.token,
        )?;
        Ok(PhoneInvite {
            camera_name,
            url: invite.url,
            qr_code_image: invite.qr_code_image,
        })
    }

    // WHY: The room exists before recording state is announced, which also covers phones joining later.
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

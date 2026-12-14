use crate::error::PublisherError;
use cameras::config::configure_camera;
use clap::Args;
use std::{collections::BTreeMap, net::SocketAddr, path::PathBuf};

#[derive(Args)]
#[command(about = "Serve camera snapshots and publish to LiveKit when a room is configured")]
pub struct ServeArguments {
    #[arg(long, default_value = "127.0.0.1:8781")]
    pub address: SocketAddr,
    /// Publish native cameras to this room and subscribe for snapshots.
    #[arg(long, value_parser = clap::builder::NonEmptyStringValueParser::new())]
    pub room: Option<String>,
    #[arg(long = "subscribe-room")]
    pub subscribe_rooms: Vec<String>,
    /// Server-owned JSON array of rooms, replaced atomically when subscriptions change.
    #[arg(long, hide = true)]
    pub subscription_file: Option<PathBuf>,
    #[arg(long = "publish-room")]
    publish_room_mappings: Vec<String>,
    #[command(flatten)]
    pub publishing: livekit_camera_publisher::config::PublishingOptions,
    #[command(flatten)]
    pub telemetry: livekit_cameras::recorder::TelemetryArguments,
    /// Exit if the server that launched this service exits.
    #[arg(long)]
    pub server_pid: Option<u32>,
    /// Unix socket exposed by the simulator.
    #[arg(long)]
    pub camera_socket: Option<PathBuf>,
    /// Native camera mapping (name=device), repeatable.
    #[arg(long = "camera")]
    camera_mappings: Vec<String>,
    /// Automatic native camera mapping (`name=VID:PID:USB_SERIAL`), repeatable.
    #[arg(long = "usb-camera")]
    usb_cameras: Vec<String>,
}

pub use livekit_camera_publisher::config::CameraConfiguration;
use livekit_camera_publisher::config::CameraDevice;
use livekit_camera_publisher::usb_camera::{self, UsbCameraIdentity, UsbMatch};

enum CameraSelection {
    Explicit(String),
    Usb(UsbCameraIdentity),
}

pub(crate) struct CameraInput {
    name: String,
    device: CameraSelection,
    publishing: livekit_camera_publisher::config::PublishingOptions,
}

impl CameraInput {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) async fn resolve(&self) -> Result<UsbMatch<CameraConfiguration>, PublisherError> {
        let device = match &self.device {
            CameraSelection::Explicit(device) => CameraDevice::Selector(device.clone()),
            CameraSelection::Usb(identity) => {
                let identity = identity.clone();
                match tokio::task::spawn_blocking(move || usb_camera::resolve(&identity))
                    .await
                    .map_err(std::io::Error::other)??
                {
                    UsbMatch::Unique(device) => device,
                    UsbMatch::Disconnected => return Ok(UsbMatch::Disconnected),
                    UsbMatch::Ambiguous => return Ok(UsbMatch::Ambiguous),
                }
            }
        };
        let mut camera = CameraConfiguration::for_device(self.name.clone(), device)?;
        camera.publishing = self.publishing.clone();
        Ok(UsbMatch::Unique(camera))
    }
}

impl ServeArguments {
    pub(crate) fn publish_rooms(&self) -> Result<BTreeMap<String, String>, PublisherError> {
        let mut rooms = BTreeMap::new();
        for specification in &self.publish_room_mappings {
            configure_camera(&mut rooms, specification)?;
        }
        Ok(rooms)
    }

    pub(crate) fn cameras(&self) -> Result<Vec<CameraInput>, PublisherError> {
        let mut automatic = BTreeMap::new();
        let mut explicit = BTreeMap::new();
        for specification in &self.usb_cameras {
            configure_camera(&mut automatic, specification)?;
        }
        for specification in &self.camera_mappings {
            configure_camera(&mut explicit, specification)?;
        }
        automatic.retain(|name, _| !explicit.contains_key(name));
        explicit
            .into_iter()
            .map(|(name, device)| Ok((name, CameraSelection::Explicit(device))))
            .chain(
                automatic
                    .into_iter()
                    .map(|(name, identity)| Ok((name, CameraSelection::Usb(identity.parse()?)))),
            )
            .map(|result: Result<_, std::io::Error>| {
                let (name, device) = result?;
                Ok(CameraInput {
                    name,
                    device,
                    publishing: self.publishing.clone(),
                })
            })
            .collect()
    }
}

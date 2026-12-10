use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RoomAccess {
    pub server_url: String,
    pub token: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_cameras: Vec<SharedCameraAccess>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SharedCameraAccess {
    pub name: crate::CameraName,
    pub server_url: String,
    pub token: String,
}

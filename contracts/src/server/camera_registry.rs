//! Cameras as installation resources: a stable identity with live publisher,
//! workspace and robot relationships.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::CameraName;

/// A camera's stable ID. It survives moving the camera to another publisher.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
#[schemars(inline, transparent)]
pub struct CameraId(
    #[schemars(regex(
        pattern = r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$"
    ))]
    String,
);

impl CameraId {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for CameraId {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let canonical = value.len() == 36
            && value.char_indices().all(|(index, character)| match index {
                8 | 13 | 18 | 23 => character == '-',
                _ => matches!(character, '0'..='9' | 'a'..='f'),
            });
        if canonical {
            Ok(Self(value))
        } else {
            Err(format!("Camera ID {value:?} must be a lowercase UUID"))
        }
    }
}

impl<'de> Deserialize<'de> for CameraId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::try_from(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl std::fmt::Display for CameraId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// What sends a camera's frames. Only the current publisher may publish.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CameraPublisher {
    /// A capture device on a controller's host.
    Usb {
        controller: String,
        /// Approved port alias on the host, as reported by its inventory.
        #[schemars(extend("pattern" = "^[A-Za-z0-9_-]{1,64}$"))]
        port: String,
    },
    /// A feed published from outside the host, such as a phone invite or a
    /// separately run publisher, issued through this controller.
    External { controller: String },
}

impl CameraPublisher {
    #[must_use]
    pub fn controller(&self) -> &str {
        match self {
            Self::Usb { controller, .. } | Self::External { controller } => controller,
        }
    }
}

/// A camera and its live relationships.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CameraRecord {
    /// Track and recording-path name.
    pub name: CameraName,
    /// None while no publisher is assigned; the feed is then unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<CameraPublisher>,
    /// Workspaces that may receive the feed. A robot can use the camera only
    /// when its workspace is listed here.
    #[serde(default)]
    pub workspaces: BTreeSet<String>,
    /// Robots that use the camera, each with the name the camera has on that robot.
    #[serde(default)]
    pub robots: BTreeMap<String, CameraName>,
}

/// One saved state of a camera. Earlier revisions stay readable so a run can
/// resolve the camera selection it used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CameraRevision {
    pub id: CameraId,
    pub revision: u64,
    pub camera: CameraRecord,
}

/// The camera revision a run used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CameraSelection {
    pub camera: CameraId,
    pub revision: u64,
    /// The camera's name on the robot that ran.
    pub label: CameraName,
}

impl CameraRevision {
    /// Whether a robot in `workspace` may receive this camera's feed.
    #[must_use]
    pub fn visible_to(&self, robot: &str, workspace: &str) -> bool {
        self.camera.robots.contains_key(robot) && self.camera.workspaces.contains(workspace)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn camera() -> CameraRevision {
        serde_json::from_value(serde_json::json!({
            "id": "7f1c2d3e-4b5a-4c6d-8e7f-0a1b2c3d4e5f",
            "revision": 1,
            "camera": {
                "name": "overview",
                "publisher": {"kind": "usb", "controller": "left", "port": "usb-1"},
                "workspaces": ["lab"],
                "robots": {"left": "overview", "right": "scene"}
            }
        }))
        .unwrap()
    }

    #[test]
    fn a_linked_robot_sees_the_camera_only_while_its_workspace_has_access() {
        let mut shared = camera();
        assert!(shared.visible_to("right", "lab"));
        assert!(!shared.visible_to("right", "other"));
        assert!(!shared.visible_to("unlinked", "lab"));
        shared.camera.workspaces.clear();
        assert!(!shared.visible_to("right", "lab"));
    }

    #[test]
    fn camera_ids_are_canonical_uuids() {
        assert!(CameraId::try_from("7f1c2d3e-4b5a-4c6d-8e7f-0a1b2c3d4e5f".to_owned()).is_ok());
        assert!(CameraId::try_from("7F1C2D3E-4B5A-4C6D-8E7F-0A1B2C3D4E5F".to_owned()).is_err());
        assert!(CameraId::try_from("overview".to_owned()).is_err());
    }
}

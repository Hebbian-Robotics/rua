//! Robots as immutable compositions of identified hardware.
//!
//! A controller is the stable process on a host. The robot it runs is one exact
//! composition: the host, each arm with its pose and calibration, and each
//! camera with its placement. Any change to the composition is a new robot.
//! Whether two robots count as the same setup is decided when history is
//! queried, by comparing their recorded parts.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{BasePose, CameraId, CameraName};

macro_rules! refined_text {
    ($(#[$meta:meta])* $name:ident, $pattern:literal, $valid:expr, $error:literal) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
        #[schemars(inline, transparent)]
        pub struct $name(#[schemars(regex(pattern = $pattern))] String);

        impl $name {
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = String;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                let valid: fn(&str) -> bool = $valid;
                if valid(&value) {
                    Ok(Self(value))
                } else {
                    Err(format!($error, value))
                }
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                Self::try_from(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str(&self.0)
            }
        }
    };
}

fn canonical_uuid(value: &str) -> bool {
    value.len() == 36
        && value.char_indices().all(|(index, character)| match index {
            8 | 13 | 18 | 23 => character == '-',
            _ => matches!(character, '0'..='9' | 'a'..='f'),
        })
}

refined_text!(
    /// A robot's ID. A new composition always gets a new ID.
    RobotId,
    r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$",
    canonical_uuid,
    "Robot ID {:?} must be a lowercase UUID"
);

refined_text!(
    /// A Raspberry Pi's board serial, read from the board itself.
    BoardSerial,
    r"^[0-9a-f]{16}$",
    |value| value.len() == 16
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
    "Board serial {:?} must be 16 lowercase hexadecimal digits"
);

refined_text!(
    /// The serial of an arm's USB controller board. A replaced board is a new arm.
    AdapterSerial,
    r"^[A-Za-z0-9_-]{1,64}$",
    |value| (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')),
    "Adapter serial {:?} must be 1 to 64 letters, digits, '_' or '-'"
);

/// The computer a robot's controller runs on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostIdentity {
    /// A board that reported its serial.
    Board { serial: BoardSerial },
    /// A host that cannot report a board serial, such as a workstation.
    Unidentified,
    /// The physics simulator.
    Simulated,
    /// A stand-in controller without hardware.
    StandIn,
}

/// The calibration an arm was composed with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CalibrationSnapshot {
    /// SHA-256 of the calibration file's bytes, in lowercase hexadecimal.
    pub sha256: String,
    pub content: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArmPart {
    /// None for arms without hardware.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter_serial: Option<AdapterSerial>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_pose: Option<BasePose>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration: Option<CalibrationSnapshot>,
}

/// Where a camera sits. A person records it, because it cannot be detected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CameraPlacement {
    /// On the wrist of the named arm.
    Wrist { arm: String },
    /// Fixed in the scene, not on an arm.
    Fixed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CameraPart {
    /// The registered camera, when the feed is a shared camera.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera: Option<CameraId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<CameraPlacement>,
}

// INVARIANT: A robot's ID is minted from the hash of this composition's JSON.
// Adding, removing or renaming a field, or changing how one serializes, gives
// every robot in every deployment a new ID at the next apply.
/// Everything that makes a robot this robot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Composition {
    pub host: HostIdentity,
    pub arms: BTreeMap<String, ArmPart>,
    #[serde(default)]
    pub cameras: BTreeMap<CameraName, CameraPart>,
}

/// One robot. Records are never edited, except to mark one retired.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RobotRecord {
    pub id: RobotId,
    /// The controller that ran it.
    pub controller: String,
    /// None for a robot that existed before compositions were recorded.
    pub composition: Option<Composition>,
    /// SHA-256 of the composition's canonical JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composition_sha256: Option<String>,
    pub minted_unix_millis: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired_unix_millis: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_identities_are_parsed_at_the_boundary() {
        assert!(BoardSerial::try_from("10000000abcdef01".to_owned()).is_ok());
        assert!(BoardSerial::try_from("10000000ABCDEF01".to_owned()).is_err());
        assert!(AdapterSerial::try_from("5B90101575".to_owned()).is_ok());
        assert!(AdapterSerial::try_from("../5B90".to_owned()).is_err());
        assert!(RobotId::try_from("7f1c2d3e-4b5a-4c6d-8e7f-0a1b2c3d4e5f".to_owned()).is_ok());
    }

    #[test]
    fn a_composition_round_trips_with_placements() {
        let composition: Composition = serde_json::from_value(serde_json::json!({
            "host": {"kind": "board", "serial": "10000000abcdef01"},
            "arms": {"left": {"adapter_serial": "5B90101575"}},
            "cameras": {"left_wrist": {"placement": {"kind": "wrist", "arm": "left"}}}
        }))
        .unwrap();
        let encoded = serde_json::to_value(&composition).unwrap();
        assert_eq!(
            serde_json::from_value::<Composition>(encoded).unwrap(),
            composition
        );
    }
}

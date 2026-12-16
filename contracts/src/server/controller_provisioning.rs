//! How a server runs one controller: where it runs and which media it serves.
//! Secrets are never stored here, only the names of the variables and files
//! that hold them.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Where a controller's motor loop runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", tag = "mode", deny_unknown_fields)]
pub enum ControllerDeploymentMode {
    /// USB arms attached to this server.
    Hardware,
    /// A simulated plant on this server.
    Simulator,
    /// A stand-in plant that accepts commands without hardware.
    StandIn,
    /// A controller on another host that connects over TLS.
    Remote {
        address: SocketAddr,
        /// Environment variable holding the controller's UUID credential.
        credential_env: EnvironmentName,
        /// Certificate and key, relative to the server's secrets directory.
        tls_certificate: SecretFile,
        tls_key: SecretFile,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pairing_code_file: Option<SecretFile>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pairing_issuer_credential_env: Option<EnvironmentName>,
    },
}

/// Who may issue camera publish tokens for this controller's cameras.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CameraPublishIssuer {
    AllowLocal,
    #[default]
    RequireGateway,
}

/// An arm a controller always has. Its group configuration can add registered
/// arms by serial, but never removes these from the controller's membership.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", tag = "source", deny_unknown_fields)]
pub enum ProvisionedArm {
    /// A physical arm, built from the arm registry by its USB adapter serial.
    /// Only hardware and remote controllers drive one.
    Registered {
        serial: crate::AdapterSerial,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_pose: Option<crate::BasePose>,
    },
    /// A simulated or stand-in arm, built from a robot profile.
    Profile {
        /// A robot profile name, such as `so101`.
        profile: String,
        /// The arm of that profile.
        profile_arm: String,
        /// Copies the joint limits of this registered arm's calibration.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mirror_serial: Option<crate::AdapterSerial>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_pose: Option<crate::BasePose>,
    },
}

impl ProvisionedArm {
    #[must_use]
    pub fn serial(&self) -> Option<&crate::AdapterSerial> {
        match self {
            Self::Registered { serial, .. } => Some(serial),
            Self::Profile { .. } => None,
        }
    }

    #[must_use]
    pub fn base_pose(&self) -> Option<crate::BasePose> {
        match self {
            Self::Registered { base_pose, .. } | Self::Profile { base_pose, .. } => *base_pose,
        }
    }
}

/// One controller's provisioning: how a server runs it and the arms it always
/// has. Its group configuration chooses everything an operator may change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ControllerProvisioning {
    pub deployment: ControllerDeploymentMode,
    pub arms: BTreeMap<Identifier, ProvisionedArm>,
    /// Keeps the robot's stored data when the controller is renamed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_id: Option<Identifier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_address: Option<SocketAddr>,
    #[serde(default)]
    pub camera_publish_issuer: CameraPublishIssuer,
    /// Network camera URLs by camera name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cameras: BTreeMap<String, String>,
    /// USB camera devices by camera name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub usb_cameras: BTreeMap<String, String>,
}

impl ControllerProvisioning {
    /// Checks what the types alone cannot.
    ///
    /// # Errors
    ///
    /// Names the first arm the deployment cannot drive.
    pub fn validate(&self) -> Result<(), String> {
        if self.arms.is_empty() {
            return Err("A controller needs at least one arm".into());
        }
        let drives_hardware = matches!(
            self.deployment,
            ControllerDeploymentMode::Hardware | ControllerDeploymentMode::Remote { .. }
        );
        let mut adapters = std::collections::BTreeSet::new();
        for (name, arm) in &self.arms {
            match arm.serial() {
                Some(_) if !drives_hardware => {
                    return Err(format!(
                        "Arm {name}: only hardware and remote controllers drive registered arms"
                    ));
                }
                None if drives_hardware => {
                    return Err(format!(
                        "Arm {name}: a hardware or remote controller names each arm by serial"
                    ));
                }
                Some(serial) if !adapters.insert(serial.as_str().to_ascii_lowercase()) => {
                    return Err(format!("Adapter {serial} is assigned to more than one arm"));
                }
                _ => {}
            }
            if arm.base_pose().is_some_and(|pose| {
                !pose.position_meters.into_iter().all(f64::is_finite)
                    || !pose.yaw_radians.is_finite()
            }) {
                return Err(format!("Arm {name} needs a finite base pose"));
            }
        }
        Ok(())
    }
}

/// A stored provisioning record, versioned for compare-and-swap edits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ControllerProvisioningRevision {
    pub controller: Identifier,
    pub revision: u64,
    pub provisioning: ControllerProvisioning,
    /// Set once the controller is retired. A retired controller never runs again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired_unix_millis: Option<u64>,
}

/// Every controller of a server. `generation` changes whenever any record
/// does, so a server can poll cheaply for changes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ControllerFleet {
    pub generation: u64,
    pub controllers: Vec<ControllerProvisioningRevision>,
}

/// What the server is doing with a provisioned controller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", tag = "state", deny_unknown_fields)]
pub enum ControllerRunState {
    /// Serving its robot.
    Running,
    /// Provisioned but not started yet.
    Starting,
    /// Removed or changed; it retires once maintenance or a recording ends.
    Draining,
    /// Could not start. A new revision retries it.
    Failed { error: String },
    /// Retired for good.
    Retired,
}

/// A provisioning record and what the server is doing with it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProvisionedControllerStatus {
    pub record: ControllerProvisioningRevision,
    pub run: ControllerRunState,
}

/// Every controller of a server and what the server is doing with each.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ControllerFleetStatus {
    pub generation: u64,
    pub controllers: Vec<ProvisionedControllerStatus>,
}

macro_rules! validated_name {
    ($name:ident, $what:literal, $valid:expr) => {
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
        #[serde(transparent)]
        pub struct $name(String);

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
                    Err(format!("Invalid {}: {value}", $what))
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

validated_name!(Identifier, "name", |value| {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
});
validated_name!(EnvironmentName, "environment variable name", |value| {
    value
        .bytes()
        .next()
        .is_some_and(|byte| byte.is_ascii_uppercase() || byte == b'_')
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
});
// INVARIANT: A secret file stays inside the secrets directory.
validated_name!(SecretFile, "secrets-directory file", |value| {
    !value.is_empty()
        && value.len() <= 255
        && !value.starts_with('/')
        && value
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provisioning_names_secrets_without_holding_them() {
        let provisioning: ControllerProvisioning = serde_json::from_value(serde_json::json!({
            "deployment": {
                "mode": "remote", "address": "100.113.14.44:8793",
                "credential_env": "RUA_CONTROLLER_CREDENTIAL",
                "tls_certificate": "host2/cert.pem", "tls_key": "host2/key.pem"
            },
            "arms": {"left": {"source": "registered", "serial": "5B90101575"}},
            "media_address": "127.0.0.1:7881",
            "usb_cameras": {"overview": "usb-1-3"}
        }))
        .expect("valid provisioning");
        assert_eq!(
            provisioning.camera_publish_issuer,
            CameraPublishIssuer::RequireGateway
        );
        for escaping in ["../key.pem", "/etc/key.pem", "a//b"] {
            assert!(
                serde_json::from_value::<SecretFile>(serde_json::json!(escaping)).is_err(),
                "{escaping}"
            );
        }
        assert!(serde_json::from_value::<EnvironmentName>(serde_json::json!("lower")).is_err());
        assert!(
            serde_json::from_value::<ControllerProvisioning>(serde_json::json!({
                "deployment": {"mode": "hardware"}, "arms": {}, "credential": "secret"
            }))
            .is_err(),
            "Unknown fields such as inline secrets are refused"
        );
    }
}

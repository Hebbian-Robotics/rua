//! How a server runs one controller: where it runs and which media it serves.
//! Secrets are never stored here, only the names of the variables and files
//! that hold them.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use crate::{BasePose, EnvironmentName, GroupConfiguration, Identifier, SecretFile};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Where a controller's motor loop runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", tag = "mode", deny_unknown_fields)]
pub enum ControllerDeploymentMode {
    /// USB control groups attached to this server.
    Hardware,
    /// A simulated plant on this server.
    Simulator,
    /// A stand-in plant that accepts commands without hardware.
    StandIn,
    /// A controller on another host that connects over TLS.
    Remote {
        address: SocketAddr,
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

/// A control group a controller always has. Its group configuration can add registered
/// control groups by serial, but never removes these from the controller's membership.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", tag = "source", deny_unknown_fields)]
pub enum ProvisionedControlGroup {
    /// One remote SO-101 with an isolated calibration supplied during pairing.
    PairedSo101 { arm: Box<crate::So101Enrollment> },
    /// A physical arm, built from the arm registry by its USB adapter serial.
    /// Only hardware and remote controllers drive one.
    Registered {
        serial: crate::AdapterSerial,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_pose: Option<BasePose>,
        /// Interpret `base_pose` in the named group's fixed base frame. Both groups need explicit poses.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        relative_to: Option<Identifier>,
    },
    /// A control group built from a robot profile, such as a simulated control group or one
    /// driven by a custom backend.
    Profile {
        /// A robot profile name, such as `so101`.
        profile: String,
        /// The control group of that profile.
        profile_control_group: String,
        /// Copies the joint limits of this registered arm's calibration.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mirror_serial: Option<crate::AdapterSerial>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_pose: Option<BasePose>,
        /// Interpret `base_pose` in the named group's fixed base frame. Both groups need explicit poses.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        relative_to: Option<Identifier>,
    },
}

impl ProvisionedControlGroup {
    #[must_use]
    pub fn serial(&self) -> Option<&crate::AdapterSerial> {
        match self {
            Self::Registered { serial, .. } => Some(serial),
            Self::PairedSo101 { arm } => Some(&arm.serial),
            Self::Profile { .. } => None,
        }
    }

    #[must_use]
    pub fn base_pose(&self) -> Option<BasePose> {
        match self {
            Self::PairedSo101 { .. } => None,
            Self::Registered { base_pose, .. } | Self::Profile { base_pose, .. } => *base_pose,
        }
    }

    #[must_use]
    pub fn relative_to(&self) -> Option<&Identifier> {
        match self {
            Self::PairedSo101 { .. } => None,
            Self::Registered { relative_to, .. } | Self::Profile { relative_to, .. } => {
                relative_to.as_ref()
            }
        }
    }
}

/// One controller's provisioning: how a server runs it and the control groups it always
/// has. Its group configuration chooses everything an operator may change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ControllerProvisioning {
    pub deployment: ControllerDeploymentMode,
    pub control_groups: BTreeMap<Identifier, ProvisionedControlGroup>,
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
    /// Rejects incompatible hardware or invalid fixed mounts.
    pub fn validate(&self) -> Result<(), String> {
        self.resolved_base_poses(None).map(drop)
    }

    /// Validate provisioning and resolve fixed mounts into the controller's common frame.
    /// A managed configuration may reposition a root and its entire subtree.
    ///
    /// # Errors
    ///
    /// Rejects incompatible hardware, invalid mount chains and inconsistent child poses.
    pub fn resolved_base_poses(
        &self,
        configuration: Option<&GroupConfiguration>,
    ) -> Result<BTreeMap<&str, BasePose>, String> {
        if self.control_groups.is_empty() {
            return Err("A controller needs at least one control group".into());
        }
        let drives_hardware = matches!(
            self.deployment,
            ControllerDeploymentMode::Hardware | ControllerDeploymentMode::Remote { .. }
        );
        let mut adapters = std::collections::BTreeSet::new();
        let override_for =
            |name: &Identifier| configuration?.control_groups.get(name.as_str())?.base_pose;
        let mut pending = Vec::new();
        let mut children = BTreeMap::<_, Vec<_>>::new();
        for (name, control_group) in &self.control_groups {
            if matches!(control_group, ProvisionedControlGroup::PairedSo101 { .. })
                && (!matches!(self.deployment, ControllerDeploymentMode::Remote { .. })
                    || self.control_groups.len() != 1
                    || configuration.is_some_and(|document| {
                        document.control_groups.len() != 1
                            || !document.control_groups.contains_key(name.as_str())
                    }))
            {
                return Err("A paired SO-101 needs a dedicated remote controller".into());
            }
            match control_group.serial() {
                Some(_) if !drives_hardware => {
                    return Err(format!(
                        "Arm {name}: only hardware and remote controllers drive registered arms"
                    ));
                }
                Some(serial) if !adapters.insert(serial.as_str().to_ascii_lowercase()) => {
                    return Err(format!(
                        "Adapter {serial} is assigned to more than one control group"
                    ));
                }
                _ => {}
            }
            if let Some(parent) = control_group.relative_to() {
                let parent_group = self.control_groups.get(parent).ok_or_else(|| {
                    format!("Control group {name} references unknown base {parent}")
                })?;
                let offset = control_group.base_pose().ok_or_else(|| {
                    format!("Control group {name} needs a base_pose relative to {parent}")
                })?;
                if parent_group.base_pose().is_none() {
                    return Err(format!(
                        "Control group {parent} needs a base_pose to mount {name}"
                    ));
                }
                children.entry(parent).or_default().push((name, offset));
            } else if let Some(pose) = override_for(name).or(control_group.base_pose()) {
                pending.push((name, pose));
            }
        }

        // INVARIANT: Only a resolved base can place its children. A cycle never reaches a root.
        let mut resolved = BTreeMap::new();
        while let Some((name, pose)) = pending.pop() {
            if !pose.is_finite() {
                return Err(format!("Control group {name} needs a finite base pose"));
            }
            resolved.insert(name.as_str(), pose);
            for (child, offset) in children.remove(name).unwrap_or_default() {
                let mounted = pose.compose(offset);
                if override_for(child).is_some_and(|requested| requested != mounted) {
                    return Err(format!(
                        "Control group {child} is fixed to {name}. Omit its base_pose override"
                    ));
                }
                pending.push((child, mounted));
            }
        }
        if let Some((name, _)) = children.first_key_value() {
            return Err(format!(
                "A cycle of fixed mounts prevents placing control group {name}"
            ));
        }
        Ok(resolved)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fixed_mount_follows_its_managed_base_and_rejects_ambiguous_placements() {
        let record = serde_json::json!({
            "deployment": {"mode":"hardware"},
            "control_groups": {
                "arm": {"source":"registered", "serial":"5B90101575",
                        "base_pose":{"position_meters":[0.0,0.0,0.0]}},
                "head": {"source":"profile", "profile":"sensor", "profile_control_group":"head",
                         "relative_to":"arm", "base_pose":{"position_meters":[0.0,0.0,0.4]}}
            }
        });
        let provisioning: ControllerProvisioning =
            serde_json::from_value(record.clone()).expect("record");
        let mut managed: GroupConfiguration = serde_json::from_value(serde_json::json!({
            "control_groups": {"arm":{"base_pose":{"position_meters":[1.0,2.0,0.0]}}, "head":{}}
        }))
        .expect("configuration");
        let poses = provisioning
            .resolved_base_poses(Some(&managed))
            .expect("moved base");
        assert_eq!(
            poses["head"],
            BasePose {
                position_meters: [1.0, 2.0, 0.4],
                yaw_radians: 0.0
            }
        );
        managed
            .control_groups
            .get_mut("head")
            .expect("head")
            .base_pose = Some(poses["arm"]);
        assert!(provisioning.resolved_base_poses(Some(&managed)).is_err());

        for (name, field, value, reason) in [
            ("arm", "relative_to", serde_json::json!("head"), "cycle"),
            (
                "head",
                "relative_to",
                serde_json::json!("missing"),
                "unknown",
            ),
            ("arm", "base_pose", serde_json::Value::Null, "base_pose"),
            ("head", "base_pose", serde_json::Value::Null, "base_pose"),
        ] {
            let mut invalid = record.clone();
            invalid["control_groups"][name][field] = value;
            let invalid: ControllerProvisioning = serde_json::from_value(invalid).expect("record");
            let error = invalid.validate().expect_err("invalid mount");
            assert!(error.contains(reason), "{error}");
        }
    }

    #[test]
    fn provisioning_names_secrets_without_holding_them() {
        let provisioning: ControllerProvisioning = serde_json::from_value(serde_json::json!({
            "deployment": {
                "mode": "remote", "address": "100.113.14.44:8793",
                "tls_certificate": "host2/cert.pem", "tls_key": "host2/key.pem"
            },
            "control_groups": {"left": {"source": "registered", "serial": "5B90101575"}},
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
                "deployment": {"mode": "hardware"}, "control_groups": {}, "credential": "secret"
            }))
            .is_err(),
            "Unknown fields such as inline secrets are refused"
        );
    }
}

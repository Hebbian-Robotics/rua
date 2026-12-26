//! Operator-visible controller configuration, independent of deployment credentials and paths.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    BasePose, CameraName, CameraStatus, ControlGroupMode, ControllerStatus, MAX_LIVE_FEEDBACK_AGE,
};

/// Active control groups, mount positions and camera roles within one provisioned controller.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GroupConfiguration {
    /// The host label is an inventory binding. It grants no authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("pattern" = "^[A-Za-z0-9][A-Za-z0-9_.+-]{0,63}$"))]
    pub host: Option<String>,
    #[schemars(extend("minProperties" = 1, "propertyNames" = serde_json::json!({"pattern":"^[A-Za-z0-9_-]{1,64}$"})))]
    pub control_groups: BTreeMap<String, ControlGroupBinding>,
    #[serde(default)]
    pub cameras: BTreeMap<CameraName, CameraBinding>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ControlGroupBinding {
    /// The USB adapter serial of a registered control group. The server loads its profile
    /// and calibration from the control group registry. Omit it for a control group the server
    /// provisions itself under this name, such as a simulated control group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<crate::AdapterSerial>,
    /// If omitted the control group keeps its provisioned transform.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_pose: Option<BasePose>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CameraBinding {
    /// Approved port alias on a managed host. Omit for externally published feeds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("pattern" = "^[A-Za-z0-9_-]{1,64}$"))]
    pub port: Option<String>,
    /// Where the camera sits, as recorded by a person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<crate::CameraPlacement>,
}

/// The immutable representation used for a strong configuration entity tag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DesiredConfiguration {
    pub revision: u64,
    pub configuration: GroupConfiguration,
}

impl From<ConfigurationRevision> for DesiredConfiguration {
    fn from(stored: ConfigurationRevision) -> Self {
        Self {
            revision: stored.revision,
            configuration: stored.configuration,
        }
    }
}

/// Only a successful independent verification advances the baseline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigurationRevision {
    pub revision: u64,
    pub configuration: GroupConfiguration,
    pub verified_revision: Option<u64>,
    pub verified_configuration: Option<GroupConfiguration>,
}

/// A revision match alone says nothing about live feedback or camera availability.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConfigurationStatus {
    pub maintenance_remaining_seconds: Option<u64>,
    pub desired: ConfigurationRevision,
    pub applied_revision: Option<u64>,
    pub provisioned_control_groups: Vec<String>,
    pub active_control_groups: Vec<String>,
    pub controller: ControllerStatus,
    pub configuration_id: Option<String>,
    /// Identity of the independently supervised motor loop, stable across controller updates.
    pub motor_runtime_id: Option<String>,
    /// Last reported mode for each control group. Check feedback age before acting on it.
    pub control_group_modes: BTreeMap<String, ControlGroupMode>,
    pub feedback_age_ms: BTreeMap<String, u64>,
    pub cameras: BTreeMap<CameraName, CameraStatus>,
}

impl ConfigurationStatus {
    /// Derive bindings that the applied runtime can positively identify. A host
    /// collector can then supply independent evidence for the host and USB ports.
    #[must_use]
    pub fn runtime_bindings(&self) -> BTreeMap<String, BindingValue> {
        let applied = match self.applied_revision {
            Some(revision) if revision == self.desired.revision => {
                Some(&self.desired.configuration)
            }
            Some(revision) if Some(revision) == self.desired.verified_revision => {
                self.desired.verified_configuration.as_ref()
            }
            _ => None,
        };
        let Some(applied) = applied else {
            return BTreeMap::new();
        };
        let mut observed = BTreeMap::new();
        if applied.host.is_none() {
            observed.insert("host".into(), BindingValue::Absent);
        }
        let attached =
            matches!(self.controller, ControllerStatus::Online) && self.configuration_id.is_some();
        // WHY: A removed registered arm leaves the membership, but its absence
        // is still evidence for the previously verified layout.
        let control_groups: std::collections::BTreeSet<&String> = self
            .provisioned_control_groups
            .iter()
            .chain(
                self.desired
                    .verified_configuration
                    .iter()
                    .flat_map(|previous| previous.control_groups.keys()),
            )
            .collect();
        for name in control_groups {
            let field = format!("control_groups.{name}");
            let active = self.active_control_groups.contains(name);
            if let Some(control_group) = applied.control_groups.get(name) {
                if active
                    && attached
                    && self.feedback_age_ms.get(name).is_some_and(|age| {
                        std::time::Duration::from_millis(*age) <= MAX_LIVE_FEEDBACK_AGE
                    })
                {
                    observed.insert(field, BindingValue::ControlGroup(control_group.clone()));
                }
            } else if !active {
                observed.insert(field, BindingValue::Absent);
            }
        }
        let cameras = self.desired.configuration.cameras.keys().chain(
            self.desired
                .verified_configuration
                .iter()
                .flat_map(|previous| previous.cameras.keys()),
        );
        for name in cameras {
            let field = format!("cameras.{name}.port");
            match applied.cameras.get(name) {
                Some(binding) if binding.port.is_none() && self.cameras.contains_key(name) => {
                    observed.insert(field, BindingValue::Camera(binding.clone()));
                }
                None => {
                    observed.insert(field, BindingValue::Absent);
                }
                Some(_) => {}
            }
        }
        observed
    }

    /// The latest live blockers, independent of any prior verification receipt.
    #[must_use]
    pub fn readiness_issues(&self) -> Vec<String> {
        let mut issues = Vec::new();
        let configuration = &self.desired.configuration;
        if self.applied_revision != Some(self.desired.revision) {
            issues.push("The runtime has not applied the approved revision".into());
        }
        let expected: std::collections::BTreeSet<_> = configuration.control_groups.keys().collect();
        if self
            .active_control_groups
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            != expected
        {
            issues.push(
                "Active control group membership differs from the approved configuration".into(),
            );
        }
        match &self.controller {
            ControllerStatus::Online if self.configuration_id.is_some() => {
                for control_group in configuration.control_groups.keys() {
                    match self.control_group_modes.get(control_group) {
                        Some(mode) if mode.refuses_everything() => {
                            issues.push(format!("{control_group} is {mode:?}. Inspect the controller fault and USB connection."));
                        }
                        None => issues.push(format!("No operating state for {control_group}")),
                        Some(_) => {}
                    }
                    match self.feedback_age_ms.get(control_group) {
                        None => issues.push(format!(
                            "{control_group} has no feedback. Check power and USB."
                        )),
                        Some(age)
                            if std::time::Duration::from_millis(*age) > MAX_LIVE_FEEDBACK_AGE =>
                        {
                            issues.push(format!(
                                "{control_group} feedback is {age} ms old. Inspect the controller and bus."
                            ));
                        }
                        Some(_) => {}
                    }
                }
            }
            ControllerStatus::Online => {
                issues.push("The active controller has no configuration ID".into());
            }
            ControllerStatus::Starting { reason } => issues.push(
                reason
                    .clone()
                    .unwrap_or_else(|| "Waiting for controller startup".into()),
            ),
            ControllerStatus::Stopping => issues.push("Controller stopping".into()),
            ControllerStatus::Unmanaged => issues.push("The controller is unmanaged".into()),
            ControllerStatus::Unavailable { reason, .. }
            | ControllerStatus::WaitingForGuard { reason, .. } => issues.push(reason.clone()),
        }
        for camera in configuration.cameras.keys() {
            if let Some(problem) = self.cameras.get(camera).map_or_else(
                || Some("No frame observed. Check the publisher and camera binding.".into()),
                CameraStatus::snapshot_problem,
            ) {
                issues.push(format!("{camera} — {problem}"));
            }
        }
        issues
    }
}

/// The opaque reservation identifier is disclosed only to the requesting operator.
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
pub struct MaintenanceReservation {
    pub id: String,
    pub expires_in_seconds: u64,
}

impl GroupConfiguration {
    /// Check the portable part before resolving references against a provisioned inventory.
    ///
    /// # Errors
    /// Returns the conflicting binding or the first malformed value.
    pub fn validate(&self) -> Result<(), String> {
        if self.control_groups.is_empty() {
            return Err("A controller needs at least one control group.".into());
        }
        if let Some(host) = &self.host
            && (!host
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
                || host.len() > 64
                || !host
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._+-".contains(&c)))
        {
            return Err("Invalid host label".into());
        }
        let mut serials = std::collections::BTreeSet::new();
        for (name, binding) in &self.control_groups {
            if !valid_alias(name) {
                return Err(format!("Invalid control group name {name}"));
            }
            if let Some(serial) = &binding.serial
                && !serials.insert(serial)
            {
                return Err(format!("More than one control group uses adapter {serial}"));
            }
            if let Some(pose) = binding.base_pose
                && (!pose.position_meters.into_iter().all(f64::is_finite)
                    || !pose.yaw_radians.is_finite())
            {
                return Err(format!("Control group {name} needs a finite base pose"));
            }
        }
        let mut ports = std::collections::BTreeSet::new();
        for (name, binding) in &self.cameras {
            let Some(port) = &binding.port else { continue };
            if !valid_alias(port) || self.host.is_none() {
                return Err(format!(
                    "Camera {} needs a valid port alias and host",
                    name.as_str()
                ));
            }
            if !ports.insert(port) {
                return Err(format!("More than one camera uses port {port}"));
            }
        }
        Ok(())
    }

    /// Inventory aliases cannot establish the physical identity of a camera.
    #[must_use]
    pub fn requires_camera_confirmation(&self, target: &Self) -> bool {
        self.cameras != target.cameras
    }

    /// A change to capture alone can keep an attached controller connected.
    #[must_use]
    pub fn same_controller(&self, other: &Self) -> bool {
        self.host == other.host && self.control_groups == other.control_groups
    }
}

fn valid_alias(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DifferenceKind {
    Planned,
    Drift,
    Conflict,
    Converged,
    Unverified,
    Unknown,
}

/// A missing field is different from a field whose value couldn't be observed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum BindingValue {
    Absent,
    ControlGroup(ControlGroupBinding),
    Camera(CameraBinding),
    Host(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigurationDifference {
    pub field: String,
    pub kind: DifferenceKind,
    pub baseline: Option<BindingValue>,
    pub desired: BindingValue,
    pub observed: Option<BindingValue>,
}

impl GroupConfiguration {
    /// The keys of this map are also the field names used in a scoped plan.
    #[must_use]
    pub fn bindings(&self) -> BTreeMap<String, BindingValue> {
        let mut values = BTreeMap::from([(
            "host".into(),
            self.host
                .clone()
                .map_or(BindingValue::Absent, BindingValue::Host),
        )]);
        for (name, control_group) in &self.control_groups {
            values.insert(
                format!("control_groups.{name}"),
                BindingValue::ControlGroup(control_group.clone()),
            );
        }
        for (name, camera) in &self.cameras {
            values.insert(
                format!("cameras.{}.port", name.as_str()),
                BindingValue::Camera(camera.clone()),
            );
        }
        values
    }

    /// Compare configuration fields with independent evidence. Omit unobserved fields
    /// from `observations`. Use `Absent` only when absence was positively established.
    #[must_use]
    pub fn differences(
        &self,
        verified: Option<&Self>,
        observations: &BTreeMap<String, BindingValue>,
    ) -> Vec<ConfigurationDifference> {
        use std::collections::BTreeSet;
        let desired = self.bindings();
        let baseline = verified.map(Self::bindings);
        let fields: BTreeSet<_> = desired
            .keys()
            .chain(observations.keys())
            .chain(baseline.iter().flat_map(BTreeMap::keys))
            .collect();
        fields
            .into_iter()
            .filter_map(|field| {
                let target = desired.get(field).unwrap_or(&BindingValue::Absent);
                let previous = baseline
                    .as_ref()
                    .map(|values| values.get(field).unwrap_or(&BindingValue::Absent));
                let actual = observations.get(field);
                let kind = match (previous, actual) {
                    (_, None) => DifferenceKind::Unknown,
                    (None, Some(_)) => DifferenceKind::Unverified,
                    (Some(old), Some(now)) if now == target && old == target => return None,
                    (Some(_), Some(now)) if now == target => DifferenceKind::Converged,
                    (Some(old), Some(now)) if old == now => DifferenceKind::Planned,
                    (Some(old), Some(_)) if old == target => DifferenceKind::Drift,
                    (Some(_), Some(_)) => DifferenceKind::Conflict,
                };
                Some(ConfigurationDifference {
                    field: field.clone(),
                    kind,
                    baseline: previous.cloned(),
                    desired: target.clone(),
                    observed: actual.cloned(),
                })
            })
            .collect()
    }
}

/// A portable proposal. The caller binds it to a trusted endpoint, group and host evidence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigurationPlan {
    pub expected_revision: u64,
    pub previous: GroupConfiguration,
    pub target: GroupConfiguration,
    pub changed_fields: Vec<String>,
    pub replace_controller: bool,
    pub confirm_cameras: bool,
}

impl ConfigurationPlan {
    /// Project the effects of a configuration edit without reading or mutating hardware.
    ///
    /// # Errors
    /// Rejects malformed or out-of-scope bindings and implicit host transfers.
    pub fn new(
        current: &ConfigurationRevision,
        provisioned_control_groups: &[String],
        target: GroupConfiguration,
    ) -> Result<Self, String> {
        current.configuration.validate()?;
        target.validate()?;
        if current.revision == 0 {
            return Err("Expected a positive base revision".into());
        }
        if current.configuration.host != target.host {
            return Err("A change of host requires a separate ownership handoff".into());
        }
        // WHY: A registered arm is identified by its adapter serial, so any arm
        // that names one can be installed; others must be provisioned here.
        for (control_group, binding) in &target.control_groups {
            if binding.serial.is_none() && !provisioned_control_groups.contains(control_group) {
                return Err(format!(
                    "Control group {control_group} is outside this controller's inventory. Name its adapter serial."
                ));
            }
        }
        let previous = &current.configuration;
        let previous_fields = previous.bindings();
        let target_fields = target.bindings();
        let fields: std::collections::BTreeSet<_> =
            previous_fields.keys().chain(target_fields.keys()).collect();
        let changed_fields = fields
            .into_iter()
            .filter(|field| previous_fields.get(*field) != target_fields.get(*field))
            .cloned()
            .collect();
        Ok(Self {
            expected_revision: current.revision,
            previous: previous.clone(),
            changed_fields,
            replace_controller: !previous.same_controller(&target),
            confirm_cameras: previous.requires_camera_confirmation(&target),
            target,
        })
    }

    /// Rebuild an untrusted proposal and distinguish a retry from a newer change.
    ///
    /// # Errors
    /// Returns an error on a stale revision, a modified effect or a change of scope.
    pub fn validate_against(&self, status: &ConfigurationStatus) -> Result<(), String> {
        let base = ConfigurationRevision {
            revision: self.expected_revision,
            configuration: self.previous.clone(),
            verified_revision: None,
            verified_configuration: None,
        };
        let reconstructed = Self::new(
            &base,
            &status.provisioned_control_groups,
            self.target.clone(),
        )?;
        if self != &reconstructed {
            return Err("The reviewed effects have changed. Generate a new plan.".into());
        }
        let current = &status.desired;
        if (current.revision == self.expected_revision && current.configuration == self.previous)
            || (current.revision == self.target_revision()? && current.configuration == self.target)
        {
            return Ok(());
        }
        Err("Stale configuration. Read the current revision and plan again.".into())
    }

    /// A no-op restore does not consume a revision.
    ///
    /// # Errors
    /// The revision counter would overflow.
    pub fn target_revision(&self) -> Result<u64, String> {
        self.expected_revision
            .checked_add(u64::from(self.previous != self.target))
            .ok_or_else(|| "Configuration revision exhausted".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(port: &str) -> Result<GroupConfiguration, serde_json::Error> {
        serde_json::from_value(serde_json::json!({
            "host": "Pi4b",
            "control_groups": {"left": {}},
            "cameras": {"wrist": {"port": port}}
        }))
    }

    #[test]
    fn camera_change_distinguishes_drift_from_planned_and_concurrent_edits()
    -> Result<(), serde_json::Error> {
        let baseline = setup("first")?;
        let edited = setup("second")?;
        let other = setup("third")?;
        assert!(edited.same_controller(&baseline));
        for (desired, actual, kind) in [
            (&baseline, &edited, DifferenceKind::Drift),
            (&edited, &baseline, DifferenceKind::Planned),
            (&edited, &other, DifferenceKind::Conflict),
            (&edited, &edited, DifferenceKind::Converged),
        ] {
            let diff = desired.differences(Some(&baseline), &actual.bindings());
            assert_eq!(diff.len(), 1);
            assert_eq!(diff[0].kind, kind);
            assert_eq!(diff[0].field, "cameras.wrist.port");
        }
        Ok(())
    }

    #[test]
    fn missing_evidence_never_removes_a_camera() -> Result<(), serde_json::Error> {
        let config = setup("first")?;
        let mut observation = config.bindings();
        observation.remove("cameras.wrist.port");
        assert_eq!(
            config.differences(Some(&config), &observation)[0].kind,
            DifferenceKind::Unknown
        );
        observation.insert("cameras.wrist.port".into(), BindingValue::Absent);
        assert_eq!(
            config.differences(Some(&config), &observation)[0].kind,
            DifferenceKind::Drift
        );
        assert_eq!(
            config.differences(None, &observation)[0].kind,
            DifferenceKind::Unverified
        );
        Ok(())
    }

    fn live_status() -> Result<ConfigurationStatus, serde_json::Error> {
        let mut configuration = setup("first")?;
        configuration.cameras.clear();
        Ok(ConfigurationStatus {
            maintenance_remaining_seconds: None,
            desired: ConfigurationRevision {
                revision: 8,
                verified_revision: Some(8),
                verified_configuration: Some(configuration.clone()),
                configuration,
            },
            applied_revision: Some(8),
            provisioned_control_groups: vec!["left".into()],
            active_control_groups: vec!["left".into()],
            controller: ControllerStatus::Online,
            configuration_id: Some("bundle".into()),
            motor_runtime_id: None,
            control_group_modes: BTreeMap::from([("left".into(), ControlGroupMode::Disabled)]),
            feedback_age_ms: BTreeMap::from([("left".into(), 10)]),
            cameras: BTreeMap::new(),
        })
    }

    #[test]
    fn verified_revision_cannot_hide_stale_or_faulted_feedback() -> Result<(), serde_json::Error> {
        let mut status = live_status()?;
        assert_eq!(status.readiness_issues(), Vec::<String>::new());
        assert!(matches!(
            status.runtime_bindings().get("control_groups.left"),
            Some(BindingValue::ControlGroup(_))
        ));
        status.feedback_age_ms.insert("left".into(), 2000);
        assert!(
            !status
                .runtime_bindings()
                .contains_key("control_groups.left")
        );
        assert_eq!(status.readiness_issues().len(), 1);
        status
            .control_group_modes
            .insert("left".into(), ControlGroupMode::Faulted);
        assert_eq!(status.readiness_issues().len(), 2);
        Ok(())
    }

    #[test]
    fn plan_rejects_changed_effects_or_a_later_revision_with_the_same_bindings()
    -> Result<(), String> {
        let mut status = live_status().map_err(|error| error.to_string())?;
        let target = setup("first").map_err(|error| error.to_string())?;
        let plan = ConfigurationPlan::new(
            &status.desired,
            &status.provisioned_control_groups,
            target.clone(),
        )?;
        plan.validate_against(&status)?;
        let mut modified = plan.clone();
        modified.replace_controller = !plan.replace_controller;
        assert!(modified.validate_against(&status).is_err());
        status.desired.revision = plan.target_revision()?;
        status.desired.configuration = target;
        plan.validate_against(&status)?;
        status.desired.revision += 2;
        assert!(plan.validate_against(&status).is_err());
        let mut invalid = plan.target.clone();
        invalid.control_groups.insert(
            "right".into(),
            ControlGroupBinding {
                serial: None,
                base_pose: None,
            },
        );
        assert!(
            ConfigurationPlan::new(&status.desired, &status.provisioned_control_groups, invalid)
                .is_err()
        );
        Ok(())
    }
}

//! Messages exchanged with a local, read-only joint driver.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{EffortUnit, SourceFrameId};

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ObservationHello {
    pub protocol_version: u32,
    pub connection_id: Uuid,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
pub enum AngleUnit {
    Radians,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
pub enum VelocityUnit {
    RadiansPerSecond,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ObservationDescription {
    pub protocol_version: u32,
    pub connection_id: Uuid,
    pub control_group: String,
    pub joint_names: Vec<String>,
    pub angle_unit: AngleUnit,
    pub velocity_unit: VelocityUnit,
    pub effort_unit: EffortUnit,
    pub has_gripper: bool,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ObservationReadRequest {
    pub connection_id: Uuid,
    pub request_id: u64,
}

/// The controller borrows each raw vector to decode into its existing feedback buffers.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "ObservationSample")]
pub struct ObservationSample<Vector = Vec<f64>> {
    pub connection_id: Uuid,
    pub request_id: u64,
    pub captured_monotonic_ns: u64,
    pub source_frame_id: Option<SourceFrameId>,
    pub positions_radians: Vector,
    pub velocities_radians_per_second: Vector,
    pub efforts: Vector,
    /// Named contact sensors in this measurement. An absent sensor has no reading.
    #[serde(default, skip_serializing_if = "crate::ContactStates::is_empty")]
    pub contacts: crate::ContactStates,
    pub gripper_radians: Option<f64>,
}

#[derive(JsonSchema)]
pub struct ObservationContract {
    pub hello: ObservationHello,
    pub description: ObservationDescription,
    pub request: ObservationReadRequest,
    pub sample: ObservationSample,
}

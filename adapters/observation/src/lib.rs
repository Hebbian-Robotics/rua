mod transport;

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use hebbian_contracts::{BackendConfig, EffortUnit};
use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller::plant::{Feedback, ObservationSource};
use nix::sys::time::TimeValLike;
use nix::time::{ClockId, clock_gettime};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use socket2::SockAddr;
use transport::{Transport, remaining};
use uuid::Uuid;

pub const BACKEND_NAME: &str = "external_observation";
const PROTOCOL_VERSION: u32 = 1;

#[derive(Deserialize, Serialize)]
#[serde(try_from = "String")]
struct Endpoint(String);

impl TryFrom<String> for Endpoint {
    type Error = anyhow::Error;

    fn try_from(name: String) -> anyhow::Result<Self> {
        ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_'),
            "Observation endpoint must contain only uppercase letters, digits and underscores"
        );
        Ok(Self(name))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileSettings {
    endpoint: Endpoint,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    endpoint: Endpoint,
    effort_unit: EffortUnit,
}

pub fn profile_backend(
    backend: &BackendConfig,
    effort_unit: EffortUnit,
) -> anyhow::Result<BackendConfig> {
    ensure!(
        backend.settings.is_object(),
        "Expected observation settings"
    );
    let profile = ProfileSettings::deserialize(&backend.settings)?;
    Ok(BackendConfig {
        name: BACKEND_NAME.into(),
        settings: serde_json::to_value(Settings {
            endpoint: profile.endpoint,
            effort_unit,
        })?,
    })
}

impl Settings {
    fn parse(config: &ControllerConfig) -> anyhow::Result<Self> {
        let backend = config
            .backend
            .as_ref()
            .context("Missing observation settings")?;
        ensure!(
            backend.settings.is_object(),
            "Expected observation settings"
        );
        let settings = Self::deserialize(&backend.settings)?;
        // CONSTRAINT: The next poll must start before the previous sample expires,
        // even when the read deadline is much shorter than the configured period.
        let minimum_hertz = hebbian_contracts::MAX_LIVE_FEEDBACK_AGE
            .as_secs_f64()
            .recip();
        ensure!(
            config.frequency_hertz > minimum_hertz,
            "External observation frequency_hertz must exceed {minimum_hertz} to refresh feedback before it expires"
        );
        ensure!(
            config.guard.is_none() && config.enable_checks.is_none(),
            "An external observation source cannot provide a guard or enable checks"
        );
        let names = config.server_joint_names();
        ensure!(
            names.len() == config.joint_count
                && names.iter().all(|name| !name.trim().is_empty())
                && names.iter().collect::<HashSet<_>>().len() == config.joint_count,
            "Observation needs one unique name per joint"
        );
        Ok(settings)
    }
}

pub fn validate(config: &ControllerConfig) -> anyhow::Result<()> {
    Settings::parse(config).map(|_| ())
}

pub fn open(
    config: &ControllerConfig,
    control_group: &str,
    read_budget: Duration,
) -> anyhow::Result<Box<dyn ObservationSource>> {
    let settings = Settings::parse(config)?;
    let variable = format!("RUA_OBSERVATION_SOCKET_{}", settings.endpoint.0);
    let endpoint = std::env::var_os(&variable)
        .with_context(|| format!("Set {variable} to the local observation driver's socket path"))?;
    Ok(Box::new(ExternalObservation::new(
        Path::new(&endpoint),
        control_group,
        config,
        settings.effort_unit,
        read_budget,
    )?))
}

#[derive(Serialize)]
struct Hello {
    protocol_version: u32,
    connection_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Description {
    protocol_version: u32,
    connection_id: Uuid,
    control_group: String,
    joint_names: Vec<String>,
    angle_unit: String,
    velocity_unit: String,
    effort_unit: EffortUnit,
    has_gripper: bool,
}

#[derive(Serialize)]
struct ReadRequest {
    connection_id: Uuid,
    request_id: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sample<'buffer> {
    connection_id: Uuid,
    request_id: u64,
    captured_monotonic_ns: u64,
    source_frame_id: Option<hebbian_contracts::SourceFrameId>,
    #[serde(borrow)]
    positions_radians: &'buffer RawValue,
    #[serde(borrow)]
    velocities_radians_per_second: &'buffer RawValue,
    #[serde(borrow)]
    efforts: &'buffer RawValue,
    gripper_radians: Option<f64>,
}

fn monotonic_nanoseconds() -> anyhow::Result<u64> {
    // CONSTRAINT: The separately started driver and controller share CLOCK_MONOTONIC.
    Ok(u64::try_from(
        clock_gettime(ClockId::CLOCK_MONOTONIC)?.num_nanoseconds(),
    )?)
}

struct Connection {
    transport: Transport,
    request: ReadRequest,
}

struct ExternalObservation {
    address: SockAddr,
    control_group: String,
    joint_names: Vec<String>,
    effort_unit: EffortUnit,
    has_gripper: bool,
    read_budget: Duration,
    last_capture: u64,
    connection: Option<Connection>,
}

impl ExternalObservation {
    fn new(
        endpoint: &Path,
        control_group: &str,
        config: &ControllerConfig,
        effort_unit: EffortUnit,
        read_budget: Duration,
    ) -> anyhow::Result<Self> {
        ensure!(
            endpoint.is_absolute(),
            "An observation socket needs an absolute path"
        );
        ensure!(
            !read_budget.is_zero(),
            "No cycle time available for observations"
        );
        Ok(Self {
            address: SockAddr::unix(endpoint)?,
            control_group: control_group.into(),
            joint_names: config.server_joint_names().to_vec(),
            effort_unit,
            has_gripper: config.gripper.is_some(),
            read_budget,
            last_capture: 0,
            connection: None,
        })
    }

    fn connect(&self, deadline: Instant) -> anyhow::Result<Connection> {
        let mut transport = Transport::connect(&self.address, deadline)
            .context("Cannot connect to observation driver")?;
        let connection_id = Uuid::new_v4();
        let description: Description = transport
            .exchange(
                &Hello {
                    protocol_version: PROTOCOL_VERSION,
                    connection_id,
                },
                deadline,
            )
            .context("Observation handshake")?;
        ensure!(
            description.protocol_version == PROTOCOL_VERSION,
            "Unsupported observation protocol version"
        );
        ensure!(
            description.connection_id == connection_id,
            "Wrong observation connection ID"
        );
        ensure!(
            description.control_group == self.control_group,
            "Wrong observation control group, expected {:?}",
            self.control_group
        );
        ensure!(
            description.joint_names == self.joint_names,
            "Wrong observation joint order, expected {:?}",
            self.joint_names
        );
        ensure!(
            description.angle_unit == "radians"
                && description.velocity_unit == "radians_per_second"
                && description.effort_unit == self.effort_unit,
            "Observation units disagree with the profile"
        );
        ensure!(
            description.has_gripper == self.has_gripper,
            "Observation gripper configuration disagrees with the profile"
        );
        Ok(Connection {
            transport,
            request: ReadRequest {
                connection_id,
                request_id: 0,
            },
        })
    }

    fn read_sample_into(
        &self,
        connection: &mut Connection,
        deadline: Instant,
        feedback: &mut Feedback,
    ) -> anyhow::Result<u64> {
        let request = &mut connection.request;
        request.request_id = request
            .request_id
            .checked_add(1)
            .context("Observation sequence exhausted")?;
        let requested_at = monotonic_nanoseconds()?;
        let sample: Sample<'_> = connection
            .transport
            .exchange(request, deadline)
            .context("Reading an observation")?;
        ensure!(
            sample.connection_id == request.connection_id
                && sample.request_id == request.request_id,
            "Observation does not answer the current request"
        );
        ensure!(
            sample.captured_monotonic_ns > self.last_capture
                && (requested_at..=monotonic_nanoseconds()?)
                    .contains(&sample.captured_monotonic_ns),
            "Stale or future observation"
        );
        ensure!(
            sample.gripper_radians.is_some() == self.has_gripper
                && sample.gripper_radians.is_none_or(f64::is_finite),
            "Invalid observation gripper measurement"
        );
        // CONSTRAINT: Decode the borrowed arrays into the controller's reusable
        // buffers instead of allocating three new vectors every cycle.
        for (encoded, values) in [
            (sample.positions_radians, &mut feedback.positions),
            (
                sample.velocities_radians_per_second,
                &mut feedback.velocities,
            ),
            (sample.efforts, &mut feedback.efforts),
        ] {
            let mut decoder = serde_json::Deserializer::from_str(encoded.get());
            Vec::deserialize_in_place(&mut decoder, values)?;
            ensure!(
                values.len() == self.joint_names.len()
                    && values.iter().all(|value| value.is_finite()),
                "Observation needs one finite position, velocity and effort per joint"
            );
        }
        feedback.temperatures_celsius.clear();
        feedback.voltages_volts.clear();
        feedback.environment_confirmations.clear();
        feedback.source_frame_id = sample.source_frame_id;
        feedback.gripper_angle = sample.gripper_radians;
        feedback.fault = None;
        remaining(deadline)?;
        Ok(sample.captured_monotonic_ns)
    }
}

impl ObservationSource for ExternalObservation {
    fn effort_unit(&self) -> Option<EffortUnit> {
        Some(self.effort_unit)
    }

    fn read_feedback_into(&mut self, feedback: &mut Feedback) -> anyhow::Result<()> {
        let deadline = Instant::now()
            .checked_add(self.read_budget)
            .context("Invalid observation read budget")?;
        // INVARIANT: A failed exchange discards the connection, including any pending bytes.
        // The controller owns retries. Each new connection must independently identify itself.
        let mut connection = match self.connection.take() {
            Some(connection) => connection,
            None => self.connect(deadline)?,
        };
        self.last_capture = self.read_sample_into(&mut connection, deadline, feedback)?;
        self.connection = Some(connection);
        Ok(())
    }
}

#[cfg(test)]
mod tests;

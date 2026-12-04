use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;

use anyhow::{Context, ensure};
use nalgebra::Isometry3;
use ort::session::Session;
use ort::value::Tensor;

pub const JOINT_COUNT: usize = super::SO101_JOINT_NAMES.len();
const FRAME_SIZE: usize = 3 * JOINT_COUNT;
const HISTORY_FRAMES: usize = 10;
const HISTORY_SIZE: usize = FRAME_SIZE * HISTORY_FRAMES;
const GOAL_SIZE: usize = 21;

// CONSTRAINT: How far ahead of a measured joint the policy may set its target: the tracking
// guard's allowance at the joint's measured speed (capped at the policy's top speed), so a
// policy trails its command exactly as far as the guard allows any controller.
// WHY: The servo's speed is proportional to the lead (about 9 rad/s per rad, measured on the
// follower and in simulation, i.e. 1 / following lag), so a fixed lead caps the joint's speed;
// at rest or blocked the policy may lead only by the static margin, like a held command.
// ROBOT-SAFETY: The servo reports load in proportion to the lead ([effort]
// reported_load_percent_per_radian_of_lead), so no joint leads further than its effort limit
// allows by that slope; a station without the slope allows no policy lead law.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct TargetLeadLaw {
    pub(crate) static_radians: f64,
    pub(crate) following_seconds: f64,
    pub(crate) max_joint_speed: f64,
    pub(crate) load_limited_radians: [f64; JOINT_COUNT],
}

impl TargetLeadLaw {
    pub(crate) fn of(config: &crate::config::ControllerConfig) -> Self {
        let mut load_limited_radians = [f64::INFINITY; JOINT_COUNT];
        if let Some(slopes) = &config.reported_load_percent_per_radian_of_lead {
            for ((limit, effort_limit), slope) in load_limited_radians
                .iter_mut()
                .zip(&config.joint_effort_limits)
                .zip(slopes)
            {
                *limit = effort_limit / slope;
            }
        }
        Self {
            static_radians: config.tracking_static_margin_radians,
            following_seconds: config.tracking_following_lag_seconds,
            max_joint_speed: config.max_joint_speed,
            load_limited_radians,
        }
    }

    fn parse(
        static_radians: &str,
        following_seconds: &str,
        max_joint_speed: &str,
        load_limited_radians: &str,
    ) -> anyhow::Result<Self> {
        let number = |name: &str, metadata: &str| -> anyhow::Result<f64> {
            let value: f64 = metadata
                .parse()
                .with_context(|| format!("Invalid `{name}` metadata"))?;
            ensure!(
                value.is_finite() && value >= 0.0,
                "The policy's `{name}` must be finite and not negative"
            );
            Ok(value)
        };
        Ok(Self {
            static_radians: number("target_lead_static_radians", static_radians)?,
            following_seconds: number("target_lead_following_seconds", following_seconds)?,
            max_joint_speed: number("target_lead_max_joint_speed", max_joint_speed)?,
            load_limited_radians: {
                let limits =
                    parse_joint_vector("target_lead_load_limited_radians", load_limited_radians)?;
                ensure!(
                    limits.iter().all(|limit| *limit > 0.0),
                    "The policy's `target_lead_load_limited_radians` must be positive"
                );
                limits
            },
        })
    }

    pub(crate) fn allowance_speed(&self, measured_velocity: f64) -> f64 {
        measured_velocity.abs().min(self.max_joint_speed)
    }

    pub(crate) fn lead(&self, joint: usize, measured_velocity: f64) -> f64 {
        (self.static_radians + self.following_seconds * self.allowance_speed(measured_velocity))
            .min(self.load_limited_radians[joint])
    }

    // ROBOT-SAFETY: The model learned to move under its training law; under any other the
    // station's clip and guard would not be the plant it was trained on.
    fn require(&self, station: &Self) -> anyhow::Result<()> {
        let matches = |left: f64, right: f64| (left - right).abs() <= 1e-9;
        ensure!(
            self.load_limited_radians
                .iter()
                .zip(&station.load_limited_radians)
                .all(|(trained, allowed)| matches(*trained, *allowed)),
            "The policy model was trained to lead its targets at most {:?} rad by the servos' reported load, but this station allows {:?} rad: [effort] joint_effort_limits / reported_load_percent_per_radian_of_lead",
            self.load_limited_radians,
            station.load_limited_radians
        );
        ensure!(
            matches(self.static_radians, station.static_radians)
                && matches(self.following_seconds, station.following_seconds)
                && matches(self.max_joint_speed, station.max_joint_speed),
            "The policy model was trained to lead its targets by {} rad + {} s x speed (up to {} rad/s), but this station allows {} rad + {} s x speed (up to {} rad/s): [tracking] static_margin_radians, following_lag_seconds and [policy] max_joint_speed",
            self.static_radians,
            self.following_seconds,
            self.max_joint_speed,
            station.static_radians,
            station.following_seconds,
            station.max_joint_speed
        );
        Ok(())
    }
}

// CONSTRAINT: Per-joint vectors in the model's metadata, as JSON arrays of five numbers.
fn parse_joint_vector(name: &str, metadata: &str) -> anyhow::Result<[f64; JOINT_COUNT]> {
    let values: [f64; JOINT_COUNT] =
        serde_json::from_str(metadata).with_context(|| format!("Invalid `{name}` metadata"))?;
    ensure!(
        values.iter().all(|value| value.is_finite()),
        "The policy's `{name}` must be finite"
    );
    Ok(values)
}

// CONSTRAINT: The trained model's action metadata defines the target mapping: the default pose
// plus a per-joint scale times the action, no further from the measured joint than the lead law.
// WHY: An absolute target lets a constant action hold the arm still as it settles.
struct ActionMapping {
    lead_law: TargetLeadLaw,
    offset: [f64; JOINT_COUNT],
    scale: [f64; JOINT_COUNT],
}

impl ActionMapping {
    fn parse(lead_law: TargetLeadLaw, offset: &str, scale: &str) -> anyhow::Result<Self> {
        let scale = parse_joint_vector("action_scale_radians", scale)?;
        ensure!(
            scale.iter().all(|value| *value > 0.0),
            "The policy's action scale must be positive"
        );
        Ok(Self {
            lead_law,
            offset: parse_joint_vector("action_offset_radians", offset)?,
            scale,
        })
    }

    fn joint_target(
        &self,
        joint: usize,
        measured_position: f64,
        measured_velocity: f64,
        action: f64,
    ) -> f64 {
        let lead = self.lead_law.lead(joint, measured_velocity);
        (self.offset[joint] + self.scale[joint] * action)
            .clamp(measured_position - lead, measured_position + lead)
    }
}
// CONSTRAINT: Timing is part of this trained controller's action and history contract.
pub(crate) const CONTROL_FREQUENCY_HERTZ: f64 = 50.0;
const METHOD: &str = "supermimic_official_so101_pose_v1";
const ACTION_MODE: &str = "default_pose_offset";

struct HardwareBinding {
    hardware: String,
    station_urdf_sha256: String,
}

impl HardwareBinding {
    // CONSTRAINT: The policy's goals are poses of the station tool frame of the URDF it was trained on;
    // refuse an arm configured with another URDF.
    fn require_urdf(&self, arm_urdf: &Path, arm_urdf_sha256: &str) -> anyhow::Result<()> {
        ensure!(
            self.station_urdf_sha256 == arm_urdf_sha256,
            "The policy model is released for {} (URDF sha256 {}), but the arm is configured with {} (sha256 {arm_urdf_sha256})",
            self.hardware,
            self.station_urdf_sha256,
            arm_urdf.display()
        );
        Ok(())
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

// CONSTRAINT: ONNX Runtime allows one environment per process, and a process holds more
// than one policy (each arm's control loop, and its ghost's rehearsal).
fn runtime_environment() -> anyhow::Result<ort::environment::Environment> {
    static ENVIRONMENT: Mutex<Option<ort::environment::Environment>> = Mutex::new(None);
    let mut shared = ENVIRONMENT
        .lock()
        .map_err(|_| anyhow::anyhow!("The policy runtime environment lock is poisoned"))?;
    if let Some(environment) = shared.as_ref() {
        return Ok(environment.clone());
    }
    let library_path = std::env::var_os("ORT_DYLIB_PATH")
        .filter(|value| !value.is_empty())
        .map_or_else(
            || {
                format!(
                    "{}onnxruntime{}",
                    std::env::consts::DLL_PREFIX,
                    std::env::consts::DLL_SUFFIX
                )
                .into()
            },
            std::path::PathBuf::from,
        );
    let environment = ort::init_from(&library_path)
        .with_context(|| {
            format!(
                "Cannot load ONNX Runtime from {}; set ORT_DYLIB_PATH to a compatible library",
                library_path.display()
            )
        })?
        .build()
        .context("Cannot start ONNX Runtime")?;
    *shared = Some(environment.clone());
    Ok(environment)
}

pub struct PolicyStep {
    pub action: [f64; JOINT_COUNT],
    // ROBOT-SAFETY: At most the lead law's lead from the measured joints (ActionMapping). The
    // loop's guards and joint limits still apply to it.
    pub joint_target: [f64; JOINT_COUNT],
    // INVARIANT: The speed each joint's lead was allowed for; the tracking guard grants the same.
    pub allowance_speeds: [f64; JOINT_COUNT],
}

pub struct Policy {
    session: Session,
    action_mapping: ActionMapping,
    observation_joint_offset: [f64; JOINT_COUNT],
    previous_action: [f64; JOINT_COUNT],
    history: Option<Vec<f64>>,
    inference_seconds: f64,
}

impl Policy {
    pub fn load(onnx_path: &Path, arm_urdf: &Path) -> anyhow::Result<Self> {
        let environment = runtime_environment()?;
        // WHY: This compact 50 Hz MLP runs faster and in full float32 on CPU MLAS without
        // platform auto-selection splitting it across mixed-precision accelerator partitions.
        let session = Session::builder(&environment)
            .and_then(|builder| {
                builder
                    .with_auto_device(ort::session::builder::AutoDevicePolicy::PreferCPU)
                    .map_err(ort::Error::from)
            })
            .and_then(|mut builder| builder.commit_from_file(onnx_path))
            .with_context(|| format!("Cannot load the policy model {}", onnx_path.display()))?;
        let (action_mapping, observation_joint_offset) = Self::check_metadata(&session)?;
        if let Some(binding) = Self::hardware_binding(&session)? {
            let arm_urdf_bytes = std::fs::read(arm_urdf)
                .with_context(|| format!("Cannot read the URDF {}", arm_urdf.display()))?;
            binding.require_urdf(arm_urdf, &sha256_hex(&arm_urdf_bytes))?;
        }
        Ok(Self {
            session,
            action_mapping,
            observation_joint_offset,
            previous_action: [0.0; JOINT_COUNT],
            history: None,
            inference_seconds: 0.0,
        })
    }

    fn check_metadata(session: &Session) -> anyhow::Result<(ActionMapping, [f64; JOINT_COUNT])> {
        let metadata = session
            .metadata()
            .context("The policy model has no metadata")?;
        let custom = |key: &str| -> anyhow::Result<String> {
            metadata
                .custom(key)
                .with_context(|| format!("The policy model has no `{key}` metadata"))
        };
        ensure!(
            custom("method")? == METHOD,
            "Unsupported SO-101 policy observation contract"
        );
        let action_mode = custom("action_mode")?;
        ensure!(
            action_mode == ACTION_MODE,
            "Unsupported SO-101 policy action mode `{action_mode}`"
        );
        let lead_law = TargetLeadLaw::parse(
            &custom("target_lead_static_radians")?,
            &custom("target_lead_following_seconds")?,
            &custom("target_lead_max_joint_speed")?,
            &custom("target_lead_load_limited_radians")?,
        )?;
        let action_mapping = ActionMapping::parse(
            lead_law,
            &custom("action_offset_radians")?,
            &custom("action_scale_radians")?,
        )?;
        let offset = parse_joint_vector(
            "observation_joint_offset",
            &custom("observation_joint_offset")?,
        )?;
        Ok((action_mapping, offset))
    }

    fn hardware_binding(session: &Session) -> anyhow::Result<Option<HardwareBinding>> {
        let metadata = session
            .metadata()
            .context("The policy model has no metadata")?;
        let Some(hardware) = metadata.custom("hardware") else {
            return Ok(None);
        };
        let custom = |key: &str| -> anyhow::Result<String> {
            metadata.custom(key).with_context(|| {
                format!("The policy model names hardware {hardware} but has no `{key}` metadata")
            })
        };
        Ok(Some(HardwareBinding {
            station_urdf_sha256: custom("station_urdf_sha256")?,
            hardware,
        }))
    }

    pub(crate) fn require_lead_law(&self, station: &TargetLeadLaw) -> anyhow::Result<()> {
        self.action_mapping.lead_law.require(station)
    }

    pub fn reset(&mut self) {
        self.previous_action = [0.0; JOINT_COUNT];
        self.history = None;
    }

    pub(crate) fn take_inference_seconds(&mut self) -> f64 {
        std::mem::take(&mut self.inference_seconds)
    }

    pub fn step(
        &mut self,
        positions: &[f64; JOINT_COUNT],
        velocities: &[f64; JOINT_COUNT],
        tool: &Isometry3<f64>,
        target: &Isometry3<f64>,
    ) -> anyhow::Result<PolicyStep> {
        ensure!(
            positions
                .iter()
                .chain(velocities)
                .all(|value| value.is_finite())
                && tool
                    .translation
                    .vector
                    .iter()
                    .all(|value| value.is_finite())
                && target
                    .translation
                    .vector
                    .iter()
                    .all(|value| value.is_finite()),
            "Policy inputs must be finite"
        );

        let relative_positions =
            std::array::from_fn(|joint| positions[joint] - self.observation_joint_offset[joint]);
        let frame = [relative_positions, *velocities, self.previous_action];
        let frame = frame.as_flattened();
        let history = match self.history.take() {
            None => frame.repeat(HISTORY_FRAMES),
            Some(mut history) => {
                history.drain(..FRAME_SIZE);
                history.extend_from_slice(frame);
                history
            }
        };
        let mut goal = [0.0; GOAL_SIZE];
        goal[..3].copy_from_slice(tool.translation.vector.as_slice());
        goal[3..6].copy_from_slice(target.translation.vector.as_slice());
        // CONSTRAINT: The first two columns of each rotation matrix, row by row.
        for (rotation_features, rotation) in goal[9..]
            .as_chunks_mut::<6>()
            .0
            .iter_mut()
            .zip([tool.rotation, target.rotation])
        {
            let matrix = rotation.to_rotation_matrix();
            for (row, columns) in rotation_features
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .enumerate()
            {
                *columns = [matrix[(row, 0)], matrix[(row, 1)]];
            }
        }
        debug_assert_eq!(history.len(), HISTORY_SIZE);

        let action = self.run_network(&goal, &history)?;
        self.history = Some(history);
        self.previous_action = action;
        let joint_target = std::array::from_fn(|joint| {
            self.action_mapping.joint_target(
                joint,
                positions[joint],
                velocities[joint],
                action[joint],
            )
        });
        let allowance_speeds = std::array::from_fn(|joint| {
            self.action_mapping
                .lead_law
                .allowance_speed(velocities[joint])
        });
        Ok(PolicyStep {
            action,
            joint_target,
            allowance_speeds,
        })
    }

    fn run_network(&mut self, goal: &[f64], history: &[f64]) -> anyhow::Result<[f64; JOINT_COUNT]> {
        let to_tensor = |name: &str, features: &[f64]| -> anyhow::Result<_> {
            let features = policy_float32_features(name, features)?;
            Ok(Tensor::from_array(([1, features.len()], features))?)
        };
        let began = Instant::now();
        let goal = to_tensor("goal", goal)?;
        let history = to_tensor("history", history)?;
        let inference = self
            .session
            .run(ort::inputs!["goal" => goal, "history" => history]);
        self.inference_seconds = began.elapsed().as_secs_f64();
        let outputs = inference?;
        let (_, values) = outputs["action"].try_extract_tensor::<f32>()?;
        ensure!(
            values.len() == JOINT_COUNT,
            "The policy returned {} values",
            values.len()
        );
        let mut action = [0.0; JOINT_COUNT];
        for (slot, value) in action.iter_mut().zip(values) {
            ensure!(
                value.is_finite(),
                "The SO-101 policy produced a non-finite action"
            );
            *slot = f64::from(*value);
        }
        Ok(action)
    }
}

fn policy_float32_features(name: &str, features: &[f64]) -> anyhow::Result<Vec<f32>> {
    let mut input = Vec::with_capacity(features.len());
    for (index, feature) in features.iter().enumerate() {
        #[allow(
            clippy::cast_possible_truncation,
            reason = "The policy model expects float32 tensors; rounding is expected."
        )]
        let narrowed = *feature as f32;
        ensure!(
            narrowed.is_finite(),
            "Policy input {name}[{index}] is not finite in float32"
        );
        input.push(narrowed);
    }
    Ok(input)
}

// CONSTRAINT: Rate and action scale are part of the trained model, not shared loop policy.
pub(crate) fn validate_control_rate(frequency_hertz: f64) -> anyhow::Result<()> {
    ensure!(
        (frequency_hertz - CONTROL_FREQUENCY_HERTZ).abs() < 1e-9,
        "The selected SO-101 policy requires a {CONTROL_FREQUENCY_HERTZ} Hz control rate"
    );
    Ok(())
}

// CONSTRAINT: The current policy was trained for one SO-101 in its original base frame.
pub(crate) fn validate_profile(
    arm_count: usize,
    joint_names: &[String],
    has_base_poses: bool,
) -> anyhow::Result<()> {
    ensure!(
        arm_count == 1 && joint_names == super::SO101_JOINT_NAMES && !has_base_poses,
        "Policy selection requires SO-101 policy settings and an untransformed base"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        ActionMapping, HardwareBinding, TargetLeadLaw, policy_float32_features, sha256_hex,
    };
    use std::path::Path;

    const STATION_LAW: TargetLeadLaw = TargetLeadLaw {
        static_radians: 0.1,
        following_seconds: 0.11,
        max_joint_speed: 2.5,
        load_limited_radians: [0.4, 0.4, 0.25, 0.4, 0.4],
    };
    const STATION_LOAD_LIMITS: &str = "[0.4, 0.4, 0.25, 0.4, 0.4]";

    fn mapping() -> ActionMapping {
        ActionMapping::parse(
            STATION_LAW,
            "[0.1, 0, 0, 0, 0]",
            "[0.4, 0.4, 0.4, 0.4, 0.4]",
        )
        .unwrap()
    }

    #[test]
    fn a_target_leads_the_joint_by_the_tracking_allowance_at_its_measured_speed() {
        let mapping = mapping();
        // WHY: A constant action names one target, so it holds the arm still as it settles.
        for measured in [0.45, 0.5, 0.55] {
            assert!((mapping.joint_target(0, measured, 0.0, 1.0) - 0.5).abs() < 1e-12);
        }
        // INVARIANT: At rest or blocked, the static margin; moving, the lag times speed on top
        // of it, whichever way the joint turns; never more than at top speed.
        for (velocity, lead) in [(0.0, 0.1), (1.0, 0.21), (-1.0, 0.21), (9.0, 0.375)] {
            assert!((mapping.joint_target(1, 0.0, velocity, 5.0) - lead).abs() < 1e-12);
            assert!((mapping.joint_target(1, 0.0, velocity, -5.0) + lead).abs() < 1e-12);
        }
        // ROBOT-SAFETY: A joint whose servo would report its effort limit at a shorter lead leads no further.
        for (velocity, lead) in [(1.0, 0.21), (9.0, 0.25)] {
            assert!((mapping.joint_target(2, 0.0, velocity, 5.0) - lead).abs() < 1e-12);
        }
    }

    #[test]
    fn a_model_trained_under_another_lead_law_or_with_malformed_metadata_is_refused() {
        let trained = TargetLeadLaw::parse("0.1", "0.11", "2.5", STATION_LOAD_LIMITS).unwrap();
        trained.require(&STATION_LAW).unwrap();
        for station in [
            TargetLeadLaw {
                static_radians: 0.12,
                ..STATION_LAW
            },
            TargetLeadLaw {
                following_seconds: 0.05,
                ..STATION_LAW
            },
            TargetLeadLaw {
                max_joint_speed: 1.0,
                ..STATION_LAW
            },
            TargetLeadLaw {
                load_limited_radians: [0.4, 0.4, 0.3, 0.4, 0.4],
                ..STATION_LAW
            },
            TargetLeadLaw {
                load_limited_radians: [f64::INFINITY; 5],
                ..STATION_LAW
            },
        ] {
            assert!(trained.require(&station).is_err(), "accepted {station:?}");
        }
        for invalid in ["", "not-a-number", "NaN", "inf", "-0.12"] {
            assert!(
                TargetLeadLaw::parse(invalid, "0.11", "2.5", STATION_LOAD_LIMITS).is_err(),
                "accepted {invalid}"
            );
        }
        for invalid in [
            "[0.4, 0.4, 0.4, 0.4]",
            "[0.4, 0.4, 0.4, 0.4, 0]",
            "[0.4, 0.4, 0.4, 0.4, NaN]",
        ] {
            assert!(
                TargetLeadLaw::parse("0.1", "0.11", "2.5", invalid).is_err(),
                "accepted {invalid}"
            );
        }
        for (offset, scale) in [
            ("[0, 0, 0, 0]", "[1, 1, 1, 1, 1]"),
            ("[0, 0, 0, 0, 0]", "[1, 1, 1, 1, 0]"),
            ("[0, 0, 0, 0, NaN]", "[1, 1, 1, 1, 1]"),
        ] {
            assert!(
                ActionMapping::parse(STATION_LAW, offset, scale).is_err(),
                "accepted {offset} {scale}"
            );
        }
    }

    #[test]
    fn policy_refuses_finite_features_that_overflow_float32() {
        for (name, feature) in [("goal", f64::MAX), ("history", -f64::MAX)] {
            let error = policy_float32_features(name, &[0.25, feature]).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("Policy input {name}[1] is not finite in float32")
            );
        }
    }

    #[test]
    fn a_hardware_bound_model_refuses_an_arm_configured_with_another_urdf() {
        let binding = HardwareBinding {
            hardware: "so101-soft-gripper-camera".into(),
            station_urdf_sha256: sha256_hex(b"<robot name=\"soft\"/>"),
        };
        let arm_urdf = Path::new("robot.urdf");
        binding
            .require_urdf(arm_urdf, &sha256_hex(b"<robot name=\"soft\"/>"))
            .unwrap();
        assert!(
            binding
                .require_urdf(arm_urdf, &sha256_hex(b"<robot name=\"stock\"/>"))
                .is_err()
        );
    }
}

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A camera participant and recording-path name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
#[schemars(inline, transparent)]
pub struct CameraName(#[schemars(regex(pattern = r"^[a-z0-9_]{1,40}$"))] String);

impl<'de> Deserialize<'de> for CameraName {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::try_from(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl std::borrow::Borrow<str> for CameraName {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl TryFrom<String> for CameraName {
    type Error = InvalidCameraName;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        if name.is_empty()
            || name.len() > 40
            || !name.bytes().all(|character| {
                character.is_ascii_lowercase() || character.is_ascii_digit() || character == b'_'
            })
        {
            return Err(InvalidCameraName(name));
        }
        Ok(Self(name))
    }
}

impl std::str::FromStr for CameraName {
    type Err = InvalidCameraName;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::try_from(name.to_owned())
    }
}

impl TryFrom<&str> for CameraName {
    type Error = InvalidCameraName;

    fn try_from(name: &str) -> Result<Self, Self::Error> {
        name.parse()
    }
}

impl CameraName {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for CameraName {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Camera address used by the server. Simulator views carry a sim_ prefix and an opaque renderer name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
#[schemars(inline, transparent)]
pub struct SnapshotName(#[schemars(regex(pattern = SnapshotName::PATTERN))] String);

impl TryFrom<String> for SnapshotName {
    type Error = InvalidCameraName;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        if name
            .strip_prefix("sim_")
            .is_some_and(|view| !view.is_empty())
        {
            return Ok(Self(name));
        }
        CameraName::try_from(name).map(|name| Self(name.0))
    }
}

impl<'de> Deserialize<'de> for SnapshotName {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::try_from(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl SnapshotName {
    pub const PATTERN: &'static str = r"^(?:[a-z0-9_]{1,40}|sim_[\s\S]+)$";
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SnapshotName {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidCameraName(String);

impl std::fmt::Display for InvalidCameraName {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "invalid camera name {:?}; use 1–40 lowercase letters, digits or underscores",
            self.0
        )
    }
}

impl std::error::Error for InvalidCameraName {}

/// One captured JPEG with its source timestamp and retrieval interval.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ObservationFrame {
    pub jpeg_base64: String,
    /// Decimal nanoseconds, encoded as text to preserve precision across SDKs.
    pub captured_at_unix_ns: Option<String>,
    pub retrieved_between_unix_seconds: [f64; 2],
}

/// Why a best-effort job image was requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobImageBoundary {
    Start,
    Motion,
    Step,
    End,
}

impl std::fmt::Display for JobImageBoundary {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Start => "start",
            Self::Motion => "motion",
            Self::Step => "step",
            Self::End => "end",
        })
    }
}

/// One image requested during a job.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct JobCameraImage {
    pub camera: crate::SnapshotName,
    pub frame: ObservationFrame,
    pub elapsed_seconds: f64,
    pub boundary: JobImageBoundary,
}

/// Selected evidence for one execution. Image timing is measured at the server.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct JobCameraHistory {
    /// Remaining retention at the time the server prepared this response.
    pub expires_in_seconds: f64,
    pub images: Vec<JobCameraImage>,
    pub missed_samples: usize,
    pub truncated: bool,
}

#[cfg(test)]
mod camera_name_tests {
    use super::{CameraName, SnapshotName};

    #[test]
    fn simulator_views_round_trip_without_becoming_participant_names() {
        let renderer_view = "sim_Left wrist/close-up";
        let name: SnapshotName = serde_json::from_value(renderer_view.into()).unwrap();
        assert_eq!(name.as_str(), renderer_view);
        assert_eq!(serde_json::to_value(name).unwrap(), renderer_view);
        assert!(CameraName::try_from(renderer_view).is_err());
        assert!(serde_json::from_value::<SnapshotName>("../outside".into()).is_err());
    }

    #[test]
    fn camera_names_use_safe_ascii_and_have_bounded_length() {
        for name in ["a", "front_2", "a".repeat(40).as_str()] {
            assert_eq!(CameraName::try_from(name).unwrap().as_str(), name);
        }
        for name in ["", "UPPER", "../outside", "café", "a".repeat(41).as_str()] {
            assert!(CameraName::try_from(name).is_err());
        }
    }
}

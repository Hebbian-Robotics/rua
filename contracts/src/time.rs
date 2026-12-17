use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Unix nanoseconds, written as a decimal string because they outgrow
/// JavaScript's exact integers (as OTLP/JSON writes 64-bit integers).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct UnixNanos(pub u64);

impl Serialize for UnixNanos {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0.to_string())
    }
}

impl<'de> Deserialize<'de> for UnixNanos {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        if !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(serde::de::Error::custom(
                "expected decimal Unix nanoseconds",
            ));
        }
        text.parse().map(Self).map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for UnixNanos {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "UnixNanos".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({"type": "string", "pattern": "^[0-9]+$"})
    }
}

impl UnixNanos {
    #[must_use]
    pub fn as_unix_seconds(self) -> f64 {
        std::time::Duration::from_nanos(self.0).as_secs_f64()
    }

    /// An earlier time, no earlier than the Unix epoch.
    #[must_use]
    pub fn minus(self, duration: std::time::Duration) -> Self {
        Self(
            self.0
                .saturating_sub(u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)),
        )
    }

    /// The current time.
    #[must_use]
    pub fn now() -> Self {
        Self(crate::unix_nanoseconds())
    }
}

/// Nanoseconds since the Unix epoch now; a clock before the epoch reads 0 and
/// one past `u64` range saturates.
#[must_use]
pub fn unix_nanoseconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
        })
}

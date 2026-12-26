pub(crate) use hebbian_contracts::JointSpeed;

#[derive(Debug, Clone, Copy)]
pub(crate) struct MeasuredPositions<'a>(&'a [f64]);

impl<'a> MeasuredPositions<'a> {
    pub(crate) fn new(positions: &'a [f64], expected: usize) -> anyhow::Result<Self> {
        anyhow::ensure!(
            positions.len() == expected && positions.iter().all(|value| value.is_finite()),
            "Invalid feedback joints: expected {expected} finite positions"
        );
        Ok(Self(positions))
    }

    pub(crate) fn as_slice(self) -> &'a [f64] {
        self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SynchronizedMoveId(String);

impl From<String> for SynchronizedMoveId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SynchronizedMoveId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl SynchronizedMoveId {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

pub fn resolve_trajectory_limits(
    limits: hebbian_contracts::TrajectoryLimits,
    acceleration: Option<f64>,
    jerk: Option<f64>,
) -> anyhow::Result<hebbian_contracts::TrajectoryLimits> {
    let resolve = |requested: Option<f64>, ceiling: f64, name: &str| {
        let value = requested.unwrap_or(ceiling);
        anyhow::ensure!(
            hebbian_contracts::TrajectoryLimits::is_valid_limit(value) && value <= ceiling,
            "Requested {name} must be positive and at or below the control group profile ceiling of {ceiling}"
        );
        Ok(value)
    };
    Ok(hebbian_contracts::TrajectoryLimits {
        acceleration_limit: resolve(
            acceleration,
            limits.acceleration_limit,
            "joint acceleration",
        )?,
        jerk_limit: resolve(jerk, limits.jerk_limit, "joint jerk")?,
    })
}

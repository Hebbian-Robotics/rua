use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::BasePose;

/// Holonomic bases can combine translation and rotation in one step.
/// A straight-or-turn base can drive forward or backward, or rotate in place.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
pub enum PlanarMotion {
    #[default]
    Holonomic,
    StraightOrTurn,
}

/// A profile can replace raw joint goals with one calibrated command space.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CommandSpace {
    /// Odometry coordinates are x and y divided by the scale, followed by unwrapped yaw.
    #[schemars(title = "PlanarCommandSpace")]
    Planar {
        #[serde(default)]
        #[schemars(title = "PlanarMotion")]
        motion: PlanarMotion,
        meters_per_radian: f64,
        max_translation_meters: f64,
        max_yaw_radians: f64,
    },
    #[schemars(title = "ScalarCommandSpace")]
    Scalar { zero_radians: f64, one_radians: f64 },
    #[schemars(title = "BinaryCommandSpace")]
    Binary { off_radians: f64, on_radians: f64 },
}

impl CommandSpace {
    #[must_use]
    pub fn is_planar(self) -> bool {
        matches!(self, Self::Planar { .. })
    }

    #[must_use]
    pub fn coordinate_count(self) -> usize {
        if self.is_planar() { 3 } else { 1 }
    }

    #[must_use]
    pub fn planar_pose(self, coordinates: &[f64]) -> Option<BasePose> {
        let (
            Self::Planar {
                meters_per_radian, ..
            },
            &[x, y, yaw_radians],
        ) = (self, coordinates)
        else {
            return None;
        };
        let pose = BasePose {
            position_meters: [x * meters_per_radian, y * meters_per_radian, 0.0],
            yaw_radians,
        };
        pose.is_finite().then_some(pose)
    }

    /// Preserve overshoot in feedback even though targets are bounded to [0, 1].
    #[must_use]
    pub fn scalar_position(self, coordinates: &[f64]) -> Option<f64> {
        let (
            Self::Scalar {
                zero_radians,
                one_radians,
            },
            &[position],
        ) = (self, coordinates)
        else {
            return None;
        };
        let scalar = (position - zero_radians) / (one_radians - zero_radians);
        scalar.is_finite().then_some(scalar)
    }

    /// Report a state only when feedback identifies one endpoint unambiguously.
    #[must_use]
    pub fn binary_state(self, coordinates: &[f64], tolerance_radians: f64) -> Option<bool> {
        let (
            Self::Binary {
                off_radians,
                on_radians,
            },
            &[position],
        ) = (self, coordinates)
        else {
            return None;
        };
        let off = (position - off_radians).abs() <= tolerance_radians;
        let on = (position - on_radians).abs() <= tolerance_radians;
        (on != off).then_some(on)
    }
}

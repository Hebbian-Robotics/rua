use hebbian_contracts::{
    CornerPlan, JawAngle, JointSpeed, PathLimited, PoseLimited, PoseOrientation,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PreparedControlGroupAction {
    control_group: String,
    #[serde(flatten)]
    action: PreparedAction,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum PreparedAction {
    Move {
        movement: PreparedMovement,
    },
    Gripper {
        gripper: PreparedGripper,
    },
    MoveAndGripper {
        movement: PreparedMovement,
        gripper: PreparedGripper,
    },
}

impl PreparedControlGroupAction {
    #[must_use]
    pub fn movement(control_group: String, movement: PreparedMovement) -> Self {
        Self {
            control_group,
            action: PreparedAction::Move { movement },
        }
    }

    #[cfg(any(test, feature = "host"))]
    #[must_use]
    pub fn gripper(control_group: String, gripper: PreparedGripper) -> Self {
        Self {
            control_group,
            action: PreparedAction::Gripper { gripper },
        }
    }

    #[cfg(feature = "host")]
    #[must_use]
    pub fn move_and_gripper(
        control_group: String,
        movement: PreparedMovement,
        gripper: PreparedGripper,
    ) -> Self {
        Self {
            control_group,
            action: PreparedAction::MoveAndGripper { movement, gripper },
        }
    }

    #[must_use]
    pub fn control_group(&self) -> &str {
        &self.control_group
    }

    #[must_use]
    pub fn record_count(&self) -> usize {
        match self.action {
            PreparedAction::Move { .. } | PreparedAction::Gripper { .. } => 1,
            PreparedAction::MoveAndGripper { .. } => 2,
        }
    }

    #[must_use]
    pub fn into_parts(self) -> (String, Option<PreparedMovement>, Option<PreparedGripper>) {
        let (movement, gripper) = match self.action {
            PreparedAction::Move { movement } => (Some(movement), None),
            PreparedAction::Gripper { gripper } => (None, Some(gripper)),
            PreparedAction::MoveAndGripper { movement, gripper } => (Some(movement), Some(gripper)),
        };
        (self.control_group, movement, gripper)
    }

    #[must_use]
    pub fn from_group_move(label: &str, part: hebbian_contracts::ControlGroupMove) -> Self {
        Self::movement(
            part.control_group,
            PreparedMovement::Trajectory {
                label: label.to_owned(),
                plan: part.plan,
                joint_speed: part.joint_speed,
                path_limited: part.path_limited,
                pose_limited: part.pose_limited,
            },
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum PreparedMovement {
    Trajectory {
        label: String,
        plan: CornerPlan,
        joint_speed: JointSpeed,
        path_limited: Option<PathLimited>,
        pose_limited: Option<PoseLimited>,
    },
    PolicyPose {
        label: String,
        position: [f64; 3],
        orientation: PoseOrientation,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PreparedGripper {
    pub angle: JawAngle,
    pub joint_speed: Option<JointSpeed>,
}

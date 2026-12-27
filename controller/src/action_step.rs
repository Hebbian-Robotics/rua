use hebbian_contracts::{
    CornerPlan, JawAngle, JointSpeed, PathLimited, PoseLimited, PoseOrientation,
};
use serde::{Deserialize, Serialize, Serializer};

// INVARIANT: Each resource has one slot. Constructors and the controller frame
// decoder require at least one target, without allocating a list per group.
#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "ActionFrame<String, PreparedMovement, PreparedGripper>")]
pub struct PreparedControlGroupAction {
    control_group: String,
    movement: Option<PreparedMovement>,
    gripper: Option<PreparedGripper>,
}

// WHY: Remote controllers and saved prepared steps use a single kind tag.
// Derive it only at the wire boundary and reject frames that disagree with it.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ActionFrame<Text, Movement, Gripper> {
    control_group: Text,
    kind: Text,
    #[serde(skip_serializing_if = "Option::is_none")]
    movement: Option<Movement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    gripper: Option<Gripper>,
}

impl Serialize for PreparedControlGroupAction {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ActionFrame {
            control_group: self.control_group.as_str(),
            kind: self.frame_kind().map_err(serde::ser::Error::custom)?,
            movement: self.movement.as_ref(),
            gripper: self.gripper.as_ref(),
        }
        .serialize(serializer)
    }
}

impl TryFrom<ActionFrame<String, PreparedMovement, PreparedGripper>>
    for PreparedControlGroupAction
{
    type Error = &'static str;

    fn try_from(
        frame: ActionFrame<String, PreparedMovement, PreparedGripper>,
    ) -> Result<Self, Self::Error> {
        let action = Self {
            control_group: frame.control_group,
            movement: frame.movement,
            gripper: frame.gripper,
        };
        if action.frame_kind()? != frame.kind {
            return Err("Action kind does not match the supplied resource targets");
        }
        Ok(action)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ExpectedCommand {
    Move,
    PolicyReach,
    Gripper,
}

impl PreparedControlGroupAction {
    fn frame_kind(&self) -> Result<&'static str, &'static str> {
        match (&self.movement, &self.gripper) {
            (Some(_), None) => Ok("move"),
            (None, Some(_)) => Ok("gripper"),
            (Some(_), Some(_)) => Ok("move_and_gripper"),
            (None, None) => Err("A control group needs at least one resource target"),
        }
    }

    #[must_use]
    pub fn movement(
        control_group: String,
        movement: PreparedMovement,
        gripper: Option<PreparedGripper>,
    ) -> Self {
        Self {
            control_group,
            movement: Some(movement),
            gripper,
        }
    }

    #[must_use]
    pub fn gripper(control_group: String, gripper: PreparedGripper) -> Self {
        Self {
            control_group,
            movement: None,
            gripper: Some(gripper),
        }
    }

    #[must_use]
    pub fn control_group(&self) -> &str {
        &self.control_group
    }

    pub(crate) fn expected_commands(&self) -> impl Iterator<Item = ExpectedCommand> {
        let motion = self.movement.as_ref().map(|movement| match movement {
            PreparedMovement::Trajectory { .. } | PreparedMovement::Hold { .. } => {
                ExpectedCommand::Move
            }
            PreparedMovement::PolicyPose { .. } => ExpectedCommand::PolicyReach,
        });
        motion
            .into_iter()
            .chain(self.gripper.as_ref().map(|_| ExpectedCommand::Gripper))
    }

    #[must_use]
    pub fn into_parts(self) -> (String, Option<PreparedMovement>, Option<PreparedGripper>) {
        (self.control_group, self.movement, self.gripper)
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
            None,
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum PreparedMovement {
    Hold {
        joint_speed: JointSpeed,
    },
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

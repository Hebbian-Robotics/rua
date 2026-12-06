use hebbian_contracts::{
    Job, MoveArmsCommand, ObservationSource, PosePreviewCandidateResult, PreviewPose, RobotState,
};

pub(crate) enum ToolOperation {
    DescribeRobot,
    Job {
        job: Job,
        purpose: String,
    },
    PosePreviews {
        poses: Vec<PreviewPose>,
    },
    MoveArms {
        command: MoveArmsCommand,
    },
    SetGripper {
        arm: String,
        opening: hebbian_contracts::GripperOpening,
        max_joint_speed: Option<hebbian_contracts::JointSpeed>,
    },
    Stop {
        arm: String,
    },
    Rehome {
        arm: String,
    },
    Observe {
        source: ObservationSource,
        wait_seconds: f64,
    },
}

pub(crate) enum ToolOperationAnswer {
    Refused {
        reason: hebbian_contracts::RejectionReason,
        detail: String,
    },
    PosePreviews {
        results: Vec<PosePreviewCandidateResult>,
    },
    Job {
        execution: crate::JobRunHandle,
    },
    Observation {
        state: Box<RobotState>,
    },
}

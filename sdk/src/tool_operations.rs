use hebbian_contracts::{
    Job, ObservationSource, PosePreviewCandidateResult, PreviewPose, RobotState,
};

pub(crate) enum ToolOperation {
    Job {
        job: Job,
        purpose: String,
    },
    PosePreviews {
        poses: Vec<PreviewPose>,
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

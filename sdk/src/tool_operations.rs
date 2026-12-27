use hebbian_contracts::{
    Job, ObservationSource, PosePreviewCandidateResult, PreviewPose, RobotState,
};

pub(crate) enum ToolOperation {
    Job {
        job: Job,
        purpose: String,
    },
    PosePreviews {
        control_group: String,
        poses: Vec<PreviewPose>,
    },
    Stop {
        control_group: String,
    },
    Rehome {
        control_group: String,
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

use axum::http::StatusCode;

use crate::runtime::{CommandError, JobError, RequestError};

pub(super) type HttpFailure = (StatusCode, String);

fn request_status(error: RequestError) -> StatusCode {
    match error {
        RequestError::InvalidOperationId => StatusCode::BAD_REQUEST,
        RequestError::InstanceChanged => StatusCode::CONFLICT,
    }
}

impl From<CommandError> for HttpFailure {
    fn from(error: CommandError) -> Self {
        let status = match &error {
            CommandError::Request(request) => request_status(*request),
            CommandError::ControlGroupsUnavailable
            | CommandError::AssignmentUnavailable(_)
            | CommandError::StateUnavailable
            | CommandError::AdmissionUnavailable
            | CommandError::Full
            | CommandError::LedgerUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            CommandError::Conflict
            | CommandError::Refused(_)
            | CommandError::SessionRequired(_) => StatusCode::CONFLICT,
            CommandError::Expired => StatusCode::GONE,
            CommandError::NotRetained(_) => StatusCode::NOT_FOUND,
            CommandError::OutcomeLost | CommandError::CommandOutcome(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        (status, error.to_string())
    }
}

impl From<JobError> for HttpFailure {
    fn from(error: JobError) -> Self {
        let status = match &error {
            JobError::Request(request) => request_status(*request),
            JobError::Unavailable(_) | JobError::HistoryUnavailable => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            JobError::Cancelled
            | JobError::ConflictingRequest
            | JobError::PreviouslyRejected(_)
            | JobError::PreviouslySubmitted
            | JobError::IncompatibleCompilation
            | JobError::SessionRequired(_)
            | JobError::ExecutionRefused(_) => StatusCode::CONFLICT,
            JobError::MissingPurpose | JobError::InvalidDemonstrationLabel => {
                StatusCode::BAD_REQUEST
            }
            JobError::MissingCompilation | JobError::NotRetained => StatusCode::NOT_FOUND,
            JobError::Expired => StatusCode::GONE,
            JobError::CompilationRejected(_) => StatusCode::UNPROCESSABLE_ENTITY,
            JobError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (status, error.to_string())
    }
}

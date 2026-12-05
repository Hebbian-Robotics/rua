use std::process::ExitCode;

use hebbian_rua::contracts::{LeaseStatus, RejectionReason};
use hebbian_rua::{ConciseOptions, Error, concise_response_with};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Debug)]
pub enum Failure {
    Sdk {
        error: Error,
        holder: Option<Box<LeaseStatus>>,
    },
    JobRunStopped {
        detail: String,
        record: Value,
    },
    Usage(String),
    Rejected {
        kind: String,
        detail: String,
        record: Value,
    },
    Io(String),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::Sdk {
            error,
            holder: None,
        }
    }
}

pub fn json_value(value: &impl Serialize) -> Result<Value, Failure> {
    serde_json::to_value(value).map_err(|error| Failure::Io(error.to_string()))
}

pub fn print_compactable(value: Value, raw: bool) -> String {
    if raw {
        return value.to_string();
    }

    // WHY: Job IDs let CLI callers inspect or continue a run. Keep them at
    // the top level while compacting the nested robot records.
    let run_identity = value
        .get("job_run_id")
        .map(|id| ("job_run_id", id.clone()))
        .or_else(|| {
            value.get("requested_steps")?;
            value.get("steps")?;
            value.get("id").map(|id| ("id", id.clone()))
        });
    let mut output = concise_response_with(
        value,
        ConciseOptions {
            keep_server_context: true,
        },
    );
    if let Some((key, identity)) = run_identity
        && let Some(fields) = output.as_object_mut()
    {
        fields.insert(key.to_owned(), identity);
    }
    output.to_string()
}

impl Failure {
    pub fn exit_code(&self) -> ExitCode {
        ExitCode::from(match self {
            Self::Usage(_) => 2,
            Self::Io(_) | Self::JobRunStopped { .. } | Self::Rejected { .. } => 1,
            Self::Sdk { error, .. } => match error {
                Error::Connection(_) | Error::Timeout(_) => 3,
                Error::LeaseHeldElsewhere(_) => 4,
                Error::Refused { reason, .. } if *reason == RejectionReason::LeaseHeldElsewhere => {
                    4
                }
                Error::Refused { .. }
                | Error::Incomplete { .. }
                | Error::FrameTooLarge(_)
                | Error::CameraUnavailable { .. }
                | Error::Http { .. } => 1,
            },
        })
    }

    pub fn to_json(&self) -> Value {
        let mut error = serde_json::Map::new();
        let mut put = |key: &str, value: Value| {
            error.insert(key.to_owned(), value);
        };
        match self {
            Self::Rejected {
                kind,
                detail,
                record,
            } => {
                put("kind", json!(kind));
                put("detail", json!(detail));
                put("record", record.clone());
            }
            Self::Usage(detail) => {
                put("kind", json!("usage"));
                put("detail", json!(detail));
            }
            Self::JobRunStopped { detail, record } => {
                put("kind", json!("incomplete"));
                put("detail", json!(detail));
                if let Some(id) = record.get("id") {
                    put("job_run_id", id.clone());
                }
                put("record", record.clone());
            }
            Self::Io(detail) => {
                put("kind", json!("io"));
                put("detail", json!(detail));
            }
            Self::Sdk { error, holder } => {
                put("detail", json!(error.to_string()));
                match error {
                    Error::Connection(_) => put("kind", json!("connection")),
                    Error::Timeout(_) => put("kind", json!("timeout")),
                    Error::LeaseHeldElsewhere(status) => {
                        put("kind", json!("lease_held_elsewhere"));
                        put("holder", json!(status));
                    }
                    Error::Refused { reason, detail } => {
                        let elsewhere = *reason == RejectionReason::LeaseHeldElsewhere;
                        put(
                            "kind",
                            json!(if elsewhere {
                                "lease_held_elsewhere"
                            } else {
                                "refused"
                            }),
                        );
                        put("reason", json!(reason));
                        put("detail", json!(detail));
                        if elsewhere {
                            put("holder", json!(holder));
                        }
                    }
                    Error::Incomplete {
                        outcome, record, ..
                    } => {
                        put("kind", json!("incomplete"));
                        put("outcome", json!(outcome));
                        put("record", json!(record));
                    }
                    Error::FrameTooLarge(_) => put("kind", json!("frame_too_large")),
                    Error::CameraUnavailable {
                        name,
                        listed,
                        last_error,
                    } => {
                        put("kind", json!("camera_unavailable"));
                        put("camera", json!(name));
                        put("listed", json!(listed));
                        put("last_error", json!(last_error));
                    }
                    Error::Http { status, body } => {
                        put("kind", json!("http"));
                        put("status", json!(status));
                        put("detail", json!(body));
                    }
                }
            }
        }
        json!({ "error": error })
    }
}

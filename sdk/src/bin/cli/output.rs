use std::process::ExitCode;

use hebbian_rua::{ConciseOptions, Error, concise_response_with, http_detail};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Debug)]
pub enum Failure {
    Sdk(Error),
    JobWait {
        job_run_id: String,
        error: Error,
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
    /// The background process that `rua connect` started reported this error.
    Background {
        exit_code: u8,
        error: Value,
    },
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::Sdk(error)
    }
}

pub fn json_value(value: &impl Serialize) -> Result<Value, Failure> {
    serde_json::to_value(value).map_err(|error| Failure::Io(error.to_string()))
}

pub fn format_camera_invite(mut invite: Value, raw: bool) -> String {
    let Some(url) = invite["url"].as_str() else {
        return invite.to_string();
    };
    if !raw {
        return url.to_owned();
    }
    // The browser invite carries both manual credentials in its URL fragment.
    if let Some((_, fragment)) = url.split_once('#') {
        let credentials = form_urlencoded::parse(fragment.as_bytes())
            .into_owned()
            .collect::<Vec<_>>();
        for (key, value) in credentials {
            match key.as_str() {
                "url" => invite["server_url"] = Value::String(value),
                "token" => invite["token"] = Value::String(value),
                _ => {}
            }
        }
    }
    invite.to_string()
}

pub fn print_compactable(value: Value, raw: bool) -> String {
    if raw {
        return value.to_string();
    }

    let run_identity = JobRunIdentity::extract(&value);
    let mut output = concise_response_with(
        value,
        ConciseOptions {
            keep_server_context: true,
        },
    );
    run_identity.restore_in_compact_output(&mut output);
    output.to_string()
}

struct JobRunIdentity {
    top_level: Option<(&'static str, Value)>,
    nested_error: Option<Value>,
}

impl JobRunIdentity {
    fn extract(original: &Value) -> Self {
        let top_level = original
            .get("job_run_id")
            .map(|id| ("job_run_id", id.clone()))
            .or_else(|| {
                original.get("requested_steps")?;
                original.get("steps")?;
                original.get("id").map(|id| ("id", id.clone()))
            });
        Self {
            top_level,
            nested_error: original.pointer("/error/job_run_id").cloned(),
        }
    }

    fn restore_in_compact_output(self, output: &mut Value) {
        if let Some((key, identity)) = self.top_level
            && let Some(fields) = output.as_object_mut()
        {
            fields.insert(key.to_owned(), identity);
        }
        if let Some(identity) = self.nested_error
            && let Some(error) = output.get_mut("error").and_then(Value::as_object_mut)
        {
            error.insert("job_run_id".to_owned(), identity);
        }
    }
}

impl Failure {
    pub fn exit_code(&self) -> ExitCode {
        ExitCode::from(match self {
            Self::Background { exit_code, .. } => *exit_code,
            Self::Usage(_) => 2,
            Self::Io(_) | Self::JobRunStopped { .. } | Self::Rejected { .. } => 1,
            Self::Sdk(error) | Self::JobWait { error, .. } => match error {
                Error::Connection(_) | Error::Timeout(_) => 3,
                Error::RobotSelection(_) => 2,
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
            Self::Background { error, .. } => return error.clone(),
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
            Self::Sdk(error) | Self::JobWait { error, .. } => {
                if let Self::JobWait { job_run_id, .. } = self {
                    put("job_run_id", json!(job_run_id));
                }
                put("detail", json!(error.to_string()));
                match error {
                    Error::Connection(_) => put("kind", json!("connection")),
                    Error::Timeout(_) => put("kind", json!("timeout")),
                    Error::Refused { reason, detail } => {
                        put("kind", json!("refused"));
                        put("reason", json!(reason));
                        put("detail", json!(detail));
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
                        put("detail", json!(http_detail(body)));
                    }
                    Error::RobotSelection(_) => put("kind", json!("robot_selection")),
                }
            }
        }
        json!({ "error": error })
    }
}

#[test]
fn camera_invite_preserves_link_and_exposes_decoded_manual_credentials_only_in_raw_json() {
    let url = "https://camera.example/#url=wss%3A%2F%2Froom.example&token=a%2Bb%3D";
    let invite = json!({"url": url, "camera_name": "phone_table", "qr_code_image": "image"});
    assert_eq!(format_camera_invite(invite.clone(), false), url);
    let raw: Value = serde_json::from_str(&format_camera_invite(invite, true)).unwrap();
    assert_eq!(
        raw,
        json!({
            "url": url, "camera_name": "phone_table", "qr_code_image": "image",
            "server_url": "wss://room.example", "token": "a+b="
        })
    );
}

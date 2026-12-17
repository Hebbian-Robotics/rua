use hebbian_contracts::{CameraListing, CommandOutcome, CommandRecord, RejectionReason};

pub type Result<T> = std::result::Result<T, Error>;

/// The failures a caller branches on.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The server could not be reached, the connection was lost before an
    /// answer arrived, or the server sent something unreadable. A command that
    /// failed this way may or may not have been accepted. Keep its operation ID to recover the outcome.
    #[error("server connection: {0}")]
    Connection(String),
    /// The server refused a command, preview or message; nothing moved.
    #[error("refused ({reason:?}): {detail}")]
    Refused {
        reason: RejectionReason,
        detail: String,
    },
    /// An accepted command ended without completing: stopped, tripped, timed out...
    #[error("command {} ended {outcome:?}{}", .record.command_id, detail_suffix(.detail.as_deref()))]
    Incomplete {
        outcome: CommandOutcome,
        detail: Option<String>,
        record: Box<CommandRecord>,
    },
    /// The server did not answer in time.
    #[error("timed out waiting for {0}")]
    Timeout(&'static str),
    /// The media service has no fresh frame for this camera. `listed` is what it reports, so a
    /// camera missing from it was never published or the name is wrong, while one listed as
    /// unavailable stopped streaming. `last_error` is the latest failure the server saw in
    /// the media programs' output for it, when the server could be asked.
    #[error("camera '{name}' is not streaming ({}){}", describe_cameras(.listed), describe_last_error(.last_error.as_deref()))]
    CameraUnavailable {
        name: String,
        listed: Vec<CameraListing>,
        last_error: Option<String>,
    },
    /// The camera frame exceeds the requested in-memory limit.
    #[error("camera response exceeds maximum of {0} bytes")]
    FrameTooLarge(usize),
    /// An HTTP route answered with an error status.
    #[error("HTTP {status}: {}", http_detail(.body))]
    Http { status: u16, body: String },
    /// No single robot matches the requested robot ID or alias.
    #[error("{0}")]
    RobotSelection(String),
}

impl From<hebbian_contracts::InvalidCameraName> for Error {
    fn from(error: hebbian_contracts::InvalidCameraName) -> Self {
        Self::Refused {
            reason: RejectionReason::InvalidTarget,
            detail: error.to_string(),
        }
    }
}
/// The server's explanation in an error response, or the whole body without one.
#[must_use]
pub fn http_detail(body: &str) -> String {
    #[derive(serde::Deserialize)]
    struct ErrorBody {
        detail: String,
    }
    serde_json::from_str::<ErrorBody>(body).map_or_else(|_| body.to_owned(), |error| error.detail)
}

fn describe_cameras(listed: &[CameraListing]) -> String {
    if listed.is_empty() {
        return "the media service lists no cameras; check that the media service is running and \
                the server's --camera device ids are current"
            .to_owned();
    }
    let names: Vec<String> = listed
        .iter()
        .map(|camera| {
            format!(
                "{} ({})",
                camera.name,
                if camera.available {
                    "streaming"
                } else {
                    "unavailable"
                }
            )
        })
        .collect();
    format!("the media service lists: {}", names.join(", "))
}

fn describe_last_error(last_error: Option<&str>) -> String {
    last_error.map_or_default(|detail| format!("; last error: {detail}"))
}

fn detail_suffix(detail: Option<&str>) -> String {
    detail.map_or_default(|detail| format!(": {detail}"))
}

impl From<reqwest::Error> for Error {
    fn from(error: reqwest::Error) -> Self {
        Self::Connection(error.to_string())
    }
}

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Marker shared by the server and recorder for a controller interruption.
pub const CONTROLLER_INTERRUPTION_MARKER: &str = ".controller-interrupted";

/// Sent on the recorder's stdout after the initial server snapshot has been flushed.
pub const RECORDER_READY: &[u8] = b"ready\n";

/// Recorder exit code for a finalized archive with a gap in control group telemetry.
pub const RECORDER_CONTROLLER_INTERRUPTED_EXIT_CODE: u8 = 20;

/// Recorder exit code for an archive finalized early because the disk was nearly full.
pub const RECORDER_LOW_DISK_SPACE_EXIT_CODE: u8 = 21;

/// Recorder exit code when free disk space was below the minimum before a usable
/// recording existed, so no recording was started.
pub const RECORDER_LOW_DISK_SPACE_AT_STARTUP_EXIT_CODE: u8 = 22;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RecordingWarning {
    ControllerInterrupted,
    LowDiskSpace,
}

/// Where the server's recorder is. Recording starts and stops only on request,
/// independent of control group power and job execution.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RecordingStatus {
    Idle,
    Starting {
        name: String,
    },
    Recording {
        name: String,
    },
    Stopping {
        name: String,
    },
    Finished {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        warning: Option<RecordingWarning>,
    },
    Failed {
        name: String,
        detail: String,
    },
}

/// One recording directory. Its data, video included, is `recording.mcap`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Recording {
    pub name: String,
    pub mcap_path: Option<String>,
    pub size_bytes: u64,
}
#[derive(Debug, Serialize, JsonSchema)]
pub struct Recordings {
    pub active: Option<String>,
    pub recordings: Vec<Recording>,
}

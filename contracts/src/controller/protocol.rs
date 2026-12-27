//! Control group feedback frames and motion inputs shared by the server and controller.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    CommandRecord, ControlGroupMode, ControlGroupRecoveryIssue, CornerPlan, JointSpeed,
    PathLimited, PoseLimited, UnixNanos,
};

/// One control group's part of a grouped move: a single straight run from where the control group
/// holds to its target.
#[derive(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ControlGroupMove {
    pub control_group: String,
    pub plan: CornerPlan,
    /// The speed the plan was made at, after clamping; recorded.
    pub joint_speed: JointSpeed,
    pub path_limited: Option<PathLimited>,
    pub pose_limited: Option<PoseLimited>,
}

/// Controller evidence beyond this age cannot establish readiness.
pub const MAX_LIVE_FEEDBACK_AGE: std::time::Duration = std::time::Duration::from_secs(1);

/// One acquisition identified by a source shared across control groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "uuid::Uuid")]
#[schemars(inline)]
pub struct SourceFrameId(uuid::Uuid);

impl TryFrom<uuid::Uuid> for SourceFrameId {
    type Error = &'static str;

    fn try_from(value: uuid::Uuid) -> Result<Self, Self::Error> {
        if value.get_version_num() == 4 && value.get_variant() == uuid::Variant::RFC4122 {
            Ok(Self(value))
        } else {
            Err("Expected a UUID v4 source frame ID")
        }
    }
}

/// Whether each sensor detected contact during this measurement.
pub type ContactStates = std::collections::BTreeMap<crate::Identifier, bool>;

/// One control cycle's state; a sample, so a slow client may miss some.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Sample {
    pub cycle: u64,
    /// UUID v4 of a shared observation frame, only when explicitly supplied by the source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_frame_id: Option<SourceFrameId>,
    pub mode: ControlGroupMode,
    /// The command being carried out, when one is.
    pub active_command: Option<String>,
    /// The segment of the active motion being followed.
    pub segment: Option<String>,
    /// Where the control group holds between commands, which a plan must start from; only
    /// while the motors are enabled.
    pub hold_pose: Option<Vec<f64>>,
    /// Where the control group rested unpowered when it was enabled; shutdown returns there.
    pub rest_pose: Option<Vec<f64>>,
    /// Measured jaw angle saved for rehome planning inside the server.
    #[serde(skip)]
    pub rest_gripper_angle: Option<f64>,
    pub positions: Vec<f64>,
    /// Joint setpoint successfully sent this cycle, if any.
    pub commanded_positions: Option<Vec<f64>>,
    pub velocities: Vec<f64>,
    /// Measured joint efforts in the same order as `positions`.
    pub efforts: Vec<f64>,
    /// Named contact sensors in this measurement. An absent sensor has no reading.
    #[serde(default, skip_serializing_if = "crate::ContactStates::is_empty")]
    pub contacts: crate::ContactStates,
    /// Unit of `efforts`, absent when the source does not declare one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_unit: Option<crate::EffortUnit>,
    /// The last reading of each driven motor, the gripper's last; empty in
    /// simulation. Sent while tripped too, so a holding control group that heats shows.
    pub temperatures_celsius: Vec<f64>,
    /// The supply voltage each driven motor last reported, as the temperatures.
    pub voltages_volts: Vec<f64>,
    pub gripper_angle: Option<f64>,
    /// A fault the hardware reports this cycle, tripped or not.
    pub fault: Option<String>,
    /// The protective check currently preventing new motion, if any.
    #[serde(default)]
    pub active_trip: Option<String>,
    pub recovery_issue: Option<ControlGroupRecoveryIssue>,
    /// Positive evidence from the motor loop that the bus was lost with torque
    /// disabled. A powered hold under inspection also reports disconnected.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disconnected_while_disabled: bool,
    pub cycle_seconds: f64,
}

impl Sample {
    /// Whether this report includes a measurement from the reporting cycle.
    /// Disconnected reports carry the last known readings for diagnosis.
    #[must_use]
    pub fn reports_measurement(&self) -> bool {
        self.mode != ControlGroupMode::Disconnected
    }

    /// An idle motor loop reporting an unavailable servo bus.
    // WHY: A disconnected control group repeats its last reading. A fault in it, such as the low
    // voltage of a power switch, says nothing about the control group now.
    #[must_use]
    pub fn idle_disconnected(&self) -> bool {
        self.mode == ControlGroupMode::Disconnected
            && self.disconnected_while_disabled
            && self.active_command.is_none()
            && self.recovery_issue.is_none()
            && self.active_trip.is_none()
    }

    /// An empty sample, for the loop to fill.
    #[must_use]
    pub fn blank() -> Self {
        Self {
            cycle: 0,
            source_frame_id: None,
            mode: ControlGroupMode::Disabled,
            active_command: None,
            segment: None,
            hold_pose: None,
            rest_pose: None,
            rest_gripper_angle: None,
            positions: Vec::new(),
            commanded_positions: None,
            velocities: Vec::new(),
            efforts: Vec::new(),
            contacts: ContactStates::new(),
            effort_unit: None,
            temperatures_celsius: Vec::new(),
            voltages_volts: Vec::new(),
            gripper_angle: None,
            fault: None,
            active_trip: None,
            recovery_issue: None,
            disconnected_while_disabled: false,
            cycle_seconds: 0.0,
        }
    }
}

/// One line from the controller: a sequenced log event or an unsequenced feedback frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Frame {
    /// Present on log events only; numbers rise by one with no gaps.
    pub seq: Option<u64>,
    /// When the controller's writer made the frame; a replayed log event keeps
    /// the time it was first emitted.
    pub emitted_unix_nano: UnixNanos,
    pub event: Event,
}

impl Frame {
    /// A frame emitted now.
    #[must_use]
    pub fn emitted_now(seq: Option<u64>, event: Event) -> Self {
        Self {
            seq,
            emitted_unix_nano: UnixNanos::now(),
            event,
        }
    }
}

/// Controller to client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    #[schemars(title = "State")]
    State(Sample),
    /// The answer to `snapshot`, and to `subscribe` when events were lost.
    #[schemars(title = "SnapshotTaken")]
    Snapshot {
        /// The newest sequence number issued; subscribing after it misses nothing.
        seq: u64,
        sample: Option<Sample>,
        mode: ControlGroupMode,
        fault: Option<String>,
        /// The commands the control group still remembers, oldest first, as they stand.
        records: Vec<CommandRecord>,
        /// The retained log, oldest first.
        log: Vec<Frame>,
    },
    /// A resume point the retained log no longer reaches, or that is ahead of
    /// it: events between `after` and `oldest_retained` are lost. A snapshot
    /// follows.
    #[schemars(title = "Resync")]
    Resync {
        after: u64,
        oldest_retained: u64,
        newest: u64,
    },
    /// A command's record changed: accepted, started, a checkpoint, ended.
    #[schemars(title = "Record")]
    Record(CommandRecord),
    /// The control group changed mode.
    #[schemars(title = "Mode")]
    Mode {
        mode: ControlGroupMode,
        /// Why, after a fault.
        fault: Option<String>,
    },
    /// A request that was not acted on, when it carried no request id to reply to.
    #[schemars(title = "Rejected")]
    Rejected { reason: String },
    /// A safety check stopped the control group, which holds where it is. Reported once
    /// each time a check starts failing.
    #[schemars(title = "Tripped")]
    Tripped { reason: String },
    /// The server lost its motor-controller process; the control group's torque is unknown.
    ControllerUnavailable { reason: String },
    /// A fresh controller passed startup checks and the control group is disabled.
    ControllerAvailable,
}

impl Event {
    /// Whether this goes in the sequenced log. Samples and per-client replies do
    /// not: a sample is superseded by the next, a reply answers one client.
    #[must_use]
    pub fn is_logged(&self) -> bool {
        match self {
            Self::State(_) | Self::Snapshot { .. } => false,
            Self::Resync { .. }
            | Self::Record(_)
            | Self::Mode { .. }
            | Self::Rejected { .. }
            | Self::Tripped { .. }
            | Self::ControllerUnavailable { .. }
            | Self::ControllerAvailable => true,
        }
    }
}

/// An event eligible for the controller's sequenced log.
pub struct LoggedEvent(Event);

impl LoggedEvent {
    #[must_use]
    pub fn from_event(event: Event) -> Option<Self> {
        event.is_logged().then_some(Self(event))
    }

    #[must_use]
    pub fn record(record: CommandRecord) -> Self {
        Self(Event::Record(record))
    }

    #[must_use]
    pub fn mode(mode: ControlGroupMode, fault: Option<String>) -> Self {
        Self(Event::Mode { mode, fault })
    }

    #[must_use]
    pub fn tripped(reason: String) -> Self {
        Self(Event::Tripped { reason })
    }

    #[must_use]
    pub fn controller_available() -> Self {
        Self(Event::ControllerAvailable)
    }
}

impl From<LoggedEvent> for Event {
    fn from(event: LoggedEvent) -> Self {
        event.0
    }
}

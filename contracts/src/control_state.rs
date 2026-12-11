//! Operator attribution and motion interlocks.
//! See `docs/control-model.md`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The role attributed to a job in execution history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OperatorRole {
    /// A model loop, started from the terminal or the agent server.
    Agent,
    /// A person driving the arms from the viewer's manual controls.
    Manual,
}

/// A condition on an arm that refuses motion until it clears.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Interlock {
    /// The bus stopped answering. Clears when the arm reconnects and holds.
    #[schemars(title = "ArmDisconnectedInterlock")]
    ArmDisconnected,
    /// The arm reconnected unpowered or failed its checks. Clears when an
    /// operator sends `approve_recovery` after supporting the arm.
    #[schemars(title = "RecoveryApprovalRequiredInterlock")]
    RecoveryApprovalRequired { motors: Vec<String> },
    /// The server cannot safely record new control request IDs.
    #[schemars(title = "ControlLedgerUnavailableInterlock")]
    ControlLedgerUnavailable,
}

impl std::fmt::Display for Interlock {
    /// What inhibits motion and what clears it, for a refusal's `detail`.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ControlLedgerUnavailable => formatter.write_str(
                "Control request history is unavailable. Motion is blocked until it can record a new request",
            ),
            Self::ArmDisconnected => formatter
                .write_str("The arm is disconnected. Motion resumes when it reconnects and holds"),
            Self::RecoveryApprovalRequired { motors } => write!(
                formatter,
                "The arm needs recovery approval ({}). Support the arm, then approve recovery",
                motors.join(", ")
            ),
        }
    }
}

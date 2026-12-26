//! Motion interlocks.
//! See `docs/control-model.md`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A condition on a control group that refuses motion until it clears.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Interlock {
    /// The bus stopped answering. Clears when the control group reconnects and holds.
    #[schemars(title = "ControlGroupDisconnectedInterlock")]
    ControlGroupDisconnected,
    /// The control group reconnected unpowered or failed its checks. Clears when an
    /// operator sends `approve_recovery` after supporting the mechanism.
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
            Self::ControlGroupDisconnected => formatter
                .write_str("The control group is disconnected. Motion resumes when it reconnects and holds"),
            Self::RecoveryApprovalRequired { motors } => write!(
                formatter,
                "The arm needs recovery approval ({}). Support the arm, then approve recovery",
                motors.join(", ")
            ),
        }
    }
}

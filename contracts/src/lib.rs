#![warn(clippy::missing_errors_doc, clippy::missing_panics_doc)]
//! Shared contracts for group controllers, job execution, server APIs and agent tools.
//! The default build re-exports all types at the crate root.

mod controller;
mod names;
mod time;
mod units;

pub use controller::*;
pub use names::*;
pub use time::*;
pub use units::*;

#[cfg(feature = "execution")]
mod execution;
#[cfg(feature = "execution")]
pub use execution::*;

#[cfg(feature = "server")]
mod server;
#[cfg(feature = "server")]
pub use server::*;

#[cfg(feature = "agent-tools")]
mod agent;
#[cfg(feature = "agent-tools")]
pub use agent::*;
#[cfg(feature = "agent-tools")]
mod agent_arguments;
#[cfg(feature = "agent-tools")]
pub use agent_arguments::*;
#[cfg(feature = "agent-tools")]
mod mcp_tools;
#[cfg(feature = "agent-tools")]
pub use mcp_tools::*;
#[cfg(feature = "agent-tools")]
mod model_view;
#[cfg(feature = "agent-tools")]
pub use model_view::*;

//! Experimental read-only history access for custom model loops.

use hebbian_contracts::{HistoryQuery, adapt_model_schema};
use schemars::{JsonSchema, generate::SchemaSettings};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Error, RobotToolCall, RobotToolOutcome, RobotToolResult, RuaClient};

const NAME: &str = "query_history";

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct HistoryArguments {
    search: Option<HistoryQuery>,
    #[schemars(length(min = 1))]
    run_id: Option<String>,
}

/// Provider-independent definition for the standalone history tool.
#[derive(Debug, Clone, Serialize)]
pub struct HistoryToolDefinition {
    pub name: &'static str,
    pub description: &'static str,
    pub parameters: Value,
}

/// Experimental tool to query live server history without a robot lease.
pub struct HistoryTool {
    server: RuaClient,
}

impl HistoryTool {
    #[must_use]
    pub fn new(server: RuaClient) -> Self {
        Self { server }
    }

    #[must_use]
    pub fn definition(&self) -> HistoryToolDefinition {
        HistoryToolDefinition {
            name: NAME,
            description: "Search previous tasks and robot jobs, or inspect one saved job trace. \
                Pass exactly one of search or run_id. To find earlier runs for the same \
                prompt, search for distinctive words from it, compare the returned task \
                descriptions, then search by task_id to find linked jobs. Pass a job's \
                run_id to see the submission, execution steps, and recorded outcome.",
            parameters: adapt_model_schema(
                SchemaSettings::default()
                    .with(|settings| settings.inline_subschemas = true)
                    .into_generator()
                    .into_root_schema_for::<HistoryArguments>(),
            ),
        }
    }

    /// Execute an explicitly routed history call.
    pub async fn execute(&self, call: RobotToolCall) -> RobotToolResult {
        let outcome = if call.name == NAME {
            match serde_json::from_value(call.arguments) {
                Ok(arguments) => self.query(arguments).await,
                Err(error) => RobotToolOutcome::InvalidInput(error.to_string()),
            }
        } else {
            RobotToolOutcome::InvalidInput(format!("Unknown history tool: {}", call.name))
        };
        RobotToolResult::new(call.id, outcome)
    }

    async fn query(&self, arguments: HistoryArguments) -> RobotToolOutcome {
        let result = match (arguments.search, arguments.run_id) {
            (Some(search), None) => self
                .server
                .search_history(&search)
                .await
                .map(serde_json::to_value),
            (None, Some(run_id)) if !run_id.is_empty() => self
                .server
                .inspect_execution_trace(&run_id)
                .await
                .map(serde_json::to_value),
            _ => {
                return RobotToolOutcome::InvalidInput(
                    "Pass exactly one of search or a nonempty run_id.".into(),
                );
            }
        };
        match result {
            Ok(Ok(data)) => RobotToolOutcome::Returned(data),
            Ok(Err(error)) => RobotToolOutcome::Failed(Error::Connection(error.to_string())),
            Err(error) => RobotToolOutcome::Failed(error),
        }
    }
}

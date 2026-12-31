# RUA Rust SDK (`hebbian-rua`)

Use this SDK when writing a Rust program that controls a robot through RUA.
Add the SDK to your Rust project:

```sh
cargo add hebbian-rua
```

For a server with several robots, [discover the robots in your workspace](../docs/write-your-own-loop.md#choose-a-robot-in-a-workspace)
before connecting to a controller.

Library users can disable the default `cli` feature to avoid the CLI dependencies.
Install the CLI with `cargo install hebbian-rua --locked`. On supported
Linux and macOS hosts, the [controller and camera tools](../cli/README.md#controller-and-camera-support-with-cargo)
download on first use. Self-hosting requires a separate server.

For a local source checkout, add the SDK as a path dependency with
`cargo add --path /path/to/rua/sdk`.

Start the RUA server with [your SO-101 connected](../docs/getting-started.md).
To try an agent first, use the [runnable examples](../examples/python/README.md);
they do not require implementing a model loop or custom formatter.

Async Rust client for RUA: submit jobs, run direct commands, read
state, preview poses, follow run telemetry, and use the server's HTTP routes
(cameras, recordings, traces, camera invites). It depends on `hebbian-rua-contracts`
and light networking crates only (tokio and reqwest), never on the
controller, server, `LiveKit` or axum. Wire types are re-exported as
`hebbian_rua::contracts`.
Use the [motion unit converters](../docs/write-your-own-loop.md#choose-motion-units-in-the-sdk)
to prepare direct SDK requests in your preferred units.

HTTPS uses the platform certificate verifier. If a private CA issues the
server or proxy certificate, trust that CA on the machine running the SDK.

```rust
use hebbian_rua::RuaClient;
use hebbian_rua::contracts::{ControlGroupCommand, ConnectRequest, Job, JobRunPhase, JobStep, MoveGoal};

let client = RuaClient::connect("http://127.0.0.1:8792").await?;
let request = ConnectRequest { client: "Joint check".parse()?, record: true };
client.connect_to_robot(&request).await?;
client.enable("arm").await?;
let step = JobStep::single("arm", ControlGroupCommand::Move {
    goal: MoveGoal::Joints { joints: vec![0.3, -0.4, 0.6, 0.1, 0.0] },
    waypoints: vec![],
    at_seconds: None,
    gripper_opening: None,
    max_joint_speed: None,
    max_joint_acceleration: None,
    max_joint_jerk: None,
});
let run = client.run_job(Job { steps: vec![step] }, "Check joint motion".into()).await?;
assert_eq!(run.phase, JobRunPhase::Completed);
let state = client.state().await?;
println!("{:?}", state.control_groups[0].measured_joints);
client.disable("arm").await?;
client.disconnect_from_robot().await?;
```

For explicit compilation, call `client.compile_job(&source).await?`.
Match `contracts::CompilationOutcome::Compiled { artifact }` or
`Rejected { diagnostics }`. `client.inspect_compiled_job(&artifact.compilation_id)`
retrieves the retained artifact. Call
`client.run_compiled_job(id, revisions, required_cameras, purpose)` to run it and
wait for the outcome. `start_compiled_job_execution` returns a
`JobRunHandle` with a durable job ID and a `wait` method. Python and
TypeScript also expose this handle. Pass a prior job run ID to link new work to a finished execution. `RuaClient::import_compiled_job`
recompiles a serialized inspection artifact against current configuration.
See [compilation and artifact semantics](../docs/control-model.md#compile-before-running).

Use `client.inspect_execution_trace(run_id).await?` to read the durable trace
after reconnecting. Supply `JobSubmissionOptions::operation_id` to retry a
submission with the same ID after losing its response.

- `RuaClient` provides immediate controls such as `enable`, `disable`, `stop`
  and `approve_recovery`. `disable` returns the arm home first, and
  `disable_immediately` turns off its motors where it is. Submit motion as jobs with `run_job` or
  `start_job_execution`. Group arms in one step when they should move together.
  The job's `phase` reports the overall outcome and `steps` contains each arm's records.
- `RuaClient::connect(api_url).await?` connects to the API's only robot and
  waits for its event reader. Use
  `RuaClient::connect_with(ConnectOptions::robot(api_url, robot)).await?` to
  choose a robot by ID, alias or location. To list robots first, open
  `RuaApi::open(api_url, token)?` and pass a robot ID to
  `RuaClient::open_robot(&api, robot_id, None)?`, which starts no requests. A
  live state read, subscription or `wait_until_connected().await?` starts one
  event reader shared across clones. It reconnects using the server cursor. `close_event_stream()`
  ends live reads for every clone and leaves HTTP requests available.
- Requests use HTTP.
  Each command submission has an operation ID that the server uses to avoid
  executing a repeated submission twice. The server's completion endpoint
  returns terminal records and the event sequence of a state that reflects
  the result. While the event stream is connected, the SDK waits for that
  sequence to reach its state cache. If the stream disconnects, the SDK can
  return the terminal records before its cache reflects the result. See
  [SDK recovery behavior](../docs/reference.md#sdk-recovery-behavior).
- Immediate controls return a finished `CommandRecord` or a typed error. An
  accepted motion job continues if its caller stops waiting. Use its job ID
  to cancel it. See [command outcomes](../docs/control-model.md#command-outcomes).
- `RuaClient::connect_with(ConnectOptions { run_after, .. })` also returns the
  run telemetry stream (`RunUpdate`), resumed after a sequence number.
- The control `_with` variants (such as `enable_with`) take `CommandOptions { trace_context,
  expected_revisions }` (arm to `ControlGroupState::revision`); once an interlock has been
  raised on an arm since, the command is refused as `StaleRevision`. Motion is
  refused as `Interlocked` while an arm has an interlock.
- `job_run_updates()` is a `watch` receiver fed by the server's updates (the newest
  value, including the snapshot after a reconnect). `cancel_job_run` waits for
  the HTTP response.
- `connect_to_robot` starts or joins a [session](../docs/sessions.md), which
  records by default. Clones share the connection, which lasts until
  `disconnect_from_robot` or the last clone is dropped. `use_connection` sends
  commands through a connection that another process keeps open.
- `camera_names`, `camera_jpeg`,
  `recording_status`, `camera_invite`, `list_traces` and
  `download_trace` are HTTP helpers. Pass a listed trace ID to
  `download_trace` to retrieve the trace bytes in their stored format.

Run `cargo test --locked -p hebbian-rua` for SDK unit and event-stream tests.
After [source setup](../docs/install-from-source.md#prepare-the-checkout), run
`cargo test --locked -p hebbian-rua-server --test sdk` for SDK and CLI tests
against the simulated SO-101.

Use the [`rua-sdk` skill](../.agents/skills/rua-sdk/SKILL.md) for
coding-agent help with this SDK. It comes with the
[RUA skills](../README.md#get-started).

## Connect through an authenticated gateway

For Hebbian RUA Cloud, get the API URL, robot and token from the
[Cloud Quickstart](../docs/cloud-quickstart.md#run-a-terminal-agent).

Pass the token to `RuaClient::connect_with_token` and use the API's HTTPS URL. The SDK
sends the token only over HTTPS or loopback HTTP, with HTTP and event-stream requests to the API origin,
including reconnects. Requests carrying the token reject redirects.

```rust,no_run
# async fn example() -> Result<(), Box<dyn std::error::Error>> {
use hebbian_rua::{ConnectOptions, RuaClient};

let token = std::env::var("RUA_API_TOKEN")?;
let (client, _run_updates) = RuaClient::connect_with_token(
    ConnectOptions::robot("https://rua.example.com", "picker"),
    Some(&token),
)
.await?;
let state = client.state().await?;
# Ok(())
# }
```

## Optional history tool

Register the experimental history tool by passing its definition alongside the
robot tool definitions to your provider. Route matching calls to its executor.

```rust
use hebbian_rua::HistoryTool;

let history = HistoryTool::new(client.clone());
let history_definition = history.definition();
// Register history_definition with your provider.
if call.name == history_definition.name {
    let result = history.execute(call).await;
    // Send result.data() back to the model.
}
```

See [history query examples](../docs/write-your-own-loop.md#let-a-model-query-saved-history).

## Model-facing tools

Use `RobotTools::new(client.clone(), "arm")` on a connected client. Its
`definitions()` returns provider-independent names, descriptions and JSON schemas;
`with_descriptions` accepts a map of description overrides. `context().await`
returns robot data and conventions for an application-owned prompt.
Execute a `RobotToolCall { id, name, arguments }` with
`tools.execute(call, CommandOptions::default()).await`. Match `RobotToolOutcome`
for returned data, invalid input, refusal or incomplete motion. Tool inputs and
`result.model_data()` use millimeters and degrees; `result.data()` and the
underlying client retain metres and radians. Rust `observe` returns
current state and configured camera JPEGs by default; `source: "last_job_run"`
requests retained job images instead. The application attaches labelled
JPEGs from `result.cameras` to its model messages. `RuaClient::camera_jpeg` remains
available for direct snapshot access. `tools.execute_calls(calls, options).await` executes
calls concurrently, waits for every outcome, and returns results in input order.
End the agent loop on `RobotToolOutcome::Faulted`, which indicates the motors
have powered off. A communication interruption returns
`RobotToolOutcome::Interrupted`. An unconfirmed call is `RobotToolOutcome::Failed`; inspect the arm before proceeding.
Each call can request a speed; server limits apply in every SDK.

Use `with_cameras(vec!["wrist".into()])` to sample images while model action
jobs execute, independently of recording. `tools.job_images()` returns
up to eight selected JPEGs with timing, their call identifier, and notices about
gaps or retention limits. Automatic observations should contain current images;
attach historical images only when requested. The `observe_robot` tool supplies them
in `result.cameras` when called with `{"source": "last_job_run"}`. See
[job image history](../docs/model-output.md#images-during-jobs)
for sampling, resource limits and timing guarantees.

`preview_pose` takes a `poses` list of objects containing only a `pose`.
Model inputs use `position_mm`, `joints_degrees`, and
`max_joint_speed_degrees_per_second`. Results follow input order without IDs or labels;
the SDK generates and matches transport IDs internally. The direct `RuaClient::preview_poses`
API retains SI units and caller-supplied IDs and labels.

For an existing client, a framework can adapt the definitions and submit a call:

```rust,ignore
use std::collections::BTreeMap;
use hebbian_rua::{CommandOptions, RobotToolCall, RobotTools};
use serde_json::json;

let tools = RobotTools::new(client.clone(), "arm").with_descriptions(BTreeMap::from([
    ("run_job".into(), "Execute ordered robot actions.".into()),
]));
let definitions = tools.definitions();
let context = tools.context().await?;
let result = tools.execute(RobotToolCall {
    id: "1".into(),
    name: "run_job".into(),
    arguments: json!({"purpose": "Open halfway for pickup.", "steps": [{"gripper_opening": 0.5}]}),
}, CommandOptions::default()).await?;
println!("{definitions:?} {context:?} {result:?}");
```

Model tools default to sequences, pose previews, observation and immediate stop.
Keep those defaults unless your application needs a different tool set. To customize
it, transform typed capability definitions before schema generation and parsing:

```rust,ignore
use hebbian_rua::contracts::{filter_job_actions, JobAction};

let tools = RobotTools::new(client.clone(), "arm")
    .map_tools(filter_job_actions(|action| action != JobAction::Joints))?;
```

`map_tools` takes `FnOnce(Vec<RobotToolCapability>) -> Vec<RobotToolCapability>`.
Each mapping receives the previous mapping's capabilities, in the selected order;
definitions retain that order.
Use iterator `filter` and `map` to select whole tools or change a job's
`JobScope`. Invalid configurations return an error. Clone a view before
mapping when both interfaces are needed; views share the same client and do not
open another connection. To replace the preset, return a selection from
`all_robot_tool_capabilities()`. Individual SDK methods remain available.

### Raw results and model views

Tool results retain complete server payloads in original SI units.
Use `result.model_data()` for the default concise model view; no custom formatter
is needed. Customize presentation only when your application needs it; see
[model output](../docs/model-output.md) for the language-specific
accessors and composition examples.

For a custom model view, compose payload transformations before serializing:

```rust,ignore
use hebbian_rua::{ConciseOptions, concise_output, model_response};

let selected = concise_output(result.data(), ConciseOptions::default());
let model_payload = model_response(selected);
let text = serde_json::to_string(&model_payload)?;
```

Both stages take and return owned JSON. Field selection preserves SI units;
conversion belongs at the end. `result.data()` retains the complete server data.

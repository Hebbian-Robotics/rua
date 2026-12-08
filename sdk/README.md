# RUA Rust SDK (`hebbian-rua`)

Use this SDK when writing a Rust program that controls a robot through RUA.
Install a released version with `cargo add hebbian-rua`. To use a local source
checkout, add it as a path dependency. The package also includes the CLI:

```sh
cargo install hebbian-rua
hebbian-rua --help
```

Library users can disable the default `cli` feature to avoid the CLI dependencies.

```sh
cargo add --path /path/to/rua/sdk
```

Start the RUA server with [your SO-101 connected](../docs/getting-started.md).
To try an agent first, use the [runnable examples](../examples/python/README.md);
they do not require implementing a model loop or custom formatter.

Async Rust client for RUA: acquire the lease, run commands and jobs, read
state, preview poses, follow run telemetry, and use the server's HTTP routes
(cameras, recordings, traces, phone invites). It depends on `hebbian-rua-contracts`
and light networking crates only (tokio and reqwest), never on the
controller, server, `LiveKit` or axum. Wire types are re-exported as
`hebbian_rua::contracts`.
Use the [motion unit converters](../docs/write-your-own-loop.md#choose-motion-units-in-the-sdk)
to prepare direct SDK requests in your preferred units.

HTTPS uses the platform certificate verifier. If a private CA issues the
server or proxy certificate, trust that CA on the machine running the SDK.

```rust
use hebbian_rua::{LeaseRequest, RuaClient, contracts::LeaseHolder};

let client = RuaClient::connect("http://127.0.0.1:8792").await?;
let lease = client
    .acquire_lease(LeaseRequest::new(LeaseHolder::Agent, "my script"))
    .await?; // Err(Error::LeaseHeldElsewhere(holder)) when someone else has it
client.enable("arm").await?; // power needs no lease handle
lease.move_to_joints("arm", vec![0.3, -0.4, 0.6, 0.1, 0.0], None).await?; // motion lives on the lease
let state = client.state().await?; // pushed ten times a second, cached
println!("{:?}", state.arms[0].measured_joints);
lease.return_lease().await?; // or drop it for a best-effort background release
```

For explicit compilation, call `client.compile_job(&source).await?`.
Match `contracts::CompilationOutcome::Compiled { artifact }` or
`Rejected { diagnostics }`. `client.inspect_compiled_job(&artifact.compilation_id)`
retrieves the retained artifact; `lease.run_compiled_job(id, revisions, purpose)`
runs it and waits for the outcome. `start_compiled_job_execution` returns a
`JobRunHandle` bound to the admitting server with a `wait` method. Python and
TypeScript also expose this handle. Pass an explicit `JobContinuation` to
continue a finished execution. `RuaClient::import_compiled_job`
recompiles a serialized inspection artifact against current configuration.
See [compilation and artifact semantics](../docs/control-model.md#compile-before-running).

Use `client.inspect_execution_trace(run_id).await?` to read the durable trace
after reconnecting.

- One method per command, generated from the contracts. `RuaClient` has the ones that
  need no lease: `enable`, `approve_recovery`, `disable`, `stop`, `clear_fault`.
  `LeaseGuard`, which `acquire_lease` and `take_lease` return, has every command that
  moves the arm: `move_to_joints`, `move_to_pose`, `stream_joints`,
  `set_gripper`, plus `run_arms`, `start_job`, `run_job`,
  `move_to_pose_keeping_orientation` and `rehome`. Use
  `GripperOpening::try_from(0.5)?` for a
  half-open gripper target in a direct command or stream update, and
  `JointSpeed::new(0.5)?` for a speed of 0.5 rad/s.
- Requests use HTTP; an event-stream task reconnects using the server cursor.
  Each command submission has an operation ID that the server uses to avoid
  executing a repeated submission twice. The server's completion endpoint
  returns terminal records and the event sequence of a state that reflects
  the result. While the event stream is connected, the SDK waits for that
  sequence to reach its state cache. If the stream disconnects, the SDK can
  return the terminal records before its cache reflects the result. See
  [SDK recovery behavior](../docs/reference.md#sdk-recovery-behavior).
- The SDK renews the lease until it is released or expires. `take_lease` takes it
  from the holder; `revoke_lease` is the operator's override. `LeaseGuard::lost()`
  resolves after a take, revoke, lapse, disconnect, or a return for an interruption
  (`on_interruption: ReturnLease`); dropping the guard attempts a background release. See
  [control leases](../docs/control-model.md#control-leases).
- The commands return the finished `CommandRecord` or a typed error such as
  `Refused { reason }`, `Incomplete { outcome }`, `Timeout`, or `Connection`.
  See [command outcomes](../docs/control-model.md#command-outcomes). Dropping a
  `run` future requests a stop in the background and returns before confirmation.
- `RuaClient::connect_with(ConnectOptions { run_after, .. })` also returns the
  run telemetry stream (`RunUpdate`), resumed after a sequence number.
- The `_with` variants (`move_to_joints_with`, `enable_with`, `run_arms_with`, ...) take `CommandOptions { trace_context,
  expected_revisions }` (arm to `ArmState::revision`); once an interlock has been
  raised on an arm since, the command is refused as `StaleRevision`. Motion is
  refused as `Interlocked` while an arm has an interlock.
- `job_run_updates()` is a `watch` receiver fed by the server's updates (the newest
  value, including the snapshot after a reconnect). `cancel_job_run` waits for
  the HTTP response.
- Lease-bound requests, on `LeaseGuard`: `report_camera(camera, available)` and
  `stop_arm(arm)` use HTTP and are refused as `lease_held_elsewhere` once the lease
  changed; `stop_recording()` is an HTTP route carrying the token. `RuaClient::ensure_recording`
  starts or joins a recording.
- `camera_names`, `camera_jpeg`,
  `start_recording`, `stop_recording`, `phone_invite`, `list_traces` and
  `download_trace` (gzip bytes selected by the listed trace ID) are thin HTTP helpers.

Run `cargo test --locked -p hebbian-rua` for SDK unit and event-stream tests.
After [source setup](../docs/install-from-source.md#prepare-the-checkout), run
`cargo test --locked -p hebbian-rua-server --test sdk` for SDK and CLI tests
against the simulated SO-101.

## Connect through an authenticated gateway

Pass the token to `RuaClient::connect_with_token` and use the gateway's HTTPS URL. The SDK
sends the token with HTTP and event-stream requests to the server origin,
including reconnects. Requests carrying the token reject redirects.

```rust,no_run
# async fn example() -> Result<(), Box<dyn std::error::Error>> {
use hebbian_rua::{ConnectOptions, RuaClient};

let token = std::env::var("HEBBIAN_RUA_BEARER_TOKEN")?;
let (client, _updates) = RuaClient::connect_with_token(
    ConnectOptions {
        server: "https://rua.example.com".into(),
        ..ConnectOptions::default()
    },
    Some(&token),
).await?;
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

Use `RobotTools::new(&lease, "arm")` after acquiring a lease. Its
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

For an existing `lease`, a framework can adapt the definitions and submit a call:

```rust,ignore
use std::collections::BTreeMap;
use hebbian_rua::{CommandOptions, RobotToolCall, RobotTools};
use serde_json::json;

let tools = RobotTools::new(&lease, "arm").with_descriptions(BTreeMap::from([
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

let tools = RobotTools::new(&lease, "arm")
    .map_tools(filter_job_actions(|action| action != JobAction::Joints))?;
```

`map_tools` takes `FnOnce(Vec<RobotToolCapability>) -> Vec<RobotToolCapability>`.
Each mapping receives the previous mapping's capabilities, in the selected order;
definitions retain that order.
Use iterator `filter` and `map` to select whole tools or change a job's
`JobScope`. Invalid configurations return an error. Clone a view before
mapping when both interfaces are needed; views borrow the same lease and do not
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

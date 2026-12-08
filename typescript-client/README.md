# RUA TypeScript SDK

Use the RUA TypeScript SDK to read robot state and control a running server
from a browser or Node.js.
Install a released version with `pnpm add hebbian-rua`.
Use ordinary Promises, callbacks, and `AbortSignal` with the public API.
The SDK manages its Effect runtime internally.
Use the [motion unit converters](../docs/write-your-own-loop.md#choose-motion-units-in-the-sdk)
to prepare direct SDK requests in your preferred units.

## Read robot state

Use Node.js 24 and the pnpm version pinned in the root `package.json`.
From the checkout root, install dependencies with `pnpm install --frozen-lockfile`.
The snippet and runnable TypeScript examples use the published SDK pinned in
their package manifests. See [Package builds](#package-builds) to try SDK changes
from this checkout.

To read state without moving the robot, start a server
([MuJoCo quickstart](../docs/simulation.md) or [hardware setup](../docs/getting-started.md)).
Save the following as `read-state.ts` in the checkout root:

```ts
import { createRuaClient } from "hebbian-rua";

const connection = createRuaClient("http://127.0.0.1:8792", "agent");
connection.start();

try {
  const state = await connection.state();
  console.log(state.arms);
} finally {
  connection.close();
}
```

Run it with `pnpm exec tsx --conditions=development read-state.ts`.

## Run a job

Start a server from this checkout and enable the arm before running this
example. If you use the viewer, [enable the arm in Agent mode](../docs/getting-started.md#enable-the-arm-in-agent-mode)
so the example can acquire its own lease.

```ts
import { createRuaClient } from "hebbian-rua";

const server = "http://127.0.0.1:8792";
const connection = createRuaClient(server, "agent");
connection.start();

let lease: Awaited<ReturnType<typeof connection.acquireLease>> | undefined;
try {
  // Motion exists only on the lease; throws LeaseHeldElsewhereError when someone else holds it.
  lease = await connection.acquireLease("my program");
  const execution = await lease.startJobExecution({
    steps: [
      { arms: { arm: { goal: { kind: "joints", joints: [0, 0, 0, 0, 0] }, gripper_opening: 1 } } },
    ],
  }, "Open the gripper at the reference pose.");
  const result = await execution.wait();
  console.log(result.phase, result.steps);
} finally {
  try {
    await lease?.return();
  } finally {
    connection.close();
  }
}
```

Use targets appropriate for your arm and workspace. A completed job
reached its planned targets; a stopped result explains why it ended. If a
dropped connection prevents lease renewal, the server stops the job
when the lease expires. See the
[control model](../docs/control-model.md) for lease and interruption behavior.

Pass `signal` or `timeoutMilliseconds` to `execution.wait()` to bound the
client's wait. To stop a running job, call `execution.cancel()` and wait for a terminal result before submitting another move.

Use `connection.inspectExecutionTrace(runId)` to read the durable trace after
reconnecting.

## Compile before running

Jobs compile automatically on submission. You can compile first to inspect the artifact:

```ts
const outcome = await connection.compileJob(source);
if (outcome.kind === "compiled") {
  console.log(outcome.artifact.compiled);
  const execution = await lease.startCompiledJobExecution(
    outcome.artifact.compilation_id,
    "Run the inspected job.",
  );
  const result = await execution.wait();
  console.log(result.compilation_id, result.phase);
} else {
  console.log(outcome.diagnostics);
}
```

Here `source` has the same shape passed to `startJob`, and `lease`
is a current lease handle. Compilation needs no lease; running still requires an
enabled arm and live admission checks. `connection.inspectCompiledJob(id)` retrieves
a retained artifact; save its JSON for portable export and load it with
`connection.importCompiledJob(artifact)`. An optional third argument to
`lease.startCompiledJobExecution` supplies `{ prior_job_run_id, next_step }` for
explicit continuation. See [compilation and artifact semantics](../docs/control-model.md#compile-before-running).

## Model-facing tools

`createRobotTools` defaults to `run_job`, `preview_pose`, `observe_robot` and
immediate `stop`. A single-arm job schema supplies the configured arm
implicitly. You can use these defaults without a mapping.
To restrict the model to pose and gripper actions:

```ts
const robot = createRobotTools({ connection, lease, arm: "arm" })
  .mapTools(filterJobActions((action) => action !== "joints"));
```

`mapTools` receives typed capability definitions and returns a new view sharing
its connection and lease. Mappings compose in order, and definitions retain the
order returned by the mapping. Filtering job actions regenerates both the schema
and accepted arguments. The original view stays unchanged. Close the shared
views only when finished using them.

A custom transformation can change an `run_job` capability's `scope` to
`{ kind: "named", arms: ["left", "right"] }`. Named arms in a step are admitted
together, including their grippers; steps run sequentially.

To replace the default mapping, return a selection from
`allRobotToolCapabilities()`, including standalone `move_arms`,
`set_arm_gripper` or `rehome` when wanted. To restore the job preset,
return `defaultRobotToolMapping(allRobotToolCapabilities())` from the mapping.
Individual SDK methods are unchanged. Model arguments
use millimeters and degrees; server SDK arguments use meters and radians.

## The server connection

`createRuaClient(url, holder, { runAfter })` sends requests over HTTP and
receives state through the server's event stream. It reconnects immediately,
then backs off from 100 ms to a 1 s cap, using the last server event cursor. If
that cursor is outside retained history, the server sends a fresh snapshot on the reconnect request;
it cannot recover every missed event. Command submissions retry transport failures
for up to 30 seconds with the same operation ID and server instance ID, so the
server can recognize a repeated submission. A failed request does not by itself
establish whether the server acted; inspect the resulting state before deciding
what to do next. An operation request that times out throws `RuaTimeoutError`.
Supply an operation ID when submitting if you need to check its outcome after a timeout.
`waitUntilConnected()` rejects when the server refuses the connection.
`close()` interrupts requests and waits owned by the connection, discards queued
telemetry, and attempts to release its lease. Call `start()` to reopen it.

- `connection.arm("arm")` has the commands that need no lease: `enable()`,
  `disable()`, `clearFault()`, `approveRecovery()` and `stop()`. `lease.arm("arm")`
  has the ones that move the arm (`moveToJoints(joints, maxJointSpeed?)`, `rehome()`,
  `moveToPose(..)`, `setGripper(opening)`, ...). Both are generated from the contracts
  (`armPowerCommands(send)` and `armMotionCommands(send)`, where `send` is any function
  taking a `RobotCommand`) and run to the outcome; pass `{ waitForOutcome: false }`
  to resolve once the server accepts the command. Pass `{ signal }` to request cancellation
  of that operation on abort. Pass `operationId` from `newOperationId()` to keep
  a handle for `getOperation`, `lease.updateStreamGoal` or `lease.cancelOperation`.
- By default, the lease's `runCommand` and `runGroup` wait for the server's
  terminal records. While the event stream is connected, they also wait for
  the server's completion event sequence to reach the state cache. If the
  stream disconnects, they can return the terminal records before the cache
  reflects the result. An aborted `AbortSignal` requests cancellation of that
  operation in the background. See
  [SDK recovery behavior](../docs/reference.md#sdk-recovery-behavior).
- `waitForState(predicate)` returns the first state frame that satisfies it, checking
  the latest first; `RuaTimeoutError` after 30 s. `state()` waits up to 10 s for
  the first frame.
- `acquireLease(label, { requiredCameras, onInterruption })` gets the lease when no
  one holds it and returns the `Lease` handle (throwing `LeaseHeldElsewhereError`,
  which names the holder, otherwise); `takeLease` takes it from the holder;
  `lease.return()` gives it back and `onLeaseLost` reports a lease that ended
  otherwise. A background renewal that exceeds its renewal interval is treated
  as lease loss. `revokeLease()` ends whoever holds it and resolves once the server
  reports no holder. The lease needs no powered arm. See
  [the control model](../docs/control-model.md).
- `lease.runCommand(arm, command, expectedRevision)` and `lease.runGroup(command, expectedRevisions)`
  are refused as `stale_revision` once an interlock was raised on the arm since that
  revision, and as `interlocked` while one is active.
- The lease reports a required camera (`lease.reportCamera`), stops an arm only while
  it is current (`lease.stopArm`) and stops the recording only while it is current
  (`lease.stopRecording`); `reportCamera` and `stopArm` throw `LeaseLostError`
  once the lease changes.
- `onRunRecord` delivers a model loop's run events, spans and resyncs, each
  record once; `recordRunEvent` and `recordRunSpans` report them.
- `createRuaHttpClient({ serverUrl })` lists cameras, fetches
  snapshots, creates phone invites and lists or downloads traces (gzip bytes as served).
  The server URL may carry a path prefix (`https://host/rua`), which the SDK keeps
  on every route, including the event stream.
  `createRobotTools` uses the server’s observation route and retrieves
  job image history from the server by execution ID. See
  [job image history](../docs/model-output.md#images-during-jobs).

Errors: `RuaConnectionError`, `RuaTimeoutError`, `CommandRefusedError` (a
message the server could not act on), `LeaseHeldElsewhereError` and
`RuaHttpError` (`status`, `body`). A refused or unfinished command is reported
in the answer's records, not thrown. Timeouts: 10 s to connect, 30 s for a reply, an
awaited state and every HTTP request. The server defaults to `http://127.0.0.1:8792`.

### Connect through an authenticated gateway

Use the gateway's HTTPS URL and pass its token as `bearerToken`. The SDK
sends it to the server's origin on HTTP requests and event-stream reconnects.
Requests carrying the token reject redirects.

```ts
import { createRuaClient, createRuaHttpClient } from "hebbian-rua";

const serverUrl = "https://rua.example.com";
const bearerToken = process.env.HEBBIAN_RUA_BEARER_TOKEN;
const auth = bearerToken === undefined ? {} : { bearerToken };
const connection = createRuaClient(serverUrl, "agent", auth);
const cameras = createRuaHttpClient({ serverUrl, ...auth });
```

Pass the same options to `createRecordingClient(serverUrl, auth)` when the
gateway permits recording requests.

## Optional history tool

Register the experimental history tool alongside the robot tool definitions in
your custom loop, and route its calls to `history.execute`.

```ts
import { createHistoryTool, type RobotToolCall } from "hebbian-rua";

const history = createHistoryTool(connection);
const toolSpecs = [...robot.tools, history.spec];

async function executeCall(call: RobotToolCall) {
  if (call.name === history.spec.name) return history.execute(call);
  const [result] = await robot.execute([call], observation.revisions);
  return result;
}
```

See [history query examples](../docs/write-your-own-loop.md#let-a-model-query-saved-history).

## Write a model loop

Start with the [TypeScript reference agent](../examples/typescript/agent/README.md)
for a CLI example with OpenAI, Anthropic and Gemini.

`createRobotTools` supplies model-facing tool declarations, observations and
execution for a loop you write. It uses the same Rust-derived catalog as the other SDKs.
Pass `descriptions: { observe: "Your description" }` when creating the tools to
customize model-facing text. `robot.tools` contains definitions, `await robot.context()`
provides robot facts for your own prompt, and `await robot.execute(calls)` returns
results with structured `data`, `text`, and outcome flags. Pass a `signal` when
creating the tools to interrupt the batch and request cancellation of pending
single-arm and group commands. Job runs have their own cancellation
handle. Calls use `{ id, name,
arguments }` with parsed JSON arguments. Model inputs use `position_mm`,
`joints_degrees`, and `max_joint_speed_degrees_per_second`. `data` retains full SI
payloads; `text` and `modelData` provide the selected model view. Preview candidates contain only a `pose`; results follow input order
without IDs or labels. The adapter generates transport IDs internally. The SDK
executes calls concurrently and returns results in input order. The server
evaluates each submitted action against current control and admission state. An
`observe_robot` defaults to current state in `data` and labelled JPEGs in `cameras`.
Call it with `{ source: "last_job_run" }` to retrieve retained job images
and timing metadata instead. Automatic `await robot.observe()` calls always
return current views. If you own the provider integration, attach tool-result
`cameras` as image inputs alongside their labels. See [job history](../docs/model-output.md#images-during-jobs)
for capture and retention limits.
For an existing connected `connection` and acquired `lease`:

```ts
const robot = createRobotTools({
  connection,
  lease,
  arm: "arm",
  descriptions: { run_job: "Execute ordered robot actions." },
});
const definitions = robot.tools;
const context = await robot.context();
const results = await robot.execute([
  { id: "1", name: "run_job", arguments: { steps: [{ gripper_opening: 0.5 }] } },
]);
console.log(definitions, context, results[0]?.data);
robot.close();
```

Acquire the lease before using `observeWhenReady()`. The server waits for arm
recovery and fresh required camera frames under that lease. Call `robot.close()` when finished to
remove its lease-loss listener. Interrupted commands do not resume; the next model
turn receives a fresh observation and decides what to do.

Helpers for a loop: `observeWhenReady({ note, extraLines })` puts lines above the state text and
throws `ArmRecoveryEndedError` (arm disabled or faulted) or `LeaseLostError`;
`waitForArmRecovery()` waits for a recovered hold with no interlock and returns false when
the arm faulted; `execute(calls, revisions, wrap)` sends each arm's observed revision as
`expected_revision`, and lets `wrap(call, run)` surround each call
(for a trace span) and hand `run` the W3C `TraceContext` that parents the server's command span
(`runCommand` and `runGroup` take it as their last argument).

### Raw results and model views

The default formatter already gives the model concise state and motion outcomes.
Tool results retain complete server payloads in original SI units, available as
`result.data` without changing that formatter. Customize presentation only when
your task needs a different view; see
[model output](../docs/model-output.md#choose-what-the-model-sees) for the language-specific
accessors and composition examples.

Compose output transforms before rendering, independently of tool selection:

```ts
import {
  renderOutput,
  selectOutputCameras,
  summarizeOutput,
} from "hebbian-rua";

const taskView = robot.withOutputFormatter((output) =>
  renderOutput(selectOutputCameras(summarizeOutput(output), ["wrist"])),
);
```

The transforms return updated outputs in SI units. The renderer converts units
once and returns text and images. For custom payload selection, the package also
exports `conciseOutput`, `modelResponse` and `conciseResponse`.

## Validate wire data

Import the named Zod validator and its inferred type from `hebbian-rua`.
For example, use `robotStateSchema.parse(payload)` to validate a state snapshot
and `RobotStateSchemaType` for its parsed type. The SDK's `RobotState` type
also describes parsed snapshots.

When upgrading from the aggregate schema export, replace
`apiSchemas.shape.RobotState` with `robotStateSchema` and
`ApiSchemas["RobotState"]` with `RobotStateSchemaType`.

## Package builds

The package exports compiled JavaScript and declarations from `dist/`.
Build with `pnpm --filter hebbian-rua build`, or pack the SDK
from the checkout root. Packing runs the build automatically:

```sh
(cd typescript-client && pnpm pack --out /tmp/rua-client.tgz)
```

From your Node.js project, install the archive with
`pnpm add /tmp/rua-client.tgz` and import `hebbian-rua`. The
archive uses the compiled entry point. SDK tests in the workspace continue to
exercise the SDK under development. Run `pnpm test:package` to pack, install,
import and typecheck the SDK in a temporary consumer outside the workspace.

The in-repo viewer and TypeScript agent use the workspace SDK so their server
contract matches the checkout. Outside the workspace, install a published
release or the packed archive above.

# RUA TypeScript SDK

Use the RUA TypeScript SDK to read robot state and control a running server
from Node.js 26+ or a browser that supports
[`Uint8Array.fromBase64()`](https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/Uint8Array/fromBase64).
Install a released version with `pnpm add hebbian-rua`.
Use ordinary Promises, callbacks, and `AbortSignal` with the public API.
The SDK manages its Effect runtime internally.
Use the [motion unit converters](../docs/write-your-own-loop.md#choose-motion-units-in-the-sdk)
to prepare direct SDK requests in your preferred units.

For a server with several robots, [discover the robots in your workspace](../docs/write-your-own-loop.md#choose-a-robot-in-a-workspace)
before connecting to a controller.

Use the [`rua-sdk` skill](../.agents/skills/rua-sdk/SKILL.md) for
coding-agent help with this SDK. It comes with the
[RUA skills](../README.md#get-started).

## Read robot state

Use the Node.js version in [`.nvmrc`](../.nvmrc) and the pnpm version in [`package.json`](../package.json).
From the checkout root, install dependencies with `pnpm install --frozen-lockfile`.
The snippet and runnable TypeScript examples use the SDK from this workspace.
Start a server from the same checkout.

To read state without moving the robot, start a server
([MuJoCo quickstart](../docs/simulation.md) or [hardware setup from source](../docs/install-from-source.md#start-the-server)).
Save the following as `read-state.ts` in the checkout root:

```ts
import { connectRobot } from "hebbian-rua";

const connection = await connectRobot("http://127.0.0.1:8792");

try {
  const state = await connection.state();
  console.log(state.control_groups);
} finally {
  connection.close();
}
```

Run it with `pnpm exec tsx --conditions=development read-state.ts`.

## Run a job

Start a server from this checkout before running this example. The arm holds
its pose when enabled and returns home when disabled.

```ts
import { connectRobot } from "hebbian-rua";

const connection = await connectRobot("http://127.0.0.1:8792");

try {
  await connection.connectToRobot();
  await connection.controlGroup("arm").enable();
  const execution = await connection.startJobExecution({
    steps: [
      { control_groups: { arm: { goal: { kind: "joints", joints: [0, 0, 0, 0, 0] }, gripper_opening: 1 } } },
    ],
  }, "Open the gripper at the reference pose.");
  const result = await execution.wait();
  console.log(result.phase, result.steps);
  await connection.controlGroup("arm").disable();
  await connection.disconnectFromRobot();
} finally {
  connection.close();
}
```

Use targets appropriate for your arm and workspace. A completed job
reached its planned targets. A stopped result explains why it ended.
An accepted run continues when the connection closes. Reconnect and look up
the run by ID. Supply an `operationId` in the submission options to retry a
lost response with the same job ID. See the [control model](../docs/control-model.md).

Use the same API with one step for a standalone move. Save `execution.id`
before waiting so you can call `connection.inspectRun(id)` after reconnecting.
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
  const execution = await connection.startCompiledJobExecution(
    outcome.artifact.compilation_id,
    "Run the inspected job.",
  );
  const result = await execution.wait();
  console.log(result.compilation_id, result.phase);
} else {
  console.log(outcome.diagnostics);
}
```

Here `source` has the same shape passed to `startJobExecution`. Running
requires an enabled arm and live admission checks. `connection.inspectCompiledJob(id)` retrieves
a retained artifact; save its JSON for portable export and load it with
`connection.importCompiledJob(artifact)`. Pass the optional parent run ID to
`connection.startCompiledJobExecution` to link new work to a finished execution. See [compilation and artifact semantics](../docs/control-model.md#compile-before-running).

## Model-facing tools

`createRobotTools` defaults to `run_job`, `preview_pose`, `observe_robot` and
immediate `stop`. A single-group job schema supplies the configured group
implicitly. You can use these defaults without a mapping.
To restrict the model to pose and gripper actions:

```ts
const robot = createRobotTools({ connection, controlGroup: "arm" })
  .mapTools(filterJobActions((action) => action !== "joints"));
```

`mapTools` receives typed capability definitions and returns a new view sharing
its connection and job tracking. Mappings compose in order, and definitions retain the
order returned by the mapping. Filtering job actions regenerates both the schema
and accepted arguments. The original view stays unchanged. Close the shared
views only when finished using them.

A custom transformation can change a `run_job` capability's `scope` to
`{ kind: "named", controlGroups: ["left", "right"] }`. The server admits the
groups in each step together. Steps run sequentially.

To tailor the TypeScript model tools to the server, supply a `JobTarget`
for the single group or a `targets` entry for every named group. The
[reference agent](../examples/typescript/agent/README.md#choose-control-groups)
uses this option to keep Cartesian goals on an arm and joint angles on a
turntable in the same job.

```ts
const { control_groups: groups } = await connection.describeRobot();
const turntable = groups["turntable"];
if (!turntable) throw new Error("Select a server with a turntable");
const robot = createRobotTools({
  connection,
  controlGroup: "turntable",
  jobScope: { kind: "single", target: { capabilities: turntable } },
});
```

Each target's optional `actions` list further restricts the server's
capabilities. The SDK applies the resulting actions and joint counts to
both tool schemas and incoming model calls. Pose preview requires pose
support and the optional `rehome` tool requires joint support. With named
targets, both tools take an explicit `control_group`. Without target
metadata, `rehome` still selects the primary group.

To replace the default mapping, return a selection from
`allRobotToolCapabilities()`, including standalone `rehome` when wanted. To restore the job preset,
return `defaultRobotToolMapping(allRobotToolCapabilities())` from the mapping.
Individual SDK methods are unchanged. Model arguments
use millimeters and degrees; server SDK arguments use meters and radians.

## The server connection

`connectRobot(apiUrl, { robot, bearerToken })` finds a robot by ID, your
alias for it or its location, and returns a client for it. Without `robot`,
the API must offer exactly one robot. To list robots first, use
`createRuaApi(apiUrl, { bearerToken })`: it provides `listRobots()`,
`getRobot()`, `setRobotAlias()`, `listWorkspaces()`, `listWorkspaceControlGroups()`,
`getServerVersion()` and `openRobot(robotId)`. `api.robotUrl(robotId)` returns
the robot's URL, which `createRuaClient` and `createRuaHttpClient` take.

The client sends requests over HTTP. Use `start()` for
listeners, or call `state()`, `waitForState()` or `waitUntilConnected()` to
start the shared event stream. After a disconnect it reconnects immediately,
then backs off from 100 ms to a 1 s cap, using the last server event cursor. If
that cursor is outside retained history, the server sends a fresh snapshot on the reconnect request;
it cannot recover every missed event. Command submissions retry transport failures
for up to 30 seconds with the same operation ID and server instance ID, so the
server can recognize a repeated immediate command. Job submissions use a
request ID that the server can recognize after a restart. A failed request does not by itself
establish whether the server acted; inspect the resulting state before deciding
what to do next. An operation request that times out throws `RuaTimeoutError`.
Supply an operation ID when submitting if you need to check its outcome after a timeout.
`waitUntilConnected()` rejects on an initial refusal. After a successful
connection it waits up to 10 seconds through reconnect attempts.
`close()` interrupts requests and waits owned by the connection, discards queued
telemetry, and leaves accepted jobs running. Call `start()` to reopen it.

- `connection.controlGroup("arm")` exposes immediate controls: `enable()`, `disable()`,
  `clearFault()`, `approveRecovery()` and `stop()`. Pass
  `{ waitForOutcome: false }` to resolve on acceptance or `{ signal }` to stop
  waiting. Submit motion through `connection.startJobExecution()`.
  `disable()` returns the arm home first. `disable({ immediately: true })` turns
  off its motors where it is, so support the arm.
- `waitForState(predicate)` checks the cached state and waits for a matching
  state frame. `state()` waits up to 10 s for the first frame.
- Use `requiredCameras` when submitting a motion job that depends on cameras.
  The server checks them throughout the run.

- `onRunRecord` delivers a model loop's run events, spans and resyncs, each
  record once; `recordRunEvent` and `recordRunSpans` report them.
- `createRuaHttpClient({ serverUrl })`, given a robot URL, lists cameras, fetches
  snapshots, creates camera invites and lists or downloads traces in their stored format.
  `createRobotTools` uses the server’s observation route and retrieves
  job image history from the server by execution ID. See
  [job image history](../docs/model-output.md#images-during-jobs).

Errors: `RuaConnectionError`, `RuaTimeoutError`, `CommandRefusedError` (a
message the server could not act on) and
`RuaHttpError` (`status`, `body`). A refused or unfinished command is reported
in the answer's records, not thrown. Timeouts: 10 s to connect, 30 s for a reply, an
awaited state and every HTTP request. The local API is `http://127.0.0.1:8792`.

### Connect through an authenticated gateway

For Hebbian RUA Cloud, get the API URL, robot and token from the
[Cloud Quickstart](../docs/cloud-quickstart.md#run-a-terminal-agent).

Use the API's HTTPS URL and pass its token as `bearerToken`. The SDK
sends it only over HTTPS or loopback HTTP, to the API's origin on HTTP
requests and event-stream reconnects.
Requests carrying the token reject redirects.

```ts
import { createRuaApi, createRuaHttpClient, parseRobotSelection } from "hebbian-rua";

const bearerToken = process.env.RUA_API_TOKEN;
const auth = bearerToken === undefined ? {} : { bearerToken };
const api = createRuaApi("https://rua.example.com", auth);
const robot = await api.findRobot(parseRobotSelection("picker"));
const connection = api.openRobot(robot.id);
const cameras = createRuaHttpClient({ serverUrl: api.robotUrl(robot.id), ...auth });
```

### Connect for the length of a task

`withSession` connects before your work and disconnects after it, including
when the work fails. [Sessions](../docs/sessions.md) are recorded by default.

```ts
import { connectRobot } from "hebbian-rua";

const client = await connectRobot("http://127.0.0.1:8792");
try {
  await client.withSession({ client: "State check" }, async (session) => {
    console.log(session.recording, await client.state());
  });
  const { sessions } = await client.searchSessions();
  console.log(sessions);
} finally {
  client.close();
}
```

Pass `record: false` to start a session without a recording. Use
`onRobotSession(listener)` to follow who is connected and to find out when the
server disconnects this client.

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

`runAgentTask` records the task lifecycle and links jobs started by
`task.robotTools(...)` to the task. Aborting the task signal requests
cancellation of those jobs and reports unconfirmed requests through
`reportError`. A connection loss or an interrupted standalone job wait leaves
the job running. Your provider loop decides when to retry, finish or call
`await task.cancelJobs()` to cancel its active jobs.
The tools support custom `descriptions`, `robot.tools` for declarations, and
`await robot.context()` for robot facts. Calls use `{ id, name, arguments }`
with parsed JSON arguments. Model inputs use `position_mm`,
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
For an existing connected `connection`:

```ts
await runAgentTask(
  connection,
  { description: "Inspect the gripper", reportError: console.warn },
  async (task) => {
    const robot = task.robotTools({ controlGroup: "arm" });
    const observation = await robot.observe();
    return { result: observation, outcome: "succeeded" };
  },
);
```

When upgrading, move any camera that must stop motion on disconnect from
`cameras` to `requiredCameras` in `createRobotTools`. Cameras in `cameras`
are sampled when available, even during motion.

The server waits for arm recovery and fresh required camera frames in
`observeWhenReady()`. Tool results include `jobOutcome` for returned jobs.
If the live state read times out after `run_job` receives a terminal run,
the result keeps both `data` and `jobOutcome` and sets `interrupted` to true.
For direct jobs, `jobOutcome(run)` distinguishes refusals, confirmed stops
and uncertain outcomes and preserves the arm records.

Helpers for a loop: `observeWhenReady({ note, extraLines })` puts lines above the state text and
throws `ControlGroupRecoveryEndedError` when the arm is disabled or faulted;
`waitForControlGroupRecovery()` waits for a recovered hold with no interlock and returns false when
the arm is disabled or faulted; `execute(calls, revisions, wrap)` sends each arm's observed revision as
`expected_revision`, and lets `wrap(call, run)` surround each call
(for a trace span) and hand `run` the W3C `TraceContext` used to link execution and agent history.

### Raw results and model views

The default formatter already gives the model concise state and motion outcomes.
Tool results retain complete server payloads in original SI units, available as
`result.data` without changing that formatter. Customize presentation only when
your task needs a different view; see
[model output](../docs/model-output.md#choose-what-the-model-sees) for the language-specific
accessors and composition examples.

`observe()` and `observeWhenReady()` pass an `observation` to the formatter.
For a current `observe_robot` call, `execute()` passes the captured images
directly to the `result` formatter. Apply camera filters to both kinds of
output if you want the same cameras in both views.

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

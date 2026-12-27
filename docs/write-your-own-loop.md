# Write your own loop

Build a loop that gives an LLM robot state and camera images, lets it choose
robot tools, then feeds the outcomes back into its next turn. Your application
owns the model and decides when to stop. RUA supplies the SDK and owns
accepted jobs through completion, cancellation or a safety stop. Each direct motion call submits a one-step job.

Start with the [Python agent](../examples/python/README.md#run-an-agent) or
[TypeScript agent](../examples/typescript/agent/README.md). The
[Rust SDK](../sdk/README.md#model-facing-tools) provides the same model tools.

The examples below use Python. See the [TypeScript SDK guide](../typescript-client/README.md#write-a-model-loop)
for its equivalent workflow and [model output](model-output.md) for units,
camera images and formatting across SDKs.

For an assigned arm, follow [the cloud connection steps](cloud-quickstart.md#run-a-terminal-agent)
to get the API URL, robot and credentials before running an example.

## Start with a working example

With the server running, start with the Python SDK's
[read-only state check](../examples/python/README.md#read-robot-state).
Try [hello_robot.py](../examples/python/hello_robot.py) in [MuJoCo](simulation.md)
or on a [physical arm](getting-started.md). Choose a suitable target and verify
clearance before running it. The example checks the preview, moves to the
target and checks the outcome before opening the gripper.

[Connect to the robot](sessions.md) with `async with server.session():` before
enabling an arm or moving. Use `server.control_group("arm")` to read state, enable the arm,
stop it or start a motion job. Check the enable result before moving. See
[job ownership](control-model.md#job-ownership) for cancellation and interruption.

## Choose a robot in a workspace

One RUA API serves many robots. Use the same discovery requests for a local
server and an authenticated shared server. The local server at
`http://127.0.0.1:8792` needs no sign-in.

| Client | List memberships | List robots you can use |
| --- | --- | --- |
| CLI | `rua workspaces list` | `rua control-groups robots` |
| Python | `await client.list_workspaces()` | `await client.list_robots()` |
| TypeScript | `await api.listWorkspaces()` | `await api.listRobots()` |
| Rust | `api.list_workspaces().await?` | `api.list_robots().await?` |

In TypeScript, `api` is `createRuaApi(apiUrl, { bearerToken })`. In Rust, it
is `RuaApi::open(api_url, token)?`. Each robot reports its `workspace_id`.
Choose a robot by its ID, your alias for it or its location. With exactly
one robot available, the SDKs and CLI use it automatically. Every robot
operation is served at `/v1/robots/{robot_id}`.

Each robot is one controller with a stable ID. A robot with two arms
appears once. Use the controller's local roles such as `left` and `right` in
its jobs. Keep the arm's asset ID for assignments. Location names can change
when hardware moves. A personal alias belongs to one account and workspace.

Check each robot's `can_control`, `readiness`, `reservation`, feedback and
capabilities. A robot with only read-only groups can be `ready` when its
feedback is fresh. Only groups that support commands need enabling.
Missing cameras or stale feedback on one robot leave the
others discoverable. Discovery is a snapshot. Submit a job with current
control group revisions to reserve the robot. For independent robots, use a client
per robot and handle each submission and result separately. Rediscover
after a move or disconnection.

## Choose motion units in the SDK

Direct SDK calls use metres and radians on the wire. To construct a command
from explicitly chosen units, use the SDK's converters. They use the same
scales as the CLI and model tools and keep the server payload in its native
schema.

In Python, pass the converted values to a normal SDK call:

```python
from hebbian_rua import angular_radians, position_metres
from hebbian_rua.client.contract.server_api import GraspOrientation, NamedApproach

target = position_metres([200, 0, 100], unit="mm")
orientation = GraspOrientation(
    approach=NamedApproach.down,
    jaw_yaw_radians=angular_radians(90, unit="deg"),
)
# Use the converted position and orientation in the candidate supplied to preview_poses.
```

In TypeScript, use `positionMetres([200, 0, 100], "mm")` and
`angularRadians(90, "deg")`. In Rust, use
`LengthUnit::Millimetres.position_metres([200.0, 0.0, 100.0])` and
`AngleUnit::Degrees.to_radians(90.0)`. Each SDK also offers a joint array
converter and a converter to degrees for display. Angular rate conversion
keeps the time denominator. For example, degrees per second squared becomes
radians per second squared.

## Commands and outcomes

| Call | Does |
| --- | --- |
| `server.control_group(name).run_job(steps, purpose=…)` | Runs ordered motion steps for one arm. Use `JobMove` with a `JobPoseGoal` in world metres or a `JobJointsGoal` in radians, `JobGripper` for jaw motion, or `JobRehome` to return to the saved rest state. |
| `server.control_group(name).preview_poses(candidates)` | Previews independent poses without moving. Pass one or more `PosePreviewCandidate` values with unique UUIDs. Each answer is a projection or a refusal. If a candidate omits orientation, the solver chooses it. |
| `server.control_group(name).stop()` | Stop arm and gripper motion and hold with torque enabled. The agent loop stays active. |

For planned single-arm moves, the SDK also accepts `max_joint_acceleration`
and `max_joint_jerk` as optional keyword arguments. Use the same caps when
previewing a pose and check `effective_motion_limits` on the preview or move
record. See [per-move trajectory caps](control-model.md#per-move-trajectory-caps).

Motion jobs return a `JobRun`. Check `phase` for completion and `steps` for
arm-specific outcomes and details. Immediate controls such as `stop` return
a `CommandResult`. Use the same explicit orientation in preview and in a pose
goal. A gripper obstruction can stop the jaws short without proving a grasp.
See [command outcomes](control-model.md#command-outcomes).

## Reading state

`arm.state()` returns an `ControlGroupState`:

```python
snapshot = await arm.state()
snapshot.mode  # ControlGroupMode: disabled, holding, moving, faulted
snapshot.measured_joints  # radians
snapshot.tool.position  # [x, y, z] metres; `tool` is None before a pose exists
snapshot.tool.quaternion  # [x, y, z, w]
snapshot.tool.orientation  # approach, radians_from_down, jaw_yaw_radians
snapshot.gripper_opening  # 0 closed to 1 open; None without a gripper
snapshot.fault  # str or None
```

Camera frames are separate: `await server.camera_names()` and
`(await server.camera_jpeg(name)).jpeg`. Frames and state are not time-synchronized.

## Run a job

Use a job when the robot should complete several ordered steps before
your application makes its next decision. A normal submission compiles
automatically. To inspect a job before running, use the
[explicit compilation workflow](control-model.md#compile-before-running).

With the arm named `arm` enabled, submit two joint targets from Python:

```python
import asyncio

from hebbian_rua.client.contract.server_api import Job, JobJointsGoal, JobMove, JobStep
from hebbian_rua.client.rua_client import RuaClient


async def main():
    source = Job(
        steps=[
            JobStep(
                control_groups={
                    "arm": JobMove(
                        goal=JobJointsGoal(joints=[0.1, 0, 0, 0, 0]),
                        gripper_opening=1.0,
                    )
                }
            ),
            JobStep(
                control_groups={
                    "arm": JobMove(goal=JobJointsGoal(joints=[0.0, 0, 0, 0, 0]))
                }
            ),
        ]
    )
    async with RuaClient() as server, server.session():
        execution = await server.start_job_execution(
            source, purpose="Open the gripper and return to the reference pose."
        )
        result = await execution.wait()
        print(result.phase, result.steps)


asyncio.run(main())
```

Use joint positions that are appropriate for your arm and workspace. A completed
job reports `completed`; a stopped job explains why it stopped.

## Link jobs to agent history

Run provider loops in [Python’s `agent_task`](../hebbian_rua/client/README.md)
or [TypeScript’s `runAgentTask`](../typescript-client/README.md#write-a-model-loop).
The SDK records the task start and finish and attaches the task ID to jobs
started by its robot tools. Record each model turn and tool result with
`task.record(event)`. Save the provider’s tool-call IDs and use a stable turn ID.
Record turns that finish without a tool call too.

For direct job submissions, pass the task, turn and tool-call IDs as SDK request
metadata. RUA propagates an active span’s W3C trace context at dispatch.
Supply a `trace` field to override the active span.

```python
from hebbian_rua import JobTraceContext

metadata = JobTraceContext(
    task_id=task_id, turn_id=turn_id, tool_call_id=model_tool_call.id
)

execution = await server.start_job_execution(
    job, purpose="Lift the part", trace_context=metadata
)
```

In a Python tool handler, you can scope metadata to the dispatch block.

```python
from hebbian_rua import jobs_traced_with

with jobs_traced_with(metadata):
    execution = await server.start_job_execution(job, purpose="Lift the part")
```

```typescript
import { trace } from "@opentelemetry/api";

const tracer = trace.getTracer("robot-app");
const execution = await tracer.startActiveSpan("run_job", async (span) => {
  try {
    return await connection.startJobExecution(job, "Lift the part", undefined, {
      traceContext: {
        task_id: taskId,
        turn_id: turnId,
        tool_call_id: modelToolCall.id,
      },
    });
  } finally {
    span.end();
  }
});
```

Configure an OpenTelemetry provider and context manager if your app uses
tracing. Compiled jobs and continuations accept the same metadata. A job
submitted without it still gets an execution trace and can be inspected on
its own.

## With a model: four pieces

Use [`RobotTools(server, control_group_name, camera_names)`](../hebbian_rua/client/llm/robot_tools.py)
with a provider adapter or dispatch calls yourself. The server applies the
same motion checks to both.

| Task | Python call | Result |
| --- | --- | --- |
| Build a prompt | `await robot.context()` | Robot facts and conventions |
| Observe | `await robot.observe()` | Text, camera images and arm revisions |
| Describe tools | `robot.tools` | Names, descriptions and JSON parameter schemas |
| Run a turn | `await robot.execute(calls, expected_revisions=observation.revisions)` | One `RobotToolResult` per `RobotToolCall`, in input order |

### Use a provider adapter

1. Supply the adapter's `.tools` and send the model `observation.message`
   from `observation = await adapter.observe(wait_for_recovery=True)`.
2. Set `turn = await adapter.execute(response, expected_revisions=observation.revisions)`.
   Stop if `turn.should_stop` is true or `turn.results` is empty. With a custom
   dispatcher, stop on any result's `halt` or `interrupted` flag.
3. Append `turn.messages` to a local transcript or send them with the
   provider's continuation ID or thread. The
   [Python example](../examples/python/agent_quickstart.py) shows all three
   provider-managed conversations, including OpenAI compaction.

| Provider API | Adapter in `hebbian_rua.client.llm` |
| --- | --- |
| OpenAI Responses | [`openai.OpenAIRobotTools`](../hebbian_rua/client/llm/openai.py), with `include_model_output=False` on `execute` for stored responses |
| Claude Message Threads | [`anthropic.AnthropicThreadRobotTools`](../hebbian_rua/client/llm/anthropic.py) |
| Gemini Interactions | [`gemini.GeminiInteractionRobotTools`](../hebbian_rua/client/llm/gemini.py) |

An interruption invalidates the old observation. For a custom single-arm
loop, use `capture, revision = await capture_when_ready(robot)` from
[`hebbian_rua.client.llm.recovery`](../hebbian_rua/client/llm/recovery.py).
Pass `expected_revision=revision` on execution. TypeScript's
`robot.observeWhenReady()` returns the capture and arm revisions. After a
`stale_revision` refusal, observe again before planning the next action.

### Choose tools and actions

The default tools are `run_job`, `preview_pose`, `stop` and `observe_robot`.
A single-arm job supports pose, joint and gripper actions, with
[optional move timing](control-model.md#optional-move-timing).
The [Python agent](../examples/python/README.md#run-an-agent) and the
[TypeScript agent](../examples/typescript/agent/README.md#choose-control-groups)
add `finish`. They use pose goals where available and joint angles for
joint-only groups. Each offers gripper targets only when the selected
group can command its gripper. The Python agent selects one group, and the
TypeScript agent can also coordinate several.

To exclude joint actions from a custom Python loop, apply a filter to both
the advertised schema and the argument parser.

```python
from hebbian_rua import RobotTools, filter_job_actions

robot = RobotTools(server, "arm").map_tools(
    filter_job_actions(lambda action: action != "joints")
)
```

- `map_tools` applies transformations in order, preserving the returned tool
  order. Each view shares the connection and [output formatter](model-output.md#your-own-formatter)
  and leaves the original unchanged. TypeScript has `mapTools` and
  `filterJobActions`. Rust's `map_tools` takes an owned `FnOnce`.
- To add the standalone rehome tool, select from
  `all_robot_tool_capabilities()` (`allRobotToolCapabilities()` in TypeScript).
  The catalog leaves direct SDK methods available. Model speeds use degrees
  per second and are capped by the profile. SDK calls use SI units.

### Compose control groups in one job

For an arm and a turntable on the same robot, build the `run_job` schema
from the robot description. The model can give the arm a tool pose and
the turntable a joint angle in [one step](control-model.md#jobs).

```python
from hebbian_rua import NamedControlGroupJob, RobotToolConfiguration, RobotTools

groups = (await server.describe_robot()).control_groups
scope = NamedControlGroupJob.from_capabilities(groups)
robot = RobotTools(server, "arm", configuration=RobotToolConfiguration(job_scope=scope))
```

The schema and input checks use each group's supported actions and joint
order. Read-only groups stay visible in observations. In a named scope,
`preview_pose`, `stop` and `rehome` require a `control_group` chosen from
the groups that support that operation. To restrict a
group further, pass a mapping such as
`NamedControlGroupJob({"arm": JobTarget(groups["arm"], frozenset({"pose"}))})`.
For a single group use `SingleControlGroupJob(JobTarget(groups["arm"]))`.
The equivalents are [TypeScript targets](../typescript-client/README.md#write-a-model-loop)
and Rust's `JobScope::NamedTargets`.

## Let a model query saved history

Custom loops can register the experimental history tool alongside robot
tools. Agents have successfully used history to inform a run, but model
behavior varies in when they search and how they use the results. The tool
queries live history through the connected server.

The Python example below shows how to register and dispatch calls. See the
[TypeScript](../typescript-client/README.md#optional-history-tool) and
[Rust](../sdk/README.md#optional-history-tool) guides for equivalent examples.

```python
from hebbian_rua import HistoryTool, RobotToolCall

history = HistoryTool(server)
tool_specs = [*robot.tools, history.spec]


async def execute_call(call: RobotToolCall):
    if call.name == history.spec.name:
        return await history.execute(call)
    return await robot.execute_one(call, expected_revisions=observation.revisions)
```

If your loop dispatches calls in batches, route history calls to
`history.execute` and pass the remaining calls to your existing robot dispatcher.
For a repeated prompt such as “Lift the part clear of the tray”, the model can
call `query_history` with `{"search": {"text": "part tray"}}`, compare the
returned task descriptions with the prompt, and search again with
`{"search": {"task_id": "…"}}`. A call with `{"run_id": "…"}` reads a job's
trace, including its steps and outcome. Use fresh observations before making
motion decisions based on saved runs.

## Host your application

Run your loop where it can reach the server, with its own model credentials
if needed. A custom planner submits targets through the API. The server and
controller own motion from admission through execution. See [control limits](control-model.md) and the
[simulator interface](simulators.md) for the plant boundary.

For a browser application, proxy server and recording routes through the
application's origin. The server API has no configurable browser CORS policy
and assumes a trusted network.

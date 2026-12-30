# Control model

Cloud and self-hosted servers use the same job API. Clients can read state
and camera snapshots while a job runs.

## Job ownership

Each named **control group** is a target for feedback and commands.
An accepted job reserves all its control groups until the run ends. Competing
jobs and direct motion commands on those groups receive a busy refusal. The server
monitors any cameras marked as required throughout the run.

Disconnecting a client leaves accepted batch jobs running. Keep the job ID to
[inspect or cancel the run](reference.md#durable-job-runs) after reconnecting.
Stopping a participating group also interrupts the job. Pass its revision from your last
observation to prevent a command based on state from before an interruption.

Check the [joint limits and protective stops](control-invariants.md).
On an SO-101, [calibrate each arm](so101-calibration.md). Verify physical workspace
clearance separately before motion.

## Batch and interactive jobs

Each run has one mode. Batch jobs execute a plan supplied up front. Interactive
jobs follow the latest tool pose on one arm and require pose support.
Both modes reserve their control groups automatically
and share job history, recording, cancellation and controller limits. The server
keeps the interactive run and its outcome in history. Individual target updates
are transient. An interactive job has no compiled plan or waypoint detours.

Connect and enable the arm first. For a batch job, use
`rua job run steps.json --purpose "Inspect the part"`. For interactive input:

```sh
rua job run --interactive --control-group left
```

The CLI prints the run ID to stderr. Enter one native tool pose per line in
metres, such as `{"position":[0.20,0.02,0.15],"orientation":null}`. A pose can
move the arm immediately. Use coordinates appropriate to your workspace.
Type `hold` to brake while retaining control. Type `finish` or close stdin to
finish and release the arm. Ctrl+C requests cancellation.

Use `rua job inspect ID` or `rua job cancel ID` from another shell. To take over,
use `rua job run --interactive --control-group left --takeover ID`. This cancels the
specified run, including any other arms in that run, waits for its outcome,
then requests a new job. Another client can acquire the arm in between.
No other run is automatically canceled. Give independent agents distinct
[named connections](sessions.md#share-one-cli-connection).

- TypeScript exposes `client.startInteractiveJob({ controlGroup, expectedRevision, onError })`.
  Call `job.update(target)` on fresh input, `await job.hold()` between gestures
  and `await job.finish()` to release. Only the newest unsent target is retained.
- Rust exposes `client.start_interactive_job(control_group, revision, None).await?`.
  Await updates, holds and finish. Use `job.run` for status and cancellation.
- Python exposes `async with client.control_group(name).interactive_job() as job`.
  Await `job.update(target)` and `job.hold()`. Exit to finish.

Both modes use `POST /job-runs`. For interactive jobs, set the program kind to
`interactive`, include `control_group` and supply its observed revision in
`expected_revisions`. Only IK controllers accept a `max_joint_speed` override.
Send `target`, `hold` or `finish` to `POST /job-runs/{id}/input` on the same
connection. Targets and holds use increasing sequence numbers starting at one.
Target acceptance does not guarantee arrival. Wait for run completion after
finish. Input silence initiates a hold before the controller watchdog expires.
Losing the owning connection ends the job. A stopped job never resumes on its own.

## Command outcomes

An admission refusal leaves that request unapplied. For an admitted command,
the record carries the outcome and the state achieved where available. Check
the outcome and limit details before deciding what to do next.

Command records carry `accepted_unix_nano` and terminal phases carry
`finished_unix_nano`. Each control group carries `sampled_unix_nano` while its
feedback is live. The field is null before the first measurement, during a
disconnect or after feedback expires. Treat any retained angles as diagnostic
history in those cases. Timestamps use decimal strings of nanoseconds since the Unix epoch.
Compare their integer values when ordering events.

The record's `command.kind` identifies the target or control action.
Its `phase.kind` distinguishes `pending`, `not_started`, `finished`, and
`outcome_unknown`. Only a finished command can carry end measurements.
For a command issued before a controller disconnect, check the phase before
using its result to plan another action. A combined arm-and-gripper step keeps
one record per resource, so each has its own outcome.

| Outcome | Meaning |
| --- | --- |
| `completed` | The planned motion finished. A limited plan can finish at an adjusted target. |
| `stopped_short` | The arm did not stay within the target tolerance for the required dwell before the settle deadline. Inspect the achieved pose and remaining errors. |
| `stopped` or `superseded` | A stop ended the command, or a new move replaced it while settling. |
| `tripped` or `timed_out` | A protective check or deadline ended the motion. Inspect state before retrying. |
| `faulted`, `interrupted` or `failed` | A fault, lost feedback or execution failure ended the command. Inspect the record and recover before continuing. |

A gripper that stops short may have contacted something. Use camera and state
feedback to assess the grasp. `stop` brakes motion and holds with torque
enabled. `disable` stops the arm, returns it home and removes torque. If the arm
cannot get home, it stays powered and the command is refused. With
`immediately`, `disable` removes torque where the arm is, so support the arm
first. A stop ends an affected job
while the application still owns its agent loop.

Planned joint and IK motion allows time for the trajectory and tracking speed reductions
before settling starts. If a trajectory section exceeds its deadline, the
controller brakes to a hold and reports `timed_out`. The bundled SO-101 profile
allows two seconds for settling once the reference stops. When that deadline
expires before the dwell completes, the arm holds at the measured pose and
reports `stopped_short`.

## Jobs

A job contains ordered steps. Each step maps one or more control group
names to actions in `control_groups`.
The runtime prepares the whole step from current feedback before submitting it
for coordinated admission. It waits for outcomes before starting the next step.
A stop, failed or limited action, or interruption can end execution early.

Choose a joint target for a set of rotary joints or a Cartesian pose for a
group with a tool frame and pose control. A simple jaw accepts
`gripper_opening` from 0 (closed) to 1 (open), alone or alongside a move.
For an articulated hand, expose its independently controlled finger joints
in the profile's joint order. Describe each finger in the profile so the
agent can interpret the angles.

Groups with a [command space](controller.md#calibrated-commands) accept a
direct `goal` with profile limits. They stop in place on disable and have no
rehome, waypoints, timing or per-move overrides.

| Goal in `run_job` and default CLI units | Meaning |
| --- | --- |
| `{"forward_mm":100,"left_mm":0,"yaw_degrees":90}` | On a holonomic base, translate in the starting heading and turn left 90°. Native `planar` uses `forward_meters`, `left_meters` and `yaw_radians`. |
| `{"scalar":0.25}` | Move one quarter of the way from the calibrated zero to one. |
| `{"binary":true}` | Move to the on position. Use `false` for off. |

For [straight-or-turn bases](controller.md#calibrated-commands), use separate
steps for driving and turning. Set `left_mm` to zero in both.

A joint or pose move has a required `goal` and optional `waypoints`. The group passes through
the waypoints in order and settles at the goal. A step-level `gripper_opening`
begins with the move. An opening attached to a waypoint begins as the arm passes
that configuration. The controller checks measured joint error at the crossing
and records the checkpoint. Physical jaw travel takes time.

The single-arm `run_job` tool takes a nonblank `purpose` and a list of
`steps`. This example opens the gripper at the waypoint. It assumes the
starting pan angle is below 10 degrees.

```json tool=run_job
{
  "purpose": "Open the gripper while moving to the inspection pose.",
  "steps": [{
    "waypoints": [{
      "at": {"joints_degrees": [10, -30, 30, 0, 0]},
      "gripper_opening": 0.8
    }],
    "goal": {"joints_degrees": [20, -30, 30, 0, 0]}
  }]
}
```

The server resolves Cartesian poses to joints and checks the generated
joint-space trajectory before execution. Continuous moves support one
joint-only or IK control group per step. Use separate goal steps wherever the group must
stop. An earlier step can complete before a later step is refused.

Server move records report the admitted `destination_joints`
and, when available, `destination_position` and `destination_quaternion`.
The model view reports `destination_joints_degrees` and
`destination_position_mm`. A policy reach records its requested `goal_pose`.
Model-facing `goal_status` indicates whether the move reached its goal or was
limited or interrupted.

### Optional move timing

Set `at_seconds` alongside `goal` to request a minimum duration for a move
by one joint-only or IK control group. For a continuous move, also set `at_seconds` beside
each waypoint's `at`. These are times from the start of the same step. They
must be finite and non-negative and increase strictly from waypoint to goal.
Omit all times for the default motion.

This example uses `run_job`. The [CLI example](../cli/README.md#timed-jobs)
uses a named arm and passes `--purpose` separately.

```json tool=run_job
{
  "purpose": "Reach the inspection pose in at least 2.5 seconds.",
  "steps": [{
    "waypoints": [{
      "at": {"joints_degrees": [10, -30, 30, 0, 0]},
      "at_seconds": 1.2
    }],
    "goal": {"joints_degrees": [20, -30, 30, 0, 0]},
    "at_seconds": 2.5
  }]
}
```

This requests at least 1.2 seconds for the first section and at least 1.3
seconds for the second. Each section takes as long as its motion limits
require. A late section shifts later arrivals by the same delay. The controller
advances the reference in control cycles and the physical arm can lag behind.
The arm settles at the goal before the next step starts with its own clock.

Use moving waypoints. When the planned arm would come to a stop at intermediate waypoints,
the preparation failure's
`phase.failure.stop_required_waypoint_indices` lists every such waypoint in
ascending order. The indices are zero-based within the failed arm's
`waypoints` array. Turn each listed waypoint into the goal of its own
step and keep the intervening waypoints in order. For timed moves, express
each arrival relative to the start of its new step. Move a gripper command
at a split waypoint to the start of the following step, or give it a
separate step if it must finish before that move.

Resubmit the revised steps for validation. The server replans and checks
each step from measured state before admitting it. If earlier steps already
ran, [continue the execution](#continue-a-finished-execution) from the failed
step. A positive duration on a direct move requires joint travel. Timing is
available for planned moves in single-arm steps.

### Per-move trajectory caps

Single-group joint and IK moves accept optional joint speed, acceleration, and jerk caps.
In a job, put these fields on the arm's move alongside `goal`
and `waypoints`.

| Cap | Model tools and default CLI JSON | Native RUA JSON (`--input-native`) |
| --- | --- | --- |
| Speed | `max_joint_speed_degrees_per_second` | `max_joint_speed` (rad/s) |
| Acceleration | `max_joint_acceleration_degrees_per_second_squared` | `max_joint_acceleration` (rad/s²) |
| Jerk | `max_joint_jerk_degrees_per_second_cubed` | `max_joint_jerk` (rad/s³) |

Omitted caps use the arm profile. The server clamps a speed
request to the profile ceiling and refuses acceleration or jerk above the
profile ceiling. Pose previews and completed move records report
`effective_motion_limits`. The acceleration and jerk overrides apply to planned
single-arm moves.

Run `rua job run --help` or `rua preview-pose --help`
for the supported CLI inputs in degrees or radians. In the viewer, open **Settings →
Advanced motion limits**. The browser saves these caps for planned joint and IK moves
and the agent runs it starts. Leave a field blank to use the arm profile.

## Coordinated motion

Put [several groups in one step](controller-configuration.md#drive-a-base-with-two-arms)
to start them together. A group can move, operate its gripper while
holding position, or do both. If a controller slows down to follow a
lagging joint, the whole step slows with it. Each group must settle within
its own tolerance and deadline and stay in tolerance until the last
gripper finishes.
Use one controller with planned trajectories, known mounts, collision
geometry and fresh feedback. Keep waypoints, timing, acceleration and
jerk overrides in single-group steps.

The [geometry checks](control-invariants.md#geometry-guards) cover modeled
parts on that controller, including stationary sibling clearance pre-checks for
coordinated steps, single-group planned moves, direct planned moves, and IK
pose previews. Verify workspace clearance separately, including the path of a
moving chassis.

## Compile before running

Normal submissions compile automatically. To inspect a program without
reserving or moving any arms, use `server.compile_job(source)`. The compiler
checks up to 1,024 steps for arm ownership, joint bounds, motion limits,
gripper availability and synchronized-step restrictions. It reports independent
problems together. This example uses a connected Python client named `server`.

```python
from hebbian_rua.client.contract.server_api import Job, JobCompiled, JobGripper, JobStep

source = Job(steps=[JobStep(control_groups={"arm": JobGripper(gripper_opening=0.8)})])
outcome = await server.compile_job(source)
if not isinstance(outcome, JobCompiled):
    raise ValueError(outcome.diagnostics)
print(outcome.artifact.compiled)
```

The compilation ID hashes the source, arm targets, compiler version and schema
version. Identical compilations reuse the artifact. Retrieve it with
`await server.inspect_compiled_job(compilation_id)`. Unknown or expired IDs
return HTTP 404. The [artifact store](../server-core/src/runtime/compiled_jobs.rs)
retains up to 128 inspection artifacts and 128 automatic compilations.
Artifacts in active use are protected from eviction.

### Run a compiled job

Compilation can succeed with torque off. To run the example, first check
gripper clearance, keep the power cutoff accessible and supervise the arm.
[Connect](sessions.md), enable it with `await server.control_group("arm").enable()` and check that the returned
result has `completed` set to true before proceeding.

```python
execution = await server.start_compiled_job_execution(
    outcome.artifact.compilation_id,
    purpose="Set the gripper opening for pickup.",
)
print(execution.id)
result = await execution.wait()
print(result.phase)
```

Each new execution starts at step zero and undergoes live admission checks.
Pass `expected_revisions` at execution time to reject a run if an observed
arm's revision has changed. Use `await execution.status()` or
`await execution.cancel()` and save `execution.id` for [recovery](reference.md#durable-job-runs).

For a stopped run, inspect the step and `stage` in `phase.failure` alongside
the actual command records. Preparation failures identify the arm. Known
refusals preserve the reason. A controller disconnect can leave a step that
was already sent without a reply (`admission_unknown`). Treat that step as
possibly attempted. See the [failure types](../contracts/src/execution/job.rs).

### Save and import a compilation

After a successful compile, save the artifact beside a recording or in your
own store. Import recompiles the saved source against the current server's
targets and compiler. Review the new result before requesting execution.

```python
from pathlib import Path
from hebbian_rua.client.contract.server_api import CompiledJob

artifact_path = Path("compilation.json")
artifact_path.write_text(outcome.artifact.model_dump_json(indent=2))
saved = CompiledJob.model_validate_json(artifact_path.read_text())
imported = await server.import_compiled_job(saved)
```

Run this after the successful-compilation branch above. Import requires the current
schema version (7) and recompiles the saved source against this server. The
imported result has the digest for the current compiler and target
configuration. Execution remains an explicit request.

### Continue a finished execution

Use `server.continue_job_execution(prior_job_run_id, remaining, purpose="Finish the placement")` in
Python or `connection.continueJobExecution(priorJobRunId, remaining, "Finish the placement")` in
TypeScript. Supply the complete program for the new run and any revision
fences or required cameras through the execution options. The server compiles
the new program against current configuration and starts it at step zero.

The parent must be terminal. The new run records its parent ID and the number
of parent steps that reached or may have reached the controller. These fields
describe lineage. The new run has its own source, step numbers, and outcomes.
If the parent outcome is uncertain, inspect the available evidence, observe
every arm in the new job, and pass each observed revision. The server checks
the revisions against live state before admitting the run.

To continue from a retained compilation, compile the complete new program and
pass `prior_job_run_id` to `server.start_compiled_job_execution` in Python.
The Rust and TypeScript SDKs accept the same parent ID. The CLI accepts
`--prior-job-run` when running a compilation.

Explicit compile and import requests save a `compilation.json` inspection file.
Executions of these compilations save records and per-step preparation and
timing snapshots under the
[temporary workspace](../server-core/src/runtime/artifact_workspace.rs).
Preparation snapshots identify the compilation, run, step, and planned arms.
Check the execution record for admission and completion. Export the inspection JSON or
copy the workspace beside your recording for longer retention.

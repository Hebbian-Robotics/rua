# Control model

The server manages robot state and runs accepted motion jobs through
completion, cancellation, or a safety stop. Cloud and self-hosted servers
use the same job API. Clients can read state and camera snapshots during a run.

See [control invariants and failure responses](control-invariants.md) for the
Rust admission guarantees and the controller's handling of invalid inputs.

## Job ownership

The server reserves each arm named by an active job and releases it when the
run ends. A disconnect leaves accepted work running. Keep the job ID to read
its outcome or explicitly cancel it after reconnecting. When required cameras
are declared on submission, the server monitors them throughout the run.

In Python, use `server.arm(...)` for state, immediate controls and one-step
motion jobs. Check the resulting outcome before continuing.

The server enforces configured joint limits and protective stops. These checks
require per-arm calibration and do not establish physical workspace clearance.
See [SO-101 calibration](so101-calibration.md) before operating a physical arm, and the
[Python example](../examples/python/hello_robot.py) for a small control program.

## Command outcomes

An admission refusal leaves that request unapplied. For an admitted command,
the record carries the outcome and the state achieved where available. Check
the outcome and limit details before deciding what to do next.

Command records carry `accepted_unix_nano` and terminal phases carry
`finished_unix_nano`. Arm state carries `sampled_unix_nano` when feedback is
available. These fields use decimal strings of nanoseconds since the Unix epoch.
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
enabled. `disable` removes torque. A stop ends an affected job
while the application still owns its agent loop.

Planned IK motion allows time for the trajectory and tracking speed reductions
before settling starts. If a trajectory section exceeds its deadline, the
controller brakes to a hold and reports `timed_out`. The bundled SO-101 profile
allows two seconds for settling once the reference stops. When that deadline
expires before the dwell completes, the arm holds at the measured pose and
reports `stopped_short`.

## Jobs

A job contains ordered steps with actions for one or more arms.
The runtime prepares the whole step from current feedback before submitting it
for coordinated admission. It waits for outcomes before starting the next step.
A stop, failed or limited action, or interruption can end execution early.

A move has a required `goal` and optional `waypoints`. The arm passes through
the waypoints, in order, and settles at the goal. A step-level `gripper_opening`
begins with the move. An opening attached to a waypoint begins as the arm passes
that configuration. The controller checks measured joint error at the crossing
and records the checkpoint. Physical jaw travel takes time.

For example, this single-arm model tool call assumes the arm starts at smaller
pan angles than the waypoint. Model joint angles are in degrees.

```json
{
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
joint-space trajectory before execution. Continuous moves currently support
one IK-controlled arm per step. If the solver needs to stop at a waypoint,
use two steps so the arm can settle there. A direct move needs only `goal`.

Use separate goal steps for a sequence of stops. The server prepares each
step from current feedback, so an earlier step can complete before a later
step is refused. Server move records report the admitted `destination_joints`
and, when available, `destination_position` and `destination_quaternion`.
The model view reports `destination_joints_degrees` and
`destination_position_mm`. A policy reach records its requested `goal_pose`.
Model-facing `goal_status` indicates whether the move reached its goal or was
limited or interrupted.

On acceptance the server reserves the job's arms until the run ends.
A competing job or direct motion command receives a busy refusal on those arms.
The client can close its connection and return later to inspect the run by ID.
Use job cancellation or an arm stop to interrupt execution. Controller
disconnects and safety interlocks still fence motion. An expected arm revision
fences a request based on observations from before an interruption.

### Optional move timing

Set `at_seconds` alongside `goal` to request a minimum duration for a move
by one IK-controlled arm. For a continuous move, also set `at_seconds` beside
each waypoint's `at`. These are times from the start of the same step. They
must be finite and non-negative and increase strictly from waypoint to goal.
Omit all times for the default motion.

This example uses the single-arm model tool. For a JSON file you can pass to
`hebbian-rua job run`, see the [CLI example](../cli/README.md#timed-jobs).

```json
{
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

Single-arm IK moves accept optional joint speed, acceleration, and jerk caps.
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

Use `--speed-degrees-per-second`, `--acceleration-degrees-per-second-squared`,
and `--jerk-degrees-per-second-cubed` with the CLI's `move-joints`, `move-pose`,
or `preview-pose` commands. For radians, use `--speed-radians-per-second`,
`--acceleration-radians-per-second-squared`, and
`--jerk-radians-per-second-cubed`. In the viewer, open **Settings →
Advanced motion limits**. The browser saves these caps for planned IK moves
and the agent runs it starts. Manual dragging in Follow mode also uses the
saved speed cap, or the arm profile default when the field is blank.

## Coordinated arm clearance

Before admitting a step with two or more arms, the server checks the
synchronized joint paths of its participating arms off the motor control
thread. Admission verifies that the checked paths still match the current hold
poses and modeled jaw angles. Each arm needs a configured
base pose, collision geometry and jaw feedback if it has a modeled gripper.
Use planned trajectories for multi-arm steps and move each jaw in a separate
step from the arm trajectories and other jaws. The check allows up to 3 mm of
modeled overlap. Verify clearance from arms outside the step and objects in the
workspace.

See [geometry guards](control-invariants.md#geometry-guards) for the scope and timing of collision checks.

## Compile before running

Normal job submissions compile automatically. To inspect a
job before reserving the arms, call `server.compile_job(source)`.
Compilation checks up to 1,024 ordered steps and reports independent static
problems together. It checks arm ownership, joint bounds, motion limits,
gripper availability and synchronized-step restrictions. The compiled program
distinguishes a single-arm action from a synchronized group of planned moves.
The runtime captures one feedback sample per participating arm before planning
the step.

```python
from hebbian_rua.client.contract.server_api import (
    JobGripper,
    Job,
    JobStep,
    JobCompiled,
)

source = Job(steps=[JobStep(arms={"arm": JobGripper(gripper_opening=0.8)})])
outcome = await server.compile_job(source)
if isinstance(outcome, JobCompiled):
    print(outcome.artifact.compiled)
    execution = await server.start_compiled_job_execution(
        outcome.artifact.compilation_id,
        purpose="Set the gripper opening for pickup.",
    )
    result = await execution.wait()
    print(result.phase)
else:
    print(outcome.diagnostics)
```

The `JobRunHandle` uses the same job ID for status, wait and cancellation
after reconnecting, including after a server restart.

Enable the arm with `server.arm("arm").enable()` and check its outcome
before running. Compilation can succeed
while an arm is disabled. Execution requires enablement and live admission checks. `inspect_compiled_job(compilation_id)` retrieves a retained
artifact; an unknown or expired artifact returns HTTP 404. The server retains
up to 128 compilations in memory, preserving those used by active executions.
A compilation ID is a digest of the schema version, compiler version,
referenced arm targets, and canonical source. Identical compiles reuse the
retained artifact. The source job contains only program steps. Supply revision
fences on the execution request when a
run must use the arm revisions from an earlier observation.

A completed or stopped execution includes its `compilation_id`, requested steps
and actual command records. Starting the compiled job again creates a new
execution beginning at its first step. Inspecting an artifact never moves
hardware.

Clients see `stopping` while the server stops the reserved arms and settles
the command records. A stopped result carries the source step and typed
`stage` in `phase.failure`. The stages are `preparation`, `dispatch_not_started`, `admission`, `admission_unknown`,
`execution`, `cancellation`,
`authority` or `runtime`. Preparation failures also identify the arm; preparation
and known admission refusals preserve the server rejection reason.
`admission_unknown` means the controller may have acted before the server
could record conclusive evidence. The possibly attempted step counts toward
the parent boundary recorded by a continuation.
After a controller disconnects, the server refuses steps still queued for
transmission and reports steps handed to the connection without a valid reply
as `admission_unknown`.
Structural compilation rejection remains separate in compilation diagnostics.

The inspection object is also the portable compilation export. Save its JSON
beside a recording or in your own artifact store, then load it through the typed
contract:

```python
from pathlib import Path
from hebbian_rua.client.contract.server_api import CompiledJob

artifact_path = Path("compilation.json")
artifact_path.write_text(outcome.artifact.model_dump_json(indent=2))
saved = CompiledJob.model_validate_json(artifact_path.read_text())
imported = await server.import_compiled_job(saved)
```

Run this after the successful-compilation branch above. Import accepts schema
version 6 and always recompiles the saved source against this server. The
imported result has the digest for the current compiler and target
configuration. Execution remains an explicit request.

### Continue a finished execution

Use `server.continue_job_execution(prior_job_run_id, remaining, purpose="Finish the placement")` in
Python or `connection.continueJobExecution(priorJobRunId, remaining, "Finish the placement")` in
TypeScript. Supply the complete program for the new run and any revision
fences or required cameras through the execution options. The server compiles
the new program against current configuration and starts it at step zero.
Submit through `POST /job-runs` with the current `server_instance_id` and
`program.kind` set to `continue`. The same endpoint accepts `source` and
`compiled` programs with the same execution options. Immediate power, fault
recovery, and stop requests use `POST /commands`.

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
[temporary workspace](../server-core/src/server_api/artifact_workspace.rs).
Preparation snapshots identify the compilation, run, step, and planned arms.
Check the execution record for admission and completion. Export the inspection JSON or
copy the workspace beside your recording for longer retention.

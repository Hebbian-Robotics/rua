# Runtime invariants and failure responses

The controller checks a plan's structure, admits it against the current arm
state, and checks live feedback during execution. See the
[control model](control-model.md) for job ownership and command behavior.

## Plan guarantees

The [path validator](../controller/src/corner_path.rs) checks that a joint
path has finite values, continuous sections and valid timing and speed.
[Motion admission](../controller/src/control_group/motion_admission.rs) checks arm
limits after rebasing to the current hold or settling pose. The measured start
can use the profile's recovery tolerance. Commanded destinations and subsequent
corners must stay within the joint bounds.

A coordinated step is admitted as a group. If any resource is refused, none of
the step's commands are applied. The
[control loop](../controller/src/control_loop/mod.rs) checks live tracking and
setpoints throughout execution. If any member’s setpoint write goes
unconfirmed, the group stops and requires a new command.

A stop or disable advances the arm’s fencing token under the server’s motion
authority before enqueueing the interrupt. The controller remembers each arm’s
highest token and rejects a step if any arm carries an older token. Grouped
steps check every token before committing any arm, including after the
clearance worker finishes. The controller continues to check numeric limits,
trajectory structure, and live measured state at admission.

The server records new control request IDs before forwarding their commands.
If a ledger write fails, the server interlocks all arms and queues an
independent stop. A successful write for a new request clears the interlock.
Interrupted jobs still require explicit continuation.

## Geometry guards

Collision checks, including the table surface guard, are best effort. They
depend on configured geometry, calibration, and available feedback.
Modeled overlap does not measure physical contact or force. Check physical
clearance from objects and arms outside a coordinated step.

The [planner](../controller/src/planning/mod.rs) checks paths against
configured geometry off the motor control thread. The motor loop applies
[setpoint guards](../controller/src/motion_guards.rs) before commanding the
arm. Per-cycle checks must fit within the control loop's timing budget. See
[coordinated motion](control-model.md#coordinated-motion).

### Self-contact

The [self-collision guard](../controller/src/self_collision.rs) checks modeled
links. For a planned single-arm path, Parry queries and bounds on link travel
check clearance between samples. Waypoint checks use each joint's generated
speed in each section. A preview can stop at the last confirmed clear point
or refuse a path from a colliding start. Check the model and calibration before changing
[profile settings](../server/src/profile/mod.rs) for overlap and excluded
link pairs.

### Same-controller arm clearance

Before admitting a synchronized step, the [clearance check](../robot-geometry/src/self_collision/grouped.rs)
bounds link travel over the shared path and each jaw's independent range.
It includes stationary siblings with usable feedback (including disabled arms
with fresh valid feedback and modeled jaw angles where required) and refuses the
step if that set changes during the check or the check exceeds its budget.
Single-group planned moves, direct planned moves, and IK pose previews run the
same 3 mm modeled penetration check off the motor control thread against
stationary siblings on the same controller, naming both arms on refusal.
Continuous moves use the executed curve and per-joint speed bounds, including
when a joint reverses. Rehome checks travel across the opening range from the
measured jaw angle to the requested release because release can stop short.
With a valid stationary sibling, a configured, modeled moving jaw requires
finite feedback for planned moves and IK previews.
Before committing a direct move or an action step, the controller rechecks
stationary feedback against the range verified by the clearance worker.
The worker bounds drift for every joint, including the jaw. It allows up to
one 12-bit encoder tick per joint when clearance permits. For close passes it
can limit the sum of absolute changes per sibling to one tick or require an
unchanged pose. Siblings that are moving, busy, or missing fresh
valid feedback are skipped. Mounts share one chassis frame, so its rigid motion
leaves relative clearances unchanged.

For groups with collision geometry and configured base poses, the
[control loop](../controller/src/control_loop/inter_group.rs) checks the next
joint target against sibling arms' poses measured in the same cycle. It ends
the affected move and writes a hold at the measured joint position when
modeled penetration exceeds 3 mm. A synchronized move uses the existing
group stop behavior.

Before writing any arm setpoints for a cycle, the loop also checks candidate
targets for each pair of arms moving in that cycle. A target pair with modeled
penetration over 3 mm trips both affected moves and writes measured-position
holds. The checks use measured jaw positions where the geometry includes them.
Targets are checked at their endpoints, not along the path between feedback
samples.

Both checks share one tenth of the nominal cycle period. If required feedback
is unavailable or stale, the loop skips that pair and continues checking the
others. Once the budget is spent, the loop skips the rest of the checks for that
cycle. A geometry operation already in progress runs to completion. Normal
writes continue for moves skipped for either reason, and the loop counts
feedback misses per pair and budget misses per cycle. If a geometry query
returns an error, the affected moves end with measured-position holds and the
loop counts the geometry error separately.

### Table surface guard

Set the table height relative to the arm base. Verify that plane against the
physical setup, especially on a raised mount. The
[surface guard](../controller/src/surface_guard.rs) checks the lowest modeled
geometry, including the gripper and camera assembly. It blocks further
descent below the configured boundary and allows upward recovery. See the
[SO-101 profile](https://github.com/Hebbian-Robotics/so101/blob/main/rua/profiles/so101-common.toml) for an example configuration.

## Failure responses

| Condition | Response |
| --- | --- |
| Invalid or inadmissible command | Refuse the submission and preserve existing targets. |
| Protective trip with trusted feedback | Stop the affected motion and hold. |
| Missing or malformed feedback | Preserve the last trusted sample. For an energized group, verify a hold or require operator recovery. A group that lost feedback while disabled stays disconnected until a new control cycle validates a measurement. |
| Hard motor fault | Release torque where appropriate. An unsupported arm can fall. |
| Controller loss | Keep the server available for inspection. On Unix hardware controllers, the independent guard can supervise a hold and release if required. The ESP32-S3 firmware stops sending setpoints, and powered servos can hold their last goal. |

See the [runner](../controller/src/control_loop/runner.rs),
[recovery checks](../controller/src/control_loop/recovery.rs), and
[independent guard](../controller/src/guard.rs) for the exact conditions and
actions. Tests in the [control loop module](../controller/src/control_loop/)
cover failure handling at the plant boundary.

## Simulation and replay

[Simulation](simulation.md) runs the server against a simulated plant so
commands and feedback exercise the control path. [Policy replay](../server/src/tools.rs)
feeds recorded observations and targets into the ONNX policy and reports its
actions and joint targets. [Recording playback](recording.md#export-and-playback)
lets you inspect captured telemetry and video.

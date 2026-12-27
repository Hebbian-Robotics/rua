# Robot adapter contract audit

At `41c140df`, RUA already has one controller interface,
[`Plant`](../controller/src/plant.rs). A simulator, a read-only source and
a physical device can all feed the same control loop. The gap for driver
authors is installing a new **powered hardware backend** independently.
Today that still takes native registration and a server build.

**Recommendation.** Share the description of a control group and the
validation of its measurements. Keep separate operations for reading a
sensor, advancing a simulation and commanding hardware. A single class
with optional write methods would make every sensor implement or reject
operations it can never perform.

## Trace one control group

| Integration | What the author implements | What the controller runs |
| --- | --- | --- |
| External observation | A fresh reading callback served by [`serve_observations`](../hebbian_rua/observation.py) | [`ExternalObservation`](../adapters/observation/src/lib.rs) implements `ObservationSource`. The registry wraps it in `ObservationOnlyPlant`, which refuses enable and motion. |
| External simulation | An engine loop using [`PlantConnection`](../hebbian_rua/simulator/connection.py) | [`SocketPlant`](../adapters/simulator/src/lib.rs) implements `Plant`. It sends a step and reads the result on the next feedback read. |
| SO-101 on a Unix host | A native [`ServoPlant`](../adapters/so101/src/plant.rs) over a serial bus | The [driver](../adapters/so101/src/driver.rs) wraps it in [`GuardedPlant`](../controller/src/guard.rs) and supplies a separate guard entry point. |

The [host](../server/src/run.rs) selects access for the deployed group.
The [registry](../server/src/controller_backend.rs) derives hardware access
from the backend variant. A named backend unknown to the server gets no
write access. A local stand-in or simulator can exercise the same model
with simulated writes. The profile alone cannot grant physical control.

[Motion selection](../server-core/src/runtime/compiled_jobs.rs) combines
that access with the available policy, planners and gripper. Discovery and
job compilation use the result. Keep this decision here. A driver should
report measurements and device properties without independently claiming
that the application can run a pose or joint job.

The [runner](../controller/src/control_loop/runner.rs) validates feedback
before treating it as fresh. Only the control loop issues a
`PlantWritePermit`. The permit is a Rust type local to the process. It
cannot revoke a command already queued in another process.

## What can be shared

| Fact | Observation | Simulator | Common rule |
| --- | --- | --- | --- |
| Group and joint order | The driver declares the group and supplies profile joint names. | The socket selects the group. The hello lists driven joints, including the jaw last when present. | Compare the peer against the configured order before accepting data. Preserve the separate jaw name when supplied. |
| Gripper | A declaration and optional measured angle in radians | An optional angle separate from the joint vectors | Require the configured measurement shape. Derive write access independently. |
| Joint measurements | Positions in radians, velocities in radians per second and efforts | The same three vectors under different field names | Require exactly one finite value per joint in each vector and a finite jaw angle when present. |
| Effort unit | The handshake must agree with the profile. | The [step protocol](../contracts/src/controller/sim_plant.rs) relies on the profile. | Use the configured unit. Validate a peer declaration when available. |

The [controller configuration](../controller/src/config.rs) already knows
the joint count, public names, driven joints and gripper. Derive the
expected layout from it once. Keep the peer's actual layout independent
so a reversed joint order can still fail the handshake.

The simulator's `check_state` and the observer's `read_sample_into` repeat
vector and gripper checks. Extract a pure check in the controller crate
over borrowed slices and an optional jaw angle.
Keep the simulator's initial state check and the observer's in-place decode.
Reuse the finite-vector rules in `Feedback::validate_for_cycle`, retaining
the controller's check for every native plant. The two wire protocols require
exact jaw presence. The controller currently requires a configured jaw but
also accepts an extra finite angle for a group without a gripper. Preserve
that distinction explicitly.

For Python driver authors, the reusable value is a measurement with three
vectors and an optional jaw angle. A driver can convert it into the
[generated simulator state](../hebbian_rua/simulator/contract.py) or attach
the acquisition time and optional frame ID to make an observation.
Keep the timestamp mandatory for observations. The [LIBERO worker](../examples/libero/rua_libero/protocol.py)
already separates measured values from the details of each exchange.

## What has different semantics

- **Observation.** The driver listens. The controller requests a new capture
  and checks connection ID, request ID and monotonic acquisition time within
  its [read budget](../adapters/observation/src/transport.rs). A failed
  exchange discards the connection. A shared source frame ID can correlate
  readings across groups. It gives no timing or motion authority.
- **Simulation.** The controller listens. A step carries targets, simulated
  duration and a power flag. Physics advances even while unpowered. A lost
  reply-paced plant ends the loop. For multiple groups in one scene, gather
  their steps and advance physics once. A simulation duration says nothing
  about when a motor command expires.
- **Hardware.** The controller inspects torque and health, supervises power
  with a guard, and distinguishes a disabled reconnection from recovery of
  an existing powered hold. A reconnected link cannot resume an interrupted
  job. Keep [session and recovery ownership](architecture.md#lifecycle-ownership)
  intact.

Even the two Unix sockets differ in how they bound reads. The observer
limits frame size and checks the remaining time across partial reads. The
simulator reads a line with a socket timeout per read after the handshake.
Reusing the latter for a live driver would lose the whole-request deadline.

[Plant setup](../server/src/controller_backend/setup.rs) enforces these
differences. A simulator controller requires compatible pacing across its
groups. Independent observers cannot share a controller with powered
devices. Sharing measurement code must preserve both checks.

## How to prove the next change

1. Start with the shared measurement checks. Exercise both socket protocols
   with valid samples, swapped joint names, short vectors and missing or
   unexpected jaw data. Reject a bad simulator hello before the first step.
   Reject a stale observation even when all its numbers are valid.
2. Use [LIBERO](../examples/libero/rua_libero/adapter.py) as the public SDK
   check. Both modes read the same Panda. Native `OSC_POSE` stays read-only.
   In joint mode the [scene](../examples/libero/rua_libero/scene.py) converts
   absolute targets into normalized deltas for `JOINT_POSITION`. Keep that
   conversion in the integration. A dual-arm benchmark also needs its own
   action mapping and a check that both arms advance in the same scene.
3. Before designing a powered transport, measure latency and jitter against
   the intended control period under load. Require explicit operator selection,
   local command expiry and a guard that survives loss of the driver.
   Use the [SO-101 integration](../robots/README.md#powered-operation) as the
   reference. Independently interrupt the controller, driver and link.
   Verify supervision, release and absence of replay or automatic enable
   on reconnection before offering that path for physical use.

The first change can preserve both existing protocols and SDK entry points.
An external powered protocol remains a design proposal.

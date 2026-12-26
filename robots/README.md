# Supported robots

| Model | Physical arm | Simulation |
| --- | --- | --- |
| [SO-101](so101/README.md) | Powered control for single-arm and bimanual setups | [MuJoCo](../docs/simulation.md) and the [simulator socket](../docs/simulators.md) |

The [fixed-feedback example](../docs/controller.md#adding-an-arm-backend) runs
without a robot and demonstrates an observation-only backend.
The [turntable example](../examples/rotary_joint/README.md) uses an external
profile and a single rotary joint without a tool frame.

## Adding a model

Use a matching server and SDK. RUA 0.3.1 includes control groups, joint-only
profiles and the external observation driver. For per-group effort units
and shared frame IDs, build both components from this revision using the
[installation guide](../docs/install-from-source.md).

| Goal | What you supply | Starting point |
| --- | --- | --- |
| Exercise a new model without hardware | Local TOML profile, URDF and controller assignment | [One rotary joint on the stand-in](../examples/rotary_joint/README.md) |
| Run a simulator you control | The model and a process that steps physics and returns measured state | [Simulator protocol](../docs/simulators.md) and [LIBERO joint mode](../examples/libero/README.md) |
| Read a device or a simulator with its own controller | The model and a local sensor process on Unix | [Two-axis driver](../docs/external-observation.md) and [LIBERO observation mode](../examples/libero/README.md) |
| Power a device that needs a new hardware backend | A native adapter, independent guard and server build | [Controller integration](../docs/controller.md#adding-an-arm-backend) |

The first three options work outside the RUA checkout. Keep the model and
meshes with your profile. In the [controller assignment](../docs/simulators.md),
set `profile` to the TOML path relative to the server configuration file.
The key under `control_groups` gives clients the public name. The
`profile_control_group` selects a group inside the profile.

Before commanding a group, compare its `joint_names` with the driver order
and check live feedback in the [state API](../examples/python/README.md#read-robot-state).
Use `describe_robot()` to check which goals the group accepts. RUA supports
rotary joints. A group can omit the tool frame for joint targets. A
multi-finger hand, a mobile base or a balancing controller may need command
types beyond joint positions and a single gripper opening.

### Contributing a bundled model

Put its README, `profiles/`, and a minimal server configuration in
`robots/<model>/`. Pin downloaded models in `assets.toml`. Source setup stages
them in `model/`. Keep checked-in model assets and attribution in `assets/`.
Add the model to the table with its supported modes. Document joint order,
effort units, and which operations you verified.

Reuse an existing backend when it fits. For a new backend, follow the
[controller guide](../docs/controller.md#adding-an-arm-backend). Keep calibration,
device paths, and other per-installation settings in local configuration. Put
application demos in [examples](../examples/README.md).

## Independently distributed hardware adapters

The vendor package supplies the profile, model assets and a separately
started driver. The operator chooses the local driver endpoint. The server
reads the profile without loading vendor code.

### Control groups

See the [robot portability audit](../docs/robot-portability-audit.md) for
the terminology, migration sequence and verification plan for issue #581.
Use a control group for an independently addressable control target.
Keep driver identity, controller membership and synchronized moves separate.

### Live feedback

The [registered observation backend](../adapters/observation/src/lib.rs)
connects to a vendor process over a local Unix socket. Follow the
[driver guide and wire protocol](../docs/external-observation.md) to install
the two-axis example or package another sensor. Physical sensors produce
measurements independently of simulation steps.

Verify from an installed distribution outside the checkout. Move an unpowered
joint and check that the state API follows it. Swap two joint names and
verify startup fails. Stop the driver and verify old samples are no longer
reported as fresh. Verify enable is refused even if a driver claims it can
write. The observation protocol has no actuator operations.

### Powered operation

Treat powered control as a separate backend with explicit operator selection.
A feedback connection can never upgrade itself to powered operation.
Keep motion authority and target validation in the controller. The adapter
owns device communication and must enforce command expiry locally.

Before defining the powered protocol, measure round-trip latency and jitter
under load against the target control period. Use the existing SO-101
implementation as the reference for startup checks, independent guard
operation, heartbeat loss and verified release. Exercise controller death,
driver death and link loss independently. Reconnection must never replay a
command or enable torque. Keep the native backend available until the
external path demonstrates equivalent behavior on hardware.

### Portability check

The [LIBERO example](../examples/libero/README.md) packages a seven-joint
Panda profile. It keeps the native controller for observation and uses an
alternate controller for joint targets. It leaves finger control, resets
and task scoring with LIBERO. For simulators that share a scene across
multiple groups, [advance physics once per tick](../docs/simulators.md#adapter-contract).

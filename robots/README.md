# Supported robots

| Model | Physical arm | Simulation |
| --- | --- | --- |
| [SO-101](so101/README.md) | Powered control for single-arm and bimanual setups | [MuJoCo](../docs/simulation.md) and the [simulator socket](../docs/simulators.md) |

## Adding a model

Use a matching server and SDK. For per-group effort units and shared
frame IDs, build both components from this revision using the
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

Keep calibration and device paths in local configuration. Put application
demos in [examples](../examples/README.md).

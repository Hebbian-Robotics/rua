# Supported robots and examples

| Robot or example | What you can run | Code to adapt |
| --- | --- | --- |
| [SO-101](so101/README.md) | [Physical control](../docs/getting-started.md) and [MuJoCo](../docs/simulation.md) with one or two arms | [SO-101 integration](https://github.com/Hebbian-Robotics/so101/tree/main/rua), [Rust adapter](https://github.com/Hebbian-Robotics/so101/blob/main/rua/src/driver.rs) and [profiles](https://github.com/Hebbian-Robotics/so101/tree/main/rua/profiles) |
| [Franka Panda in LIBERO](../examples/libero/README.md) | Simulation only. Observe native control or run joint targets with a different controller. | [Python adapter](../examples/libero/rua_libero/adapter.py) and [profiles](../examples/libero/model) |
| [Pan and tilt head](../docs/external-observation.md) | Read-only feedback from a virtual sensor | [Standalone Python package](../examples/external_observation) |
| [Mobile manipulator](../docs/controller-configuration.md#drive-a-base-with-two-arms) | Two arms on a planar base, stand-in only | [Base profile](../examples/mobile_manipulator/base.toml) and [coordinated job](../examples/mobile_manipulator/move.json) |
| [Turntable](../examples/rotary_joint/README.md) | One rotary joint on the stand-in or a software device with a supervised driver | [Minimal profile](../examples/rotary_joint/turntable.toml), [driver profile](../examples/rotary_joint/driver.toml) and [Rust executable](../server/examples/rotary_driver.rs) |

Run `hebbian-rua-server drivers` to see which drivers this build includes.
Use `discover --driver NAME` to list devices or [run a prebuilt adapter](../docs/controller.md#adding-a-hardware-driver).

## Adding a model

Keep the integration in your own repository. Start with the turntable profile,
supply your URDF and meshes, and set joint order, limits and effort units.
In the [controller assignment](../examples/rotary_joint/configuration/controllers/main.json),
`profile` is relative to the server configuration file. The key under
`control_groups` names the group for clients. The `profile_control_group`
selects a group inside the profile.

- **Simulation or sensor feedback** — Build [matching wheels](../docs/install-from-source.md#build-matching-adapter-wheels).
  Use `JointAdapter` to [step a simulator](../docs/simulators.md) or
  [serve observations](../docs/external-observation.md) on Unix.
- **Powered hardware** — Implement [`HardwareDriver`](../controller/src/hardware.rs)
  and [link it into your executable](../docs/controller.md#adding-a-hardware-driver).
  The turntable shows how to register a typed
  [`HardwareProfile`](../controller/src/hardware/profile.rs) with the driver.
  See SO-101 for device access, startup checks and recovery.

Check `describe_robot()` for supported goals and verify
[live measurements](../examples/python/README.md#read-robot-state) against
the driver's joint order. For a base or single actuator, configure its
[command space](../docs/controller.md#calibrated-commands). To combine groups,
[configure their mounts](../docs/controller-configuration.md) and
[scope the agent's tools](../docs/write-your-own-loop.md#compose-control-groups-in-one-job).

To list an external integration here, link to its repository and setup
instructions and identify which modes you verified on hardware or in simulation.

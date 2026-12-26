# Supported robots

| Model | Physical arm | Simulation |
| --- | --- | --- |
| [SO-101](so101/README.md) | Powered control for single-arm and bimanual setups | [MuJoCo](../docs/simulation.md) and the [simulator socket](../docs/simulators.md) |

The [fixed-feedback example](../docs/controller.md#adding-an-arm-backend) runs
without a robot and demonstrates an observation-only backend.
The [turntable example](../examples/rotary_joint/README.md) uses an external
profile and a single rotary joint without a tool frame.

## Adding a model

For a private model, point the [server configuration](../docs/controller.md)
at a local TOML profile. Keep the URDF and meshes with the profile. If an
existing backend fits, you can keep these files outside RUA. A custom
[simulator adapter](../docs/simulators.md) can also run outside RUA.
An [external observation driver](../docs/external-observation.md) supplies
live joint feedback without rebuilding RUA. A new powered hardware backend
still requires a server build.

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

## Proposal for independently distributed hardware adapters

The goal is to install stock RUA and a vendor package on a clean machine,
select a local profile and read the robot through the existing state API.
The vendor package supplies the profile, model assets and a separately
started driver. The operator chooses the local driver endpoint. Loading a
profile must never execute vendor code inside the server.

### Control groups

See the [robot portability audit](../docs/robot-portability-audit.md) for
the terminology, migration sequence and verification plan for issue #581.
Use a control group for an independently addressable control target.
Keep driver identity, controller membership and synchronized moves separate.

### First milestone — live feedback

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

Package a second robot without changing the registry, server or SDK. Track
unsupported joint types and end effectors separately from driver transport.
For LIBERO and RoboDojo, first exercise the existing simulator socket with
an external profile. Keep task resets, cameras and success evaluation in
the benchmark integration.

# Robot geometry

Internal Rust package for URDF loading, serial-chain forward and inverse
kinematics, collision hull queries and lowest-point calculations. It has no
server, hardware-driver, profile or control-loop dependencies.

`Robot::load` reads geometry and an ordered list of driven revolute joints.
`Robot::serial_chain` builds a tool chain; `IkSolver::new` takes that chain,
joint limits and an explicit seed recovery tolerance. `solve` returns either a
solved pose or a failure reason with the best bounded pose found. Malformed
requests are reported separately as `IkRefusal`.

`SelfCollisionModel` uses Parry to query convex hulls. It excludes shapes on
the same or neighboring joints and uses a caller-supplied penetration
allowance. For a sweep, the caller supplies the joint path and upper bounds
on joint speed. The model bounds how far each pair can move, subdivides
intervals where needed, and reports where it can no longer verify clearance.

RUA keeps configuration adaptation, path sampling, table recovery, command
admission and motion supervision in `server-core`. The [controller contracts](../contracts/src/controller/mod.rs)
define solver requests and outcomes. The `orientation` feature provides the
same quaternion and grasp conversions to the job compiler and the controller.
The default `model` feature adds URDF loading, kinematics and collision queries.
The controller preserves its existing geometry module paths, adapting its
arm/gripper convention before calling the shared model.

This package stays in the monorepo while its API evolves. Check it independently:

```sh
cargo test --locked -p hebbian-robot-geometry
cargo clippy --locked -p hebbian-robot-geometry --all-targets --all-features
```

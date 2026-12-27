# Robot portability audit

[Issue #581](https://github.com/Hebbian-Robotics/rua/issues/581) asks where
RUA assumes arms. Use **control group** for the independently addressable
unit of feedback, commands and reservations. Keep **arm** for actual
manipulators, their calibration and their physical placement.

This audit covers the working tree at `acd9cb80` and the subsequent
[recorder](https://github.com/Hebbian-Robotics/rua/pull/583) and
[capability](https://github.com/Hebbian-Robotics/rua/pull/582) fixes.
The live API now uses control groups. Follow the
[upgrade guide](control-group-migration.md) to move a deployment and
convert stored records before starting the new server.
Since the audit, control groups have gained per-group profiles and joint
layouts, [joint-only motion](../examples/rotary_joint/README.md), and
[independently installed observers](external-observation.md). The
[LIBERO Panda example](../examples/libero/README.md) exercises both SDK
interfaces in an external simulator. The [adapter audit](adapter-contract-audit.md)
traces how those interfaces reach the same controller as a physical device.

## Reproduced failure at the audited revision

The [controller guide](controller.md#adding-an-arm-backend) now documents
the corrected behavior. The following describes the original failure.

With the existing debug build, I ran the
[fixed feedback example](../examples/observation_only/arm.toml) from a
temporary copy with its configuration directory selected explicitly.
`GET /v1/robots` reported fresh feedback and both
`supports_joint_moves: true` and `supports_pose_moves: true`.
The [observation plant](../controller/src/plant.rs) refuses enable, joint
writes and gripper writes. This is a discovery error. No motion was attempted.

To reproduce from the checkout using a built server, copy the example
directory to a temporary location and run there with the corresponding
paths, or use the example paths directly.

```sh
target/debug/hebbian-rua-server serve \
  --config examples/observation_only/server.json \
  --configuration-directory examples/observation_only/configuration \
  --local-only-no-remote-cameras
# In another terminal
curl -s http://127.0.0.1:8792/v1/robots
```

Omitting the configuration directory in this environment fell through to
SO-101 registry discovery. The example's server JSON is empty. Its controller
assignment lives in the separate configuration directory.

1. [Profile conversion](../server/src/profile/controller_config.rs) sets
   a tool link. [ControlLink](../controller/src/control_link.rs) constructs
   a planner for the model.
2. [Compilation targets](../server-core/src/runtime/compiled_jobs.rs) select
   learned policy, planned IK or observation-only based on policy and planner
   presence. The backend's write authority is absent from that decision.
3. [Discovery](../server-core/src/runtime/jobs.rs) derives both motion flags
   from that mode. The [compiler](../compiler/src/lib.rs) independently
   checks the mode and gripper presence. A gripper measurement alone cannot
   establish permission to command it.

The fix uses backend write access when selecting the compilation target's
control mode. Discovery and compilation query that mode. Direct and
interactive commands also check backend access. Keep transient readiness,
session ownership and interlocks separate. A disabled powered device can
still support movement. A read-only device can still expose geometry for
visualization and preview.

## Which identities should change?

| Original use | Meaning after migration | Evidence |
| --- | --- | --- |
| Arm name in feedback, revisions, commands and job steps | Control group ID, scoped to the robot | [Events](../controller/src/controller_transport.rs), [job contract](../contracts/src/execution/job.rs) |
| Controller group, configuration `--group` | Controller membership and availability domain | [Configuration](../contracts/src/server/configuration.rs), [motion authority](../controller/src/motion_authority.rs) |
| `group_id` on a recorded move | Synchronized move ID for one execution | [Command state](../contracts/src/controller/state.rs), [group execution](../controller/src/control_loop/group.rs) |
| Serial, calibration, workspace assignment | Physical device identity and access | [Registry](../contracts/src/server/robot_registry.rs), [workspaces](../contracts/src/server/workspaces.rs) |
| Wrist camera, jaws, TCP, grasp orientation | Manipulator-specific features | [Registry](../contracts/src/server/robot_registry.rs), [pose validation](../compiler/src/lib.rs) |

Use `control_group` for a named selector and `control_groups` for a
collection. Use `control_group_id` for a stable inventory identifier and
`synchronized_move_id` for an execution. A base can be one control group. Two legs
sharing a balance controller may also be one. A bimanual step can target
two groups without creating a third owner of the same actuators.

## Control and execution

- [Job compilation](../compiler/src/lib.rs) resolves each step's `control_groups`
  map and requires synchronized members to share a controller.
  [Batch admission](../server-core/src/runtime/executor.rs) validates
  revisions and interlocks, then fences prior submissions while reserving.
  [Interactive jobs](../server-core/src/runtime/interactive.rs) reuse the
  reservation path but also require a holding state. Keep that requirement
  specific to operations that need it.
- [Motion authority](../controller/src/motion_authority.rs) tracks individual
  generations and controller-wide availability separately. Preserve both.
  Reject duplicate actuator ownership when resolving configuration. A
  composite job must reserve all constituent groups atomically. A controller
  outage must invalidate its members without interrupting unrelated work.
- [Startup](../server/src/controller_backend/setup.rs) validates common loop
  frequency and pacing and rejects mixed physical and simulator plants on
  one controller. [Clearance checks](../controller/src/control_loop/inter_group.rs)
  compare modeled bodies using joint feedback and gripper angle. Keep those
  checks for supported geometries. A moving base changes the transforms of
  every mounted arm. Static mount poses cannot account for that motion.

## Morphology and adapter boundaries

| Boundary | At the audited revision | Limitations identified in the audit |
| --- | --- | --- |
| [Profiles](../server/src/profile/mod.rs) | Local files, variable joint count, optional gripper | Required tool frame and jaw axis, even for a joint-only device |
| [Geometry](../robot-geometry/src/robot.rs) | Revolute and continuous driven joints | Driven prismatic joints rejected. The tool path expects ordered arm slots, limiting branched models |
| [Planner](../controller/src/planning/mod.rs) | Seven-joint [test fixtures](../controller/src/planning/tests.rs) already exist | Without a tool link there is no planner. The compiler ties joint moves to planned IK |
| [Plant](../controller/src/plant.rs) and [configuration](../controller/src/config.rs) | Variable joint vectors and separate observation source | One optional scalar gripper follows the arm joints. Velocity-only bases and multi-finger hands need different command semantics |
| [Simulator](simulators.md) | External process and Python connection | Position targets, angle feedback and per-arm stepping. Shared physics must advance once per tick |
| [Native backend](../server/src/controller_backend.rs) | Reusable Rust traits, validation and independent guard | Static registry selects open, tracking and guard functions. A profile cannot register a new implementation |
| [Policy](../controller/src/policy/mod.rs) | Explicit model selection | [SO-101 policy](../controller/src/policy/so101.rs) has five-joint metadata and model checks. Keep them local to this policy |
| [Deployment](../controller-cloud/controller.proto) | Assignment and feedback for multiple control groups on a controller | [ESP32](../firmware/esp32/src/main.rs) still requires one assigned group |

[Registered discovery](../server/src/profile/discovery.rs) selects SO-101
profiles and variants. [Provisioning](../server/src/serve/configuration/control_groups.rs)
uses SO-101 serial lookup, calibration and port resolution.
[Profile conversion](../server/src/profile/controller_config.rs) builds
Feetech backend settings. Isolate those paths behind the vendor integration.
Keep explicit profile selection independent of USB discovery. SO-101 test
fixtures and the dedicated setup CLI can remain model-specific.

The LIBERO example keeps the two sliding fingers in the simulator.
It reads joint feedback under the benchmark controller and runs position
jobs with an alternate controller. For RoboDojo,
exercise synchronized feedback from two groups in one scene. Both need
benchmark-specific action conversion, reset and success evaluation outside
the control loop. Neither experiment requires a powered hardware plugin.
Whole-body balance and locomotion remain separate control problems.

## Breaking migration and stored data

Upgrade live clients and servers together. There are no live aliases for
the old selectors. The [migration tool](control-group-migration.md)
converts stored data offline.

- **Robot identity.** [Composition](../contracts/src/server/robot_registry.rs)
  derives robot identity from serialized fields. Changing `arms` changes the
  identity of unchanged hardware. Keep the canonical identity representation
  independent of public DTO names. Test an existing composition before and
  after migration, including wrist placement. Preserve workspace ownership.
- **Configuration and history.** Convert controller revisions, profiles and
  [saved job JSON](../server-core/src/runtime/history.rs) offline using a
  backup and dry run. Verify IDs, revisions and outcomes. Invalidate compiled
  artifacts when their schema or configuration identity changes. Never
  resubmit a saved command as part of conversion.
- **MCAP.** The [writer](../rua-media/src/recorder/archive.rs) now uses
  `/<name>/joint_states` and `/<name>/commanded_positions`. Keep those names
  and `/server/control/<name>`. Earlier archives can contain
  `/arms/<name>/joint_states`. Use the channel metadata when reading them.
  [Telemetry](../rua-media/src/recorder/server_telemetry.rs) now uses
  `x-rua-expected-control-groups`. The [viewer](../examples/typescript/viewer/src/recording-timeline.ts)
  reads both generations of archived state without modifying the original MCAP.
  [Archive keys](../recordings/src/archive.rs) also use the name in storage
  paths and download IDs. A variable rename must not move stored objects.
- **Public surface.** Change [Rust contracts](../contracts/src/server/http_api.rs),
  [routes](../server-schema/src/lib.rs), [MCP tools](../contracts/src/mcp_tools.rs)
  and the cloud protocol at their sources. Run `uv run rua-dev contracts`.
  Review the [CLI](../sdk/src/bin/cli/main.rs), [Rust SDK](../sdk/src/lib.rs),
  [Python client](../hebbian_rua/client/rua_client.py),
  [bindings](../python-bindings/src/model_tools.rs) and
  [TypeScript client](../typescript-client/src/rua-client.ts) for handwritten
  selectors, revision maps and tool names. Update examples, skills and
  guides in the same release. Follow the [contract checks](development.md#generated-contracts-and-sdks).

## Implementation order and exit criteria

1. **Capability correctness.** Run the read-only example with a tool frame
   and gripper. Discovery must report no writes and command admission must
   refuse motion. A disabled powered SO-101 must still advertise support.
2. **Control group migration.** Separate controller and synchronized move
   IDs first. Migrate contracts and consumers together. Exercise one arm,
   two arms, overlapping jobs, independent controllers, stale revisions,
   saved history and unchanged robot identity.
3. **Joint-only control.** Run a rotary joint without a tool, jaw or gripper.
   Verify joint motion and refusal of pose commands. Test a seven-axis chain
   and shared-scene simulation before expanding geometry and units.
4. **External adapters.** Follow the [adapter guide](../robots/README.md#independently-distributed-hardware-adapters).
   Install a second driver outside the checkout. Verify feedback loss,
   controller loss and driver loss independently under the
   [lifecycle rules](architecture.md#lifecycle-ownership). Keep powered
   operation gated on independent guard and timing verification.

The local migration check used two simulated groups named `arm` and `arms`.
The previous server completed a synchronized move and a gripper step.
On two starts of the upgraded server, the converted trace preserved the
robot ID, run ID, command outcomes, synchronized move ID and literal names.
Physical hardware, cloud deployment and benchmark task performance still
need independent verification.

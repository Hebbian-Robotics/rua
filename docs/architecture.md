# Architecture

Your application owns the model loop. The server compiles and tracks jobs,
controllers run the motor cycles, and the media companion handles cameras.

## Workspaces and robots

A workspace groups people and the robots they can use. One person can belong
to several workspaces. A controller manages one or more control groups. A two-arm robot
accepts a coordinated job. Two independent robots accept separate jobs even if
their controllers run on the same machine.

A robot ID identifies a particular controller host, its devices, mounts,
calibration and camera placement. For example, an SO-101 setup includes
each arm's USB controller board. The server records that composition when a configuration is applied.
The same composition keeps its robot ID. Learning which board an unidentified
host already ran on also preserves the ID. Any other composition change,
including undoing an earlier one, gives the controller a new robot ID.
The previous ID answers
`410 Gone` with its record, which names the controller but no successor:
list `/v1/robots` to choose the robot the controller runs now. Robots that
share parts can still be compared, because every record keeps its composition.

Every run and agent event records the robot ID it ran as. Filter a robot's
history with `robot_id` to read the runs of an earlier composition. On a managed
server, `GET /v1/robot-records/{robot_id}/related` lists the robots that share a
board, an arm's USB controller or a registered camera with that robot, and names
the robot each one's controller runs now, whose history holds its runs. Records
are never edited. When shared parts give the wrong answer, an operator appends a
correction with `POST /v1/robot-corrections`, a `same_setup` or
`different_setup` statement about two robots with an author and a reason. The
latest correction about a pair applies; add `?raw=true` to ignore corrections.
`rua operator robots related ROBOT_ID`, `rua operator robots corrections` and
`rua operator robots correct FIRST SECOND --same|--different --reason TEXT` run
these with `RUA_MANAGEMENT_TOKEN`, or with an operator sign-in on hosted RUA.

Clients use the [workspace API](write-your-own-loop.md#choose-a-robot-in-a-workspace)
for discovery. Membership determines what a caller can see. The server checks
authorization again when handling requests. Offline robots remain discoverable,
so an agent can distinguish unavailable hardware from missing access.

The [built-in server database](install-from-source.md#choose-the-server-database)
uses SQLite by default. Self-hosters can point the server at plain PostgreSQL
with `RUA_DATABASE_URL`. Both use the same schema and transactions for
workspaces, access, controller provisioning, configuration revisions, hardware
inventory and shared-camera viewer grants. During [experimental enrollment](robot-enrollment.md),
the server reserves the listener, assigns the controller to a workspace and
stores the pairing code in one transaction. The CLI and controller only need
the server endpoint and their own credentials.

Profiles, models, calibration files and TLS keys remain on the server host.
Running locally requires no cloud account. Deployments with a separate
identity provider and physical inventory can reuse the server's
[PostgreSQL catalog](../server/src/workspace_catalog.rs) through
`postgres_catalog`. The service supplies a `WorkspacePolicy` for account ID
normalization, live route authorization and access limits. The server owns
membership changes, assignments, aliases, API tokens and viewer recovery.

A restricted catalog login uses the same transaction queries against views in
`rua_catalog`. Each transaction sets `rua.namespace` and checks
`rua_catalog.namespace()` against the database login. Requests also set
`rua.issuer` and `rua.subject` locally to the transaction. The views supply
effective membership roles and enforce write permissions. A deployment can
bind a physical arm to a controller role through `catalog_control_groups`
and publish current robot identities through `catalog_robots`. A missing
binding grants no access. Standalone PostgreSQL and SQLite need none of
these views or login mappings.

One API serves every robot. Robot operations live under
`/v1/robots/{robot_id}`. Operator routes such as configuration and pairing live
under `/v1/controllers/{controller_id}` and need the operator's credential.
The server owns request handling, robot lookup and controller pairing.
An embedding service can supply a workspace catalog, identity verifier and
recording archive through `ServerExtensions`.

The [enrollment transaction](../server/src/run/groups/workspaces/catalog/enrollment.rs)
reserves a robot, checks the workspace assignment again before returning a
pending code and redeems it once on the assigned listener. SQLite and
PostgreSQL run the same queries. For a deployment with a separate PostgreSQL
configuration login, that login calls `rua_enrollment.authorize` with its
namespace, issuer and subject. The database exposes the eligible workspace
and inventory rows through restricted views for the transaction. The
workspace login never needs permission to provision a controller.

## Job system, compiler and runtime

The server owns [job execution](control-model.md#jobs). Agents, scripts and
other clients submit work over the same HTTP API. Each step waits for all
participating control groups before the next step can begin.

```mermaid
flowchart TB
    Agent["Agent loop (LLM and robot tools)"] --> SDK["Python, TypeScript or Rust SDK"]
    SDK -->|"HTTP requests"| API

    subgraph Server["Server process"]
        API["HTTP adapter"] -->|"Typed requests"| Runtime["Job runtime per controller group"]
        Runtime -->|"Source job and targets"| Compiler["Job compiler"]
        Compiler --> Artifact["Compiled job"]
        Artifact --> Runtime
        Runtime -->|"Prepared step or immediate control"| Admission["Command admission"]
    end

    Admission -->|"Prepared step and fencing tokens"| Controller["Motor controller process"]
    Controller -->|"Plant"| Adapter["Hardware, observation or simulator adapter"]
    Adapter --> Robot["Robot or simulator"]
    Controller -.->|"Control group feedback"| Runtime
    Runtime -.->|"State and command outcomes"| API
    API -.->|"State, outcomes and snapshots"| SDK
    Media["Camera service"] -.->|"Camera snapshots"| API
    SDK -.->|"Observations and tool results"| Agent
```

1. The [job API](../server-core/src/server_api/job_http.rs) accepts source,
   compiled, and continuation programs at `POST /job-runs`. Each controller
   group owns a [job runtime](../server-core/src/runtime/mod.rs) that handles
   [submission and replay](../server-core/src/runtime/submit.rs). The pure compiler
   validates static constraints against referenced control groups and lowers
   valid source into single-group and synchronized steps. The artifact ID
   hashes the source, referenced targets, compiler version, and schema version.
2. The [executor](../server-core/src/runtime/executor.rs) requests one
   reservation for all control groups in the job. A synchronized move has its own ID and
   can span several groups on one controller. The shared
   [motion authority](../controller/src/motion_authority.rs) checks that
   the groups are registered, distinct, current and available before
   advancing any generation. A refused reservation leaves other submissions
   valid. Each step uses one feedback snapshot per control group for planning.
   The runtime waits on controller
   completions, cancellation, authority changes, and required-camera loss.
3. The [admission task](../server-core/src/runtime/admission.rs) serializes
   reservations, controller handoff, and outcome publication. It publishes
   `stopping` before stop and settlement. An execution worker that exits
   unexpectedly triggers cleanup, retains an uncertain outcome, and releases
   its reservation. The controller uses fencing tokens to refuse delayed
   steps superseded by an interrupt.
4. Clients use the job run ID to track or cancel an execution. The
   [job history store](../server-core/src/runtime/history.rs) persists
   execution progress and outcomes. Before controller handoff, the runtime
   persists a dispatch intent identified by the run and step. Controller
   receipts and terminal outcomes are recorded in subsequent checkpoints.
   A restart after intent leaves the step possibly attempted. A continuation
   starts a new program at step zero and records its parent’s attempted boundary. See the
   [control model](control-model.md#jobs) for job semantics,
   [artifact inspection](control-model.md#compile-before-running), and
   [continuation](control-model.md#continue-a-finished-execution).

The [history routes](../server-core/src/server_api/history_http.rs) use the
durable history store and server instance ID to ingest agent events, search
history, and stream change notifications.

## Lifecycle ownership

A worker outage changes what the robot can do. It does not change who
owns the [session](sessions.md#how-a-session-ends). Keep each decision with
the component that has the evidence to make it.

- The session runtime decides when a session ends. A client ending a
  session must identify it so a delayed request cannot end its successor.
- The job runtime admits work and records outcomes. Reconnecting a
  transport must never replay interrupted motion.
- The motor runtime uses local feedback to decide whether it can keep
  holding. An external service manager restarts independently deployed processes.

When adding a timeout, identify the resource it protects and test what
stays alive when it expires. The [controller tests](../server/tests/controller_process/management.rs)
exercise both worker loss and planned replacement.

## Server and companion processes

Each controller owns the motor buses and control loop for its assigned
control groups. SO-101 hardware slows trajectories when tracking lags. Simulators and
stand-ins keep the planned pace. All three enforce tracking limits and
report pacing in fault diagnostics.

### Controller server and client

The Linux and macOS installer and Python wheel package `rua` with private
[controller](../server/src/controller_main.rs) and
[camera](../rua-media/src/camera_main.rs) executables.
The [Cargo CLI](../cli/README.md#controller-and-camera-support-with-cargo) caches
these same executables on first use. `rua controller start` and `rua camera publish`
run on the device host.
`rua server start` requires a separately installed server. Its media
service handles snapshots and recording on the server host.

The RUA server hosts the gRPC ingress for the
[ControllerLink protocol](../controller-cloud/controller.proto). Each motor
controller process acts as a gRPC client and opens one authenticated,
bidirectional `Attach` stream for its assigned control groups. The controller
announces its identity and control groups, signals readiness, and sends feedback and
correlated replies. The server sends control requests and can signal shutdown
on the same stream. SDK clients use the server's HTTP API.

Every controller starts independently, including hardware, simulators and
stand-ins on the server host. The server never launches a controller. On
the same host, the server publishes a private connection file with the
loopback endpoint, credential and paths to the assigned configurations.
Across hosts, the controller uses TLS and fetches the configuration and models
with a paired or provisioned credential. Both use the same authenticated stream.
The [controller session](../controller/src/controller_service.rs) owns readiness,
feedback deadlines and disconnect fencing. The [server listener](../server/src/controller_supervisor.rs)
accepts replacements. The controller host owns motor guard cleanup and an
external service manager can restart the process.
[Connection setup](../server/src/controller_connection.rs) resolves endpoints
and credentials and locks the saved connection for the process lifetime.
See [server configuration](controller.md#configuring-the-server) for group
assignment and [remote enrollment](controller.md#enrolling-a-remote-so-101)
for provisioning. The [ESP32-S3 controller firmware](../firmware/esp32/README.md)
uses the same protocol for a single assigned SO-101 arm. Learned policy
inference is available on the Unix controller.

On Unix the [network controller](../server/src/run/controller/network.rs)
and [motor runtime](../server/src/run/controller/motor.rs) can also run as
independent services. The worker opens a bidirectional gRPC stream to
`MotorRuntime.Attach` over a private Unix socket. The
[Protobuf schema](../controller-cloud/controller.proto) shares request, reply
and feedback frames with the cloud link. Only the local socket serves the
motor RPC. The network controller owns credentials
and uploads. The motor runtime owns the bus, trajectories, feedback and
guards for the group. Its identity stays stable across network sessions,
which lets an operator [verify a controller update](controller.md#update-a-controller-while-holding).

Controllers resolve each control group's backend
through the [controller registry](../server/src/controller_backend.rs).
[Plant setup](../server/src/controller_backend/setup.rs) validates every control group
before opening a device. The controller binds all simulator sockets before
waiting for any simulator. For hardware, it connects to the server first so
it can report a delay in obtaining motor feedback. The
server uses the profile's model and limits for planning and passes each control group's
configuration to its controller. The [SO-101 adapter](https://github.com/Hebbian-Robotics/so101/blob/main/rua/src/plant.rs)
connects the same servo driver to embedded UART and to the
[host serial bus](https://github.com/Hebbian-Robotics/so101/blob/main/rua/src/driver.rs). The adapter implements
the controller's [hardware interface](../controller/src/hardware.rs).
The server registers the adapter and the shared guard manages readiness,
takeover and torque release.
See [adding a hardware driver](controller.md#adding-a-hardware-driver) for registration
and profile configuration. The media companion owns snapshots and live video
publishing. See the
[server reference](reference.md) for operation and recovery.

The [reference agent](../examples/typescript/agent/README.md) and the
[optional viewer](install-from-source.md#optional-viewer) are server clients.
Several clients can observe and submit jobs. The server reserves control groups for each active job.
Use a trusted network because reachable clients can issue a stop. See the
[control model](control-model.md) for job ownership and interlock behavior.

## Components

| Owner | Location | Responsibility |
| --- | --- | --- |
| Shared contracts | [Rust contracts](../contracts/src/lib.rs) and [OpenAPI](../schemas/openapi.json) | Typed requests, outcomes and generated SDK contracts |
| Job compiler | [`compiler`](../compiler/src/lib.rs) | Structural analysis and typed robot operations |
| Artifact store | [Compiled jobs](../server-core/src/runtime/compiled_jobs.rs) | Saved compilations, validity, retention and inspection |
| Job runtime | [Runtime](../server-core/src/runtime/mod.rs) | Submission, live step preparation, coordinated admission and recovery |
| HTTP adapter | [Server API](../server-core/src/server_api/mod.rs) | Request decoding, status codes, response encoding and event streams |
| Server host | [Configuration](../server/src/serve.rs) and [server startup](../server/src/run.rs) | Connect each runtime to history, cameras, HTTP and controller listeners |
| Controller host | [Controller startup](../server/src/run/controller.rs) | Connect configured arms, run the motor loop and manage reconnection |
| Motor controller | [Motor loop](../controller/src/control_loop/mod.rs) | Feedback, setpoints, protective checks and plant commands |
| Plant adapters | [SO-101](https://github.com/Hebbian-Robotics/so101/tree/main/rua), [external observation](../adapters/observation/src/lib.rs) and [simulator](../adapters/simulator/src/lib.rs) | Device settings, feedback and supported commands for each transport |
| Profile resolution | [Profile loader](../server/src/profile/mod.rs) | Models, per-arm hardware mapping and configured limits |
| Robot geometry | [Geometry library](../robot-geometry/README.md) | Robot models, kinematics and collision queries used by the planner |
| Camera access | [Server access](../server-access/README.md) | Camera credentials, token grants and invites |
| Camera companion | [Media CLI](../rua-media/src/main.rs) | Capture, snapshots, publishing and recording video |
| Recording library | [Recording library](../recordings/src/library.rs) | Retained recordings and playback access |

The controller commands hardware and simulators through the same
[plant interface](../controller/src/plant.rs). Adapters depend on the
controller. Only the control loop can issue the permit for a plant write.
The host selects an adapter when it sets up each control group.
The [controller guide](controller.md) explains which component owns each motion
path. The [simulator contract](simulators.md) describes how to attach an engine.

## Client SDKs

The [Python SDK](../hebbian_rua/client/README.md) uses [PyO3 bindings](../python-bindings/src/lib.rs)
to the [Rust client](../sdk/README.md), which also powers the [CLI](../cli/README.md).
The [TypeScript SDK](../typescript-client/README.md) implements the same contracts
in browsers and Node.js with Promises and `AbortSignal`.

Each client shares one resumable reader for live observations. The
[TypeScript lifecycle](../typescript-client/src/server-lifecycle.ts) and
[Rust reader](../sdk/src/connection.rs) own retries, replay cursors and cache
invalidation. The Rust client, session and event reader share robot selection and
authentication independently of the observation cache. HTTP calls work without a
reader. See [SDK recovery](reference.md#sdk-recovery-behavior).

Keep the server independent of SDKs and model providers. The
[Python adapters](../hebbian_rua/client/llm/) and
[TypeScript agent](../examples/typescript/agent/README.md) handle provider messages.
Rust applications assemble them from SDK tool results.

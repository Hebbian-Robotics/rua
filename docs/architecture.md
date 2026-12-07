# Architecture

RUA helps you build robot-use agents. An LLM observes robot state and camera
images, chooses actions through robot tools, and uses the outcomes to decide
what to do next. Your application owns the model loop. RUA provides the SDKs,
compiler, runtime and motor control that execute its actions on the robot.

## Robot Use Compiler and Runtime

The server compiles jobs automatically and prepares each step
against live robot state. Scripts and other SDK clients can use the same
commands and jobs directly.

```mermaid
flowchart TB
    Agent["Agent loop (LLM and robot tools)"] --> SDK["Python, TypeScript or Rust SDK"]
    SDK -->|"HTTP requests"| API

    subgraph Server["Server process"]
        API["Server API"] -->|"Job"| Compiler["Robot Use Compiler"]
        Compiler --> Artifact["Compiled job"]
        Artifact --> Runtime["Robot Use Runtime"]
        Runtime -->|"Prepared step"| Admission["Command admission"]
        API -->|"Prepared command"| Admission
    end

    Admission --> Controller["Motor controller process"]
    Controller --> Robot["Robot"]
    Controller -.->|"Arm feedback"| Runtime
    Controller -.->|"State and command outcomes"| API
    API -.->|"State and outcomes"| SDK
    Media["Camera service"] -.->|"Camera snapshots"| SDK
    SDK -.->|"Observations and tool results"| Agent
```

Direct commands and compiled steps share the server planner. A server task
orders their admission and cancellations, then the controller checks live
authority and applies protective checks before driving the arms. See
[compile before running](control-model.md#compile-before-running) to inspect
and run a compiled artifact and the [controller guide](controller.md) for how
commands reach the motor loop.

The [server command service](../server-core/src/server_api/command_service.rs)
coordinates command preparation, submission, cancellation, and stream updates.
The [admission task](../server-core/src/server_api/admission.rs) serializes
reservations, controller handoff, and outcome publication. HTTP handlers use
named admission operations to start and query runs and report lease updates.
Job start checks cancellation, registers the run, and publishes its initial
state in one decision. Preparation and controller waits run outside that task.
Commands and jobs use one operation registry, so retries reuse the
original reservation. Command results come from controller records, and
job results come from runtime progress.
The SDKs wait on the server's retained outcomes.

The [history routes](../server-core/src/server_api/history_http.rs) use the
durable history store and server instance ID to ingest agent events, search
history, and stream change notifications.

## Server and companion processes

The server owns the HTTP API, control leases, compilation artifacts and
recording sessions. Each of its controllers owns the motor buses and
coordinated control loop for its assigned arms. Controller setup selects whether measured tracking lag
slows an active trajectory and includes that pacing in its fault diagnostics.
SO-101 hardware uses slowdown. Simulator and stand-in trajectories advance
at their planned rate. All three retain tracking fault limits.

The server launches each local controller and accepts one authenticated
bidirectional gRPC stream per controller over loopback. Each launch has a fresh
credential and an assigned arm list. The [controller session](../server-core/src/controller_service.rs)
owns readiness, feedback deadlines, and disconnect fencing for that group.
Local process launch and guard recovery stay with the server's supervisor.
The [controller command](../server/src/run.rs) owns controller startup and
retry. [Connection setup](../server/src/controller_connection.rs) resolves
endpoints and credentials and acquires the saved-connection lock that the
startup path holds during supervision.
See [server configuration](controller.md#configuring-the-server)
for group assignment and the server lease.

Local and separately launched controllers resolve each arm's hardware backend
through the [controller registry](../server/src/controller_backend.rs). The
server uses the profile's model and limits for planning and passes each arm's
configuration to its controller. The [SO-101 adapter](../server-core/src/so101/driver.rs)
opens the plant, supplies bus timing, and connects the independent guard to
the servo bus. The shared guard manages readiness, takeover, and torque release.
See [adding an arm backend](controller.md#adding-an-arm-backend) for registration
and profile configuration. The media companion owns snapshots and live video
publishing. See the
[server reference](reference.md) for operation and recovery.

The [reference agent](../examples/typescript/agent/README.md) and the
[optional viewer](install-from-source.md#optional-viewer) are server clients.
Several clients can observe at once. One lease holder can send motion commands.
Use a trusted network because reachable clients can issue a stop. See the
[control model](control-model.md) for lease and interlock behavior.

## Components

| Owner | Location | Responsibility |
| --- | --- | --- |
| Shared contracts | [Rust contracts](../contracts/src/lib.rs) and [OpenAPI](../schemas/openapi.json) | Typed requests, outcomes and generated SDK contracts |
| Robot Use Compiler | [`server-core/src/compiler.rs`](../server-core/src/compiler.rs) | Structural analysis and typed robot operations |
| Artifact store | [`server-core/src/server_api/compiled_jobs.rs`](../server-core/src/server_api/compiled_jobs.rs) | Saved compilations, validity, retention and inspection |
| Robot Use Runtime | [`server-core/src/server_api/runtime.rs`](../server-core/src/server_api/runtime.rs) | Live step preparation, coordinated admission and truthful outcomes |
| Server host | [Server composition](../server/src/serve.rs) | HTTP composition and process supervision |
| Motor controller | [Motor loop](../server-core/src/control_loop/mod.rs) | Feedback, setpoints, protective checks and plant commands |
| Profile resolution | [Profile loader](../server-core/src/profile/mod.rs) | Models, per-arm hardware mapping and configured limits |
| Robot geometry | [Geometry library](../robot-geometry/README.md) | Robot models, kinematics and collision queries used by the planner |
| Camera access | [Server access](../server-access/README.md) | Camera credentials, token grants and invites |
| Camera companion | [Media CLI](../livekit-cameras/src/main.rs) | Capture, snapshots, publishing and recording video |
| Recording library | [Recording library](../recordings/src/library.rs) | Retained recordings and playback access |

The controller commands hardware and simulators through the same
[plant interface](../server-core/src/plant.rs). The
[controller guide](controller.md) explains which component owns each motion
path. The [simulator contract](simulators.md) describes how to attach an engine.

## Client SDKs

The [Python SDK](../hebbian_rua/client/README.md) uses [PyO3 bindings](../python-bindings/src/lib.rs) to the [Rust client](../sdk/README.md). Both share server transport, leases, command execution and telemetry. The [TypeScript SDK](../typescript-client/README.md) uses the same contracts and runs on browsers and Node.js, with Promises and `AbortSignal` at the public boundary.

The TypeScript [server lifecycle](../typescript-client/src/server-lifecycle.ts)
decides connection and lease transitions. The [connection adapter](../typescript-client/src/rua-client.ts)
runs the reader and renewal in Effect scopes and publishes the resulting state.
Rust uses [connection and lease variants](../sdk/src/connection.rs) and ties lease
cleanup to its [acquisition and lease guards](../sdk/src/server.rs).

Provider adapters handle model-specific messages. See the
[Python adapters](../hebbian_rua/client/llm/) and
[TypeScript agent](../examples/typescript/agent/README.md). Rust applications
assemble provider messages from SDK tool results.

The [command-line client](../cli/README.md) uses the Rust SDK. Keep server code
independent of SDKs and provider adapters. Use the
[source setup](install-from-source.md) and [contributing guide](../CONTRIBUTING.md)
for validation commands.

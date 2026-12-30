# RUA server reference

Use the [Cloud Quickstart](cloud-quickstart.md) for an assigned arm,
[Getting Started](getting-started.md) for a self-managed arm, or
[simulation](simulation.md) to test without hardware. The
[OpenAPI contract](../schemas/openapi.json) describes the server API.

## RUA server

Use a separate working directory per server. Run
`cargo run --locked -p hebbian-rua-server -- serve --help` for flags and defaults.

- [Server configuration](controller.md#configuring-the-server) assigns arms
  to controllers. Profiles define models, hardware mappings and limits.
  [Local controllers](controller.md#start-a-controller-on-the-server-host) use the printed connection file.
  [Remote controllers](controller.md#enrolling-a-remote-so-101) connect outbound.
- [Camera and recording options](install-from-source.md#choose-camera-and-recording-options)
  determine startup requirements. A media restart interrupts snapshots and
  publishing while control and state remain available. Check `GET /media/status`
  for service and [camera](cameras.md) errors.

Support and disable the arm before restarting the server. Graceful shutdown
can attempt a return to the recorded rest pose before releasing torque.
After controller failure, [recover the arm](so101-manual-control.md#recovering-from-a-fault)
before resuming control.

### Inspect or change a controller group

Use [controller configuration](controller-configuration.md) to check the
server setup offline, inspect live feedback and replace a group's approved
configuration on a running server.

### Diagnose a CLI connection

```sh
rua doctor
rua doctor --api-url "$RUA_API_URL"
rua capabilities --robot ROBOT
```

`rua doctor` prints JSON with the `api_url` it used, the server's build
metadata and the robots you can use. A successful robot lookup can return an
empty list. The command exits with code 1 if any check fails.

`rua capabilities` reports whether remote cameras and new recordings are
enabled on the selected server or controller. Use the result to decide which
optional operations to offer. These settings describe configuration. Camera
stream health and account access are checked separately.

### Check a running server

```sh
cargo run --locked -p hebbian-rua-server -- status --camera wrist
```

The check requires advancing arm feedback even with torque off. Pass
`--api-url URL` (or set `RUA_API_URL`) for another API, and `--robot ROBOT`
(or `RUA_ROBOT`) when it serves more than one robot. Run it on the server's
host: it sends no token. Failed checks exit nonzero.

- `--camera NAME` also requests a fresh JPEG. The gateway forwards
  `X-Captured-At-Unix-Ns` (capture time in Unix nanoseconds) when present.
- With LiveKit enabled, the check joins without publishing or subscribing.
  It reports published video, a room waiting for cameras or a failed join.
  Add `--require-livekit-video` to require published video.

### HTTP and event access

Robot routes in this guide are relative to `/v1/robots/{robot_id}`. For
example, `GET /events` means `GET /v1/robots/{robot_id}/events`. List robots
with `GET /v1/robots`. `/health` and `/version` stay at the server root.

```sh
curl http://127.0.0.1:8792/v1/robots
ROBOT=ROBOT_ID_FROM_THE_LIST
curl "http://127.0.0.1:8792/v1/robots/$ROBOT/state"
```

`GET /events` carries state and run telemetry on one SSE stream with idle
keepalives. The SDKs [resume each independently](../server-core/src/server_api/http.rs).

| Stream data | Request header for replay | Expired cursor or server restart |
| --- | --- | --- |
| State | `Last-Event-ID` with the last applied event ID | Fresh state snapshot |
| Run telemetry (`run`) | `X-RUA-Run-Cursor` with `<server-instance>:<sequence>` | `run_resync` and a fresh run snapshot |

Omit the run cursor or send `latest` for the current snapshot. The response
returns the server instance in `X-RUA-Run-Cursor`. After a hosted
`rua_stream_rotate` marker and clean close, reopen the authenticated stream
with both saved cursors. The marker has no ID. Handle failed reconnects
as ordinary disconnects.

### Robot capabilities

`GET /robot` lists each control group's profile, joint layout, motion types
and gripper access without waiting for feedback. A null camera inventory
means lookup failed. CLI agents can use `rua describe`.

Use `POST /observations` for current state, control group revisions and images. Each
required camera must return an image. Set `wait` with a control group and a deadline
of up to five seconds for recovery and fresh frames. Pass the revisions
back with motion requests to reject stale observations. See
[model observations](model-output.md) for `observe_robot`.

### SDK recovery behavior

The SDKs resume server state and run telemetry with independent cursors and
refresh the affected snapshot when its history expires. See [job ownership](control-model.md#job-ownership)
for what to verify before resuming motion after an interruption.

The SDKs retry transient submission failures for commands and jobs for up to 30 seconds. Each retry sends the same request and operation
ID to the original server instance. The server returns the original admission
and rejects reuse of that ID for different work, including across operation
types. A job's `request_id` becomes its run ID.

The server caches up to 10,000 submission receipts across commands and jobs.
It begins evicting finished job runs from memory at 100. The server stores job
IDs, compilations, refusals, and run states in its durable history store.
By default this is `history.sqlite3` in the recordings directory. Deployments
can configure [Postgres run history](recording.md#postgres-run-history). Use
`GET /job-runs/{id}` with the bare run ID to inspect a saved run
after a restart. Resubmitting a saved job ID cannot execute the job again.
A retry targeting a different server instance returns a conflict.

Use `GET /job-runs/{id}/trace` to inspect the execution trace. It includes the
original submission, compilation, outcome, operator, and recording references.
After a restart, history reports a saved submission with no execution
checkpoint or recorded rejection as interrupted before its first step.
To label a human demonstration, include `demonstration_label` in the job submission.
The optional `operator` field supplies attribution for history. Both are saved
with the run and its recording references.

A job submission requires a nonblank `purpose` describing what the job should accomplish.
The server saves it on the run and includes it in history text search.
The default `run_job` tool requires `purpose`. With the CLI, pass
`--purpose "Lift the part clear of the tray"` to `job run` or `debug compilation run`.

Harnesses can save model turns and tool results through `POST /history/events`.
Keep the event ID stable when retrying. A successful response means the event
is in durable storage. Reusing an ID with a different payload returns HTTP 409.
Read task events through `GET /history/tasks/{id}/events/{after}`, starting with
cursor `0`. A newer server can return kinds of events a client does not know;
the SDKs return those with their stored fields instead of failing. Job requests
can carry task, turn, and tool-call IDs alongside W3C trace context in
`trace_context`.

Use `POST /history/search` to find saved tasks and jobs. Combine text with
the task ID, model, operator role, or failure filter to narrow results.
Text search covers task descriptions, reasoning summaries, operator and
demonstration labels, and job diagnostics. A response can include up to
100 matches of each kind and indicates when more matches exist.

When a caller waits for a command to finish, the SDKs use
`POST /operations/{id}/completion` on the server that accepted it. This
endpoint returns the terminal command records and the event sequence of a state
that reflects the result. If the controller lost feedback, the state reports
that loss. The SDKs wait for that event sequence to reach their state cache
while connected. The SDK reads `GET /instance` before submission to bind
the operation and its completion to the same server. Admission-only
submissions return as soon as admitted.
Cancel by job ID. The server temporarily retains early cancellation requests
in memory to handle a cancellation that arrives before submission.

See [durable job runs](#durable-job-runs) for job completion and
cancellation.

## Control, tools and results

See the [control model](control-model.md) for job ownership, command outcomes and [explicit compilation](control-model.md#compile-before-running).
[Write your own loop](write-your-own-loop.md) covers direct commands and tool
selection. [Model output](model-output.md) describes the data shown to models.

## Pose preview — no motor commands

Preview checks one or more independent Cartesian targets against the current
arm configuration. Results stay in input order. See the [tool catalog](../schemas/robot-tools.json)
for model-facing inputs and the [planner](../controller/src/planning/mod.rs) for
IK and path checks.

Before planning, the server waits briefly for current arm feedback. It refuses
the preview or motion request if recent feedback is unavailable.

With no orientation supplied, preview lets IK choose one. A move preserves the
current orientation. To compare a specific pose, supply the same explicit
orientation in both calls. Quaternion components are ordered `[x, y, z, w]`.

A constrained preview reports a feasible result and how far it falls short.
Motion follows a checked joint-space path. Check physical clearance separately.
See [commands and outcomes](write-your-own-loop.md#commands-and-outcomes).

Pose projections include `jaw_yaw_ranges` when the robot profile declares
`jaw_yaw_roll_joint`. This optional setting names an arm joint whose positive
rotation increases jaw yaw by the same angle while preserving the approach.
For a custom SO-101 profile with the standard joint names, use
`jaw_yaw_roll_joint = "wrist_roll"`. In raw controller JSON, use the exact driven
URDF joint name, including the arm prefix when present.

## Read joint feedback

`GET /state` returns a `control_groups` array. Match each group by its
`control_group` name and use its own `joint_names` to interpret measured
and commanded values. For a [calibrated group](controller.md#calibrated-commands),
read `measured_planar_pose`, `measured_scalar` or `measured_binary`. These
fields require live feedback.

Each entry in `fixed_joint_origins` has a `joint` from that group's
`joint_names` and an `origin_meters` position in the shared robot frame.
On a [mobile robot](controller-configuration.md#drive-a-base-with-two-arms)
this frame moves with the chassis.
The server applies the configured base placement and includes driven joints with rigid paths from
the robot base to their parent links. The list is empty when no fixed origins
are available. Model-facing tool output uses `origin_mm`.

## Guard process and stop behaviour

On Unix hardware controllers, the independent guard can supervise a hold
after controller loss and release torque if the hold becomes unsafe or times
out. It depends on the host, power and serial link. The
[ESP32-S3 firmware](../firmware/esp32/README.md) stops issuing setpoints after
connection loss. Powered servos can continue holding their last goal.

A software stop brakes and holds the arm. Disabling releases torque, and an
unsupported arm can fall. A physical power cutoff operates separately from the
controller. See [failure responses](control-invariants.md#failure-responses)
for protective stops and recovery.

### Durable job runs

Use `GET /job-runs/{id}` for status, `GET /job-runs/{id}/completion` to wait,
and `POST /job-runs/{id}/cancel` to request cancellation. Use the same job ID
after reconnecting to the server, including after a restart. The completion
endpoint returns the terminal record or `null` while the job remains active.

On a server with job history, the acceptance record is durable before the
server acknowledges it. Retry with the original request payload and request
ID to recover the accepted job ID. Reusing the ID with a different payload
returns HTTP 409. A stored submission requires a purpose and a request
fingerprint. If the server restarts before committing
acceptance, an identical retry reports the recorded interruption with HTTP
409. Inspect the trace for that ID to confirm that dispatch never began
before submitting again with a fresh ID.

[Interactive jobs](control-model.md#batch-and-interactive-jobs) enter `running`
without a compilation. Batch jobs start in `preparing`. The server commits a `dispatch_intent` checkpoint
before handing the step to the controller, and a `running` checkpoint when
it records the controller receipts. After restart, `dispatch_not_started`
identifies a step that remained in preparation. A step that crossed the
checkpoint without a recorded terminal outcome reports `admission_unknown`. Use current
feedback when planning the next run.
Cancellation progresses through `canceling` to `canceled` when the controller
confirms the stop. An unconfirmed stop retains the arm receipts and reports an
uncertain outcome.

## Client request timing

The CLI and the Rust, Python and TypeScript SDKs propagate W3C trace context
by default. A server exporting sampled traces can request a timing for a
successful API call by returning `X-RUA-Timing-Parent`. The client posts
`elapsed_ms` to `/v1/client-timings` on the same API origin with the original
authentication and the server span as parent. A deployment mounted under
`/lab` receives reports at `/lab/v1/client-timings`. Only versioned API calls
report timings. Reports run in the background with at most four in flight and no
application retries. Short-lived clients can exit before delivery.

Compare `rua.client.elapsed_ms` on the report span with its parent request
duration. Timing starts after credential resolution and ends when the
response headers arrive. It excludes downloading the body, rendering,
and real-time media. Treat the
number as client-reported. A timeout before headers cannot report this way.

Set `OTEL_SDK_DISABLED=true` or `OTEL_TRACES_EXPORTER=none` before creating
clients to opt out. TypeScript clients also accept `{ telemetry: false }` in
the browser or Node. Explicit job metadata and the server's own tracing
are independent of this setting.

## Job trace export

Set `OTEL_EXPORTER_OTLP_ENDPOINT` on the server to send job spans to an
OTLP HTTP collector. For a full traces URL, including the path, use
`OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`. Leave both unset to disable export.
The default service name is `hebbian-rua-server` and can be set with
`OTEL_SERVICE_NAME`.

The trace includes submission, execution, step preparation, durable dispatch
intent, controller handoff, and outcome waits. Use the run ID to look up
the durable job history. Export runs in batches outside the controller
handoff path.

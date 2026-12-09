# RUA server reference

Follow [getting started](getting-started.md) to set up a physical arm.
Use [simulation](simulation.md) to test without hardware. The
[OpenAPI contract](../schemas/openapi.json) describes the server API.

## RUA server

The server serves state, commands, events, camera access and recordings.
`hebbian-rua` is a [separate client CLI](../cli/README.md). The [server configuration](controller.md#configuring-the-server)
assigns arms to controllers, and each robot profile supplies its model, hardware
mapping and limits. Use a separate work directory for each
running server. See [serve options](../server/src/commands/mod.rs) or run
`uv run cargo run -p hebbian-rua-server -- serve --help` for flags
and defaults.

On Linux, the server and its supervised controller use mimalloc for Rust heap
allocations. The separate media companion uses its own allocator.

The server supervises its local controllers and the media companion. A media
restart interrupts snapshots and live publishing while control and state
remain available. `GET /media/status` reports service and camera errors. The
server resolves LiveKit and recording requirements at startup. See
[configuration](cameras.md#rua-configuration) for local-only mode and FFmpeg.
After a controller failure, use explicit recovery before resuming control.

Support and disable the arm before restarting the server to apply code,
profile or environment changes. A graceful shutdown can attempt to return to
the recorded rest pose before releasing torque. See
[failure handling](control-invariants.md#failure-responses).

### Run the controller on the arm's computer

By default, the server starts its local controller groups, which connect over
loopback. For a hosted controller, configure a `remote` group and make the arm's
calibration available when preparing its configuration. The example below uses
a manually provisioned credential. See
[remote enrollment](controller.md#enrolling-a-remote-so-101) for pairing and
managed reconnect.

Provision a distinct random UUID v4 for the group and set
`RUA_CONTROLLER_CREDENTIAL` on the server and arm computer. Keep this credential
separate from participant API keys. Use a TLS certificate the arm computer trusts.

```json
{
  "arms": { "arm": { "profile": "so101.toml", "profile_arm": "arm" } },
  "controllers": {
    "main": {
      "arms": ["arm"],
      "deployment": {
        "mode": "remote",
        "address": "0.0.0.0:8793",
        "credential_env": "RUA_CONTROLLER_CREDENTIAL",
        "tls_certificate": "fullchain.pem",
        "tls_key": "private-key.pem",
        "usb_serials": { "arm": "ARM_A" }
      }
    }
  }
}
```

```sh
hebbian-rua-server serve --config /path/to/server.json --work-directory /path/to/work
```

Replace `ARM_A` with the USB servo adapter's serial. On the arm computer,
set the group credential and start the controller.

```sh
hebbian-rua-server controller --server-endpoint https://controller.example.com:8793
```

The controller downloads its configuration and model assets, then matches the
USB adapter by serial. See [controller configuration](controller.md#configuring-the-server)
for manual setup and supported model files.

The controller initiates the connection, so it needs outbound TCP access to the
TLS listener. The public HTTP API and team routing still use their existing
addresses. With the explicit `--server-endpoint` launch above, the controller
exits if it loses the server connection. Follow the arm recovery procedure
before restarting it. A controller started from a saved enrollment also ends
its motor session on disconnect, and its supervisor retries transient failures.
The server waits for fresh disabled feedback and ends the control lease when
no controller group remains online.

### Check a running server

```sh
rua status --camera wrist
```

The check looks for advancing arm feedback, which works with torque off, and
requests a fresh JPEG from the named camera. Leave out `--camera` to skip the
snapshot check. For a server on another address, pass `--server URL`.

The LiveKit check briefly joins the room without publishing or subscribing to
tracks. It reports whether video is published, the room is waiting for cameras,
or the join failed. With LiveKit off, local server and camera checks still
run. A failed check returns a nonzero exit status. Add
`--require-livekit-video` when setup or automation requires published video.

A JPEG snapshot may include `X-Captured-At-Unix-Ns`, the frame's capture time
as Unix nanoseconds. The hosted gateway forwards this header when present.

### HTTP and event access

Use the [OpenAPI contract](../schemas/openapi.json) for routes and payloads.
The [server route table](../server-schema/src/lib.rs) owns those descriptions.

- To retry a submission after a lost reply, reuse the operation ID and the
  original request body. A different body with that ID conflicts. An expired
  outcome returns HTTP 410 on retry. Inspect or cancel a running request by
  operation ID. See [request tracking](../server-core/src/server_api/submissions.rs).
- Send stream goal updates with increasing sequence numbers for the same
  operation ID. The stream keeps the speed set when it started.
- Release a job stream with `POST /operations/{id}/finish-stream`. Wait for
  the job run to confirm the controller wrote the braking hold. Cancellation
  and the watchdog still produce stopped runs.
- Resume the event stream with the last event ID. If its history is unavailable,
  the server begins that stream with a fresh state snapshot. Streams use
  keepalives while idle. Hosted streams can close when their authorization
  expires. Reconnect with a current credential and the last received event ID.
  [Event replay](../server-core/src/server_api/events.rs).
- Revoke control with `POST /leases/revoke`. Include the server instance ID
  and reuse the request ID on retry. A successful response confirms that the
  stop settled and the lease cleared. When acquisition is refused because
  another client holds the lease, the JSON reply includes the holder observed
  at refusal. [Server routes](../server-schema/src/lib.rs).
- Run telemetry travels on the same HTTP stream as SSE events named `run`.
  Omit `X-RUA-Run-Cursor` or use `latest` to begin with the current run
  snapshot. Use `<server-instance>:<sequence>` to resume after a delivered
  run record. The response returns the current server instance in this
  header. An expired run cursor or a server restart
  produces `run_resync` and a fresh run snapshot while state replay uses
  its own cursor.
- Request [observations](../server-schema/src/lib.rs) to read arm state and camera
  snapshots together. Required cameras must return an image. The returned arm
  revisions let you reject motion based on a stale observation. A lease holder
  can add a `wait` with the selected arm, lease token and a deadline of up to
  five seconds. The server waits for arm recovery and fresh required
  camera frames and reports a timeout, an arm that became disabled or faulted,
  or HTTP 403 if the lease was lost.

### Robot capabilities

`GET /robot` describes the configured arms, supported motion types, grippers,
and camera inventory without waiting for arm feedback. A null camera inventory
means the server could not obtain it. Use `observe_robot` for current state and
images. The SDK tool catalog also offers `describe_robot` for agents that need
to look up capabilities during a task.

### SDK recovery behavior

The SDKs resume server state and run telemetry with independent cursors and
refresh the affected snapshot when its history expires. See [control leases](control-model.md#control-leases)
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
To label a human demonstration, submit a job under a manual lease with
`demonstration_label`. The label and recording references are saved with the run.

A job submission requires a nonblank `purpose` describing what the job should accomplish.
The server saves it on the run and includes it in history text search.
The default `run_job` tool requires `purpose`. With the CLI, pass
`--purpose "Lift the part clear of the tray"` to `job run` or `compilation run`.

Harnesses can save model turns and tool results through `POST /history/events`.
Keep the event ID stable when retrying. A successful response means the event
is in durable storage. Reusing an ID with a different payload returns HTTP 409.
Read task events through `GET /history/tasks/{id}/events/{after}`, starting with
cursor `0`. Job requests can carry task, turn, and tool-call IDs alongside W3C
trace context in `trace_context`.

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
while connected. A server advertises this capability via `GET /instance`.
The SDK rejects a completion-waiting command before submission if the server
needs an upgrade. Admission-only submissions still return as soon as admitted.
Cancel a command or job through `POST /operations/{id}/cancel`
using its original server instance and lease. This also fences a submission
that has yet to reach the server.

The SDKs wait for jobs through
`GET /job-runs/{server_instance_id}/{id}/completion`. The adjacent
`GET /job-runs/{server_instance_id}/{id}` and
`POST /job-runs/{server_instance_id}/{id}/cancel` routes inspect and cancel a run.
Both route parameters are UUIDs. These routes return HTTP 409 if the accepting
server instance has changed. Use lowercase letters, digits, and hyphens when
choosing new hosted arm IDs. Put human-readable names in arm metadata.
The completion route returns the terminal
record, `null` if the job is still running after twenty seconds, or
HTTP 404 if the execution is unknown or has been evicted. A caller can
stop waiting without cancelling the execution. Use the updated SDKs with
a server that exposes this route.

## Control, tools and results

See the [control model](control-model.md) for leases, command outcomes, jobs and [explicit compilation](control-model.md#compile-before-running).
[Write your own loop](write-your-own-loop.md) covers direct commands and tool
selection. [Model output](model-output.md) describes the data shown to models.

## Pose preview — no motor commands

Preview checks one or more independent Cartesian targets against the current
arm configuration. Results stay in input order. See the [tool catalog](../schemas/robot-tools.json)
for model-facing inputs and the [planner](../server-core/src/planning/mod.rs) for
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
Both bundled SO-101 profiles declare it. Custom SO-101 profiles that previously
inferred this capability from the joint name should set
`jaw_yaw_roll_joint = "wrist_roll"`. In raw controller JSON, use the exact driven
URDF joint name, including the arm prefix when present.

Each arm in `GET /state` reports `fixed_joint_origins` in place of the previous
shoulder-pan field. Entries have a `joint` from the server's `joint_names` and
an `origin_meters` position in the robot world frame. The server applies the
configured base placement and includes driven arm joints with rigid paths from
the robot base to their parent links. The list is empty when no fixed origins
are available. Model-facing tool output uses `origin_mm`.

## Cameras

[Camera setup](cameras.md) covers USB, phone and LiveKit feeds. Start the server
with `--local-only-no-remote-cameras` to serve local USB and simulator snapshots
to SDK clients without LiveKit. See
[simulator integration](simulators.md) for other engines.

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

### Server-bound job runs

Use `GET /job-runs/{server_instance_id}/{id}` for instance-bound status,
`GET /job-runs/{server_instance_id}/{id}/completion` to wait, and
`POST /job-runs/{server_instance_id}/{id}/cancel` to cancel. The server checks
the instance before looking up or cancelling the execution. A different
instance returns HTTP 409, including after a restart at the same URL. The
corresponding routes under `/job-runs/{id}` accept a bare job run ID.
SDK execution handles retain the instance from the accepted submission and
the connection used for it. Create a new connection when selecting a different
server. A TypeScript URL callback is evaluated once at connection creation.

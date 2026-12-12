# RUA server reference

Use the [Cloud Quickstart](cloud-quickstart.md) for an assigned arm,
[Getting Started](getting-started.md) for a self-managed arm, or
[simulation](simulation.md) to test without hardware. The
[OpenAPI contract](../schemas/openapi.json) describes the server API.

## RUA server

The server serves state, commands, events, camera access and recordings.
`rua` is the [client CLI](../cli/README.md). The [server configuration](controller.md#configuring-the-server)
assigns arms to controllers, and each robot profile supplies its model, hardware
mapping and limits. Use a separate work directory for each
running server. See [serve options](../server/src/commands/mod.rs) or run
`uv run cargo run -p hebbian-rua-server -- serve --help` for flags
and defaults.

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

Update the server, controller (including firmware), media service, viewer and
SDKs together. Generate per-arm JSON again from your profiles. The server
identifies a configuration by its contents, so a change in the generated
fields can change compilation IDs. Recompile saved job sources before use.

RUA does not migrate saved files. History reads require the current submission
and job formats, and [finalized recordings](recording.md) require a
`/recording/status` message. Keep the matching software available if you
need to inspect data written in other formats.

### Run the controller on the arm's computer

The controller initiates an outbound connection to the remote listener.
See the [controller guide](controller.md#enrolling-a-remote-so-101) for pairing,
manual credentials, and reconnect behavior.

### Inspect or change a controller group

Use [controller configuration](controller-configuration.md) to check the
server setup offline, inspect live feedback and replace a group's approved
configuration on a running server.

### Check a running server

```sh
cargo run --locked -p hebbian-rua-server -- status --camera wrist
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
  operation ID. See [request tracking](../server-core/src/runtime/submissions.rs).
- The hosted gateway sends a `rua_stream_rotate` event before a planned event
  stream closure. After that event and a clean end of the stream, reopen the
  authenticated stream with the last applied event ID. If the replacement stream fails, follow the normal disconnect
  handling. The marker itself has no cursor.
- Resume the event stream with the last event ID. If its history is unavailable,
  the server begins that stream with a fresh state snapshot. Streams use
  keepalives while idle. [Event replay](../server-core/src/runtime/events.rs).
- Run telemetry travels on the same HTTP stream as SSE events named `run`.
  Omit `X-RUA-Run-Cursor` or use `latest` to begin with the current run
  snapshot. An initial numeric sequence starts replay within the current
  instance. Use `<server-instance>:<sequence>` to resume after a delivered
  run record. Forward the response header to clients so they can verify the
  server instance against the snapshot. An expired run cursor or a server restart
  produces `run_resync` and a fresh run snapshot while state replay uses
  its own cursor.
- Request [observations](../server-schema/src/lib.rs) to read arm state and camera
  snapshots together. Required cameras must return an image. The returned arm
  revisions let you reject motion based on a stale observation. Add a `wait`
  with the selected arm and a deadline of up to five seconds to wait for
  arm recovery and fresh required camera frames.

### Robot capabilities

`GET /robot` describes the configured arms, supported motion types, grippers,
and camera inventory without waiting for arm feedback. A null camera inventory
means the server could not obtain it. Use `observe_robot` for current state and
images. The SDK tool catalog also offers `describe_robot` for agents that need
to look up capabilities during a task.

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

Each arm in `GET /state` reports `fixed_joint_origins`. Entries have a `joint` from the server's `joint_names` and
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

Every job starts in `preparing`. The server commits a `dispatch_intent` checkpoint
before handing the step to the controller, and a `running` checkpoint when
it records the controller receipts. After restart, `dispatch_not_started`
identifies a step that remained in preparation. A step that crossed the
checkpoint without a recorded terminal outcome reports `admission_unknown`. Use current
feedback when planning the next run.
Cancellation progresses through `canceling` to `canceled` when the controller
confirms the stop. An unconfirmed stop retains the arm receipts and reports an
uncertain outcome.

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

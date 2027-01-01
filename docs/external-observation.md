# Read live joints from an external driver

An independently started driver can supply measurements to a stock Unix
controller over a local socket. The controller loads a profile and URDF.
The vendor process owns the sensor, its libraries and its calibration.
RUA never imports or launches the driver. The `external_observation` backend
has no power, motion, gripper command or guard operations.

The [LIBERO example](../examples/libero/README.md) uses this interface to
read a seven-joint Panda while LIBERO retains its native controller.

## Try the two-axis example

The [example package](../examples/external_observation) supplies a pan and
tilt model, controller assignment and Python driver. Two virtual dials in
`angles.json` stand in for stationary, unloaded sensors. No hardware is needed.

Build [matching SDK and server wheels](install-from-source.md#build-matching-adapter-wheels).
To package the vendor example from source, run
`uv build --wheel --out-dir dist examples/external_observation`. Reuse the
RUA wheels for future drivers. Put the three wheels in one directory
and set `WHEELS` to its absolute path. In a terminal with
[uv](https://docs.astral.sh/uv/), run the following outside the checkout.

```sh
demo="$(mktemp -d /tmp/rua-head.XXXXXXXX)"
cd "$demo"
pwd
uv venv --python 3.14 .venv
uv pip install --python .venv/bin/python \
  "$WHEELS"/hebbian_rua-*.whl "$WHEELS"/hebbian_rua_server-*.whl \
  "$WHEELS"/rua_head_example-*.whl
.venv/bin/rua-head-example init bench
.venv/bin/rua-head-example serve bench
```

In a second terminal, change to the directory printed by `pwd`. Start the server.

```sh
umask 077
openssl rand -hex 32 > operator-token
RUA_MANAGEMENT_TOKEN="$(cat operator-token)" RUA_DATABASE_URL="sqlite://$PWD/rua.sqlite3" \
.venv/bin/hebbian-rua-server serve \
  --profile-directory "$PWD/bench" \
  --work-directory "$PWD/work" \
  --config bench/server.json \
  --local-only-no-remote-cameras
```

In a third terminal in the same directory, register the controller once.

```sh
RUA_MANAGEMENT_TOKEN="$(cat operator-token)" RUA_API_URL=http://127.0.0.1:8792 \
  .venv/bin/rua operator controllers apply main bench/configuration/controllers/main.json
```

When the server prints `Start controller`, start the controller with the
observation socket selected on the robot host.

```sh
RUA_OBSERVATION_SOCKET_HEAD="$PWD/bench/head.sock" \
.venv/bin/hebbian-rua-server controller --connection-file "$PWD/work/controllers/main/controller.connection"
```

The deployment uses `hardware` to select a registered backend. Both the
profile and the controller record are required. The camera companion is
unnecessary for reading joints. Without it, a camera warning is expected.
If the socket is missing or the handshake fails, the controller stays
offline. The server still answers HTTP requests for inspection. Check the
startup diagnostics, fix the driver or binding and restart the controller.

In a fourth terminal, change to the same directory. Wait for the inventory
to report `feedback_fresh: true` before checking the first measurement.

```sh
robots=http://127.0.0.1:8792/v1/robots
curl -fsS "$robots" | .venv/bin/python -m json.tool
robot_id="$(curl -fsS "$robots" | .venv/bin/python -c 'import json,sys; print(json.load(sys.stdin)[0]["id"])')"
curl -fsS "$robots/$robot_id/state" | .venv/bin/python -m json.tool
printf '[-0.5, 0.25]\n' > bench/next.json
mv bench/next.json bench/angles.json
```

Repeat the state request after a cycle. For `bench`, `measured_joints`
changes from `[0.125, -0.25]` to `[-0.5, 0.25]`. This group's
`effort_unit` is `newton_metres` in both state and capabilities. In the inventory,
`control_groups[0].capabilities` reports `supports_joint_moves` and
`supports_pose_moves` as false and `gripper_access` as null. A healthy
observer reports `ready` with its motors disabled. The separate `can_control`
flag describes the credential's scope.

Stop the driver with Ctrl+C and check `/v1/robots` again after the
controller's failure grace period. `feedback_fresh` becomes
false and the robot reports `offline`. In `disconnected` mode, the last
trusted angles may remain visible for diagnosis. The measurement timestamp
and tool pose are null and RUA refuses pose previews. Restart the driver
and verify fresh measurements resume. Stop the
controller, driver and server with Ctrl+C when finished.

## Package a driver

Keep the [profile, model and assignment](../examples/external_observation/src/rua_head_example/files)
together. Configure a separate endpoint for each observed control group.
An observation-only profile can omit both
[`[enable]` and `[guard]`](controller.md#hardware-power-settings-in-profiles).
The endpoint is a name consisting of uppercase letters, digits and
underscores. The profile cannot supply an executable or a socket path.
Configure `control.frequency_hertz` above 1 Hz so the next poll starts
before RUA's one-second feedback freshness limit. Leave enough time for
acquisition and scheduling jitter.

```toml
driver = "backend"
control_groups = ["head"]

[backends.head]
name = "external_observation"
settings = { endpoint = "HEAD" }
```

Set `RUA_OBSERVATION_SOCKET_<endpoint>` to an absolute Unix stream socket
path in an operator-controlled private directory. Use a short path to fit
the Unix socket name limit. Start the driver before the controller. The
[Python helper](../hebbian_rua/adapters/__init__.py) refuses to overwrite any path.
The example cleans up on `SIGINT` or `SIGTERM`. Arrange orderly shutdown for
your driver or let its supervisor manage a private runtime directory.
After a crash, verify the old driver has exited before removing a stale socket.
Keep powered devices on a different controller. External measurements and
response times have no powered-control safety guarantees.

Several sensors can share a local controller without base poses or collision
models when every group uses a registered read-only backend in `hardware`
mode. Use the same control frequency and a separate endpoint for each group.
Remote controllers and controllers that can move still require base poses
and collision models for all groups when they have more than one group.
This includes stand-ins and simulators.

Create a `hebbian_rua.adapters.JointAdapter` with the assigned control group
(`bench` here), the driver's joint order, effort unit and optional gripper
joint. The profile key (`head`) can differ. Call `adapter.serve_observations`
as in the [example driver](../examples/external_observation/src/rua_head_example/__init__.py).
Each read returns an `Observation` containing a `JointState` and the
`capture_time_ns()` timestamp taken at acquisition.
Never give a cached reading a new timestamp. A sensor with no new
measurement must fail the read. Bound the sensor call in the driver.
Sensor errors propagate out of the helper. The helper drops a controller
that leaves a protocol read or write waiting for five seconds. It accepts a
new controller connection after the previous one closes.

## Match readings from one scene

Give each shared physics step or sensor frame one fresh `uuid.uuid4()`.
Pass it as `source_frame_id` on every `Observation` from that frame, and
timestamp each acquisition separately with `capture_time_ns()`. Never
reuse an ID after a reset. Leave it unset for independent sensors.

Groups update independently. With a connected `RuaClient`, match readings
by ID across up to two consecutive updates. Results follow argument order.
Pass `previous` to skip a repeated frame.

```python
left, right = await client.wait_for_source_frame("left", "right")
left, right = await client.wait_for_source_frame(
    "left", "right", previous=left.source_frame_id
)
```

```ts
const [left, right] = await client.waitForSourceFrame(["left", "right"]);
const next = await client.waitForSourceFrame(
  ["left", "right"],
  left.source_frame_id,
);
```

The SDK discards buffered readings on missing labels, lost feedback,
skipped updates or reconnects. It raises `TimeoutError`, or
`RuaTimeoutError` in TypeScript, if no match arrives within 30 seconds. Use the readings for measurements and `await client.state()`
for current command status and interlocks.

## Wire protocol v1

For other languages, use the [generated schema](../schemas/observation.schema.json)
or run `hebbian-rua-server schema --observation`. Send one UTF-8 JSON
object per line, at most 65,536 bytes including LF, with no extra fields.

1. Answer the controller's hello with a description echoing version 1 and
   the connection UUID. List unprefixed joints in order, excluding the jaw.
   The controller checks group, order, units and jaw presence before polling.
2. For each read, echo the connection UUID and request number (starting at
   one). Return one finite value per joint in each vector, a finite jaw
   angle when configured and the host's `CLOCK_MONOTONIC` timestamp in
   nanoseconds. A shared source frame ID must be a UUID v4.

The timestamp must advance and fall between the read request and validation
of its reply. The controller divides the shortest of its period, configured
loop deadlines and one second among all groups on the controller. For this
single group at 10 Hz the read budget is 100 ms. Connecting, handshaking,
sending and receiving share that deadline. Partial frames cannot extend it.

A timeout, disconnect or invalid reply discards the connection. The
[controller](control-invariants.md#failure-responses) handles failed reads
and retries with a new handshake. A driver cannot end the
[session](architecture.md#lifecycle-ownership), enable the device or replay
a job. An external service manager owns driver restarts.

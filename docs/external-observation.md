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

RUA 0.3.1 includes this backend and `hebbian_rua.observation`. The
[public Python release](releasing.md) contains the client and SDK. Use the
matching server from your runtime provider. For multiple passive groups
without base poses or [shared frame IDs](#match-readings-from-one-scene),
build both components from this revision. Self-hosters can produce the two
wheels once from a [prepared checkout](install-from-source.md) with
`uv run rua-dev package component sdk dist` and
`uv run rua-dev package component server dist`.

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

In a second terminal, change to the directory printed by `pwd`. The operator
selects the socket on the controller host. Here the server starts that
controller locally, so it inherits the environment variable.

```sh
RUA_OBSERVATION_SOCKET_HEAD="$PWD/bench/head.sock" \
RUA_WORKSPACE_DATABASE="$PWD/workspaces.sqlite3" \
.venv/bin/hebbian-rua-server serve \
  --profile-directory "$PWD/bench" \
  --config bench/server.json \
  --configuration-directory bench/configuration \
  --local-only-no-remote-cameras
```

The deployment uses `hardware` to select a registered backend. Both the
profile and the controller record are required. The camera companion is
unnecessary for reading joints. Without it, a camera warning is expected.
If the socket is missing or the handshake fails, the controller stays
offline. The server still answers HTTP requests for inspection. Check the
startup diagnostics, fix the driver or binding and restart the example server.

In a third terminal, change to the same directory. Wait for the inventory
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
driver and server with Ctrl+C when finished.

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
[Python helper](../hebbian_rua/observation.py) refuses to overwrite any path.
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

Use `hebbian_rua.observation.serve_observations` as in the
[example driver](../examples/external_observation/src/rua_head_example/__init__.py).
Pass the assigned API control group (`bench` here), which can differ from
the profile key (`head`). Supply the driver's independent joint order,
effort unit and gripper presence. On every callback, acquire one new sample
and return an `Observation`. Call `capture_time_ns()` at acquisition.
Never give a cached reading a new timestamp. A sensor with no new
measurement must fail the read. Bound the sensor call in the driver.
Sensor errors propagate out of the helper. The helper drops a controller
that leaves a protocol read or write waiting for five seconds. It accepts a
new controller connection after the previous one closes.

## Match readings from one scene

RUA updates each group independently. A single state response can contain
the left arm from one physics step and the right arm from the next. Neither
server receipt times nor per-group cycle counts prove the readings came
from the same step.

When your source can identify a shared frame, generate one `uuid.uuid4()`
per frame in the source. Pass it as `source_frame_id` on every `Observation`
from that frame. For example, hold a simulator at one step while each
callback reads its own joints, then advance physics once. Timestamp each
actual acquisition with `capture_time_ns()`. Give the next step a new UUID,
including after a reset. Leave the field unset for independent sensors
or when the source cannot establish a match.

The SDK might always receive updates between the two reads. For example,
one update contains left frame 4 and right frame 3. The next contains
left frame 5 and right frame 4. Match the first left reading with the
second right reading by ID. Keep just one previous update and discard it
if either group loses its label or live feedback.

This example uses groups named `left` and `right`. With a connected client,
call `left, right = await next_pair(client)`. Pass `left.source_frame_id`
as `previous` on the next call to skip repeat readings.

```python
import asyncio
from uuid import UUID

from hebbian_rua import RuaClient
from hebbian_rua.client.contract.server_api import ControlGroupState

Pair = tuple[ControlGroupState, ControlGroupState]


async def next_pair(client: RuaClient, previous: UUID | None = None) -> Pair:
    prior: Pair | None = None
    async with asyncio.timeout(30):
        while True:
            cursor = client.change_stamp()
            state = await client.state()
            live = {
                group.control_group: group
                for group in state.control_groups
                if group.source_frame_id is not None
            }
            if "left" in live and "right" in live:
                left, right = live["left"], live["right"]
                candidates = [(left, right)]
                if prior is not None:
                    prior_left, prior_right = prior
                    candidates.extend([(prior_left, right), (left, prior_right)])
                for candidate_left, candidate_right in candidates:
                    frame = candidate_left.source_frame_id
                    if frame != previous and frame == candidate_right.source_frame_id:
                        return candidate_left, candidate_right
                prior = left, right
            else:
                prior = None
            await client.wait_for_change(cursor)
```

Use the pair for the measured values. Each reading keeps its original
receipt time. Read the current state separately for command status and
interlocks. RUA clears the ID when feedback expires or disconnects.
Matching depends on correct source labels. Readers can miss frames, and
the function raises `TimeoutError` if no pair arrives within 30 seconds.
Other groups continue reporting during an outage, and the controller
never waits for a match.

## Wire protocol v1

Each frame is one UTF-8 JSON object followed by LF, at most 65,536 bytes
including LF. Send exactly one reply per request. Extra fields are rejected.
The controller opens a fresh Unix connection and sends a greeting with a
random UUID.

```json
{"protocol_version":1,"connection_id":"4059ae71-7b61-4fc9-9e8c-a7664c25f46d"}
```

The driver answers with its own layout. Use unprefixed profile joint names
in order, excluding the optional gripper. Efforts must use the profile's
`newton_metres` or `percent_of_rated_load` unit. Position and gripper units
are radians. A mismatch prevents the controller from requesting samples.

```json
{"protocol_version":1,"connection_id":"4059ae71-7b61-4fc9-9e8c-a7664c25f46d","control_group":"bench","joint_names":["pan","tilt"],"angle_unit":"radians","velocity_unit":"radians_per_second","effort_unit":"newton_metres","has_gripper":false}
```

Each read on this connection gets a strictly increasing unsigned 64-bit
request number starting at one.

```json
{"connection_id":"4059ae71-7b61-4fc9-9e8c-a7664c25f46d","request_id":1}
```

Echo both IDs and provide one finite number per joint in each vector.
For [a shared frame](#match-readings-from-one-scene), include an optional
`source_frame_id` as a UUID v4 string in the measurement reply.
Provide a finite `gripper_radians` when configured. Otherwise omit it or
send `null`. Use the host's `CLOCK_MONOTONIC` in nanoseconds as an integer.
The example timestamp is illustrative.

```json
{"connection_id":"4059ae71-7b61-4fc9-9e8c-a7664c25f46d","request_id":1,"captured_monotonic_ns":3546147773088406,"positions_radians":[0.125,-0.25],"velocities_radians_per_second":[0,0],"efforts":[0,0],"gripper_radians":null}
```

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

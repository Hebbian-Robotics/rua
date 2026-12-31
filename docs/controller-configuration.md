# Configure control groups on one controller

A controller coordinates the control groups on one robot. For example, two
arms and a turntable can each have their own driver and profile. Keep all
installed groups in the configuration so the controller can account for
their positions. To move just one, select it in the job.

## Prepare a controller assignment

Follow the [source setup](install-from-source.md#prepare-the-checkout).
Build the server and client from the same revision.

```sh
cargo build --locked -p hebbian-rua-server -p hebbian-rua
```

Save `{}` as `server.json`. The server accepts `files_directory` for relative
file references and `media_room_namespace` for media isolation. The
[server database](install-from-source.md#choose-the-server-database) holds
the hardware and deployment settings. The JSON passed to `apply` describes
the requested setup. Editing it has no effect until you apply a new revision.

Save this example as `pair.json`. It uses two stand-ins with illustrative
mounts. For a registered arm use `{"source":"registered","serial":"ADAPTER_SERIAL"}`
and configure the appropriate deployment mode.

```json
{
  "deployment": {"mode": "stand_in"},
  "control_groups": {
    "left": {
      "source": "profile",
      "profile": "so101-sim-only-no-real-arm",
      "profile_control_group": "arm",
      "base_pose": {"position_meters": [0, 0.2, 0], "yaw_radians": 0}
    },
    "right": {
      "source": "profile",
      "profile": "so101-sim-only-no-real-arm",
      "profile_control_group": "arm",
      "relative_to": "left",
      "base_pose": {"position_meters": [0, -0.4, 0], "yaw_radians": 0}
    }
  }
}
```

Here `right` is mounted 0.4 m along the negative Y axis of the **base** of
`left`. Both profile and registered groups accept `relative_to`. Give each
group in a chain an explicit `base_pose`. RUA combines the offsets and yaw
angles before startup. Mounts are rigid and cannot follow a wrist.

## Drive a base with two arms

The [stand-in configuration](../examples/mobile_manipulator/configuration/controllers/main.json)
mounts two SO-101 arms on one [planar base](../examples/mobile_manipulator/base.toml).
Run it from the checkout after building the binaries above. Use an interactive
shell with job control. This example creates a fresh SQLite database.

```sh
demo="$(mktemp -d)"
token="$(openssl rand -hex 32)"
RUA_DATABASE_URL="sqlite://$demo/rua.sqlite3" RUA_MANAGEMENT_TOKEN="$token" \
target/debug/hebbian-rua-server serve \
  --config examples/mobile_manipulator/server.json \
  --http-address 127.0.0.1:18792 --local-only-no-remote-cameras &
```

When the server prints its HTTP address, apply the assignment in the same
shell and return the server to the foreground.

```sh
RUA_MANAGEMENT_TOKEN="$token" RUA_API_URL=http://127.0.0.1:18792 \
  target/debug/rua operator controllers apply main examples/mobile_manipulator/configuration/controllers/main.json
fg
```

Run the printed [controller command](controller.md#start-a-controller-on-the-server-host)
in a separate terminal. After feedback arrives, run the [two-step job](../examples/mobile_manipulator/move.json).

```sh
export RUA_API_URL=http://127.0.0.1:18792
target/debug/rua connect --no-record
for group in base left right; do target/debug/rua enable "$group"; done
target/debug/rua job run examples/mobile_manipulator/move.json --purpose "Turn and drive"
target/debug/rua state
for group in base left right; do target/debug/rua disable "$group"; done
target/debug/rua disconnect
```

The base travels 100 mm while turning left 90° and both grippers open.
The next 100 mm follows the new heading. Expect `measured_planar_pose`
near (100, 100) mm in the CLI. Each arm's `base_pose` stays fixed on the chassis.
Its `odometry_base_pose` follows the chassis while both groups report live
feedback. Arm poses use the shared chassis frame.

## Enable local configuration management

The management API is opt-in. Use a private directory and a separate random
operator credential. Keep the listener on loopback or protect it with an
authenticated TLS proxy. Do not share the credential with participants.

```sh
umask 077
mkdir -p "$HOME/.config/rua-demo"
test -f "$HOME/.config/rua-demo/operator-token" || openssl rand -hex 32 > "$HOME/.config/rua-demo/operator-token"
RUA_MANAGEMENT_TOKEN="$(cat "$HOME/.config/rua-demo/operator-token")" \
RUA_DATABASE_URL="sqlite://$HOME/.config/rua-demo/rua.sqlite3" \
target/debug/hebbian-rua-server serve --config server.json \
  --local-only-no-remote-cameras
```

Keep the operator directory private and reuse the same stored token on
restart. See [media prerequisites](cameras.md#rua-configuration) for the
companion and camera setup. When managing several controllers in one server,
configure [independent API groups](controller.md#serving-independent-controllers-from-one-process).
From another terminal with the same management token, create the pair
and inspect its runtime status.

```sh
export RUA_MANAGEMENT_TOKEN="$(cat "$HOME/.config/rua-demo/operator-token")"
export RUA_API_URL=http://127.0.0.1:8792
target/debug/rua operator controllers apply pair pair.json
target/debug/rua operator controllers list
target/debug/rua operator controllers show pair
```

Run the printed [controller command](controller.md#start-a-controller-on-the-server-host)
in a separate terminal. On restart, use the same server database. Apply the
assignment only when creating or changing a controller.

To inspect stored assignments without running a server or opening devices,
point `check-setup` at that database. It resolves the default configuration
for each active controller and lists checks that still need a live system.

```sh
RUA_DATABASE_URL="sqlite://$HOME/.config/rua-demo/rua.sqlite3" \
  target/debug/hebbian-rua-server check-setup --config server.json
```

To update the pair, edit the provisioning JSON and run
`rua operator controllers apply pair pair.json --expected-revision 1`,
substituting the revision you read. To drain and retire a controller, use
`rua operator controllers retire pair --expected-revision 2` with its current
revision. Retired controller IDs stay reserved.

## Plan and apply a change

In another terminal with the same working directory, run the following
commands. The example uses jq to edit the complete group configuration.

```sh
export RUA_MANAGEMENT_TOKEN="$(cat "$HOME/.config/rua-demo/operator-token")"
target/debug/rua configuration --group pair status
target/debug/rua configuration --group pair diff
target/debug/rua configuration --group pair show > "$HOME/.config/rua-demo/pair.json"
jq 'del(.control_groups.right)' "$HOME/.config/rua-demo/pair.json" > "$HOME/.config/rua-demo/left.json"
target/debug/rua configuration --group pair plan "$HOME/.config/rua-demo/left.json" > "$HOME/.config/rua-demo/change.json"
cat "$HOME/.config/rua-demo/change.json"
```

The key in `control_groups` is the public name. To install an arm the server was not
started with, give it a new name and its USB adapter serial, for example
`{"control_groups": {"arm1": {"serial": "5B7B009587"}}}`. The server loads its profile and
calibration from the SO-101 arm registry (`$SO101_SETUP_DIRECTORY`), so the
adapter needs an entry there. This works for hardware and remote controllers;
one adapter can belong to only one arm.

Check the server, group, expected revision, changed fields and confirmations.
The example uses stand-ins, so it can switch directly. For physical hardware,
finish jobs, [end the session](sessions.md#how-a-session-ends), support the arms and disable
them. For a local controller, keep the original hardware connected and
reporting fresh feedback through apply. Connect any new adapters first.
If the devices cannot coexist, stop the server and change the startup
configuration offline before restarting. For a remote controller, stop its
worker and motor runtime before rewiring and restart them after applying. Measure any changed base pose in meters and radians and plan the
new bindings against the current revision. Every controller needs at least one control group.

```sh
target/debug/rua configuration --group pair apply "$HOME/.config/rua-demo/change.json"
target/debug/rua configuration --group pair status
```

`diff` compares the approved revision with the last verified settings and live
evidence. Missing observations are unknown. A feed alone cannot prove its
physical USB port.

Review host, arm bindings and mounts in the plan before applying.

The change is committed before its runtime is replaced. Use `--confirm-cameras`
when changing camera roles or ports. Fixed camera devices come from the
server setup. External publishers must be configured on their host. Shared
camera permissions remain provisioned. A camera-only change can keep the
controller connected. An unavailable camera and a controller fault appear
separately in status.

If the assignment changed, start the controller with the new connection file
after the old controller and any guard have exited. A service manager can
handle this restart. Once feedback returns, verify the **exact revision**
returned by apply. Arms and cameras may be offline. For a fresh example the
new revision is 2.

```sh
target/debug/rua configuration --group pair verify --revision 2
```

Verification records the installed configuration as a baseline; it does not
assert that hardware is currently ready. Check status for live feedback and
camera availability. To
restore the pair, confirm the devices and mounts, plan against the saved
`pair.json`, review the new proposal and apply it. The restored pair gets a
new revision even when its controller bundle is identical to an earlier one.

## Handle a blocked or interrupted change

| Result | Next step |
| --- | --- |
| Open session, busy, reserved or active recovery | Resolve the reported blocker before applying. Stop and disable remain available. |
| Stale proposal | Read the latest configuration and make a new plan. |
| Desired and applied revisions differ | Inspect status and retry the reviewed proposal if the target still matches. |
| Current revision differs from the last verified one | Verify the current revision once it is applied. Check controller and media status separately. |

The [Rust SDK](../sdk/src/configuration.rs) exposes `ConfigurationClient` for
operators. Pass the server origin, exact group and operator token separately.
Use `reserve` and `release` around multi-step host changes. Before changing
services, use `status_in_maintenance` with that reservation. A status request
with `X-Rua-Maintenance` returns HTTP 409 if the reservation has expired or
been replaced. An ordinary status read remains available for diagnostics.
Repeating a configuration change never replays a motion command.

The [OpenAPI contract](../schemas/openapi.json) describes the management
routes under `/v1/controllers/{controller_id}/configuration`. GET returns a
strong ETag for the desired revision. Use it in `If-Match` on mutations.
A stale edit yields HTTP 412. Feedback, verification and camera updates do
not change the desired ETag. Participant credentials cannot edit the group.

## Integrate a hosted PostgreSQL configuration authority

For standard self-hosted PostgreSQL, follow
[Choose the server database](install-from-source.md#choose-the-server-database).
Only deployments implementing the database functions below need this
integration. Provision each group in the hosted authority first.
Set `RUA_CONFIGURATION_DATABASE_URL` and `RUA_CONFIGURATION_NAMESPACE`
on the server and leave `RUA_DATABASE_URL` unset. Keep
`RUA_MANAGEMENT_TOKEN` private to the management origin and its gateway.
Remote database connections require verified TLS.

The recommended operator entry point is an authenticated gateway. It
authenticates the signed-in operator and supplies a short-lived proof for
each apply and verify request. If the gateway exposes the API under
`/v1/fleet`, use the gateway's bearer credential and prefix for every
step, including plan and apply.

```sh
RUA_MANAGEMENT_TOKEN="$OPERATOR_SESSION" target/debug/rua configuration \
  --api-url "$GATEWAY_ORIGIN" --api-prefix v1/fleet --group pair status
```

The Rust equivalent is
`ConfigurationClient::with_prefix(origin, &["v1", "fleet"], group, session)`.
An approved plan is tied to its origin, prefix and group. Credentials stay
out of the plan.

A direct PostgreSQL integration needs a trusted issuer. Give the CLI its
one-use proof through `RUA_CONFIGURATION_OPERATOR_PROOF` for the single
apply or verify invocation, or call `client.with_operator_proof(&proof)?`
in Rust. The client sends `X-Rua-Operator-Proof` only on those writes.
Use a fresh proof for the next operation or retry. A caller-supplied
operator name grants no authority. Missing or invalid authorization for
a database write returns HTTP 403.

### Database contract

Provide these functions in the `rua_configuration` schema. Group operations return a
JSONB [configuration revision](../contracts/src/server/configuration.rs).

| Function | Arguments, in order |
| --- | --- |
| `list_controllers` | namespace text |
| `read_controller` | namespace text, controller text |
| `commit_controller` | namespace text, controller text, expected revision bigint, provisioning jsonb, `p_proof` text |
| `retire_controller` | namespace text, controller text, expected revision bigint, `p_proof` text |
| `read_group` | namespace text, group text |
| `commit_group` | namespace text, group text, expected revision bigint, target jsonb, `p_proof` text |
| `verify_group` | namespace text, group text, expected revision bigint, `p_proof` text |
| `list_cameras` | namespace text |
| `read_camera` | namespace text, camera ID text |
| `read_camera_revision` | namespace text, camera ID text, revision bigint |
| `commit_camera` | namespace text, camera ID text, expected revision bigint, camera jsonb, `p_proof` text |
| `record_robot` | namespace text, controller text, composition jsonb, composition SHA-256 text |
| `current_robot` | namespace text, controller text |
| `read_robot` | namespace text, robot ID text |
| `list_robot_records` | namespace text |
| `record_robot_correction` | namespace text, recorded correction jsonb |
| `list_robot_corrections` | namespace text |

Controller reads and writes return a [provisioning revision](../contracts/src/server/controller_provisioning.rs)
with `controller`, `revision`, `provisioning` and optional `retired_unix_millis`.
An unknown controller reads as null. Creation expects revision zero.
Retirement keeps the final provisioning and permanently reserves the ID.
Return the generation and controller array together from `list_controllers`.
Increment the namespace generation in the same transaction as each change.
An identical write leaves both counters unchanged.

The camera functions return a JSONB [camera revision](../contracts/src/server/camera_registry.rs),
or an array of them for `list_cameras`. `read_camera` returns null for an
unknown camera. `commit_camera` creates the camera when the expected revision
is 0, and otherwise advances it by one. Keep every revision readable.

`record_robot` returns the [robot record](../contracts/src/server/robot_registry.rs)
for the controller's composition. Serialize calls for each namespace and
controller, including the first call. If the composition matches the current
record, return it unchanged. Keep the robot ID when filling in a missing
composition or when the only change is identifying a previously unknown
host board. For any other composition change, retire the current record
and create a new robot ID in the same transaction. Returning to an earlier
composition also creates a new ID.

`current_robot` looks up the current record by controller. `read_robot`
looks up a record by ID, including retired robots.
Both lookups return null if there is no match. `list_robot_records` returns
a JSONB array of all records, including retired robots.

`record_robot_correction` appends the supplied `RecordedRobotCorrection` and
returns it unchanged. `list_robot_corrections` returns a JSONB array of
corrections in insertion order.

Restrict the runtime role to its namespace and grant execution of these
functions without direct table writes. For functions that require a proof,
the server passes the credential by the argument name `p_proof`.
The database must authenticate and consume the proof in the same
transaction as the write. Bind it to the authenticated operator, group,
operation and expected revision. Recheck
current access, reject expired or replayed proofs and derive the audit
identity from the verified grant. Never use the proof itself as the author.

Compare revisions under a lock. Keep the revision unchanged for an identical
target and advance it once for a new target. Verification records the exact
current revision and configuration. Report access denial as SQLSTATE
`42501`, a stale revision as `40001`, an invalid binding as `22023` and an
occupied device as `23505`.

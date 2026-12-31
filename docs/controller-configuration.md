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

## Connect your inventory and workspace catalog

The [built-in server database](install-from-source.md#choose-the-server-database)
supports SQLite and PostgreSQL. If your service manages hardware assignments
and operator approvals, set [`ServerExtensions::workspace_storage`](../server/src/entrypoint.rs)
to a `WorkspaceStorage`. Use `catalog` to open the workspace catalog and
`inventory` to return a [`PostgresInventory`](../server/src/inventory.rs)
with a connection pool and an `InventoryPolicy`. Leave `RUA_DATABASE_URL` unset.

The server opens the transaction. Use the supplied connection for each check
and write so permissions and assignments stay valid through commit.

- In `begin`, scope the transaction to the deployment.
- In `authorize_enrollment`, check who may reserve a controller. Only
  pairing code redemption runs without an account or local operator.
- In `lock_robot`, lock the controller assignment while the server records
  the robot's composition.
- In `approve`, verify the operator, target, requested change and expected
  revision. Consume the proof exactly once, even for an unchanged controller
  assignment. Return the resulting revision as JSON.

An authenticated gateway can supply the proof for each apply or verify
request. For direct requests, set `RUA_CONFIGURATION_OPERATOR_PROOF` for
one CLI invocation or use `ConfigurationClient::with_operator_proof` in Rust.
The client sends `X-Rua-Operator-Proof` on the write. Obtain a fresh proof
for each retry.

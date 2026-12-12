# Change the installed arms on one controller

A controller can coordinate several arms. If the arms stay mounted and you
only want one of them to move, select that arm for your run. Keep every
installed arm in the configuration so the controller can account for its
position. Use this procedure when the installed devices or their mounts
actually change.

## Inspect a setup without starting the server

Follow the [source setup](install-from-source.md#prepare-the-checkout).
Build the server and client from the same revision.

```sh
cargo build --locked -p hebbian-rua-server -p hebbian-rua
```

Save this example as `server.json`. It uses two stand-ins with illustrative
mounts and requires no physical arms. For hardware, use your registered
profiles, calibrations and measured mounts.

```json
{
  "arms": {
    "left": {
      "profile": "so101-sim-only-no-real-arm",
      "profile_arm": "arm",
      "base_pose": {"position_meters": [0, 0.2, 0], "yaw_radians": 0}
    },
    "right": {
      "profile": "so101-sim-only-no-real-arm",
      "profile_arm": "arm",
      "base_pose": {"position_meters": [0, -0.2, 0], "yaw_radians": 0}
    }
  },
  "controllers": {
    "pair": {"arms": ["left", "right"], "deployment": {"mode": "stand_in"}}
  }
}
```

```sh
target/debug/hebbian-rua-server check-setup --config server.json
target/debug/hebbian-rua-server schema --group-configuration
```

The first command uses startup's profile, assignment, model, mount and
frequency checks. It prints each provisioned group's initial configuration
and the checks still needed on a live system. It uses temporary scratch space
without creating the server's working files, opening devices, binding a
listener or issuing pairing credentials. The second command prints the
[JSON Schema](../schemas/group-configuration.schema.json) for an editable
group. It is distinct from the [server setup](controller.md#configuring-the-server)
that defines the permitted hardware, network and credentials.

For a local registered SO-101, set the deployment mode to `hardware` and use
`"so101_serial"` on the arm entry in place of `profile` and `profile_arm`.
Supply `so101_config_directory` if your arm registry lives outside its usual
location. The controller resolves the adapter at startup for each selected
arm. Check the physical arm and adapter pairing before applying a change.
An adapter serial alone cannot establish which arm it is plugged into.

## Enable local configuration management

The management API is opt-in. Use a private directory and a separate random
operator credential. Keep the listener on loopback or protect it with an
authenticated TLS proxy. Do not share the credential with participants.

```sh
umask 077
mkdir -p "$HOME/.config/rua-demo"
test -f "$HOME/.config/rua-demo/operator-token" || openssl rand -hex 32 > "$HOME/.config/rua-demo/operator-token"
export RUA_MANAGEMENT_TOKEN="$(cat "$HOME/.config/rua-demo/operator-token")"
target/debug/hebbian-rua-server serve --config server.json \
  --configuration-directory "$HOME/.config/rua-demo/configurations" \
  --local-only-no-remote-cameras
```

Keep the operator directory private and reuse the same stored token on
restart. See [media prerequisites](cameras.md#rua-configuration) for the
companion and camera setup. When managing several controllers in one server,
configure [independent API groups](controller.md#serving-independent-controllers-from-one-process).
The first start initializes each group. Later starts load its approved
revision from the directory, even if the original setup lists more arms.

## Plan and apply a change

In another terminal with the same working directory, run the following
commands. The example uses jq to edit the complete group configuration.

```sh
export RUA_MANAGEMENT_TOKEN="$(cat "$HOME/.config/rua-demo/operator-token")"
target/debug/rua configuration --group pair status
target/debug/rua configuration --group pair diff
target/debug/rua configuration --group pair show > "$HOME/.config/rua-demo/pair.json"
jq 'del(.arms.right)' "$HOME/.config/rua-demo/pair.json" > "$HOME/.config/rua-demo/left.json"
target/debug/rua configuration --group pair plan "$HOME/.config/rua-demo/left.json" > "$HOME/.config/rua-demo/change.json"
cat "$HOME/.config/rua-demo/change.json"
```

Check the server, group, expected revision, changed fields and confirmations.
The example uses stand-ins, so it can switch directly. For physical hardware,
finish jobs and recordings, release control, support the arms and disable
them. While both still report feedback, first plan and apply a configuration
with `parked` set to true and the existing bindings intact. Verify that
revision and confirm the devices are released before disconnecting them.

After removing the old device from the working area, measure any changed
base pose in meters and radians. Set `parked` to false in the new configuration
and generate a fresh plan against the parked revision. An empty arm set is
invalid even when parked.

```sh
target/debug/rua configuration --group pair apply "$HOME/.config/rua-demo/change.json" --confirm-layout
target/debug/rua configuration --group pair status
```

`diff` compares the approved revision with the last verified settings and live
evidence. Missing observations are unknown. A feed alone cannot prove its
physical USB port.

The change is committed before its runtime is replaced. Use `--confirm-cameras`
when changing camera roles or ports. Fixed camera devices come from the
server setup. External publishers must be configured on their host. Shared
camera permissions remain provisioned. A camera-only change can keep the
controller connected. An unavailable camera and a controller fault appear
separately in status.

When the selected arms have fresh feedback, are disabled and all required
camera feeds are current, verify the **exact revision** returned by apply.
For a fresh example the new revision is 2.

```sh
target/debug/rua configuration --group pair verify --revision 2
```

Verification records a baseline. Live checks run again after a restart. To
restore the pair, confirm the devices and mounts, plan against the saved
`pair.json`, review the new proposal and apply it. The restored pair gets a
new revision even when its controller bundle is identical to an earlier one.

## Handle a blocked or interrupted change

| Result | Next step |
| --- | --- |
| Busy, reserved, active recovery or finalizing recording | Resolve the reported blocker before applying. Stop and disable remain available. |
| Stale proposal | Read the latest configuration and make a new plan. |
| Desired and applied revisions differ | Inspect status and retry the reviewed proposal if the target still matches. |
| Current revision differs from the last verified one | Check the live controller and media. Verify the current revision when ready. |
| Parked | The group is intentionally unavailable for runs. Review its bindings before returning it to service. |

The [Rust SDK](../sdk/src/configuration.rs) exposes `ConfigurationClient` for
operators. Pass the server origin, exact group and operator token separately.
Use `reserve` and `release` around multi-step host changes. Reservations
expire automatically. Repeating a configuration change never replays a
motion command.

The [OpenAPI contract](../schemas/openapi.json) describes the management
routes under `/v1/controllers/{controller_id}/configuration`. GET returns a
strong ETag for the desired revision. Use it in `If-Match` on mutations.
A stale edit yields HTTP 412. Feedback, verification and camera updates do
not change the desired ETag. Participant credentials cannot edit the group.

# Run a turntable without a tool frame

This example runs one revolute joint on the local stand-in. It needs no
hardware, calibration, camera or external simulator. The
[profile](turntable.toml) names the `rotation` joint in the adjacent
[URDF](turntable.urdf). Positive angles turn the platform counterclockwise
when viewed from above. Limits are −1.57 to 1.57 radians and effort is in
newton-metres.

From a [prepared checkout](../../docs/install-from-source.md#prepare-the-checkout),
build the server and CLI, then start the server with a temporary SQLite
database. Use an interactive shell with job control.

```sh
cargo build --locked -p hebbian-rua-server -p hebbian-rua
demo="$(mktemp -d)"
token="$(openssl rand -hex 32)"
RUA_DATABASE_URL="sqlite://$demo/rua.sqlite3" RUA_MANAGEMENT_TOKEN="$token" \
target/debug/hebbian-rua-server serve \
  --config examples/rotary_joint/server.json \
  --http-address 127.0.0.1:18792 \
  --local-only-no-remote-cameras &
```

When the server prints its HTTP address, register the controller in the same
shell and bring the server back to the foreground.

```sh
RUA_MANAGEMENT_TOKEN="$token" RUA_API_URL=http://127.0.0.1:18792 \
  target/debug/rua operator controllers apply main examples/rotary_joint/configuration/controllers/main.json
fg
```

Run the printed [controller command](../../docs/controller.md#start-a-controller-on-the-server-host)
with `target/debug/hebbian-rua-server` in another terminal. Once connected,
in a third shell at the checkout root, check that the server lists only
`turntable`. Its capabilities should report `supports_joint_moves` as true
and `supports_pose_moves` as false, with `gripper_access` set to null, even while disabled.

```sh
export RUA_API_URL=http://127.0.0.1:18792
curl -fsS "$RUA_API_URL/v1/robots"
```

Connect to the stand-in, enable the group and run the [30° move](rotate.json).

```sh
target/debug/rua connect --no-record
target/debug/rua enable turntable
target/debug/rua job run examples/rotary_joint/rotate.json --purpose "Turn the platform"
target/debug/rua state
target/debug/rua disable turntable
target/debug/rua disconnect
```

The job should complete with the platform near 30° (0.524 radians).
`disable` returns it to its initial angle. Stop the controller and server with Ctrl+C.

## Adapt the example

Keep the profile and model together when moving the directory outside the
checkout. Omit `tool_frame`, `jaw_closing_axis`, `jaw_yaw_roll_joint` and
`[gripper]` for joint-only control. The server infers `controller = "joints"`.
The server checks speed, acceleration, jerk and geometry for joint moves,
timed waypoints and the return home. It refuses pose goals, pose waypoints,
interactive pose jobs and gripper requests.

For a [socket simulator](../../docs/simulators.md), change the deployment mode
in [the assignment](configuration/controllers/main.json) to `simulator`.
Add `--work-directory /tmp/rua-turntable` to the server command. Connect
your simulator to `/tmp/rua-turntable/turntable.plant.sock`, send
`["rotation"]` as the joint names and use one-element feedback vectors with
`gripper_angle` set to `null`.

### Try a moving turntable

[`turntable_sim.py`](turntable_sim.py) is a small socket simulator for this
example. It models inertia, friction and a PID position controller, so the
platform follows each target with a short delay instead of jumping to it. With
the changes above, start the server and controller, then run the simulator from
the checkout root before the controller's 30 second connection timeout.

```sh
uv run --locked python examples/rotary_joint/turntable_sim.py /tmp/rua-turntable
```

Then connect, enable the group and run the 30° move as before. The inertia and
friction are estimates. Change them at the top of the file to see how the
controller gains follow.

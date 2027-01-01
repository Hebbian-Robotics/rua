# Simulate the SO-101 with MuJoCo

Run a RUA server with one or two simulated SO-101 arms and try the Python
client without physical hardware. See the
[MuJoCo fixture](../examples/mujoco_sim/README.md) for arm and table model details
or the [simulator interface](simulators.md) for other engines.

## Prepare the checkout

Follow [source setup](install-from-source.md#prepare-the-checkout) from the
repository root and [build the media companion](install-from-source.md#build-the-media-companion)
for camera snapshots. Run the simulator and client examples through the root
environment so their Python SDK and the server come from the same checkout.
The root development dependencies include MuJoCo and the model providers used
by the Python examples.

## 1. Run the server with a simulated robot

From the repository root, build the CLI and server. Use an interactive shell
with job control. Each run of this block creates a fresh SQLite database.

```sh
cargo build --locked -p hebbian-rua-server -p hebbian-rua
demo="$(mktemp -d)"
token="$(openssl rand -hex 32)"
RUA_DATABASE_URL="sqlite://$demo/rua.sqlite3" RUA_MANAGEMENT_TOKEN="$token" \
target/debug/hebbian-rua-server serve --local-only-no-remote-cameras \
  --config examples/mujoco_sim/server.json \
  --work-directory /tmp/hebbian-server &
```

When the server prints its HTTP address, use the same shell to register
the controller and bring the server back to the foreground.

```sh
RUA_MANAGEMENT_TOKEN="$token" RUA_API_URL=http://127.0.0.1:8792 \
  target/debug/rua operator controllers apply main examples/mujoco_sim/configuration/controllers/main.json
fg
```

Wait for `Start controller`, then start the controller in a second terminal.

```sh
target/debug/hebbian-rua-server controller --connection-file /tmp/hebbian-server/controllers/main/controller.connection
```

When the controller logs `Simulator plant sockets are ready`, start MuJoCo in a
third terminal.

```sh
uv run --locked python examples/mujoco_sim/run.py \
  --socket-directory /tmp/hebbian-server
```

The first run may download the pinned MJCF model. If the download needs more
than the default 30 seconds, add `--simulator-connect-seconds 120` to the
server command.

## 2. Run hello_robot

Wait for populated `measured_joints` in
`cargo run --locked -p hebbian-rua --bin rua -- state --raw`. Then run the
[Python example](../examples/python/hello_robot.py) in a fourth terminal:

```sh
uv run --locked python examples/python/hello_robot.py --no-record
```

This server has no recording, so the example [connects](sessions.md) with
`--no-record`. It enables the arm, previews a target 160 mm above the table, moves
to it, and opens the gripper after the move completes.

For two arms, repeat the setup with a fresh database, passing
[`examples/mujoco_sim/configuration-bimanual/controllers/main.json`](../examples/mujoco_sim/configuration-bimanual/controllers/main.json)
to `apply`. Restart the controller and MuJoCo. Pass `--control-group left` or
`--control-group right` to `hello_robot.py` to select one.

## Run an ONNX policy

The [policy profile](../examples/mujoco_sim/profiles/policy.toml) selects the
single-arm fixture and the [SO-101 policy adapter](so101-hardware.md#learned-policies).
Place a compatible model at `.cache/so101-policy-assets/policy.onnx` in the
checkout, as configured in [the policy settings](https://github.com/Hebbian-Robotics/so101/blob/main/rua/profiles/so101-policy-settings.toml).
Supply the path to your ONNX Runtime shared library in the server and
controller shells.

```sh
export ORT_DYLIB_PATH=/absolute/path/to/libonnxruntime.so
```

Use the library for your platform, such as `libonnxruntime.dylib` on macOS.
Repeat the setup with a fresh database, passing
[`examples/mujoco_sim/configuration-policy/controllers/main.json`](../examples/mujoco_sim/configuration-policy/controllers/main.json)
to `apply`. Start the controller and MuJoCo as above. Use pose goals to
exercise the policy adapter.

## Camera snapshots

For headless rendering on Linux, install OSMesa (`libosmesa6` on
Ubuntu) or set `MUJOCO_GL` to a backend supported by your system.

```sh
cargo run --locked -p hebbian-rua --bin rua -- camera list
cargo run --locked -p hebbian-rua --bin rua -- camera snapshot sim_overview --out overview.jpg
```

Use `sim_wrist` for a single-arm wrist view or `sim_left_wrist` and
`sim_right_wrist` for the bimanual fixture.

MuJoCo serves JPEG snapshots through the simulator socket. Each snapshot uses
the joint positions reported for that simulation step. For live USB or phone
video, use the [LiveKit room viewer](cameras.md#watch-a-usb-camera).

If a listed camera returns HTTP 504, software rendering may have exceeded
the [server's forwarding timeout](../server/src/camera_proxy.rs). Reduce CPU
load and retry the snapshot. If the server also reports lost feedback,
[restart the simulated server and MuJoCo](#1-run-the-server-with-a-simulated-robot).
Check that joint feedback has resumed before requesting motion.

## Run a model loop

For a single simulated arm, set `OPENAI_API_KEY` in your environment. The
example supplies the model with robot tools and captures images
if you pass a camera name:

```sh
uv run --locked python examples/python/agent_quickstart.py \
  --provider openai --model gpt-6.3-astra "Wave hello" --camera sim_overview --no-record
```

Omit `--camera` for a state-only run. See the
[Python agent guide](../examples/python/README.md#run-an-agent) for other
providers and options.

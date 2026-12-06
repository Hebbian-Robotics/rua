# Simulate the SO-101 with MuJoCo

Run a RUA server with one or two simulated SO-101 arms and try the Python
client without physical hardware. See the
[MuJoCo fixture](../examples/mujoco_sim/README.md) for arm and table model details
or the [simulator interface](simulators.md) for other engines.

## Prepare the checkout

Install [uv](https://docs.astral.sh/uv/getting-started/installation/) and use a
[checkout that pins the examples to RUA 0.1.11](getting-started.md#check-out-the-examples).
Build the server from this checkout for the JSON server configuration below.
The simulator fixture and Python client use their pinned wheel. From the
repository root, install the example dependencies:

```sh
uv sync --project examples/mujoco_sim --locked
uv sync --project examples/python --locked
```

## 1. Run the server with a simulated robot

Start the server from the repository root:

```sh
uv run cargo run --locked -p hebbian-rua-server -- serve --local-only-no-remote-cameras \
  --config examples/mujoco_sim/server.json \
  --work-directory /tmp/hebbian-server
```

When the server logs `Simulator plant sockets are ready`, start MuJoCo in a
second terminal:

```sh
uv run --project examples/mujoco_sim --locked python examples/mujoco_sim/run.py \
  --socket-directory /tmp/hebbian-server
```

The first run may download the pinned MJCF model. If the download needs more
than the default 30 seconds, add `--simulator-connect-seconds 120` to the
server command.

## 2. Run hello_robot

Wait for populated `measured_joints` in [server state](http://127.0.0.1:8792/state)
or run `uv run --project examples/mujoco_sim --locked hebbian-rua --raw state`. Then run the
[Python example](../examples/python/hello_robot.py) in a third terminal:

```sh
uv run --project examples/python --locked python examples/python/hello_robot.py
```

The example enables the arm, previews a target 160 mm above the table, moves
to it, and opens the gripper after the move completes.

The integration check runs this single-arm quickstart under the candidate wheel.
It then connects the packed TypeScript SDK to the same server and verifies
that it can capture the simulator overview camera while holding a lease.

For two arms, restart the server with
[`server-bimanual.json`](../examples/mujoco_sim/server-bimanual.json) in place of
`server.json` and use the same MuJoCo command. Pass `--arm left` or
`--arm right` to `hello_robot.py` to select one.

## Run an ONNX policy

The [policy profile](../examples/mujoco_sim/profiles/policy.toml) selects the
single-arm fixture and the [SO-101 policy adapter](hardware.md#learned-policies).
Supply a compatible ONNX model and an ONNX Runtime shared library. Create a
server configuration that references the policy profile and your model:

```sh
policy_directory="$(mktemp -d)"
cat > "$policy_directory/server.json" <<EOF
{
  "arms": {
    "arm": {
      "profile": "$PWD/examples/mujoco_sim/profiles/policy.toml",
      "profile_arm": "arm",
      "policy_onnx": "/absolute/path/to/policy.onnx"
    }
  },
  "controllers": {
    "main": { "arms": ["arm"], "deployment": { "mode": "simulator" } }
  }
}
EOF

ORT_DYLIB_PATH=/absolute/path/to/libonnxruntime.so \
  uv run cargo run --locked -p hebbian-rua-server -- serve --local-only-no-remote-cameras \
  --config "$policy_directory/server.json" \
  --work-directory /tmp/hebbian-server
```

Use the library for your platform, such as `libonnxruntime.dylib` on macOS.
Start MuJoCo in the second terminal as above. Use pose goals to exercise the
policy adapter. The example profile supplies controller settings; you supply the
model.

## Camera snapshots

The published wheel includes the [media companion](cameras.md#rua-configuration).
For headless rendering on Linux, install OSMesa (`libosmesa6` on
Ubuntu) or set `MUJOCO_GL` to a backend supported by your system.

```sh
uv run --project examples/mujoco_sim --locked hebbian-rua camera list
uv run --project examples/mujoco_sim --locked hebbian-rua camera snapshot sim_overview --out overview.jpg
```

Use `sim_wrist` for a single-arm wrist view or `sim_left_wrist` and
`sim_right_wrist` for the bimanual fixture.

MuJoCo's camera feeds are JPEG snapshots from the simulator socket. The
[LiveKit room viewer](cameras.md#watch-a-usb-camera) shows tracks published to
LiveKit, such as a USB or phone camera.

## Run a model loop

For a single simulated arm, set `OPENAI_API_KEY` in your environment. The
example supplies the model with robot tools and captures images
if you pass a camera name:

```sh
uv run --project examples/python --locked python examples/python/agent_quickstart.py \
  --provider openai --model gpt-6.2-astra "Wave hello" --camera sim_overview
```

Omit `--camera` for a state-only run. See the
[Python agent guide](../examples/python/README.md#run-an-agent) for other
providers and options.

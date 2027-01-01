# Connect your simulator

RUA controls a robot model. You choose, install and run the physics engine.
No simulator, scene or renderer is included in `hebbian-rua`.

The [LIBERO Panda example](../examples/libero/README.md) connects a
seven-joint arm using the Python SDK. One `hebbian_rua.adapters.JointAdapter`
can [read the benchmark's native controller](external-observation.md)
or step an alternate joint-position controller.

Use [a real arm](getting-started.md) whenever available. Reserve a simulator
profile for testing without hardware.

[Prepare the checkout](install-from-source.md#prepare-the-checkout) and
[build the media companion](install-from-source.md#build-the-media-companion).
Save `{}` as `server.json`. Create `main.json`
with this provisioning request. For an external profile, set `profile` to a
TOML path relative to `server.json`. The key under `control_groups` is the
name visible to clients. The `profile_control_group` selects a name from
the profile, which can differ from the public name.

```json
{
  "deployment": { "mode": "simulator" },
  "control_groups": {
    "arm": {
      "source": "profile",
      "profile": "so101-sim-only-no-real-arm",
      "profile_control_group": "arm"
    }
  }
}
```

Start a server with a fresh SQLite database in an interactive shell with job control.

```sh
cargo build --locked -p hebbian-rua-server -p hebbian-rua
demo="$(mktemp -d)"
token="$(openssl rand -hex 32)"
RUA_DATABASE_URL="sqlite://$demo/rua.sqlite3" RUA_MANAGEMENT_TOKEN="$token" \
target/debug/hebbian-rua-server serve --local-only-no-remote-cameras \
  --config server.json --work-directory /tmp/rua-server &
```

When the server prints its HTTP address, register the controller in the same shell.

```sh
RUA_MANAGEMENT_TOKEN="$token" RUA_API_URL=http://127.0.0.1:8792 \
  target/debug/rua operator controllers apply main main.json
fg
```

Run the printed [controller command](controller.md#start-a-controller-on-the-server-host)
separately. Once the controller opens the plant sockets, start your simulator
integration before the connection timeout,
30 seconds by default (`--simulator-connect-seconds`).
For the bundled SO-101 profile it connects to `/tmp/rua-server/arm.plant.sock`.
The `so101-sim-only-no-real-arm` preset and the hardware profile share the
SO-101 control defaults in [`so101-common.toml`](https://github.com/Hebbian-Robotics/so101/blob/main/rua/profiles/so101-common.toml).
The simulator adapter supplies plant feedback and uses its own physics and transport settings.
Each control group has a Unix-domain stream socket named `<name>.plant.sock`.
Control group names in profiles must be unique and use ASCII letters, digits,
underscores or hyphens.
Use a separate work directory for each running server. The socket transport
runs on Unix-like systems. On Windows, run all three processes inside WSL2.

For two simulated arms, create a local profile with
`extends = ["so101-sim-only-no-real-arm", "so101-bimanual-layout"]` and give it a `name`.
Override the base poses to match your scene.

## Profile effort units

The stock SO-101 simulation reports a percentage of rated load based on
how far each target leads its measured joint. To report actuator torque
in newton-metres, provide new limits in joint order in the same profile
that changes the unit. For example, this simulator profile sets a limit
of 1 N·m per joint.

```toml
extends = "so101-sim-only-no-real-arm"

[effort]
unit = "newton_metres"
joint_effort_limits = [1, 1, 1, 1, 1]
```

Changing units drops inherited load calibration. The MuJoCo example then
reads actuator forces. Only `percent_of_rated_load` profiles can set
`reported_load_percent_per_radian_of_lead`. If you supply controller
JSON directly, match its `simulation_model.effort_unit` and limits to
the values you send.

## Adapter contract

For one group, call `adapter.serve_simulation(directory, initial=state, step=step)`.
The callback takes a `SimStep` and returns a measured `JointState`.
For [shared MuJoCo scenes](simulation.md), open a
`hebbian_rua.simulator.PlantConnection` per group. Call `send_hello` on each,
collect every `read_step()`, advance physics once, then `send_state` for each
group. Use substeps when the engine timestep is shorter than the requested duration.

For other languages, connect to the RUA socket and exchange one UTF-8 JSON
object per line. Use the [simulator schema](../schemas/sim-plant.schema.json)
from the matching checkout or `hebbian_rua/sim-plant.schema.json` from the
installed wheel.

1. Send a hello with `protocol_version: 1`, `joint_names` and initial `state`.
   Joint names must match the configured driven joints, including the gripper
   when present. The profile’s `gripper.joint_name` defaults to `gripper`
   and follows the `urdf_naming` rule. For SO-101: `shoulder_pan`, `shoulder_lift`, `elbow_flex`,
   `wrist_flex`, `wrist_roll`, `gripper`.
2. Read a step containing arm target `positions`, `gripper_angle`, `seconds`
   and `powered`. Apply these targets to your actuators and advance your engine
   by `seconds`. With `powered: false`, disable actuator torque and let gravity,
   passive forces and contacts move the arm.
3. Reply with measured `positions`, `velocities`, `efforts` and `gripper_angle`.
   Repeat for each step. Arm vectors exclude the gripper, whose angle is separate.

Angles are radians, velocity is radians/second, time is seconds. Effort units
come from the profile. Feedback must contain finite values with the configured
vector sizes. Disconnects and reply timeouts stop control.

Your adapter owns physics, actuator modeling, contacts, scenes and rendering.
RUA owns target generation and its configured control limits. To publish your
simulator’s frames to LiveKit, choose a [LiveKit startup option](install-from-source.md#choose-camera-and-recording-options)
and restart the server without `--local-only-no-remote-cameras`.

For another robot, supply its URDF, joint order, limits and control profile.
Use `driver = "simulator"` without a `[feetech]` section. You can omit both
[`[enable]` and `[guard]`](controller.md#hardware-power-settings-in-profiles).
Keep engine-specific settings in your simulator application. The
[rotary joint example](../examples/rotary_joint/README.md) uses a single
angle and `null` for `gripper_angle`.

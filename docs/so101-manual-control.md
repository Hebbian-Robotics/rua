# SO-101 manual viewer control

The viewer submits one-step jobs for manual moves on the selected SO-101 arm.

Manual and agent operation use the same motor controller, hardware driver, feedback,
joint limits, trajectory checks and watchdogs.

## Start

For a first run, follow [Getting started](getting-started.md). If the viewer
already shows your arm, go to [Controls](#controls).

### Automatically select a registered SO-101

RUA looks for the [arm's setup and calibration files](so101-calibration.md)
in `$XDG_CONFIG_HOME/so101-setup` (defaulting to `~/.config/so101-setup`).
You can also [set a custom directory](so101-calibration.md#custom-setup-directory).

List connected USB adapters and their registry matches without opening any
serial device:

```sh
cargo run --locked -p hebbian-rua-server -- discover --driver feetech
```

At [startup](install-from-source.md#start-the-server), the server selects
the only registered USB adapter, uses its current
serial port, and installs the registry calibration into LeRobot's calibration
directory if absent. Matching local calibration is reused; differing or malformed
local calibration stops startup without being overwritten. The motor controller's
existing motor-register checks still apply before torque can be enabled; config
discovery itself never changes motor registers or applies PID gains.

If several registered arms are connected, select one with
`--device <USB-serial>`. Duplicate USB serials are refused. To use a
checkout for just one command, pass `--registry-directory /absolute/checkout`.
The same options work with `config --profile auto --control-group arm` to inspect the
resolved controller config. Automatic selection currently handles one SO-101
arm. Native setup names it `arm`. Existing registered TOML profiles retain
their configured names. Bimanual setups use explicit profiles.

### Select the servo supply

Registered arms default to a 12 V supply. For an arm with 7.4 V servos rated
for a 5 V supply, put `supply = "5V"` in `arms/<serial>/power.toml`. This
selects a 4.5–5.5 V operating window. Confirm the servo model first. A 12 V
arm with its servo supply off can also report about 5 V from USB.

### Tune motion for one registered arm

Leave the optional `arms/<serial>/motion.toml` absent if the arm runs well on the
defaults. To tune one arm, create it beside that arm's `setup.toml` and include only
the values you need to change. This example lowers the speed ceiling and the
acceleration and jerk limits:

```toml
[motion]
max_joint_speed = 1.0 # rad/s

[trajectory]
acceleration_limit = 2.0 # rad/s²
jerk_limit = 8.0 # rad/s³
```

The short form inherits the arm's model profile. If you omit
`default_joint_speed`, the inherited default is capped at the new maximum.
If you set it explicitly, it must be at or below the maximum. Rates must be
positive and finite. Inspect the resolved values with
`config --profile auto --control-group arm`, then restart the disabled server.

A tracking trip reports the affected joint, tracking error and allowance,
and commanded and measured joint speeds when available. Individual Feetech IK
moves also report their planned peak and the last adaptive speed request.

An unregistered USB adapter needs its own setup and calibration entry. When
replacing or swapping an adapter, verify which arm it connects to before
reusing calibration.

### Set up each SO-101

For a new arm, keep it supported with torque off and the server stopped.
[Calibrate the arm](so101-calibration.md) and verify the servo settings.
To supply your own port and calibration ID, [use a LeRobot profile](so101-hardware.md#use-an-existing-lerobot-calibration).

#### Check the model before enabling

With the server running and torque off, compare each joint and the
gripper against the 3D model, and correct the registry entry's signs, offsets or
endpoints if needed. Restart the disabled server after calibration changes.
The USB adapter serial identifies the registry entry.

The SO-101 profile includes a provisional `[rest_reference]` with joint positions
and per-joint tolerances observed on one calibrated arm resting on its table.
The wrist-roll tolerance is intentionally broad because wrist rotation does not
determine whether the arm is supported. Compare the 3D model and physical arm
and validate this reference on each assembly; override it in the local profile
if needed. The profile loader's `RestReference::matches` compares measured
joint angles with those tolerances. A matching pose does not establish
physical support, command a move, or change the controller's runtime rest pose
or shutdown behavior.

The selected assembly’s URDF supplies the geometry, including the TPU fingers,
bracket and camera when using the soft-gripper-camera profile. For hardware the controller
converts that arm’s calibration endpoints through its configured signs and
model offsets, and applies those limits to planning, tracking, inverse kinematics, and the
gripper rotation range the preview reports. The bundled URDF limits remain the defaults for simulation. The
controller refuses invalid/missing calibration; startup errors identify the joint
and measured/model limits. A calibration file or profile change requires a
restart of the disabled controller. A two-arm server uses a unique port and
calibration ID per arm. Compose a local profile and substitute the actual ports,
calibration IDs and measured base poses. The signs and offsets are shared, so
both assemblies must use the same joint mapping.

```toml
extends = ["so101", "so101-bimanual-layout"]
name = "two-arms"

[feetech]
ports = { left = "/dev/so101-left", right = "/dev/so101-right" }
calibration_ids = { left = "left", right = "right" }
```

To exercise the interface with a
stand-in with no physics, set the controller deployment mode to `stand_in` in the
[server configuration](controller.md#configuring-the-server) and use different ports
from any real server. The stand-in checks the control interface and configured geometry guards;
it has no physical contact, gravity or servo loads.

Native registered-arm setup uses a 3-second independent guard heartbeat timeout
for both stock and TPU assemblies, including agent runs. Direct hardware
profiles inherit a 0.5-second timeout by default.

## Controls

From the checkout root, use `cargo run --locked -p hebbian-rua --bin rua -- state`
to read the same arms. After [`connect`](sessions.md), use `enable <arm>` for power.
`stop <arm>` works without connecting. See the [CLI guide](../cli/README.md) for the command
installed by the release wheel.

Choose **Manual** while the arm is disabled, then select and enable the arm.
The server reserves the arm for an active job. Use **Stop arms** to interrupt
motion or wait for the run to finish before starting another move.
To continue in Agent mode, follow the
[viewer handoff](getting-started.md#enable-the-arm-in-agent-mode).
The server checks [interlocks and command requirements](control-model.md).

- **Connect & Enable** saves and holds the measured starting pose. **Stop arms**
  stops motion regardless of which client submitted the job.
- The first enable starts or joins a [session](sessions.md). Disabling the last
  enabled arm disconnects this viewer.
- **Disable & Disconnect** returns the arm home automatically before releasing torque.
  It first tries to open the gripper at the current position, then returns to
  the saved joint pose and restores the saved gripper opening. Use this when
  the gripper has a safe release location, the path is clear, and the saved
  pose supports the arm. If the gripper stops short, the joints can still
  return home. Clear the path for anything the gripper may still hold.
  A failed or refused release command stops the return before joint travel.
  The command result reports any jaw shortfall. Once the joints are home,
  restoring the saved opening is best effort. If the jaw stops short,
  the server still releases torque.
  A failed jaw command still stops the sequence. If the arm does not get home,
  it stays powered.
  A saved joint angle just beyond its limit is clamped within the configured
  recovery tolerance. A larger deviation is refused.
  To disable at the current pose, physically support the arm and confirm
  **Disable in place…**.

- **Set goal to current position** copies the measured tool position and gripper
  opening into a preview. Drag the 3D arrows, or open **Motion options** to
  enter X, Y and Z in millimetres and select **Preview coordinates**.
  Dragging previews the goal by default. With **Follow target while dragging**
  checked, the arm moves as you drag. Release to brake and hold.
- **Approach** lets the solver choose an orientation, or holds a downward,
  forward or current approach. **Jaw yaw** sets the gripper rotation. The
  server reports unreachable yaw ranges and reasons when available.
- **Move to goal** sends the latest confirmed preview and then applies the
  previewed gripper opening. A constrained preview is a feasible local result,
  not a globally closest-pose guarantee. An IK arm moves to the previewed
  joints; a policy arm receives the requested pose. The ghost is a prediction,
  not proof of physical tracking or object clearance.
- [Advanced motion limits](control-model.md#per-move-trajectory-caps) in
  **Settings** apply to future planned IK moves. Learned motion uses the
  profile's joint-speed limit.
- **Clear goal** removes the goal and preview. An old
  preview response cannot authorize a move after the goal changes or clears.

The preview checks the robot display meshes against the server's configured
surface plane and leeway. A blocked preview cannot be used for a move, and the last valid ghost remains visible. The server enforces its own
limits for every client. Verify physical clearance from objects and other arms
before moving. See the [surface guard reference](control-invariants.md#table-surface-guard)
for configuration.

## Recovering from a fault

If an arm's bus stops answering for about half a second, the server interrupts
the command, raises the `control_group_disconnected` interlock (motion is refused, and every
arm's revision moves so stale commands are refused) and retries the serial connection. It does not
deliberately turn torque off. Powered servos can continue toward their last goals
while communication is unavailable, so the interrupted command is not a success.
If servo power is lost, software cannot prevent the arm from falling.

After the bus reconnects, the server reads motor positions, torque and health.
If all motors still have torque and the checks pass, it establishes and verifies a
hold at the measured position and clears the interlock; a client continues with a
fresh observation. If a motor lost torque or a recovery check fails, the arm raises
the `recovery_approval_required` interlock and waits for an operator. Inspect and
support the arm, check that the workspace is clear, and approve recovery only when it
is safe; anyone may send `approve_recovery`. The server rechecks the arm and verifies
a hold before clearing the interlock. Inspect the outcome of the interrupted job.

If the server reports a fault, inspect the arm and resolve the cause first. The
viewer offers **Clear fault** when an arm is faulted. It only clears the
controller's fault after it has received recent feedback showing that all motors,
including the gripper, are healthy and disabled. Clearing does not enable or move
the arm. If feedback stays stale while the controller is still online, check the
arm's power and USB connection and inspect the reported fault.

If the motor controller stops responding or exits, the server and viewer stay
available. A separate guard can take over the serial connection and supervise the
arm's hold before releasing it. The viewer reports the controller and guard
status; torque is unknown until the motors answer again. Support every affected
arm before selecting **I have supported all affected arms** and **Reconnect arm**. The
server waits for the guard to release the connection, then checks fresh motor
feedback, faults and torque. The arm returns disabled; select **Connect & Enable**
separately when it is safe to do so.

If reconnect fails, inspect the displayed reason and guard report. Check the USB
connection and power; with the arm supported, power cycle it if needed and retry.
Inspect the original fault before enabling and submitting another job.
For a server or profile change, support and disable the arm before restarting
the server as described in [server operation](reference.md#rua-server).

## Troubleshooting physical tracking

If the ghost reaches a target but the physical arm does not, record the arm move's
outcome, detail, target joints and achieved joints. Compare measured joints with
the ghost and check model signs and offsets. For jerky motion or a hot motor,
stop motion, support the arm, then cut power and let it cool. Check for collision,
binding, mechanical damage and wiring or supply problems before further motion.

Check the affected servo’s actual P/I/D registers against the gains the pinned
so101 runtime defines for its joint (P=32 on shoulder lift and elbow flex, 16
elsewhere; Return_Delay_Time 0, since the factory 250 slows every read). The
driver verifies them during preflight but does **not** write them to the motor. A gain from another robot is not a
safe substitute for measuring this arm. Track temperature, load and error while
investigating, and do not relax the tracking, timing or temperature limits
to hide a problem. The controller owns the serial port while running; do not open
a second motor connection without first safely stopping the disabled controller.

## Hardware validation

The [SO-101 profile](https://github.com/Hebbian-Robotics/so101/blob/main/rua/profiles/so101.toml)
provides starting limits. Per-arm profiles may override them.
Servo gains are defined by joint in the pinned so101 runtime.
Validate tracking, settling, bus timing, load, temperature and supply voltage on
the actual arm before increasing speed. Encoder-based forward kinematics is not
an independent measurement of Cartesian accuracy.

Server code or profile changes require supporting and disabling the arm before
restarting the server. See [server operation](reference.md#rua-server).

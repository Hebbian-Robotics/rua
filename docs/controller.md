# Motor controller

The Unix controller runs a soft-real-time motor loop in a separate process.
Serial I/O, scheduling, torque changes and policy inference can delay a cycle.
[Measure cycle timing](#the-cycle-trace) on the deployed host under representative load.

- [Process and module ownership](architecture.md#server-and-companion-processes)
- [Plan admission and failure responses](control-invariants.md)
- [Inspect and change an installed controller group](controller-configuration.md)
- [Hardware operation](so101-hardware.md)
- [Simulator adapter contract](simulators.md)

The [Linux and macOS CLI release](../cli/README.md#install-and-run-the-cli)
includes the controller for built-in drivers. Use `rua controller start` to
connect to a local server or a [provisioned remote group](#enrolling-a-remote-so-101).

## Building an executable for an existing install

[Prepare the checkout](install-from-source.md#prepare-the-checkout) on the target
machine. The source build also provides `hebbian-rua-server` with both `serve` and `controller`.

```sh
cargo build --locked --release -p hebbian-rua-server
target/release/hebbian-rua-server controller --help
```

## Start a controller on the server host

Run `serve` first. It prints a `Start controller` command for each local
controller, including simulators and stand-ins. Run each command separately,
under the same user account. Until the controller connects and reports fresh
feedback, the robot is visible but unavailable.

For example, with `--work-directory /tmp/rua-server` and controller `main`,
run this in another terminal with the CLI installed.

```sh
rua controller start --connection-file /tmp/rua-server/controllers/main/controller.connection
```

Use matching server and controller versions and the same driver environment. For an adapter
package, use `hebbian-rua-server adapter "$package" controller --connection-file PATH`.
Keep the work directory private. The file contains a loopback credential and
references the current assignment. Use the file in place and keep the server
running. A server restart or assignment replacement publishes a new file.
Choose a fixed work directory for a service manager. Exit code 75 requests
a restart after guard cleanup. Wait for the new connection file before retrying.
The server never starts or restarts the controller. Check the controller
host's logs for guard activity.

## Configuring the server

Use [automatic discovery](install-from-source.md#start-with-a-registered-arm)
for one registered SO-101. For explicit assignments, follow the
[controller provisioning guide](controller-configuration.md). Each key in
`control_groups` is an API name. A registered arm uses its adapter serial.
A profile binding selects a bundled profile or a TOML path relative to
`files_directory`.

Assign groups that coordinate or could collide to the same controller.
For coordinated motion, provide collision models and base poses in a common
frame. Separate controllers can run at different rates.

Start with an empty [database](install-from-source.md#choose-the-server-database)
and [enable management](controller-configuration.md#enable-local-configuration-management)
to serve an empty fleet. Use `rua operator controllers apply` to add the first
controller while the server runs. Each controller must own at least one control group.

The local deployment modes are `hardware`, `simulator`, and `stand_in`.
For a controller on another host, use `remote` with `address`,
`tls_certificate` and `tls_key`. Set `RUA_CONTROLLER_ROOT_KEY` on the
origin to 32 random bytes encoded as 64 hexadecimal digits. Use a separate
root per environment. Only the origin and trusted provisioning runner should
have access. Adding a controller requires no server restart.

### Serving independent controllers from one process

To isolate jobs, events, history, recordings and LiveKit rooms behind one
HTTP listener, give each provisioning record a distinct loopback
`media_address`, such as `127.0.0.1:8871` and `127.0.0.1:8872`.
The record also holds its `storage_id`, `camera_publish_issuer`, `cameras`
and `usb_cameras`.

Each controller group is one robot. The server serves it at
`/v1/robots/{robot_id}`. Pass the server origin to the CLI or SDK and choose
the robot with `--robot` or `RUA_ROBOT`. Each isolated API has its own
instance ID. The private `/groups/<group>`
mount also serves local media and health checks.

| Request | Result |
| --- | --- |
| `GET /v1/robots` | Robots, their control groups and readiness |
| `GET /v1/robots/<robot-id>` | One robot |
| `GET /v1/robots/<robot-id>/state` | State for that robot's control groups |

Set a controller's optional `storage_id` when renaming a controller route that
already has recordings or run history. Use the group's previous storage ID
(or its previous group name if unset). The same ID selects local recordings,
the recording archive, and Postgres run history. IDs must be distinct within
the server regardless of case and follow the same naming rules as controller groups. An unset
ID uses the current group name.

Robot routes cover only that controller. When using a gateway, restrict the
origin to that gateway and set `RUA_REQUIRE_CONTROLLER_MEMBERSHIP=true` to
require the gateway's expected arm set on operator routes under
`/v1/controllers/{controller_id}`.

Configure `cameras` and `usb_cameras` inside each API group. The simulator
camera socket requires an unscoped deployment. The default
`camera_publish_issuer` is `"require_gateway"` and needs a
[gateway token](cameras.md#configure-hosted-camera-publishing). Use
`"allow_local"` only on a local-only origin for loopback publishing.

### Remote controller configuration and status

Give each `remote` group its own TLS listen address. The
controller needs outbound TCP access and must trust the server certificate.
See the [deployment JSON](#launch-a-unix-controller-with-a-provisioned-credential)
for the listener fields. Use [pairing](#enrolling-a-remote-so-101) or provision
the credential directly. On a trusted machine, pipe the output of
`hebbian-rua-server controller-credential main` into your secret manager
for controller `main`. Give each host only its own credential. After rotating
the root, provision all remote controllers again and verify each connection.
Retire the controller ID to revoke its binding.

The peers prefer hybrid `X25519MLKEM768` over TLS 1.3 and support classical
fallback with existing certificates. For new certificates, P-384 and RSA-3072
are classical options. Before using ML-DSA in private PKI, verify the chain and
leaf key with every peer and terminating proxy. Keep a classical certificate
for the [ESP32-S3 controller](../firmware/esp32/README.md) and older controllers.

| Arm assignment | Configuration |
| --- | --- |
| [Registered SO-101](so101-manual-control.md#automatically-select-a-registered-so-101) | Make the registry available on the server. Use `{"source":"registered","serial":"ARM_A"}` to select the adapter and load its setup and calibration. |
| Local configuration files | Pass `--control-group NAME=PATH` per control group and `--hardware` for real servos. Both sides must derive the same configuration ID from the files and assets. Use server-provided configuration for assigned USB serials. |

Each time the server builds a registered arm configuration it reads the current
`setup.toml` and `calibration.json` from the registry. Existing controllers keep
their running configuration until it is rebuilt. The server leaves any
[local LeRobot calibration](so101-hardware.md#use-an-existing-lerobot-calibration) untouched.

Relative paths use the server JSON directory. The server validates calibration
and sends the resulting limits. Keep meshes under the URDF directory and use
self-contained ONNX files within the [transfer limit](../controller-cloud/src/lib.rs).
Unix controllers verify assets by digest and share them across arms in
`$XDG_CACHE_HOME/rua/controller-models` (default `~/.cache/rua/controller-models`).
Support and disable the arms before restarting both processes after changes.

Inspect `GET /v1/robots/{robot_id}/controller`. Losing a controller
fences its arms and stops affected jobs. Other online groups remain available.
For a **local** controller,
[support all affected arms](so101-manual-control.md#recovering-from-a-fault),
check the controller logs and wait for guard cleanup before restarting the
[controller process](#start-a-controller-on-the-server-host).

### Enrolling a remote SO-101

Configure the [remote group](#remote-controller-configuration-and-status).
Before startup, create a private directory and set a separate `pairing_code_file`
per group. As the server user, issue a code for that file. It expires after
15 minutes and replaces any unused code for the group.

```sh
target/release/hebbian-rua-server pairing-code --file /path/to/private/left-controller.pairing
```

A hosted gateway can instead call `POST /v1/controllers/{controller_id}/pairing-code`
on the private origin. Set `pairing_issuer_credential_env` to the variable
holding a separate random UUID v4 bearer credential. Restrict the credential
and endpoint to the gateway.

On the USB host, enter the code when prompted.

```sh
rua controller start --pair --server-endpoint https://controller.example.com:8793
```

For subsequent starts, run `rua controller start`.
Use a distinct `--connection-file PATH` on both invocations for each group.

The controller waits for its adapter and reconnects after brief stream loss.
Check feedback and arm state before resuming. Interrupted commands are never replayed.

For automatic recovery, configure your service manager to restart on exit
75 after a short delay. Allow the guard to finish during shutdown. Exit 1
indicates an error to investigate.

### Launch a Unix controller with a provisioned credential

Set `RUA_CONTROLLER_CREDENTIAL` on the controller host to the
[group credential](#remote-controller-configuration-and-status). Keep it
separate from participant API keys. Replace `ARM_A` with the adapter serial.

Save the provisioning record as `main.json`. Put the certificate and key
in the server's configured files directory.

```json
{
  "control_groups": { "arm": { "source": "registered", "serial": "ARM_A" } },
  "deployment": {
    "mode": "remote",
    "address": "0.0.0.0:8793",
    "tls_certificate": "fullchain.pem",
    "tls_key": "private-key.pem"
  }
}
```

With the [management API](controller-configuration.md#enable-local-configuration-management)
running, provision the controller.

```sh
rua operator controllers apply main main.json
```

On the arm computer, start the controller.

```sh
hebbian-rua-server controller --server-endpoint https://controller.example.com:8793
```

The controller matches adapters by USB serial and caches verified models by
digest under `$XDG_CACHE_HOME/rua/controller-models` (default
`~/.cache/rua/controller-models`).

The controller initiates the connection, so it needs outbound TCP access to the
TLS listener. With the explicit `--server-endpoint` launch above, the controller
exits if it loses the server connection. Follow the arm recovery procedure
before restarting it. A controller started from a saved enrollment can
reconnect while supervising a hold.

Keep model meshes under the URDF directory. The assignment transfer supports
self-contained ONNX policy files. The Unix client uses the
[shared configuration size limit](../controller-cloud/src/lib.rs).

### Update a controller while holding

Use separate services on a Unix host when you need to update the network
controller while a group stays stationary. The ordinary `controller` command
still runs both parts together. First install the two services with all
arms disabled and the old controller stopped.

Create a private directory for each group. Run both commands as its owner
in separate terminals or service units. Give only the motor runtime access
to the USB adapters and only the network controller the saved enrollment.

```sh
install -d -m 0700 "$HOME/.local/share/rua/pair"
hebbian-rua-server motor-runtime --directory "$HOME/.local/share/rua/pair" --hardware
```

```sh
hebbian-rua-server controller --motor-runtime "$HOME/.local/share/rua/pair" --connection-file "$HOME/.config/rua/pair.json"
```

Run each command as a separate service. When the worker disconnects, the
motor runtime stops motion and preserves a settled hold while fresh local
feedback confirms the group remains ready. Torque can stay on throughout
a network outage. Reconnecting does not resume interrupted motion. The motor runtime uses the same exit codes
as the enrolled controller.

For probes, give each service a private `--health-address` such as
`127.0.0.1:9091`. Check `/livez` for responsiveness and `/readyz` for an
active connection. A missing peer can make a healthy process unready. Use only
`/livez` for restart decisions. The worker serves this probe on its relay event
loop and reconnects with jitter. Each new stream gets a fresh controller
identity. Interrupted motion is never replayed. Scrape `/metrics` for readiness,
disconnect count and time to the latest activation. After attachment,
`rua_controller_trace_pending_bytes` and `rua_controller_trace_oldest_seconds`
report completed trace files awaiting upload for that assignment, even during
a disconnect. The age uses the oldest file’s last write time.

Under backpressure, replies can pass queued state samples. The controller
keeps the newest sample per arm among pending updates and preserves the order
of logged events and readiness transitions.

The controller connects to the motor runtime using bidirectional gRPC over
`motor.sock`. This private Unix socket requires no TCP port. Deploy both
services together with the arms disabled or powered off when upgrading to
motor protocol 3. The motor loop reports whether a bus disconnected while
disabled. A powered recovery must finish verifying its hold before handoff.
The shared directory also contains the model cache and trace spool.
Protect it as control access. The controller downloads the assigned configuration
and opens the authenticated stream. The motor runtime resolves the adapters,
runs coordinated trajectories, holds position and monitors feedback. Keep
that process and its guards running throughout a controller update.

1. Stage the replacement and keep the previous executable available. Compare
   `hebbian-rua-server motor-runtime --protocol` on both builds. A mismatch
   requires a full installation with the arms disabled or powered off.
2. On a [managed group](controller-configuration.md#enable-local-configuration-management),
   read `GET /v1/controllers/{id}/configuration/status`. Record the revision,
   configuration ID, motor runtime ID and arm modes. Wait for commands, jobs and reservations
   to finish. The [session](sessions.md) can stay open. Each arm must be holding, disabled or reporting an idle disconnected bus.
   A lost controller connection does not qualify. Independently
   check the host's motor service and its active lock on `motor.lock` in the
   shared directory. The file holds two space-separated UUIDs. The first
   identifies the motor process and must match status. The second confirms
   the server activated this connection. Keep it private. A runtime ID from
   status alone cannot establish who owns the motors.
3. Reserve `POST /v1/controllers/{id}/configuration/maintenance/controller-update`
   with the management credential, the quoted revision in `If-Match` and
   the second UUID from the locked file in `X-Rua-Motor-Attachment`.
   This blocks new work and cannot authorize configuration writes. Both maintenance
   endpoints accept `?duration_seconds=180` to change the reservation expiry
   for that request (default 120 seconds).
4. Send `SIGTERM` to the network controller only. Start the replacement
   immediately with the same arguments and enrollment. Remote control and
   telemetry pause while it reconnects. The motor runtime checks for fresh, settled
   feedback every five seconds while it waits.
5. Read the locked file again. Require the same motor process and a new
   attachment. Check status with that new UUID in `X-Rua-Motor-Attachment`
   and the reservation ID in `X-Rua-Maintenance`. Require fresh
   feedback, unchanged arm modes and matching configuration and motor runtime IDs.
   Release with `DELETE /v1/controllers/{id}/configuration/maintenance` using
   the same ID and revision. Start a fresh run when ready.

If the motor runtime exits, the guard takes over. Follow the
[hardware recovery guidance](so101-hardware.md) before resuming work. Replacing the
motor runtime, changing the assignment or rebooting the host requires disabling
the arms first.

### Run a remote controller on ESP32-S3

The [ESP32-S3 firmware guide](../firmware/esp32/README.md) covers flashing,
wiring, and pairing one SO-101 arm. The firmware accepts assignments up to
6 MiB and runs the shared motion loop and in-loop protective checks.
Unix controllers support learned policy inference, an independent guard,
and local trace spooling. After connection loss, the firmware stops sending
setpoints and powered servos can hold their last goal.

## Joint-only control groups

The [turntable example](../examples/rotary_joint/README.md) runs a local
profile and URDF with one revolute joint. A profile without a tool frame
defaults to `controller = "joints"`. Omit the jaw settings and gripper.
Pose controllers and Feetech profiles require both `tool_frame` and
`jaw_closing_axis`.

A writable joint-only group accepts joint goals, waypoints and rehoming
by default. Read-only groups reject motion regardless of their model.

### Calibrated commands

Set `[command_space]` on a joint-only profile to replace joint goals with
one [calibrated goal](control-model.md#jobs). A single rotary actuator can
use `kind = "scalar"` with `zero_radians` and `one_radians`, or
`kind = "binary"` with `off_radians` and `on_radians`. Both follow the
profile trajectory through intermediate positions. Feedback reports
`measured_scalar` or, when exactly one endpoint matches, `measured_binary`.

For `kind = "planar"`, use the [base profile](../examples/mobile_manipulator/base.toml)
and [URDF](../examples/mobile_manipulator/base.urdf) as a template. One chassis
carries all groups on that controller. Keep collision shapes on the rigid
chassis. The three virtual revolute joints encode odometry in order as
`x / meters_per_radian`, `y / meters_per_radian` and unwrapped yaw in
radians. The scale also converts trajectory and tracking limits. Bound
each step with `max_translation_meters` and `max_yaw_radians`.

A powered driver must opt in through `HardwareDriver::supports_command_space`.
It owns device control, measured feedback and stopping on stale commands.
The default `motion = "holonomic"` allows simultaneous translation and rotation.
For a base that drives straight or turns in place, set
`motion = "straight_or_turn"` in `[command_space]`. Each step must set
`left_mm` to zero and leave either `forward_mm` or `yaw_degrees` at zero.
A driver must reject a profile if it cannot track all allowed motions.
The stand-in models neither wheel dynamics nor obstacles.

## Hardware power settings in profiles

Provide both `[enable]` and `[guard]` if any control group uses Feetech, another
powered backend or a backend unknown to this server. The server preserves
these checks for remote controllers even when it cannot verify their drivers.

Profiles with `driver = "simulator"` or only registered read-only backends
can omit both sections. A profile can inherit them together from a shared
base. The loader validates both sections when supplied and rejects a partial
pair. Only groups that need power settings receive them in the resolved
controller configuration.

## Adding a hardware driver

For live read-only feedback, use the
[external observation protocol](external-observation.md). Vendor drivers
can run outside the checkout with an installed server.

For powered groups, implement [`Plant`](../controller/src/plant.rs),
[`GuardedControlGroup`](../controller/src/guard.rs) and
[`HardwareDriver`](../controller/src/hardware.rs) as in the
[SO-101 adapter](https://github.com/Hebbian-Robotics/so101/blob/main/rua/src/driver.rs).
Register the driver through `ServerExtensions` in your own executable.

The [software turntable](../server/examples/rotary_driver.rs) registers
`Backend::discoverable::<TurntableProfile>()`. Its [profile](../examples/rotary_joint/driver.toml)
uses `HardwareDriver::NAME` for both `driver` and the settings section.
Choose a name distinct from shared fields. Assets resolve beside their TOML file.

- [`HardwareProfile`](../controller/src/hardware/profile.rs) decodes settings,
  checks the layout and resolves calibrated limits per group. With no discovery
  provider, register it with `Backend::profiled`.
- [`HardwareDiscovery`](../server/src/controller_backend/discovery.rs) lists
  devices without opening them. Select a unique match and use
  `load_hardware_profile` to fill in its address before validation.
- For automatic controller downloads, opt in with `HardwareProfile::BIND_DEVICE`.
  Verify the device identity from the profile settings and any assigned serial.
  If the profile knows a stable device ID, return it from `adapter_serial`
  so provisioning can reserve it and verify remote assignments.
  The guard uses a private snapshot of the controller’s bound settings.

For a standalone executable next to a RUA checkout, use the following Cargo
manifest entries. Put the patch at the workspace root so every linked driver
uses the same controller types.

```toml
[dependencies]
anyhow = "1"
serde = { version = "1", features = ["derive"] }
hebbian-rua-server = { path = "../rua/server" }
hebbian-rua-controller = { path = "../rua/controller", features = ["host"] }

[patch."https://github.com/Hebbian-Robotics/rua"]
hebbian-rua-controller = { path = "../rua/controller" }
```

To distribute a prebuilt adapter, ship that executable as `bin/rua-adapter`
with a sibling `robots/` directory at the package root. The server, controller
and guard all run the package executable. Use only trusted packages.

```sh
package=/absolute/path/to/turntable
hebbian-rua-server adapter "$package" drivers
hebbian-rua-server adapter "$package" discover --driver software_turntable
hebbian-rua-server adapter "$package" serve --driver software_turntable --device turntable
```

Validate settings before opening the device. Opening must preserve torque
and targets. Report torque for every joint and optional jaw at startup.
RUA refuses mixed torque. On powered startup the [runner](../controller/src/control_loop/runner.rs)
starts supervision and verifies the hold. Reject powered startup if your
driver cannot recover it. The independent guard must be able to reopen
the same device exclusively, supervise the hold and verify release.
Check cycle timing under load, controller loss, guard takeover, driver
failure and link loss. Reconnection must never replay a command or enable torque.

If users already have controller settings, `Backend::powered::<MyDriver>()`
needs only the driver. Select backends per group with `driver = "backend"`.
This form also works with profiled drivers and uses URDF joint limits.

```toml
driver = "backend"
control_groups = ["arm"]

[backends.arm]
name = "my_registered_backend"
settings = { device = "example-device" }
```

Both forms generate controller JSON with a `backend` entry. A controller can
receive this JSON directly, so always validate it in
`HardwareDriver::validate`. Feetech requires `percent_of_rated_load` for effort
limits.

Before powered motion, verify feedback through the server API. Report joints
in profile order, positions in radians, velocities in rad/s and effort in
the profile's units. Each control group's capabilities expose the configured
`effort_unit`. Read the group's `effort_unit` alongside `measured_joint_efforts`
in state or `efforts` in a controller sample. One group can report
`newton_metres` while another reports `percent_of_rated_load`.
Treat a missing or null unit as unknown. A controller without a profile
can supply the unit with its feedback. See the
[profile example](simulators.md#profile-effort-units) for changing effort
units and supplying compatible limits.

For tactile feedback, set `Feedback.contacts` in Rust or `JointState.contacts`
in a Python simulator or observation driver. Each entry maps a sensor name
to a boolean, for example `{"thumb": true, "index": false}`. Use 1–64 ASCII
letters, digits, underscores or hyphens. Omit sensors without a current
measurement. Live state and the concise model view keep these readings.
Only an explicit `false` means the sensor reported no contact.

## Diagnostic logs

The server, controller and media process write timestamped diagnostics to
stderr. Set `RUST_LOG` on each process to choose levels by module.
For example, `RUST_LOG=warn,hebbian_rua_controller::guard=debug` shows guard
startup details alongside warnings and errors. The guard inherits the controller's filter. Guard reports and the bound HTTP address are emitted
independently of it.

## Live target updates

The controller accepts live motion through the same fenced command link as
other arm commands. These are internal controller messages. The public job API
still takes a fixed plan.

- `StartLiveMotion` takes the first target and returns one command ID. Joint
  targets can include a gripper opening. Learned pose targets require a policy.
- `UpdateLiveMotion` replaces the target for that ID. Sequence numbers start
  at one and may skip values. A late or duplicate update cannot change the
  target or refresh its deadline. The target kind and joint speed stay fixed.
- `FinishLiveMotion` closes updates immediately. The motor loop brakes and
  holds. Updates also expire after `stream_goal_timeout_seconds` without a
  valid target, even between motor ticks.

The controller measures that timeout from local receipt. A sender must discard
superseded input before transmission. Sequence numbers alone cannot identify
a delayed first target.

## Motion path boundaries

| Input | Final reference owner |
| --- | --- |
| Planned joint-space sections | [Trajectory execution](../controller/src/control_loop/activity/trajectory.rs) and [scalar path generator](../controller/src/corner_path.rs) |
| Single-arm pass-through waypoints | [Local Ruckig waypoint solver](../controller/src/corner_path/continuous.rs) |
| Changing joint destinations and normal braking | [Reference filter](../controller/src/reference_filter.rs) |
| Learned pose goals | [Learned reach and stream handling](../controller/src/control_loop/activity/learned.rs) |

Direct moves follow straight joint-space sections. The trajectory generator
retains commanded velocity and acceleration between updates. Applying the
destination filter again would change the [checked path](control-invariants.md#plan-guarantees).

Continuous moves share velocity and acceleration across sections. Each section
outlasts the controller's largest integration step so a delayed cycle cannot
skip a waypoint. The planner checks the path between waypoints. The controller
must confirm each crossing from feedback within the allowed lag and before
the next section ends. Waypoint jaw motion starts after confirmation and a
successful arm write. The move waits for the final jaw command.

The runner computes joint and jaw setpoints before writing either. It lends
adapters a `Plant` write permit for one call. [Grouped trajectories](../controller/src/control_loop/group.rs)
share a progress gate and same-cycle feedback. Completion and checkpoints
require confirmed writes from every member. [Protective checks](control-invariants.md#failure-responses)
can override normal braking and report trips even if the hold write fails.

After enable, the controller verifies the hold over successive cycles before
accepting motion. Other arms continue running. See the
[tracking tests](../controller/tests/integration/tracking.rs) for bounds,
path geometry and stuck arms.

## Learned control

To supply a pose controller from your own Rust crate, implement
[`PolicyDefinition`](../controller/src/policy/registry.rs) and
[`LearnedPolicy`](../controller/src/policy/mod.rs).
Register the definition in `ServerExtensions.policies` alongside your
[hardware driver](#adding-a-hardware-driver). Set the profile's `controller`
to `"policy"`, use the registered name for `[policy].kind` and supply the
model through `[policy].onnx`. Use the same build for server and controller.
The definition checks the layout and rate and loads a separate policy for
each runtime. Each step uses feedback and the current and requested tool
poses to propose joint targets. RUA checks them against joint and tracking
limits before writing to the device.

The [SO-101 model](https://github.com/Hebbian-Robotics/so101/tree/main/policy) predicts joint positions from pose goals and recent feedback. The
[controller](../controller/src/policy/so101.rs) limits how far targets can lead
measured positions and applies the [setpoint guards](../controller/src/motion_guards.rs).
See [model requirements](so101-hardware.md#learned-policies) and
[MuJoCo policy setup](simulation.md#run-an-onnx-policy).

### Previewing a policy pose

A preview reports planned IK joints for an IK arm and the rehearsal endpoint
for a policy arm. [Preview](../controller/src/preview.rs) uses the shared
[reach assessment](../controller/src/policy/reach.rs) with its own policy history
and a stand-in with no physics. It leaves live commands and policy state untouched.
The stand-in has no load, backlash, table or contact, so the result only estimates
policy behavior without them. Apply the [physical arm guide](so101-hardware.md) when
operating hardware.

## The cycle trace

The [trace writer](../controller/src/trace.rs) writes one JSON message per cycle on `/<control_group>/motor_cycles` in MCAP. It defines the fields, queue
capacity and drop accounting. The writer publishes a trace segment after 6,000 records or when it closes
successfully. The local trace API also exposes the current segment. If the
controller exits before closing the trace, the
hidden partial file remains in its trace directory for recovery. From the
checkout root, use the CLI to list traces and download traces:

```sh
rua debug traces list
rua debug traces pull --output ./traces
```

Pass listed IDs to `pull` to select files. Downloads use `<trace-id>.mcap`. Older traces keep their `.jsonl.gz` downloads.
The same ID works with `GET /v1/robots/{robot_id}/traces/{id}` and survives restarts at the same
path.

Local controllers normally write `controller-*-trace.mcap` under
`traces/controller/<control_group>/`. Use `--trace-directory` to change the root.
[Isolated API groups](#serving-independent-controllers-from-one-process)
keep separate trace directories.

Host controllers, including Raspberry Pis, compress each MCAP chunk with
Zstandard on the trace writer thread. The writer flushes every 25 cycles
and seals a segment every 6,000 cycles. Use an MCAP reader with Zstandard
support. Builds without the controller's `host` feature write uncompressed
chunks.

HTTPS controllers queue completed segments and retry uploads on reconnect
with the same enrollment. They retain files until the server confirms the
digest. With an [object store archive](recording.md#recording-archives),
confirmation follows upload to a separate prefix in the recording container.
Archived traces remain available after server disk replacement.
The server keeps every distinct segment without a storage quota. Only enroll trusted controllers. Monitor disk space or object storage costs and configure retention in your storage system.
On managed servers, operators can list completed segments with
`GET /v1/trace-archives/{controller}` and download one with
`GET /v1/trace-archives/{controller}/{trace}`. Use the archive scope (the API group's `storage_id`, or its name if
unset) and the management bearer credential. These endpoints
read the object store directly, including after the controller is removed.

### Export motor health snapshots

Set `RUA_MOTOR_METRICS_PATH` on the motor runtime to publish a Prometheus
textfile every 30 seconds. The file reports the last window's deadline
misses, longest cycle, maximum feedback age and number of arms without
feedback. Compare `rua_pi_motor_sample_unixtime` with the current time to
exclude stale snapshots from stopped runtimes. File writes run on the
diagnostics worker outside the control loop.

The `rua_pi_motor_enabled` gauge samples controller mode at publication.
It is 1 if any arm with fresh feedback is holding or moving, and 0 if all
arms have fresh feedback and none are in those modes. Otherwise the field
is absent. Treat missing or stale samples as unknown. This gauge cannot
confirm individual motor torque or whether an arm is safe to handle.

The same file includes per-controller motion statistics from measured joint
positions. Counters reset when the motor loop restarts.

- `rua_pi_motor_joint_travel_radians_total` sums absolute joint travel. Each
  joint must move at least 0.01 radians from its last counted position.
- `rua_pi_motor_motion_seconds_total` sums estimated active arm-seconds.
  Each arm contributes the duration of each roughly 100 ms interval with
  counted travel, even if several joints moved. Missing feedback resets the
  baseline and discards the incomplete interval.
- `rua_pi_motor_motion_seconds` reports active arm-seconds in the latest
  reporting window. Multiple arms can contribute simultaneously.
- `rua_pi_motor_max_tracking_error_radians` reports the largest absolute
  difference from the preceding powered cycle's target in that window.

These estimates are for monitoring only. Small movements can go uncounted.

### Read recorded cycles

The channel metadata records the control group, joint names, effort unit when known,
and trace start. The MCAP log time is `capturedUnixNano`. Preserve monotonic
read and write times for delay measurements. A gap in cycle numbers means
samples are missing. Feedback precedes this cycle's command. Compare it to
the previous command only when cycle numbers are consecutive.

```python
import json
from mcap.reader import make_reader

with open("trace.mcap", "rb") as source:
    for _, channel, message in make_reader(source).iter_messages(log_time_order=False):
        cycle = json.loads(message.data)
        print(channel.topic, cycle["cycle"], cycle["timings"]["actualCycleSeconds"])
```

Install the `mcap` Python package to run the example on a finished trace.
A live file can lack its final index. Recover a copy with `mcap recover`
before using indexed readers. Legacy downloads contain gzip-compressed JSON lines.

### Measure cycle timing

Use the deadline from the profile deployed for the run. Read
`timings.actualCycleSeconds` for each cycle. For example, the bundled
[SO-101 profile](https://github.com/Hebbian-Robotics/so101/blob/main/rua/profiles/so101-common.toml)
uses 200 ms.

- Compare `seconds` on consecutive cycles. `cycleSeconds` caps the integration
  step. Deadline comparisons use only recorded actual intervals. Missing rows
  or an abrupt stop can hide an overrun, so check [logs](#diagnostic-logs).
- For slow cycles, inspect admission, feedback, inference and write timings.
  These include scheduling delays. A batch budget cannot preempt one request
  or serial operation. Use hardware traces for hardware timing.
- For temperature or voltage trips, retain both the original and confirmation
  readings. The [pinned runtime](development.md#so-101-dependency) owns
  servo retries and environmental checks.

### Estimate following lag

Each cycle pairs feedback with the command computed from it. To measure delay,
compare `writeTime` with the first later reading that moves. During steady-speed
motion, compare each position with the previous command. Fit error versus
command velocity to estimate following lag. With samples in both directions,
the intercept estimates static offset. Exclude gaps and clock resets.

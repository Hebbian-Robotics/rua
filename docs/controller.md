# Motor controller

The controller runs the motor cycle separately from the server and its clients.
The Unix controller runs a soft-real-time loop on a general-purpose OS. Serial I/O, scheduling,
torque changes and synchronous policy inference can all delay a cycle.
Measure on the deployed host under representative load.

- [Process and module ownership](architecture.md#server-and-companion-processes)
- [Plan admission and failure responses](control-invariants.md)
- [Inspect and change an installed controller group](controller-configuration.md)
- [Hardware operation](hardware.md)
- [Simulator adapter contract](simulators.md)

## Building an executable for an existing install

Follow [source setup](install-from-source.md#prepare-the-checkout) on the target machine, then build the executable that provides both server and controller modes:

```sh
cargo build --locked --release -p hebbian-rua-server
target/release/hebbian-rua-server controller --help
```

## Configuring the server

Run `serve` to discover a registered SO-101, or pass a JSON file with
`serve --config server.json`. Use the same format for one controller or several.
Each arm references
a robot profile and selects an arm entry from that profile. The reference can
be a bundled profile name or a TOML path relative to the server configuration.
Use the top-level arm name in API commands. Assign each arm to exactly one
controller group.

```json
{
  "arms": {
    "left": {
      "profile": "so101-sim-only-no-real-arm",
      "profile_arm": "arm",
      "base_pose": { "position_meters": [0.0, 0.2, 0.0], "yaw_radians": 0.0 }
    },
    "right": {
      "profile": "so101-sim-only-no-real-arm",
      "profile_arm": "arm",
      "base_pose": { "position_meters": [0.0, -0.2, 0.0], "yaw_radians": 0.0 }
    }
  },
  "controllers": {
    "left_controller": { "arms": ["left"], "deployment": { "mode": "stand_in" } },
    "right_controller": { "arms": ["right"], "deployment": { "mode": "stand_in" } }
  }
}
```

You can start the server before assigning any arms. Use
`{"arms": {}, "controllers": {}}` as the configuration. The server answers
`GET /health` and reports empty inventories without starting a controller or
media process. Add an arm and its controller to the file and restart the
server when the hardware is ready. Each configured controller must own at
least one arm.

The local deployment modes are `hardware`, `simulator`, and `stand_in`.
For a separately launched controller, use `remote` with `address`,
`tls_certificate`, `tls_key`, and `credential_env`. Give each remote group
its own listen address and random UUID credential. Set `credential_env` to
the name of the server environment variable holding that credential.

The server and Unix controller prefer hybrid `X25519MLKEM768` key exchange
over TLS 1.3. The [ESP32-S3 controller](../firmware/esp32/README.md) uses
classical key exchange with the same listener.

For newly issued certificates, P-384 and RSA-3072 are classical options.
For private PKI, consider ML-DSA after verifying that every TLS peer,
including any proxy that terminates the connection, accepts the certificate
chain and supports the leaf key.

### Serving independent controllers from one process

To serve independent controller groups from one HTTP listener, add an
`api_groups` object to the server configuration. Include every controller
group and give each one a distinct loopback media address. A group can
serve one arm or a set of arms that operate together.

```json
"api_groups": {
  "left_controller": { "media_address": "127.0.0.1:8871" },
  "right_controller": { "media_address": "127.0.0.1:8872" }
}
```

Point the gateway to the server's private HTTP origin. Each controller
group has its own API at `/v1/controllers/<controller-group>`, with a separate
instance ID, jobs, event stream, history, recordings, and LiveKit room. Configure
any server-side cameras in the corresponding group's `cameras` and
`usb_cameras` maps. The simulator camera socket is available in the
unscoped deployment. Protect the HTTP origin so participant requests go
through the authenticated gateway.

For a local-only HTTP origin, set `camera_publish_issuer` to
`"allow_local"` on a group to let a loopback client publish directly
to its room. A group defaults to `"require_gateway"`, which requires
the issuer token used by the authenticated Cloud gateway.

On a Cloud origin, set `RUA_REQUIRE_CONTROLLER_MEMBERSHIP=true` to
require the gateway’s expected arm set and disable unscoped inventory
and controller access. `GET /health` stays available. Use one controller
per API group. The gateway and local media processes send
`X-RUA-Expected-Controller-Arms` as a JSON array of all provisioned arm
names, including any currently inactive arms. A mismatch returns HTTP 409.
Restrict the origin to trusted gateway traffic.

Use `GET /v1/controllers` to list controllers and their arm IDs, and
`GET /v1/arms` to look up the controller for each arm. The root paths
list the server inventory. Requests under a group prefix list only that
controller and its arms. Use `GET /v1/arms/<arm-id>/state` to read
one arm’s state.
For example, `GET /v1/controllers/left_controller/state` reads the arm
state for `left_controller`. This prefix also works on a single-controller server.
Use the controller URL as the SDK's server URL to scope jobs
and events to that controller. For the CLI, the same URL works with
`--server` or `HEBBIAN_RUA_SERVER_URL`.

### Enrolling a remote SO-101

On the server, make the existing [SO-101 arm registry](so101-manual-control.md#automatically-select-a-registered-so-101) available. Set an
arm's `so101_serial` to the adapter serial shown by `cargo run --locked -p hebbian-rua-server -- so101-discover`.
RUA loads `arms/<serial>/setup.toml` and `calibration.json` from that
checkout and uses the same serial for USB matching on the controller. Set
`so101_config_directory` on the arm if the checkout is outside the default
registry path. An explicit profile can also use the remote deployment's
`usb_serials` map when its model and calibration are already configured.

For an explicit Feetech profile, set `calibration_directory` on the arm to
select its LeRobot calibration root. Paths are resolved from the server
configuration directory. Place the file at
`robots/so_follower/<calibration-id>.json` inside that root, where the ID comes
from the profile’s `calibration_ids`. The server validates the file while
building the configuration and includes the resulting limits in the controller
bundle. Restart with the arm disabled to apply a new calibration.

Set `pairing_code_file` in the group's remote deployment to a file in a
private directory accessible to the operator issuing codes. Create the
directory before starting the server and use a separate file for each group.
Resolve relative paths from the server JSON directory. Issue a code on the
server using the same user that runs RUA. Each code expires after 15 minutes and issuing a new code
replaces any unused code for that group.

```sh
target/release/hebbian-rua-server pairing-code --file /path/to/private/left-controller.pairing
```

A hosted gateway can issue the same code for a controller group, including a group with multiple arms.
Set `pairing_issuer_credential_env` in the remote deployment to the name
of an environment variable containing a separate random version 4 UUID.
The gateway uses this secret as the bearer credential for
`POST /controllers/{group}/pairing-code` on the private server origin.
Give only the gateway access to this credential and endpoint.

On the computer connected to the arm over USB, enter the code when prompted.

```sh
cargo run --locked -p hebbian-rua-server -- controller --pair --server-endpoint https://controller.example.com:8793
```

After enrollment, run `cargo run --locked -p hebbian-rua-server -- controller` to use the saved connection.
Use `--connection-file PATH` on both invocations if the computer runs
multiple controller groups. Each enrolled process waits for its assigned
adapter, retries bus communication failures while the arm starts, and
reconnects after a transient connection failure. Configuration errors and
failed motor safety checks require operator intervention. A reconnect
uses a fresh session. Check the reported mode of each arm before starting
new work. Interrupted commands are never replayed.

To launch automatically at login, run the source-built `hebbian-rua-server` executable with
the single argument `controller` in a macOS LaunchAgent or a Linux systemd
user service. Use the same user and connection file as enrollment and
disable service-manager restart policies. RUA owns reconnect and waits
for the previous guard to release. For systemd, set `KillMode=process`
and `SendSIGKILL=no` so the service manager signals the RUA supervisor
and leaves the independent arm guard to finish.

### Launch a Unix controller with a provisioned credential

Provision a distinct random UUID v4 for the group and set
`RUA_CONTROLLER_CREDENTIAL` on the server and arm computer. Keep this credential
separate from participant API keys. Use a TLS certificate the arm computer trusts.

```json
{
  "arms": { "arm": { "profile": "so101.toml", "profile_arm": "arm" } },
  "controllers": {
    "main": {
      "arms": ["arm"],
      "deployment": {
        "mode": "remote",
        "address": "0.0.0.0:8793",
        "credential_env": "RUA_CONTROLLER_CREDENTIAL",
        "tls_certificate": "fullchain.pem",
        "tls_key": "private-key.pem",
        "usb_serials": { "arm": "ARM_A" }
      }
    }
  }
}
```

```sh
hebbian-rua-server serve --config /path/to/server.json --work-directory /path/to/work
```

Replace `ARM_A` with the USB servo adapter's serial. On the arm computer,
set the group credential and start the controller.

```sh
hebbian-rua-server controller --server-endpoint https://controller.example.com:8793
```

The controller downloads a manifest with the arm configuration, USB serial,
and model digest. It matches the USB adapter by serial. On Unix, controllers
under the same OS account share a model cache at
`$XDG_CACHE_HOME/rua/controller-models` (default
`~/.cache/rua/controller-models`). A controller downloads model assets by
digest on a cache miss and
checks the digest before reusing or saving them. Arms using the same assets
share one cache entry even when their calibration and USB serials differ. See [server configuration](#configuring-the-server)
for manual setup and supported model files.

The controller initiates the connection, so it needs outbound TCP access to the
TLS listener. With the explicit `--server-endpoint` launch above, the controller
exits if it loses the server connection. Follow the arm recovery procedure
before restarting it. A controller started from a saved enrollment can
reconnect while supervising a hold. Its supervisor retries transient failures.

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

The shared directory contains the local socket, model cache and trace spool.
Protect it as control access. The controller downloads the assigned configuration
and opens the authenticated stream. The motor runtime resolves the adapters,
runs coordinated trajectories, holds position and monitors feedback. Keep
that process and its guards running throughout a controller update.

1. Stage the replacement and keep the previous executable available. Compare
   `hebbian-rua-server motor-runtime --protocol` on both builds. A mismatch
   requires a disabled installation.
2. On a [managed group](controller-configuration.md#enable-local-configuration-management),
   read `GET /v1/controllers/{id}/configuration/status`. Record the revision,
   configuration ID, motor runtime ID and arm modes. Wait for all work and
   recording to finish. Each arm must be holding or disabled. Independently
   check the host's motor service and its active lock on `motor.lock` in the
   shared directory. The file holds two space-separated UUIDs. The first
   identifies the motor process and must match status. The second confirms
   the server activated this connection. Keep it private. A runtime ID from
   status alone cannot establish who owns the motors.
3. Reserve `POST /v1/controllers/{id}/configuration/maintenance/controller-update`
   with the management credential, the quoted revision in `If-Match` and
   the second UUID from the locked file in `X-Rua-Motor-Attachment`.
   This blocks new work and cannot authorize configuration writes.
4. Send `SIGTERM` to the network controller only. Start the replacement
   immediately with the same arguments and enrollment. Remote control and
   telemetry pause while it reconnects. Allow up to 30 seconds from detach
   for a compatible session, including any retry with the previous executable.
   The motor runtime checks that the group has settled before granting that window.
5. Read the locked file again. Require the same motor process and a new
   attachment. Check status with that new UUID in `X-Rua-Motor-Attachment`
   and the reservation ID in `X-Rua-Maintenance`. Require fresh
   feedback, unchanged arm modes and matching configuration and motor runtime IDs.
   Release with `DELETE /v1/controllers/{id}/configuration/maintenance` using
   the same ID and revision. Start a fresh run when ready.

If the window expires, the guard takes over. Follow the
[hardware recovery guidance](hardware.md) before resuming work. Replacing the
motor runtime, changing the assignment or rebooting the host requires disabling
the arms first. An accidental disconnect keeps the usual short recovery deadline.

### Run a remote controller on ESP32-S3

The [ESP32-S3 firmware guide](../firmware/esp32/README.md) covers flashing,
wiring, and pairing one SO-101 arm. The firmware accepts assignments up to
6 MiB and runs the shared motion loop and in-loop protective checks.
Unix controllers support learned policy inference, an independent guard,
and local trace spooling. After connection loss, the firmware stops sending
setpoints and powered servos can hold their last goal.

### Remote controller configuration and status

For manual setup and other hardware backends, pass the assigned arm names and
local JSON paths as `--arm NAME=PATH` and use `--hardware` for real servos.
The controller and server derive the configuration ID from the arm manifest,
including the model digest. Both must use the same configuration to attach.
For a remote listener with an assigned USB serial, let the controller fetch
its configuration so the serial assignment is included. Restart the server
and controller to apply a configuration change.

Set `cameras` and `usb_cameras` at the top level to configure named camera
sources. An arm entry can set `policy_onnx` to a local ONNX file. For a simulated
arm, add `mirror_so101_serial` to use the joint limits of a registered SO-101.
An optional `so101_config_directory` on that arm entry selects a different
registration directory.

Use one group for arms that coordinate motion or can collide. The server
requires a base pose and collision model for every arm in a multi-arm group.
Set the base poses in the same coordinate frame. A synchronized
step must fit in one group. Include the arms whose clearance the step needs
to check. Arms in different groups may run at different rates
and execute independent jobs. Losing a controller fences its arms and stops
affected jobs. Other online groups remain available.

Read each group's status at `GET /controllers/{group}`, or list them with
`GET /controllers`. To reconnect a local controller after supporting its arms,
post `{"supported": true}` to `/controllers/{group}/reconnect`.

When an enrolled controller loses its cloud stream, it can stop the group
and attempt a quick reconnect while the same process owns the bus. The
replacement session waits for fresh feedback from every arm. A failed
attempt falls back to guard recovery and normal startup checks. Start a
fresh run after reconnecting.

## Adding an arm backend

Start with the [robot integration layout](../robots/README.md#adding-a-model).
Put the device implementation in a crate under [adapters](../adapters).
Depend on the [controller](../controller/Cargo.toml) and register the backend
in [`controller_backend.rs`](../server/src/controller_backend.rs).
The registry calls the adapter's validation for each arm before opening a device.

- For feedback only, implement [`ObservationSource`](../controller/src/plant.rs)
  and register an `ObservationOnly` backend. Open the device using read-only
  operations. The controller wraps the source and refuses enable and actuator
  commands. The adapter supplies feedback and has no actuator command methods.
- For powered operation, implement `Plant`, choose a tracking policy, and
  provide an independent guard. The plant must confirm torque is off before
  startup and wire its guard into the plant lifecycle.

The [fixed feedback adapter](../adapters/simulator/src/fixed_feedback.rs)
is a runnable example that uses no hardware. Its deployment mode is
`hardware` because that mode selects a registered backend. Run it from a
prepared source checkout.

```sh
uv run cargo run --locked -p hebbian-rua-server -- serve \
  --config examples/observation_only/server.json --local-only-no-remote-cameras
```

Inspect `GET /state` for the configured joint values under
`arms[].measured_joints`. An enable request for this arm fails with an
observation-only error.

Use an explicit robot profile with the URDF, driven joint names in feedback
order, and motion and effort limits. A profile can select a backend for each
arm under `[backends.<arm>]`. This example configures an arm named `arm`.

```toml
driver = "backend"
arms = ["arm"]

[backends.arm]
name = "my_registered_backend"
settings = { device = "example-device" }
```

The generated per-arm controller JSON carries that entry as `backend`. The
same JSON works for a separately launched controller with `--hardware`.
The stock SO-101 profile resolves its calibration and motor mapping into
`backend.name = "feetech"` and `backend.settings`. Hardware profiles must use
`percent_of_rated_load` for Feetech effort limits. For explicit per-arm
backends, joint limits come from the URDF. Check them against the installed arm.

Report joint positions in radians and velocities in radians per second, in the
configured arm joint order. Effort feedback must use the same scale as the
profile's joint effort limits. Validate joint feedback through the existing
server API before testing powered motion.


Arms sharing a controller must use the same control frequency and pacing mode.
Simulator arms on one controller must agree on whether replies advance simulated
time at wall-clock speed or as fast as possible. Startup reports incompatible
arm names and settings before connecting to a simulator.

## Diagnostic logs

The server, controller and media process write timestamped diagnostics to
stderr. Set `RUST_LOG` when starting the server to choose levels by module.
For example, `RUST_LOG=warn,hebbian_rua_controller::guard=debug` shows guard
startup details alongside warnings and errors. The server's child processes
inherit the filter. Guard reports and the bound HTTP address are emitted
independently of it.

## Motion path boundaries

| Input | Final reference owner |
| --- | --- |
| Planned joint-space sections | [Trajectory execution](../controller/src/control_loop/activity/trajectory.rs) and [scalar path generator](../controller/src/corner_path.rs) |
| Single-arm pass-through waypoints | [Local Ruckig waypoint solver](../controller/src/corner_path/continuous.rs) |
| Changing joint destinations and normal braking | [Reference filter](../controller/src/reference_filter.rs) |
| Learned pose goals | [Learned reach and stream handling](../controller/src/control_loop/activity/learned.rs) |

Direct moves follow straight joint-space sections. The scalar trajectory
targets the actual section endpoint and retains commanded velocity and
acceleration between updates. Sending those setpoints through the destination
filter again would change the checked path. [Tracking regressions](../controller/tests/integration/tracking.rs)
exercise bounds, path geometry and stuck-arm behavior.

A continuous move uses Ruckig to compute section durations and share velocity
and acceleration across section boundaries. Each section lasts longer than the
controller's largest integration step so a delayed cycle cannot skip a crossing.
The planner checks joint limits and collisions along the generated path,
including motion between waypoints.
The controller confirms each crossing from measured feedback within the
configured following lag and before the next section ends. It starts any
waypoint jaw command after confirmation and a successful arm setpoint write.
It waits for the final jaw command before completing the move.

Grouped trajectories share a progress gate and use feedback from the same cycle.
The [group implementation](../controller/src/control_loop/group.rs) handles member
failure and coordinated stopping. All paths share the [final setpoint guards](../controller/src/motion_guards.rs).
Planning uses a snapshot, so the loop still checks live feedback. A protective
trip can override normal trajectory braking.

Each powered cycle computes its joint and jaw setpoints before writing either.
The runner owns the writable plant. Actuation methods on `Plant` require a
permit that the runner creates and lends to adapters for the duration of a call.
The runner publishes motion completion and checkpoints after the write is
confirmed. A grouped step waits for confirmation from every member. Protective
trips are reported even if the hold write fails.

After enable turns on torque, the controller checks the startup hold over
successive cycles. Other arms continue running during those observations. The
enabling arm accepts motion only after verification succeeds.

## Learned control

The SO-101 ONNX adapter converts pose goals and recent joint feedback into
joint targets. The runner evaluates the policy synchronously when the cycle
requests it, then passes the result through the usual setpoint guards. See
[learned-policy setup](hardware.md#learned-policies) for profile configuration.
The [SO-101 pose policy](../controller/src/policy/so101.rs) defines the model's inputs,
observation history, action scaling and required metadata. Set
`ORT_DYLIB_PATH` if the server needs an explicit path to ONNX Runtime.

For simulation, use the [MuJoCo policy profile](../examples/mujoco_sim/profiles/policy.toml)
with a compatible model.

### Previewing a policy pose

A preview reports planned IK joints for an IK arm and the rehearsal endpoint
for a policy arm. [Preview](../controller/src/preview.rs) uses the shared
[reach assessment](../controller/src/policy/reach.rs) with its own policy history
and a stand-in with no physics. It leaves live commands and policy state untouched.
The stand-in has no load, backlash, table or contact, so the result only estimates
policy behavior without them. Apply the [physical arm guide](hardware.md) when
operating hardware.

## The cycle trace

The [trace writer](../controller/src/trace.rs) defines the JSONL fields, queue
capacity and drop accounting. The writer publishes a trace segment after 6,000 records or when it closes
successfully. The local trace API also exposes the current segment. If the
controller exits before closing the trace, the
hidden partial file remains in its trace directory for recovery. From the
checkout root, use the CLI to list traces and download gzip-compressed files:

```sh
cargo run --locked -p hebbian-rua --bin rua -- debug traces list
cargo run --locked -p hebbian-rua --bin rua -- debug traces pull --output ./traces
```

A controller connected over HTTPS queues completed segments for its assigned
arm and uploads them in the background with its controller credential. Segments
stay in the controller's trace directory until the server confirms the content
digest. The controller retries queued files when it reconnects using the same
enrollment. Local controllers keep their traces in the configured directory.
When Azure recording storage is configured, the server puts remote controller
traces in the same private container under a distinct prefix. It acknowledges
a trace after the archive upload completes. The server can list and download
those traces after its local disk is replaced.

The listing shows each trace's original name and its opaque ID. Pass one or more
listed IDs to `rua debug traces pull` to select specific traces. Each download is saved as
`<trace-id>.jsonl.gz`, so traces with the same name can share an output directory.
Trace IDs remain stable across server restarts while the files stay at the same
paths.

Trace downloads use the ID from the listing, including in `GET /traces/{id}`.
The [release wheel](../cli/README.md) provides the same commands through `rua debug traces`.

Each row contains feedback from the start of the cycle and the command computed
from that feedback. Measure command-to-motion delay from one row's `writeTime`
to the first later reading that moves. Compare `seconds` across consecutive
cycle numbers to measure real intervals. The controller caps the integration
interval in `cycleSeconds` while the deadline guard uses uncapped time.
Trace drops create gaps. Phase timings include OS scheduling delays.

Summarize the cycle intervals and the feedback, inference, and write phases
from a completed trace without connecting to an arm. Pass the deadline from the
profile used for that run. The bundled SO-101 profile uses 200 ms.

```sh
uv run --with numpy python scripts/estimate_following_lag.py --timing --deadline-ms 200 path/to/trace.jsonl.gz
```

The report counts only recorded actual intervals against the deadline.
Missing rows reduce coverage, and a deadline miss that ends tracing can be
absent from the trace. Check the controller logs for reported faults. Simulator
traces may report nominal cycle intervals, so use hardware traces for hardware
timing comparisons.

To investigate a slow cycle, separate request admission, feedback read,
reference computation and writes using the timing fields. The [motor loop](../controller/src/control_loop/mod.rs) defines phase order and
where admission yields. A batch budget cannot preempt an individual request or serial
operation. Use the [SO-101 dependency guide](development.md#so-101-dependency) to locate the
pinned runtime that owns servo retries and environmental checks. Retain both the
original and confirmation readings when investigating temperature or voltage
trips.

# RUA command-line client

Use `rua` to read robot state, fetch camera images and send commands
to a running RUA server. The command is built on the RUA Rust SDK.
Coding agents can chain these commands in the shell. Each invocation runs one command.
Commands print JSON to stdout, with plain-text
output for the camera invite URL.

For a server you manage, see [controller configuration](../docs/controller-configuration.md)
for `rua configuration` and the separate operator credential.

## Agent skill

Codex discovers the [`rua-cli` skill](../.agents/skills/rua-cli/SKILL.md) when
you open the RUA checkout as a local project. To use it from another project,
install it there:

```sh
npx skills add Hebbian-Robotics/rua --skill rua-cli
```

Choose the agent and installation scope when prompted. Add `--global` to install
for your user instead of the current project. To refresh an installed skill,
run `npx skills update rua-cli` (add `--global` for a global installation).
The skill provides operating guidance. Install the RUA CLI separately
as described below.

## Install and run the CLI

For an assigned arm, continue with [cloud sign-in](../docs/cloud-quickstart.md#connect-with-the-cli)
after installing.

### Linux and macOS

The installer supports Linux amd64, Linux ARM64, and macOS on Apple Silicon.

```sh
curl -fsSL https://raw.githubusercontent.com/Hebbian-Robotics/rua/main/scripts/install.sh | sh
```

The installer verifies the archive and puts `rua` in `~/.local/bin` by default.

The installer and the `hebbian-rua` Python wheel include the controller and
camera publisher. On a robot host, use `rua controller start` with an
[existing assignment](../docs/controller.md#enrolling-a-remote-so-101).
On a camera host, use `rua camera devices` and
[`rua camera publish`](../docs/cameras.md#publish-a-camera-from-another-computer).
Neither host needs a local server.

On a self-hosted server with enrollment enabled, use
[`rua robot add`](../docs/robot-enrollment.md) to pair a robot.

Run `rua update --check` to check for updates or
`rua update` to update immediately. Set `HEBBIAN_NO_UPDATE_CHECK=1` to
skip automatic checks.

### Windows

On Windows x64, download `rua-client-windows-amd64.zip` from the
[latest GitHub release](https://github.com/Hebbian-Robotics/rua/releases/latest).
In PowerShell, run:

```powershell
Expand-Archive -Path .\rua-client-windows-amd64.zip -DestinationPath .\rua-client
.\rua-client\rua.exe --help
```

Add the extracted folder to your Windows PATH to run `rua` from any directory.

### Other installation methods

The [Python wheel](../hebbian_rua/client/README.md#install) bundles the `rua`
command. The native Windows ZIP provides the client alone.

| What you want to do | Command |
| --- | --- |
| Run the bundled CLI in a uv project that depends on `hebbian-rua` | `uv run rua --help` |
| Install the CLI as a standalone uv tool | `uv tool install hebbian-rua` |
| Run the CLI once with uv, outside a project | `uvx --from hebbian-rua rua --help` |
| Build and install the published CLI with Cargo | `cargo install hebbian-rua --locked` |
| Build and install the CLI from a RUA checkout | `cargo install --locked --path sdk` |
| Run the CLI directly from a RUA checkout | `cargo run --locked -p hebbian-rua --bin rua -- --help` |

### Controller and camera support with Cargo

On Linux amd64, Linux ARM64 and Apple Silicon macOS, `cargo install hebbian-rua --locked`
installs `rua`. The first local controller or camera command downloads the
matching release archive from GitHub, checks its SHA-256 digest and caches the
tools under `$XDG_CACHE_HOME/rua/companions` (default `~/.cache/rua/companions`).
This uses `sh`, `curl`, `tar` and `sha256sum` or `shasum`.

Run `rua controller start --help` once while online to prepare both tools
for offline use. Each CLI version has its own cache. Regular cloud commands
need no companion download. For an unreleased checkout, build the local
binaries alongside `rua` after installing the
[media prerequisites](../docs/install-from-source.md#build-the-media-companion).

```sh
cargo build --locked -p hebbian-rua -p hebbian-rua-server -p rua-media \
  --bin rua --bin hebbian-rua-controller --bin hebbian-rua-camera
target/debug/rua controller start --help
```

### Run against a local server

For self-hosting, [build the server separately](../docs/install-from-source.md).
On Linux and macOS, `rua server start` runs `hebbian-rua-server serve` with
the supplied options. Put the server on `PATH` or set `HEBBIAN_RUA_SERVER`
to its absolute path. On Windows, use [WSL2](../docs/windows-wsl.md) to run the server.

To use a second computer, [share the server on a private network](../docs/install-from-source.md#share-a-server-without-sign-in)
or [configure individual accounts](../docs/install-from-source.md#enable-shared-workspace-api-access).

```sh
rua --help
rua state
rua connect
rua enable arm
echo '{"control_group":"arm","poses":[{"pose":{"position_mm":[200,0,100]}}]}' | rua preview-pose -
```

[Connect](../docs/sessions.md) before you enable an arm or run a job. Every shell
and agent on the computer shares the connection. `rua disable CONTROL_GROUP` returns the
arm home before turning off its motors. `--immediately` turns them off where the
arm is, so support it first.

## Account API tokens

Sign in with `rua auth login` before managing your account tokens.

```sh
rua auth keys list
rua auth keys create --label "SDK automation" --scope read
rua auth keys revoke TOKEN_ID
```

Use `--scope control` when the client needs to send control commands. The
create command prints the secret once. Save it in your credential store.
List returns metadata only. Tokens expire after 90 days and follow your
current workspace permissions.

## Connection and input conventions

These examples use `arm`, the name assigned by native SO-101 setup. Run
`rua state` to discover the names served by a custom profile.

`--api-url` (env `RUA_API_URL`) is the RUA API URL, including for camera
requests. Without it, the CLI uses the API saved by `rua select`, then the
API of the signed-in account (`RUA_API_TOKEN` or `rua auth login`), then the
local server at `http://127.0.0.1:8792`. The local server needs no sign-in.
A token is only sent over HTTPS or to a loopback address.

One API serves many robots. `--robot` (env `RUA_ROBOT`) chooses one by its ID,
your alias for it or its location. With exactly one robot available, it is
used automatically. `rua select ROBOT` saves the API and robot for later
commands. `rua select --clear` forgets it.

To choose an assigned robot, [sign in](../docs/cloud-quickstart.md#connect-with-the-cli)
and list the robots you can use:

```sh
rua control-groups robots
rua control-groups alias --robot ROBOT_ID picker
rua select picker
rua state
```

Use the robot ID for a stable selection. When connecting from another
machine, see [remote sign-in](../docs/cloud-quickstart.md#sign-in-from-a-remote-machine).

The CLI emits the concise model view with millimetres and degrees. Use
`--raw` for full server output in native units. Gripper opening runs from
0 (closed) to 1 (open). Jaw yaw uses degrees in model JSON,
and radians in native RUA server JSON.

For `preview-pose` and `job run`, use the SDK model
fields `position_mm`, `joints_degrees`, and
`max_joint_speed_degrees_per_second`. The optional caps are
`max_joint_acceleration_degrees_per_second_squared` and
`max_joint_jerk_degrees_per_second_cubed`. For native RUA server JSON, pass
`--input-native` to that command. See
[Model output](../docs/model-output.md) for more on the shared model format.

## Commands

```text
rua connect
rua disconnect
rua session  status | list
rua state
rua describe
rua observation
rua enable
rua approve-recovery
rua disable
rua stop
rua clear-fault
rua preview-pose
rua job  run | cancel | inspect | trace | images
rua camera  invite | list | snapshot
rua debug
  operation
  compilation  compile | inspect | import | run
  recording
  traces  list | pull
rua auth
  login
  token
  logout
  keys  list | create | revoke
rua workspaces  list | create | assign-control-group | invite | set-member | remove-member
rua control-groups  list | robots | alias
rua select [ROBOT] | --clear
rua help [COMMAND]...
```

The Python installation also provides `rua update` for uv tool installs and `rua debug history export|merge|query` for local recording archives. Use `--help` at any level for arguments and flags.

Use `rua describe` for robot geometry and coordinate frames, `rua observation` for current feedback and camera images, and `rua stop CONTROL_GROUP` to interrupt motion. Use `rua debug --help` for retained operations, compilation artifacts, recordings and controller traces.

`observation [--control-group NAME] [--camera NAME] [--optional-camera NAME] --output DIR`
captures selected arms and saves JPEGs, with per-frame timestamps and missing optional
cameras. The server checks selected arm revisions across capture; frames are not necessarily
simultaneous. Required cameras fail the observation if unavailable.
`debug operation <id>` reads retained operation status. Use `job cancel` to cancel a named job or `stop` to stop an arm.

`debug compilation compile <file|->` compiles a job without moving and prints its native-unit
artifact; `debug compilation inspect <id>` retrieves it, and `debug compilation import <file>` recompiles
a saved artifact for this server. Save an artifact using shell redirection. `debug compilation run
<id> --purpose "Run the inspected job"` starts a job and waits for the result, applying `--expected-revision`.
Compile input uses model units by default or native units with `--input-native`. Artifacts
are always printed in native units so they can be imported unchanged.
The run prints `job_run_id` alongside the result. Compile the new program and
link its run to a finished job with
`debug compilation run <id> --purpose "Finish the placement" --prior-job-run <job-run-id>`.
The linked run starts at step zero.

For the full command tree and flags, run `rua --help` or
`rua <command> --help`. The [CLI definitions](../sdk/src/bin/cli/commands/mod.rs)
also supply that help. To publish a camera, follow the
[remote camera workflow](../docs/cameras.md#publish-a-camera-from-another-computer).

## Pose previews

Pass a JSON object with `control_group` and a `poses` array to `rua preview-pose <file|->`.
Each entry has a `pose` and an optional `label`. Use one entry for a single
candidate or several to compare independent endpoints in one request.
The `results` array contains one answer per candidate in input order.
The arm stays in place during the preview.

## Timed jobs

Save this model-unit example as `steps.json` and run
`rua job run steps.json --purpose "Move to the inspection pose"`. Replace `arm` with the server's
arm name if needed.

```json
{
  "steps": [{
    "control_groups": {
      "arm": {
        "waypoints": [{
          "at": {"joints_degrees": [5, -30, 30, 0, 0]},
          "at_seconds": 1
        }],
        "goal": {"joints_degrees": [10, -30, 30, 0, 0]},
        "at_seconds": 3
      }
    }
  }]
}
```

Both CLI input formats use the `control_groups` map and measure `at_seconds` from the
start of the step. See [optional move timing](../docs/control-model.md#optional-move-timing)
for how the server applies those times.
The global `--expected-revision CONTROL_GROUP=REV` also applies to `job run`; it is
merged with revisions in the request, and conflicting values are rejected.

Pass `--no-wait` to `job run` or `debug compilation run` to return
`{"job_run_id":"…"}` upon acceptance. Use `job inspect <id>` or
`job cancel <id>` with that ID. Blocking invocations include the accepted ID
in errors reported after submission.

To sample cameras during a job, repeat `--camera` on the run command:

```sh
rua job run steps.json --purpose "Move to the inspection pose" --camera wrist --camera overhead
rua job images <job-run-id> --output job-images
```

When cameras are selected, the run prints `job_run_id` alongside its result. The images command saves numbered JPEGs and
prints their camera names, capture times, elapsed times and job boundaries, along with
retention, missed sample and truncation information. Capture is best effort and does not
delay motion. It returns `null` while capture is pending or if history is unavailable. A
completed history expires after five minutes or earlier if evicted. Compiled job runs
do not currently request camera capture.

## Set up live cameras

Run `rua camera invite overhead` to get a private browser link for a phone,
tablet or laptop webcam. The supplied name is the feed name, so use
`rua camera snapshot overhead --out overhead.jpg` once streaming starts.
Add `--raw` for JSON with `camera_name`, `url`, `qr_code_image`, `server_url`
and `token`. See [browser camera setup](../docs/cameras.md#add-a-phone)
for QR and manual connection instructions.

Follow the [camera guide](../docs/cameras.md) to configure LiveKit, select
devices, list cameras, and watch their feeds. It also covers browser camera invites and
[options when LiveKit Cloud is unavailable](../docs/cameras.md#when-livekit-cloud-is-unavailable).
Run `rua camera --help` for CLI commands.

## Exit codes and errors

| Code | Meaning |
| --- | --- |
| 0 | completed |
| 1 | refused or not completed: a refusal, or a motion that ended stopped, faulted or limited |
| 2 | usage (bad arguments or input JSON) |
| 3 | connection failure or timeout |

Failures print `{"error": {"kind", "detail", ...}}` on stderr, with `reason`,
`outcome` or `record` when known. Motion commands wait for their outcome.

## Motion ownership

Motion commands submit jobs that reserve their arms through the run's outcome.
Use `state` to see interlocks and `stop` to stop an arm immediately. See the
[control model](../docs/control-model.md#jobs).

## Run the CLI integration tests

After [source setup](../docs/install-from-source.md#prepare-the-checkout), run
the CLI integration tests against the simulated SO-101:

```sh
cargo test --locked -p hebbian-rua-server --test sdk cli::
```

### Distributed tracing

The CLI automatically shares [request timings](../docs/reference.md#client-request-timing)
with the connected server when it requests them. To additionally send local spans, set `OTEL_EXPORTER_OTLP_ENDPOINT` to an
OTLP/HTTP collector you operate or trust. For a complete traces URL, use
`OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`. The CLI has no default collector and
exports without changing command output. Set `OTEL_SDK_DISABLED=true` or
`OTEL_TRACES_EXPORTER=none` to stop exporting.

The CLI and server can send their spans to the same collector. HTTP calls made
by the Rust SDK propagate the active OpenTelemetry trace to RUA. Workspace
commands also record how long it takes to resolve credentials before the
API request.

# RUA command-line client

Use `rua` to read robot state, fetch camera images and send commands
to a running RUA server. The command is built on the RUA Rust SDK.
Coding agents can chain these commands in the shell. Each invocation runs one command.
HTTP requests such as `rua debug record status` need no event stream. Commands print JSON to stdout, with plain-text
output for the phone invite URL.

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

Use a CLI version matching the server. For an assigned arm, continue with
[cloud sign-in](../docs/cloud-quickstart.md#connect-with-the-cli) after installing.

### Standalone CLI on Linux and macOS

The standalone archive contains the RUA client for Linux amd64, Linux ARM64, and Apple Silicon.
Install a release that provides standalone archives:

```sh
curl -fsSL https://raw.githubusercontent.com/Hebbian-Robotics/rua/main/scripts/install.sh | sh
```

Build the [server and controller from source](../docs/install-from-source.md) to host your own robot. Rerun the installer to update the standalone CLI.
Set `RUA_VERSION` to pin a release tag. The installer verifies the release
archive and puts the command in `~/.local/bin` by default.

On installer-managed builds, successful interactive commands check GitHub and
suggest the update command when a newer release is ready for your platform. A
successful lookup suppresses checks for 24 hours. A failed lookup retries after
five minutes on the next successful interactive command. Run `rua update --check` to check immediately or
`rua update` to install the latest release. Set `HEBBIAN_NO_UPDATE_CHECK=1` to
skip automatic checks. If you installed an older standalone build, rerun the
installer once to enable these commands. Use your original installation method
for Windows, Python wheel, Cargo, and source installs. The `rua-staging`
launcher continues to select the build deployed on staging.

### Native Windows client

On native Windows x64, download `rua-client-windows-amd64.zip` from the
[GitHub release](https://github.com/Hebbian-Robotics/rua/releases) matching
your RUA server version. In PowerShell, run:

```powershell
Expand-Archive -Path .\rua-client-windows-amd64.zip -DestinationPath .\rua-client
.\rua-client\rua.exe --server http://192.168.1.10:8792 state
```

Replace the example address with your server URL. Add the extracted folder
to your Windows PATH to run `rua` from any directory. See
[Windows with WSL2](../docs/windows-wsl.md) for running the server.

### Other installation methods

The [Python wheel](../hebbian_rua/client/README.md#install) bundles the `rua`
command. Choose the command that fits how you want to use it.

| What you want to do | Command |
| --- | --- |
| Run the bundled CLI in a uv project that depends on `hebbian-rua` | `uv run rua --help` |
| Install the CLI as a standalone uv tool | `uv tool install hebbian-rua` |
| Run the CLI once with uv, outside a project | `uvx --from hebbian-rua rua --help` |
| Build and install the published CLI with Cargo | `cargo install hebbian-rua --locked` |
| Build and install the CLI from a RUA checkout | `cargo install --locked --path sdk` |
| Run the CLI directly from a RUA checkout | `cargo run --locked -p hebbian-rua --bin rua -- --help` |

Run the checkout commands from the repository root. To match a specific server
release, use `hebbian-rua==VERSION` in the uv install or `uvx --from` command, or
add `--version VERSION` to the published Cargo install command.

### Run against a local server

```sh
rua --help
rua state
rua enable arm
echo '{"arm":"arm","poses":[{"pose":{"position_mm":[200,0,100]}}]}' | rua preview-pose -
```

## Connection and input conventions

These examples use `arm`, the name assigned by native SO-101 setup. Run
`rua state` to discover the names served by a custom profile.

`--server` (default `http://127.0.0.1:8792`) is the server URL, including for
camera requests. Set
`HEBBIAN_RUA_SERVER_URL` to change the default server URL. For an authenticated
gateway, use its HTTPS URL and set `RUA_API_TOKEN` in the environment.

With a production Rua Cloud account token in `RUA_API_TOKEN`, account commands
use Rua Cloud by default. For other tokens, set `--api-url` or `RUA_API_URL`
to the instance that issued the token.

To choose an assigned robot, [sign in](../docs/cloud-quickstart.md#connect-with-the-cli)
and inspect the robots your workspace can access. Use the workspace name or
UUID and the robot ID from the results. The optional alias is personal to you
in that workspace.

```sh
rua workspaces list
rua arms robots --workspace Lab
rua arms alias --workspace Lab --robot ROBOT_ID picker
rua --workspace Lab --robot picker state
```

`--robot` accepts a UUID, an alias or the current location label. Use the UUID
in automation that should follow the same robot after a move. When connecting
from another machine, see [remote sign-in](../docs/cloud-quickstart.md#sign-in-from-a-remote-machine).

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
rua phone-invite
rua camera  list | snapshot
rua debug
  operation
  compilation  compile | inspect | import | run
  record  start | stop [NAME] | status
  traces  list | pull
rua auth
  login
  token
  logout
  keys  list | create | revoke
rua workspaces  list | create | assign-arm | invite | set-member | remove-member
rua arms  list | controllers | robots | alias
rua help [COMMAND]...
```

The Python installation also provides `rua update` for uv tool installs and `rua debug history export|merge|query` for local recording archives. Use `--help` at any level for arguments and flags.

Use `rua describe` for robot geometry and coordinate frames, `rua observation` for current feedback and camera images, and `rua stop ARM` to interrupt motion. Use `rua debug --help` for retained operations, compilation artifacts, recordings and controller traces.

`observation [--arm NAME] [--camera NAME] [--optional-camera NAME] --output DIR`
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

Pass a JSON object with `arm` and a `poses` array to `rua preview-pose <file|->`.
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
    "arms": {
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

Both CLI input formats use the `arms` map and measure `at_seconds` from the
start of the step. See [optional move timing](../docs/control-model.md#optional-move-timing)
for how the server applies those times.
The global `--expected-revision ARM=REV` also applies to `job run`; it is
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

Follow the [camera guide](../docs/cameras.md) to configure LiveKit, select
devices, list cameras, and watch their feeds. It also covers phone invites and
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

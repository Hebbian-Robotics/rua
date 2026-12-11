# RUA command-line client

Use `rua client` to read robot state, fetch camera images and send commands
to a running RUA server. The command is built on the RUA Rust SDK.
Coding agents can chain these commands in the shell. Each invocation opens a
connection and runs one command. Commands print JSON to stdout, with plain-text
output for the phone invite URL.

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
The skill provides operating guidance; install the RUA CLI separately
as described below. Its guidance follows the repository's current version, so
check the installed CLI's `--help` if your server uses an older release.

## Install and run the CLI

Use the CLI from the server’s release. For an assigned arm, continue with
[cloud sign-in](../docs/cloud-quickstart.md#connect-with-the-cli) after installing.

### Standalone CLI on Linux and macOS

The standalone release includes the server, controller, camera companion,
SO-101 setup tools, and robot models. It runs without Python, Node.js, or Rust
on Ubuntu 24.04 or compatible Linux (amd64 and ARM64) and macOS on Apple Silicon.
Install a release that provides standalone archives:

```sh
curl -fsSLo rua-install.sh https://raw.githubusercontent.com/Hebbian-Robotics/rua/main/scripts/install.sh
sh rua-install.sh
rua --help
```

Run `rua serve` to start a local RUA server, `rua controller` to attach a
controller, `rua client --help` for robot commands, and `rua so101 --help`
for hardware setup. Rerun the installer to update the standalone CLI.
Set `RUA_VERSION` to pin a release tag. The installer verifies the release
archive and puts the command in `~/.local/bin` by default.

### Native Windows client

On native Windows x64, download `rua-client-windows-amd64.zip` from the
[GitHub release](https://github.com/Hebbian-Robotics/rua/releases) matching
your RUA server version. In PowerShell, run:

```powershell
Expand-Archive -Path .\rua-client-windows-amd64.zip -DestinationPath .\rua-client
.\rua-client\rua.exe client --server http://192.168.1.10:8792 state
```

Replace the example address with your server URL. Add the extracted folder
to your Windows PATH to run `rua client` from any directory. The ZIP contains
the `rua client` commands. See
[Windows with WSL2](../docs/windows-wsl.md) for running the server.

### Run against a local server

```sh
rua client --help
rua client state
rua client enable arm
rua client move-joints arm --joints-degrees 17,-23,34,6,0 --speed-degrees-per-second 30
rua client move-pose arm --position-mm 200,0,100 --approach down --jaw-yaw-degrees 0
rua client preview-pose arm --position-mm 200,0,100
```

### Other installation methods

The [Python wheel](../hebbian_rua/client/README.md#install) includes the client.
In a uv project, run `uv run rua client`.

Install the CLI from crates.io with `cargo install hebbian-rua --version VERSION`,
using the server’s release version.

Without a project, pin the server’s version with `uvx --from hebbian-rua==VERSION rua client state`.
From a source checkout, `cargo run --locked -p hebbian-rua --bin hebbian-rua -- state` builds and runs
the current source, and `cargo install --locked --path sdk` installs it. The
examples below omit the `uv run` prefix.

## Connection and input conventions

These examples use `arm`, the name assigned by native SO-101 setup. Run
`rua client state` to discover the names served by a custom profile.

`--server` (default `http://127.0.0.1:8792`) is the server URL, including for
camera requests. Set
`HEBBIAN_RUA_SERVER_URL` to change the default server URL. For an authenticated
gateway, use its HTTPS URL and set `HEBBIAN_RUA_BEARER_TOKEN` in the environment.
Use `--position-mm` for world positions and `--joints-degrees` for joint
angles. Speed, acceleration, and jerk flags spell out their degree or radian
units. For native server input, choose `--position-m` and `--joints-radians`.
The former unitless flags (`--position`, `--joints`, `--speed`, `--acceleration`,
and `--jerk`) must be migrated before using this CLI.

The CLI emits the concise model view with millimetres and degrees. Use
`--raw` for full server output in native units. Gripper opening runs from
0 (closed) to 1 (open). Jaw yaw uses degrees in CLI flags and model JSON,
and radians in native RUA server JSON.

For `move-arms`, `preview-poses`, and `job run`, use the SDK model
fields `position_mm`, `joints_degrees`, and
`max_joint_speed_degrees_per_second`. The optional caps are
`max_joint_acceleration_degrees_per_second_squared` and
`max_joint_jerk_degrees_per_second_cubed`. For native RUA server JSON, pass
`--input-native` to that command. See
[Model output](../docs/model-output.md) for more on the shared model format.

## Commands

`observation [--arm NAME] [--camera NAME] [--optional-camera NAME] --output DIR`
captures selected arms and saves JPEGs, with per-frame timestamps and missing optional
cameras. The server checks selected arm revisions across capture; frames are not necessarily
simultaneous. Required cameras fail the observation if unavailable.
`operation <id>` reads retained operation status. Use `job cancel` to cancel a named job or `stop` to stop an arm.

`compilation compile <file|->` compiles a job without moving and prints its native-unit
artifact; `compilation inspect <id>` retrieves it, and `compilation import <file>` recompiles
a saved artifact for this server. Save an artifact using shell redirection. `compilation run
<id> --purpose "Run the inspected job"` starts a job and waits for the result, applying `--expected-revision`.
Compile input uses model units by default or native units with `--input-native`. Artifacts
are always printed in native units so they can be imported unchanged.
The run prints `job_run_id` alongside the result. Compile the new program and
link its run to a finished job with
`compilation run <id> --purpose "Finish the placement" --prior-job-run <job-run-id>`.
The linked run starts at step zero.

For the full command tree and flags, run `rua client --help` or
`rua client <command> --help`. The [CLI definitions](../sdk/src/bin/cli/commands/mod.rs)
also supply that help. To publish a camera, follow the
[remote camera workflow](../docs/cameras.md#publish-a-camera-from-another-computer).

## Timed jobs

Save this model-unit example as `steps.json` and run
`rua client job run steps.json --purpose "Move to the inspection pose"`. Replace `arm` with the server's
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

To sample cameras during a job, repeat `--camera` on the run command:

```sh
rua client job run steps.json --purpose "Move to the inspection pose" --camera wrist --camera overhead
rua client job images <job-run-id> --output job-images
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
Run `rua client camera --help` for CLI commands.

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

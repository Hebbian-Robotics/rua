# Record and replay RUA sessions

The server makes recording available by default. Capture starts when a client
requests a recording and saves server telemetry and LiveKit video to an
MCAP file for playback in the browser viewer.
Use `cargo run --locked -p hebbian-rua-server -- serve --no-recording` to keep LiveKit streaming without FFmpeg.

RUA owns recording sessions, server telemetry and interruption status.
[LiveKit Cameras](https://github.com/Hebbian-Robotics/livekit-cameras/tree/main/native/recorder)
handles video capture/encoding; [MCAP Tools](https://github.com/Hebbian-Robotics/mcap-tools)
handles file writing, video export and browser playback primitives. Their guides
cover those components independently of RUA.

## Prerequisites

Build the
[media companion](../livekit-cameras/README.md#build-and-verification).
Install `ffmpeg` on the server process’s `PATH`.

## Install FFmpeg

Install FFmpeg on the machine running the server, in the environment that
launches `cargo run --locked -p hebbian-rua-server -- serve`. Installing it only on a remote SDK client is insufficient.

### Ubuntu / Debian

```sh
sudo apt update
sudo apt install ffmpeg
```

### macOS

With [Homebrew](https://formulae.brew.sh/formula/ffmpeg) installed:

```sh
brew install ffmpeg
```

### Windows with WSL2

Install FFmpeg inside the Ubuntu environment running the server, using the
Ubuntu commands above. A Windows `ffmpeg.exe` installation does not provide the
Linux executable needed by RUA in WSL. See [WSL setup](windows-wsl.md).

### Other Linux distributions

Use your distribution's FFmpeg package or a build linked from the
[FFmpeg download page](https://ffmpeg.org/download.html). Choose a build with
the `libx264` encoder; some distribution packages omit it.

### Verify before starting the server

Run these commands in the terminal that will launch the server (the same
commands work in PowerShell):

```sh
ffmpeg -version
ffmpeg -hide_banner -encoders
ffmpeg -hide_banner -f lavfi -i color=size=64x64:rate=1 -frames:v 1 -c:v libx264 -f null -
```

The encoder list must include `libx264`, and the final command must finish
successfully. It encodes one synthetic frame without writing a file or using a
camera. The recorder uses `libx264` as its portable encoder; Linux can also use
Intel VAAPI when available.

If `ffmpeg` is not found, add its executable directory to `PATH` and reopen the
terminal. For a service or container, install FFmpeg and configure `PATH` inside
that environment too, then restart the server so it sees the change. Support
and disable a connected arm before restarting its server.

## Start a recording

Configure [LiveKit cameras](cameras.md) and install FFmpeg before starting the
server. Use `--local-only-no-remote-cameras` to run without LiveKit or recording.

For a manual recording, save the name the server returns. In Python,
use `name = await server.start_recording()` to start a new recording or
`name = await server.ensure_recording()` to start or join one. In TypeScript,
use `await client.startRecording()` or `await client.ensureRecording()`.
The server reports `starting` until the recorder installs its shutdown handlers
and flushes the initial server snapshot to the local MCAP file. Start and ensure
wait for that confirmation. Concurrent callers of ensure receive the same
name or startup error. If the recorder cannot confirm readiness within eight
seconds, the server shuts it down and reports a failure. Camera subscriptions
connect independently, so video can begin after the first telemetry sample.

Disconnecting the client leaves a manual recording running. Use
`await server.stop_recording(name)` or `await client.stopRecording(name)`
to finish that recording. The HTTP route is `POST /recording/stop?name=NAME`.
A delayed request for a previous recording leaves any replacement running.
To stop whichever recording is active in this group, omit the name in either
SDK or call `POST /recording/stop`.

Stop waits for the local file to finish, including its index and the
`/recording/status` message. A failed finalization returns an error. After
a successful stop you can start the next recording immediately. A concurrent
start during `stopping` is refused. Check `GET /recording/status` for the
current state and any warnings. Configured uploads run in the background.
Python's `async with server.recording() as name:` waits for startup on entry
and local finalization on exit.

In the viewer, use **Record** and **Stop recording** for manual sessions. To
start recording automatically when you run a task, turn on **Auto-record agent
tasks** in Settings. The agent sends this preference with its task start event.
The server owns the resulting recording and finalizes it when that task finishes,
fails, or is cancelled. If the agent disappears, the recording expires after ten
minutes without a task event. An existing manual recording can span tasks and
stays under manual control. If automatic capture cannot start, the task still
runs and the viewer displays the server's reason. Task completion waits for
the local file to close and reports a warning if finalization fails.

During shutdown, the server refuses new recordings, finalizes the active one,
and waits for the final LiveKit room-state announcement attempt. Announcement
requests have a timeout; failures are logged and do not prevent shutdown.
If the motor controller disconnects for 15 seconds, the server stops and saves
the recording. A reconnect within that window lets recording continue. The
saved recording reports the interruption even if the controller reconnects.
The server logs the recording name and the agent run ID when the viewer or
reference agent starts the recording. When the archive finalizes successfully, the server reports
`finished` with the `controller_interrupted` warning, and the viewer reports
that the recording was saved with a telemetry gap. A `.controller-interrupted`
file means the server observed a controller interruption. Use it to flag the
telemetry gap in clip tooling and use the MCAP's `/recording/status` channel to
read the archive's outcome. A recorder whose supervising server exits finalizes
as incomplete when possible.
When recording is disabled, the server still serves saved recordings.
The viewer requires a `/recording/status` message in finalized MCAP files.
If capture ends mid-write, the viewer can play the readable data and shows
a warning that the file was never finalized.
Camera streaming runs independently of recording.
Startup requires LiveKit credentials and a successful `ffmpeg -version` check
by default. The server reports a startup error when a required dependency is
missing.

The recorder starts with a server snapshot and receives arm and agent telemetry
on the same event stream. After a disconnect it resumes each from its own
recorded position. If the server can no longer replay a position, the recorder
writes a gap marker and continues from the new baseline.

See the [recording format](../recordings/README.md#recording-format) for
topics, timestamps and gaps.

## Export and playback

The server writes recordings to `recordings/` by default. Use
`--recordings-directory` (or `HEBBIAN_RECORDINGS_DIRECTORY`) with `cargo run --locked -p hebbian-rua-server -- serve`
to choose another location. Each recording is a directory named after the
recording, and its MCAP file is `recordings/<recording-name>/recording.mcap`.
A relative directory is resolved from the server process's working directory,
not from the folder where you run the viewer. If you run the example viewer,
open **Recordings** and select the saved recording.

The viewer reuses nearby MCAP byte ranges when loading the timeline and camera
clips. It retries temporary HTTP failures twice. If the timeline still fails
to load, choose **Retry loading** to reuse the downloaded ranges or
**Download recording MCAP** to inspect the file locally.

In **Manual** control, enter a **Demonstration label** before moving the arm
to tag new manual job runs. Start a recording to capture their video and
telemetry. Find the runs by label in **History** and open their recording links.

### Azure Blob recording storage

Set `RUA_RECORDING_AZURE_ACCOUNT`, `RUA_RECORDING_AZURE_CONTAINER`, and
`RUA_RECORDING_NAMESPACE` to store finalized MCAP recordings in Azure Blob
Storage. Use a private container and grant its blob read/write permissions
to the server's Azure managed identity. The namespace separates deployments.
Archive retention and deletion are managed in Azure. Local recordings remain
listed when the archive is unavailable. Local files can also be deleted during
an archive outage.
Each API group has a distinct prefix within it.

The active recorder writes to the usual local directory. After finalization
the server uploads the MCAP and removes the local file once the upload is
confirmed. A failed upload leaves the local file available for recovery and
reports an error. The usual recording endpoints serve archived files and
support byte-range reads for playback. Keep the namespace stable across
server replacements to preserve playback of existing recordings.

The local export command reads the local recordings directory. Download archived
MCAP files from Azure if you need to include their bytes in an offline export.

### Postgres run history

RUA uses SQLite for run history by default. Deployments with a provisioned
Postgres history schema can set `RUA_HISTORY_DATABASE_URL` and
`RUA_HISTORY_NAMESPACE`. Use a TLS endpoint and a dedicated database
credential. Set a different namespace for each deployment sharing a database.
Each API group has its own history within that namespace.

Selecting Postgres starts reading and writing run history there. Existing
SQLite history remains in its original file. The export command below reads
SQLite history and local recordings.

### Export history across robots

With the Python package installed on each robot, export from the server's recordings directory. Each export
contains a consistent SQLite snapshot and the finalized MCAP files it
references. Finish any active recording before exporting if you want its media
included. A reference remains queryable when its recording is unavailable.

```sh
rua debug history export recordings robot-a
# Repeat on the second robot and bring its export to the same machine.
rua debug history merge combined robot-a robot-b
rua debug history query combined 'SELECT run_id, name, relative_path FROM history_archive_recordings'
```

Export and merge create new directories. Repeated exports can overlap.
Merge preserves event and job-run IDs, keeps matching copies once, and reports
conflicts if the same ID refers to different history. Query results are JSON
lines. Recording paths are relative to the merged directory.

Use `job_submissions` to identify the server instance that admitted each run,
and `job_events` to read submissions, steps, outcomes, and recording references.
A submission's trace context joins it to the task, model turn, and tool call
in `agent_events`. Use `history_archive_job_trace` to find those links,
the separately reported task outcome, and gaps in the trace.
Inspect `history_archive_recordings` for unavailable media, which has a null
`relative_path`.

Use [MCAP Tools' video exporter](https://github.com/Hebbian-Robotics/mcap-tools#export-mcap-camera-video-to-mp4)
with a RUA camera topic of the form `/cameras/<camera>/video`, using the camera's
registered name. Its guide covers commands,
supported formats and timing limits. RUA's viewer provides server-specific
playback; its range reader, video remuxing and shared clock come from the
[MCAP browser library](https://github.com/Hebbian-Robotics/mcap-tools/tree/main/typescript).

The MP4 export needs an indexed MCAP. A recording that was not finalized, for
example after a crash, has no summary, and the exporter stops with "camera export
requires an indexed MCAP file". Repair a copy with the
[MCAP CLI](https://github.com/foxglove/mcap/releases) and export from the copy:

```sh
mcap recover recording.mcap -o recording-recovered.mcap
```

The original file is left unchanged. The command exits with status 3 when it
discarded data, so check that status before relying on the copy.

For shared-library changes, update the native pin in `livekit-cameras/Cargo.toml`
and `Cargo.lock`, or the browser pin in `package.json` and `pnpm-lock.yaml`,
according to the affected integration.

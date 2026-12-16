# Record and replay RUA sessions

The server can record arm and agent telemetry alongside [LiveKit video](https://github.com/Hebbian-Robotics/livekit-cameras/tree/main/native/recorder)
in one [MCAP file](../recordings/README.md#recording-format). Recording is
available by default. Capture starts on request.

## Prerequisites

[Build the media companion](install-from-source.md#build-the-media-companion)
and [configure LiveKit](cameras.md#configure-livekit). By default the server
checks LiveKit credentials and runs `ffmpeg -version` at startup. You can
[disable recording](install-from-source.md#choose-camera-and-recording-options)
and still stream video or play saved sessions.

## Install FFmpeg

Install FFmpeg with `libx264` on the **server's** `PATH`, including inside
its container or service environment.

- On Ubuntu or Debian, run `sudo apt update && sudo apt install ffmpeg`.
  For [WSL2](windows-wsl.md), run this inside Ubuntu.
- On macOS, run `brew install ffmpeg` with [Homebrew](https://formulae.brew.sh/formula/ffmpeg).
- On other Linux distributions, use the system package or an
  [FFmpeg build](https://ffmpeg.org/download.html) with `libx264`.

### Verify before starting the server

Run both commands in the server's environment. The second encodes one
synthetic frame without a camera or output file.

```sh
ffmpeg -version
ffmpeg -hide_banner -f lavfi -i color=size=64x64:rate=1 -frames:v 1 -c:v libx264 -f null -
```

If the first fails, check `PATH`. If the second fails, check the encoder
build. Linux can also use Intel VAAPI. Support and disable the arm before
restarting the server to pick up changes.

## Start a recording

In the viewer, use **Record now** and **Stop recording**. In an SDK, save
the returned name. Manual recordings continue across client disconnects.

| Action | Python | TypeScript |
| --- | --- | --- |
| Start a new recording | `name = await server.start_recording()` | `const name = await client.startRecording()` |
| Start or join | `name = await server.ensure_recording()` | `const name = await client.ensureRecording()` |
| Stop by name | `await server.stop_recording(name)` | `await client.stopRecording(name)` |

Stopping by name (`POST /recording/stop?name=NAME`) protects a later recording
from a delayed stop. Omit the name only to stop whichever recording is active
in this group. Python's `async with server.recording() as name:` handles
startup and cleanup.

Check `GET /recording/status` for state and warnings.

- **`starting`** — Start and ensure wait up to eight seconds for shutdown
  handlers and the first server snapshot flushed to disk. Concurrent ensure
  calls receive the same name or startup error. Video can start later while
  the recorder checks encoders and connects to cameras.
- **`stopping`** — The server refuses new starts. Stop waits for the local
  MCAP index and `/recording/status` message, reporting an error if the file
  cannot be finalized. After success you can start again immediately.
  Uploads run in the background.

### Automatic task recordings

In **Settings**, enable **Auto-record agent tasks**. The server records from
task start until completion, failure, cancellation or ten minutes without a
task event. An existing manual recording stays under manual control and can
span tasks. A failed start leaves the task running. Task completion waits
for the local file to close. The viewer reports capture or cleanup failures.

### Interruptions

| Event | Recording behavior |
| --- | --- |
| Controller disconnect | Reconnect within 15 seconds to continue. Otherwise the server stops and saves the recording. Both cases flag the telemetry gap. |
| Event stream disconnect | Arm and agent events resume independently. An expired cursor leaves a gap marker before the new baseline. |
| Server shutdown | The server refuses new starts, finishes the active recording and waits for a final LiveKit announcement or timeout. |
| Unexpected server exit | The recorder marks the file incomplete when possible. |

After a controller interruption, a successful save reports `finished` with
`controller_interrupted`. The MCAP `/recording/status` channel marks the data
`incomplete`. Clip tools can also check for the `.controller-interrupted` file.
Use the recording name and agent run ID in the server logs to correlate events.

## Export and playback

In the viewer, open **Recordings** and select a session. To find manual runs
later, set **Demonstration label** in **Manual** before moving the arm, then
search **History** for the label and follow the recording links.

The default path is `recordings/<recording-name>/recording.mcap`. Override
the root with `serve --recordings-directory` or `HEBBIAN_RECORDINGS_DIRECTORY`.
Relative paths use the server's working directory.

The viewer reuses nearby MCAP byte ranges when loading the timeline and camera
clips. It retries temporary HTTP failures twice. If the timeline still fails
to load, choose **Retry loading** to reuse the downloaded ranges or
**Download recording MCAP** to inspect the file locally.

### Export camera video

Use the [MCAP Tools MP4 exporter](https://github.com/Hebbian-Robotics/mcap-tools#export-mcap-camera-video-to-mp4)
with the registered camera's `/cameras/<camera>/video` topic. If a crash left
the MCAP without an index, use the [MCAP CLI](https://github.com/foxglove/mcap/releases)
to recover a separate copy before exporting.

```sh
mcap recover recording.mcap -o recording-recovered.mcap
```

Check the exit status. Status 3 means recovery discarded data.

### Recording archives

A server embedding RUA can supply an object store through the recording
archive factory. Keep storage namespaces stable across server replacements
and use a separate prefix for each API group. The stock server stores
recordings locally.

The server removes the local MCAP only after a confirmed upload. Failed
uploads report an error and leave the file available. Local files remain
listed and deletable during outages. The usual playback endpoints support
byte ranges for archived recordings. Configure retention in the archive backend.

### Postgres run history

To use a provisioned Postgres history schema, set `RUA_HISTORY_DATABASE_URL`
and `RUA_HISTORY_NAMESPACE`. Use TLS, a dedicated credential and a distinct
namespace per deployment. Each API group has separate history. Switching
stores leaves existing SQLite history in its original file.

### History retention

History is kept until you set `RUA_HISTORY_RETENTION_DAYS`. Then the server
hourly deletes runs that finished or were refused more than that many days ago,
and agent events received before then. A run that may still be moving is never
deleted. Robot records and corrections are always kept.

### Export history across robots

The CLI in the [Python package](../hebbian_rua/client/README.md#install) exports a SQLite
snapshot and referenced local MCAP files. Finish active recordings and
download archived files to their original paths first if you need their media.

```sh
rua debug history export recordings robot-a
# Repeat on the second robot and bring its export to the same machine.
rua debug history merge combined robot-a robot-b
rua debug history query combined 'SELECT run_id, name, relative_path FROM history_archive_recordings'
```

Export and merge create new directories. Merge preserves job and event IDs,
deduplicates matching records and reports conflicting IDs. Queries return
JSON lines.

| Table or view | Use |
| --- | --- |
| `history_archive_recordings` | Paths relative to the merged directory. Missing media has a null `relative_path`. |
| `job_submissions` | Admitting server instance and trace context |
| `job_events` | Submissions, steps, outcomes and recording references |
| `agent_events` | Tasks, model turns and tool calls |
| `history_archive_job_trace` | Links between jobs and agent events, separate task outcomes and trace gaps |

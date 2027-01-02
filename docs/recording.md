# Record and replay RUA sessions

The server can record arm and agent telemetry alongside [LiveKit video](https://github.com/Hebbian-Robotics/livekit-cameras/tree/main/native/recorder)
in one [MCAP file](../recordings/README.md#recording-format). Recording is
available by default, and every [session](sessions.md) is recorded unless you
opt out.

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

Connect to the robot. Recording starts with the [session](sessions.md) and
stops when it ends, so it covers everyone's work and is never split between
tasks. To opt out, see [record the session](sessions.md#record-the-session).

Check `GET /recording/status`, or `rua debug recording`, for state and warnings.

- **`starting`** — Connecting waits up to eight seconds for shutdown handlers
  and the first server snapshot flushed to disk. Video can start later while
  the recorder checks encoders and connects to cameras.
- **`stopping`** — The recorder writes the local MCAP index and
  `/recording/status` message. The session ends once the file is closed.
  Uploads run in the background.

### Interruptions

| Event | Recording behavior |
| --- | --- |
| Controller disconnect | The recording stays open with the session and flags the telemetry gap. |
| Event stream disconnect | Arm and agent events resume independently. An expired cursor leaves a gap marker before the new baseline. |
| Server shutdown | The session ends. The server finishes the active recording and waits for a final LiveKit announcement or timeout. |
| Unexpected server exit | The recorder marks the file incomplete when possible. |
| Disk nearly full | The recorder finalizes the file early and reports `finished` with `low_disk_space`. |
| Disk already nearly full at start | No recording is started. The status is `failed` and says there is not enough free disk space. |

Before it creates the file, the recorder checks free space on the recordings
disk. Below 1 GiB, it starts no recording, and the status says why. After that
it checks every five seconds. If free space falls below 1 GiB, it stops and writes the MCAP index while there is still room,
so the file stays readable. The `/recording/status` channel marks the data
`incomplete`, and `/server/recording_errors` records why. The session keeps
running without a recording. Free up space, end the current session, then
connect again to start a new recording.

While recording, the recorder flushes buffered MCAP records to the file once
per second. A process crash can still leave the file without its final index
and status message. This flush does not guarantee persistence through an OS or
power failure.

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

Playback requires a browser with module Web Worker support. For indexed
recordings the worker reads the timeline from selected MCAP chunks. It
prepares five seconds of video across cameras at a time and
prefetches the next five seconds during playback. Seeking loads the requested
interval from a preceding keyframe. During normal playback the clock waits
for active cameras to buffer. At 8× and 16× it skips ahead while video loads.

Files without a usable index require a full download. The viewer retries
transient HTTP failures up to twice. If a remote read fails while opening
the recording, choose **Retry loading** to try again.

If the viewer reports an invalid file or a missing recording status,
choose **Download recording MCAP** and inspect the file in an MCAP viewer
such as [Foxglove](https://docs.foxglove.dev/docs).

### Share a download link

A signed-in browser app can offer downloads without handling the file or
exposing a credential:

1. List finished recordings with `GET /v1/robots/{robot_id}/session-recordings`.
   Only sessions from the robot's current workspace appear. To see older ones,
   pass `older_before_unix_nano` from the response as `?before_unix_nano=`.
   Continue until it is null, even if a page has no recordings.
   `archive_unavailable` means recordings stored only in the archive are missing.
2. Request `GET /v1/robots/{robot_id}/session-recordings/{session_id}/download-link`.
3. Open the returned `path` on the same server. Add `?filename=name.mcap` to
   name the file.

Anyone with the link can download that recording for five minutes, so request
it when the user chooses to download. A download that has started can finish
after the link expires. A link also stops working when the server restarts,
the requester's credential is revoked or expires, or the requester loses
access to the robot.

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

RUA stores recordings locally by default. To archive recordings and motor
traces in an existing S3 bucket, set `RUA_RECORDING_ARCHIVE=s3://my-bucket/site`
on the server. Use a stable prefix unique to this installation. Each path
segment can contain letters, digits, hyphens and underscores. RUA separates
API groups automatically.

Set `AWS_DEFAULT_REGION` and use an IAM role or set `AWS_ACCESS_KEY_ID`
and `AWS_SECRET_ACCESS_KEY`. For S3-compatible services, set
`AWS_ENDPOINT_URL_S3` to the service endpoint. For local HTTP testing,
also set `AWS_ALLOW_HTTP=true`. If you embed RUA, a recording archive
factory you supply takes precedence.

The server removes the local MCAP only after a confirmed upload. Failed
uploads report an error and leave the file available. Local files remain
listed and deletable during outages. The usual playback endpoints support
byte ranges for archived recordings. A successful request with explicit
start and end offsets takes one storage read. Suffix and open-ended requests
use the object metadata to resolve the offsets. Configure retention in the
archive backend.

### Postgres run history

Follow the [PostgreSQL setup](install-from-source.md#choose-the-server-database).
Keep `RUA_HISTORY_NAMESPACE` stable and unique to each deployment.

RUA creates the [history schema](../server-core/src/runtime/history/schema.sql)
on startup. For a restricted login, apply the SQL file once as the owner.
Grant the server role usage on the schema and its sequences, plus read and
write access to the history tables.

### History retention

History is kept until you set `RUA_HISTORY_RETENTION_DAYS`. Then the server
hourly deletes runs that finished or were refused more than that many days ago,
and agent events received before then. A run that may still be moving is never
deleted. Sessions, robot records and corrections are always kept.

### Export history across robots

The CLI in the [Python package](../hebbian_rua/client/README.md#install) exports a SQLite
snapshot and local MCAP files referenced by jobs or sessions, including
sessions with no jobs. Finish active recordings and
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

For jobs without a robot ID, the trace view only links events that appeared
in the same source snapshot as the job.

| Table or view | Use |
| --- | --- |
| `history_archive_artifacts` | One row per copied file, with its name, relative path, size and SHA-256 digest. |
| `history_archive_recordings` | Recording references from jobs. Missing media has a null `relative_path`. |
| `job_submissions` | Admitting server instance and trace context |
| `job_events` | Submissions, steps, outcomes and recording references |
| `agent_events` | Tasks, model turns, tool results and MCP app tool calls |
| `history_archive_job_trace` | Links between jobs and agent events, separate task outcomes and trace gaps |

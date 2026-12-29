# Recordings

RUA's recording library lists and serves saved recordings, supports byte-range
reads, and protects active recordings from deletion. See the
[recording guide](../docs/recording.md) for setup and shared MCAP tools.

Successful `GET /recordings` responses include `X-Rua-Archive-Status`.
`ok` means the archive listing succeeded, `local` means this server uses
local storage only, and `unavailable` means the list contains only local
recordings because the archive could not be read.

## Recording format

The archive stores H.264 video as `foxglove.CompressedVideo` on
`/cameras/<camera>/video` and measured joints as ROS 2
`sensor_msgs/msg/JointState` on `/<name>/joint_states`. The
[archive writer](../rua-media/src/recorder/archive.rs) owns the encodings.
Each camera has its own chunk group so indexed reads can skip other cameras.
Telemetry shares a separate group. Each group buffers roughly 512 KiB plus
the message that crosses the threshold, with a periodic flush every second.

Every finalized recording includes a `/recording/status` message with the
outcome `complete` or `incomplete`. The viewer requires this message when
opening a finalized file.

Use `/server/job_runs` for job run IDs, steps, and outcomes,
`/server/command_records` for admitted commands and streamed target updates,
and `/server/control/<name>` for controller samples. The
`/<name>/commanded_positions` topic contains a JSON `position` array
only when the controller sent a joint setpoint, at the sample's emission
time. Measured positions remain on the joint state topic.

Read the joint order from each control group's `joint_names` in
`/server/state`. Joint counts and names can differ between groups.
During a disconnect, `/server/state` retains the last readings for diagnosis
with `sampled_unix_nano` set to null. The affected joint state topic pauses
until live measurements resume.
Earlier snapshots carried a shared list at the top level. The viewer
uses it only when reading those recordings.

The namespace is the configured name. For example, an arm named
`left` records `/left/joint_states` and
`/left/commanded_positions`. The measured state uses ROS 2 JointState.
The sent setpoints use the recorder's JSON payload. Older recordings
can carry measured state at `/arms/<name>/joint_states`. Readers of
mixed archives should select the topic present in each file.

A recording session can include multiple jobs or none. Job events describe
execution history. Dataset pipelines choose training intervals independently.

Joint positions are in radians and velocities in radians per second.
Read `effort_unit` from each group's `/server/state` entry or the metadata
of its `/<name>/joint_states` and `/server/control/<name>` channels.
The value can be `newton_metres` or `percent_of_rated_load`. The recorder
preserves the reported numbers. Treat a missing unit as unknown, including
in earlier recordings. Unreported velocity or effort arrays are empty.

An external observer can identify a [shared source frame](../docs/external-observation.md#match-readings-from-one-scene)
with `source_frame_id`. Look for the same non-null UUID in the groups'
`/server/state` entries or their `/server/control/<name>` samples. Recording
timestamps describe publication and cannot establish a common acquisition.
The ROS joint-state frame name remains the group name.

A recording can contain telemetry even when video is unavailable. Check
`/server/recording_errors` and `/recording/metadata` for interruptions. Run
events and span revisions can replay while their job history is retained.
Unsequenced control samples and decimated state lost during disconnects leave
gaps. The controller’s cycle trace can provide additional evidence for that
interval.

Arm-frame log times use the controller's emission timestamp. Server snapshots
use recorder arrival time. Run-span log times use server receipt time while the
span payload retains the original start and end. Camera capture timestamps and robot telemetry do not
establish a synchronized measurement.

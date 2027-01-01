import {
  RemoteFileError,
  sparseChunkReads,
} from "@hebbian/mcap-tools/http-range-readable";
import {
  readVideoWindow,
  type VideoMessages,
  type VideoWindow,
} from "@hebbian/mcap-tools/video-window";
import {
  type IReadable,
  MCAP_MAGIC,
  McapIndexedReader,
  McapStreamReader,
} from "@mcap/core";
import {
  commandPlan,
  commandRecordSchema,
  commandWasLimited,
  controlGroupStateSchema,
  traceSpanSchema,
  unixNanosSchema,
} from "hebbian-rua";
import * as z from "zod";
import { ZSTDDecoder } from "zstddec";
import {
  type ControlGroupTrack,
  hasJointMeasurements,
  type StateTrack,
} from "./features/telemetry/state-track.js";
import type { TraceSpan } from "./span-time.js";

const MAXIMUM_EVENTS_PER_GROUP = 5000;
const NANOSECONDS_PER_SECOND = 1_000_000_000;
// CONSTRAINT: The MCAP remuxer gives an isolated video packet this duration.
const SINGLE_FRAME_DURATION_SECONDS = 1 / 30;
const EVENT_TOPICS = new Set([
  "/recording/metadata",
  "/server/command_records",
  "/server/rejections",
  "/server/recording_errors",
  "/server/recording_statistics",
  "/model/events",
]);

const recordedSpanSchema = z
  .object({
    traceId: z.string(),
    spanId: z.string(),
    parentSpanId: z.string().nullish(),
    name: z.string(),
    startTimeUnixNano: unixNanosSchema,
    endTimeUnixNano: unixNanosSchema,
    attributes: z.record(z.string(), z.unknown()).default({}),
    status: traceSpanSchema.shape.status,
  })
  .transform(
    (span): TraceSpan => ({
      trace_id: span.traceId,
      span_id: span.spanId,
      parent_span_id: span.parentSpanId ?? null,
      name: span.name,
      start_time_unix_nano: span.startTimeUnixNano,
      end_time_unix_nano: span.endTimeUnixNano,
      attributes: span.attributes,
      status: span.status,
    }),
  );

const controlGroupSampleSchema = z.object({
  control_group: z.string(),
  joint_names: z.array(z.string()),
  // WHY: Keep other tracks playable when a newer recording uses an unfamiliar feedback mode.
  mode: controlGroupStateSchema.shape.mode
    .or(z.string().transform(() => "unknown" as const))
    .optional(),
  sampled_unix_nano: unixNanosSchema.nullish(),
  base_pose: controlGroupStateSchema.shape.base_pose.default(null),
  measured_joints: z.array(z.number()),
  commanded_joints: z.array(z.number()).nullish(),
  gripper_opening: z.number().nullish(),
  active_command: commandRecordSchema.nullish(),
});
// WHY: Archived /server/state snapshots predate the control group API.
// Normalize only the fields the player reads, leaving the recording untouched.
function archivedGroupSample(value: unknown): unknown {
  if (!isObject(value)) return value;
  const { arm, active_command, ...sample } = value;
  let activeCommand = active_command;
  if (isObject(active_command) && isObject(active_command["command"])) {
    const { group_id, ...command } = active_command["command"];
    if (command["kind"] === "move") {
      activeCommand = {
        ...active_command,
        command: { ...command, synchronized_move_id: group_id ?? null },
      };
    }
  }
  return { ...sample, control_group: arm, active_command: activeCommand };
}

const serverSampleSchema = z.preprocess(
  (value) => {
    if (!isObject(value)) return value;
    const groups =
      value["control_groups"] ??
      (Array.isArray(value["arms"])
        ? value["arms"].map(archivedGroupSample)
        : undefined);
    if (!Array.isArray(groups)) return value;
    if (!Array.isArray(value["joint_names"])) return { control_groups: groups };
    // WHY: Older state messages stored one joint list on the entire robot.
    return {
      control_groups: groups.map((sample: unknown) =>
        isObject(sample)
          ? { joint_names: value["joint_names"], ...sample }
          : sample,
      ),
    };
  },
  z.object({ control_groups: z.array(controlGroupSampleSchema) }),
);
type ControlGroupSample = z.infer<typeof controlGroupSampleSchema>;

interface TimelineEvent {
  timestamp: number;
  topic: string;
  data: Record<string, unknown>;
}

export interface RecordingClip {
  cameraName: string;

  segment: string;
  startTime: number;
  durationSeconds: number;
  startNanoseconds: bigint;
  endNanoseconds: bigint;
  width: number;
  height: number;
}

export function groupRecordingClips(
  clips: readonly RecordingClip[],
): Map<string, RecordingClip[]> {
  const cameras = new Map<string, RecordingClip[]>();
  for (const clip of clips) {
    const cameraClips = cameras.get(clip.cameraName) ?? [];
    cameraClips.push(clip);
    cameras.set(clip.cameraName, cameraClips);
  }
  return cameras;
}

export interface RecordingTimeline {
  clips: RecordingClip[];
  events: TimelineEvent[];
  outcome: z.infer<typeof recordingOutcomeSchema> | { status: "unfinalized" };
  state: StateTrack | null;
  spans: TraceSpan[];
}

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

const modelEventSchema = z.looseObject({
  event: z
    .looseObject({ type: z.string(), cameras: z.unknown().optional() })
    .optional(),
});

function eventData(topic: string, value: unknown): Record<string, unknown> {
  if (!isObject(value)) throw new Error("expected a JSON object");
  if (topic !== "/model/events") return value;
  const { event, ...rest } = modelEventSchema.parse(value);
  if (event?.type !== "observation") return value;
  // WHY: Observations embed whole camera images; keep only which cameras were seen.
  const cameras = isObject(event.cameras) ? Object.keys(event.cameras) : [];
  return { ...rest, event: { ...event, cameras } };
}

function controlGroupTrack(
  controlGroup: string,
  snapshots: (ControlGroupSample | null)[],
): ControlGroupTrack {
  const jointNames =
    snapshots.findLast((sample) => sample?.joint_names.length)?.joint_names ??
    [];
  const jointCount = jointNames.length;
  const joints = (
    pick: (snapshot: ControlGroupSample) => number[] | null | undefined,
  ): (number | null)[][] =>
    Array.from({ length: jointCount }, (_, index) =>
      snapshots.map((snapshot) => {
        const values = snapshot ? pick(snapshot) : null;
        return values?.[index] ?? null;
      }),
    );
  return {
    controlGroup,
    jointNames,
    basePose:
      snapshots.find((snapshot) => snapshot !== null)?.base_pose ?? null,
    measuredJoints: joints((snapshot) =>
      hasJointMeasurements(snapshot) ? snapshot.measured_joints : null,
    ),
    commandedJoints: joints((snapshot) => snapshot.commanded_joints),
    destinationJoints: snapshots.map((snapshot) => {
      const target = commandPlan(snapshot?.active_command)?.destination_joints;
      return target && target.length === jointCount ? target : null;
    }),
    destinationLimited: snapshots.map((snapshot) =>
      commandWasLimited(snapshot?.active_command),
    ),
    gripperOpening: snapshots.map((snapshot) =>
      snapshot && hasJointMeasurements(snapshot)
        ? (snapshot.gripper_opening ?? null)
        : null,
    ),
  };
}

function stateTrack(
  samples: {
    time: number;
    control_groups: ControlGroupSample[];
  }[],
): StateTrack | null {
  if (samples.length === 0) return null;
  samples.sort((first, second) => first.time - second.time);
  const snapshotsByControlGroup = new Map<
    string,
    (ControlGroupSample | null)[]
  >();
  for (const [index, sample] of samples.entries()) {
    for (const snapshots of snapshotsByControlGroup.values())
      snapshots.push(null);
    for (const groupSample of sample.control_groups) {
      let snapshots = snapshotsByControlGroup.get(groupSample.control_group);
      if (!snapshots) {
        snapshots = new Array<ControlGroupSample | null>(index + 1).fill(null);
        snapshotsByControlGroup.set(groupSample.control_group, snapshots);
      }
      snapshots[index] = groupSample;
    }
  }
  return {
    times: samples.map((sample) => sample.time),
    controlGroups: [...snapshotsByControlGroup.entries()]
      .sort(([first], [second]) => first.localeCompare(second))
      .map(([controlGroup, snapshots]) =>
        controlGroupTrack(controlGroup, snapshots),
      ),
  };
}

const segmentTopic = /^\/cameras\/([^/]+)\/segments$/;
const videoTopic = (camera: string) => `/cameras/${camera}/video`;
function isTimelineTopic(topic: string): boolean {
  return (
    topic === "/recording/status" ||
    topic === "/server/state" ||
    topic === "/trace/spans" ||
    segmentTopic.test(topic) ||
    EVENT_TOPICS.has(topic)
  );
}

const segmentMarkerSchema = z.object({
  camera: z.string(),
  segment: z.string(),
  // CONSTRAINT: Strings: a nanosecond Unix time does not fit a JSON number exactly.
  started_unix_nano: z.string().optional(),
  ended_unix_nano: z.string().optional(),
  width: z.number().optional(),
  height: z.number().optional(),
});

const recordingOutcomeSchema = z.discriminatedUnion("status", [
  z.object({ status: z.literal("complete") }),
  z.object({ status: z.literal("incomplete"), reason: z.string() }),
]);

interface TopicMessage {
  topic: string;
  logTime: bigint;
  data: Uint8Array;
}

interface MessageSource {
  telemetry(): AsyncIterable<TopicMessage>;
  video: VideoMessages;
}

const zstd = new ZSTDDecoder();
const decompressHandlers = {
  zstd(buffer: Uint8Array, decompressedSize: bigint) {
    const bytes = zstd.decode(buffer, Number(decompressedSize));
    if (BigInt(bytes.length) !== decompressedSize)
      throw new Error("The recording contains an invalid Zstandard chunk.");
    return bytes;
  },
};

// WHY: Use the finished recording's index to read only chunks for the requested
// telemetry or camera video.
async function indexedSource(readable: IReadable): Promise<MessageSource> {
  const reader = await McapIndexedReader.Initialize({
    readable,
    decompressHandlers,
  });
  // WHY: A summary can exist without an index for the recorded messages.
  if (reader.chunkIndexes.length === 0 || reader.channelsById.size === 0)
    throw new Error("Recording has no usable chunk index");
  const topicOf = (channelId: number) =>
    reader.channelsById.get(channelId)?.topic ?? "";
  async function* messages(
    topics: string[],
    startingAt?: bigint,
    endingBefore?: bigint,
    signal?: AbortSignal,
  ): AsyncGenerator<TopicMessage> {
    if (topics.length === 0) return;
    for await (const message of reader.readMessages({
      topics,
      startingAt,
      endingBefore,
      readOptions:
        startingAt === undefined ? sparseChunkReads(reader, topics) : signal,
    }))
      yield {
        topic: topicOf(message.channelId),
        logTime: message.logTime,
        data: message.data,
      };
  }
  return {
    telemetry: () =>
      messages(
        [...reader.channelsById.values()]
          .map((channel) => channel.topic)
          .filter(isTimelineTopic),
      ),
    video: messages,
  };
}

// WHY: Both unindexed files and interrupted captures need a sequential read.
// Only the latter may omit the recording status.
function streamedSource(bytes: Uint8Array): {
  source: MessageSource;
  truncated: boolean;
} {
  const reader = new McapStreamReader({ decompressHandlers });
  reader.append(bytes);
  const topics = new Map<number, string>();
  const all: TopicMessage[] = [];
  for (let record = reader.nextRecord(); record; record = reader.nextRecord()) {
    if (record.type === "Channel") topics.set(record.id, record.topic);
    else if (record.type === "Message")
      all.push({
        topic: topics.get(record.channelId) ?? "",
        logTime: record.logTime,
        data: record.data,
      });
  }
  const truncated = !reader.done();
  const suffix = bytes.subarray(-MCAP_MAGIC.length);
  if (
    bytes.length < MCAP_MAGIC.length ||
    (truncated && MCAP_MAGIC.every((byte, index) => suffix[index] === byte))
  )
    throw new Error("Invalid MCAP recording");
  return {
    truncated,
    source: {
      telemetry: async function* () {
        for (const message of all)
          if (isTimelineTopic(message.topic)) yield message;
      },
      video: async function* (topics, startingAt, endingBefore) {
        const selected = new Set(topics);
        for (const message of all)
          if (
            selected.has(message.topic) &&
            message.logTime >= startingAt &&
            message.logTime < endingBefore
          )
            yield message;
      },
    },
  };
}

async function buildTimeline(
  messages: AsyncIterable<TopicMessage>,
  truncatedInput: boolean,
): Promise<RecordingTimeline> {
  const events: TimelineEvent[] = [];
  const eventCounts = { model: 0, other: 0 };
  const spans = new Map<string, TraceSpan>();
  const samples: {
    time: number;
    control_groups: ControlGroupSample[];
  }[] = [];
  const clips = new Map<string, RecordingClip>();
  const startedSegments = new Set<string>();
  const endedSegments = new Set<string>();
  let outcome: z.infer<typeof recordingOutcomeSchema> | undefined;

  function addEvent(
    time: number,
    topic: string,
    data: Record<string, unknown>,
  ) {
    // WHY: Routine recording diagnostics must leave room for model playback.
    const group = topic === "/model/events" ? "model" : "other";
    if (eventCounts[group] >= MAXIMUM_EVENTS_PER_GROUP) return;
    eventCounts[group]++;
    events.push({ timestamp: time, topic, data });
  }

  const decoder = new TextDecoder();
  for await (const message of messages) {
    const { topic } = message;
    const time = Number(message.logTime) / NANOSECONDS_PER_SECOND;
    const isSegment = segmentTopic.test(topic);
    const isOutcome = topic === "/recording/status";
    try {
      const value: unknown = JSON.parse(decoder.decode(message.data));
      if (isOutcome) {
        outcome = recordingOutcomeSchema.parse(value);
      } else if (isSegment) {
        const marker = segmentMarkerSchema.parse(value);
        const clip = clips.get(marker.segment) ?? {
          cameraName: marker.camera,
          segment: marker.segment,
          startTime: time,
          durationSeconds: 0,
          startNanoseconds: message.logTime,
          endNanoseconds: message.logTime,
          width: marker.width ?? 0,
          height: marker.height ?? 0,
        };
        if (marker.started_unix_nano !== undefined) {
          clip.startNanoseconds = BigInt(marker.started_unix_nano);
          startedSegments.add(marker.segment);
          clip.startTime =
            Number(clip.startNanoseconds) / NANOSECONDS_PER_SECOND;
          clip.width = marker.width ?? clip.width;
          clip.height = marker.height ?? clip.height;
        }
        if (marker.ended_unix_nano !== undefined) {
          clip.endNanoseconds = BigInt(marker.ended_unix_nano);
          endedSegments.add(marker.segment);
          clip.durationSeconds =
            Number(clip.endNanoseconds - clip.startNanoseconds) /
            NANOSECONDS_PER_SECOND;
        }
        clips.set(marker.segment, clip);
      } else if (topic === "/server/state") {
        const sample = serverSampleSchema.parse(value);
        samples.push({
          time,
          control_groups: sample.control_groups,
        });
      } else if (topic === "/trace/spans") {
        const span = recordedSpanSchema.parse(value);
        spans.set(`${span.trace_id}/${span.span_id}`, span);
      } else {
        addEvent(time, topic, eventData(topic, value));
      }
    } catch (error: unknown) {
      if (isOutcome)
        throw new Error("Invalid /recording/status message", { cause: error });
      addEvent(time, "/server/recording_errors", {
        source: "playback",
        topic,
        detail: `Invalid recording data: ${error instanceof Error ? error.message : String(error)}; sample skipped`,
      });
    }
  }

  // WHY: Only an interruption before the recorder closed the file can omit its status.
  if (!outcome && !truncatedInput)
    throw new Error("Finalized recording is missing /recording/status");
  const orderedClips = [...clips.values()].sort(
    (first, second) => first.startTime - second.startTime,
  );
  for (const cameraClips of groupRecordingClips(orderedClips).values()) {
    for (const [index, clip] of cameraClips.entries()) {
      if (
        !startedSegments.has(clip.segment) ||
        !endedSegments.has(clip.segment) ||
        clip.startNanoseconds !== clip.endNanoseconds
      )
        continue;
      const next = cameraClips[index + 1];
      clip.durationSeconds = next
        ? Math.min(
            SINGLE_FRAME_DURATION_SECONDS,
            next.startTime - clip.startTime,
          )
        : SINGLE_FRAME_DURATION_SECONDS;
    }
  }
  events.sort((first, second) => first.timestamp - second.timestamp);
  return {
    clips: orderedClips,
    events,
    outcome: outcome ?? { status: "unfinalized" },
    state: stateTrack(samples),
    spans: [...spans.values()].sort((first, second) =>
      Number(
        BigInt(first.start_time_unix_nano) -
          BigInt(second.start_time_unix_nano),
      ),
    ),
  };
}

export type RecordingVideos = Map<string, VideoWindow | Error>;

export interface LoadedRecording {
  timeline: RecordingTimeline;

  videoWindow(
    startingAt: bigint,
    endingBefore: bigint,
    signal: AbortSignal,
  ): Promise<RecordingVideos>;
}

export async function loadRecording(
  readable: IReadable,
): Promise<LoadedRecording> {
  await zstd.init();
  let source: MessageSource;
  let truncated = false;
  try {
    source = await indexedSource(readable);
  } catch (error) {
    // WHY: Re-reading the entire file cannot repair a failed HTTP request.
    if (error instanceof RemoteFileError) throw error;
    const size = await readable.size();
    const streamed = streamedSource(await readable.read(0n, size));
    source = streamed.source;
    truncated = streamed.truncated;
  }
  const timeline = await buildTimeline(source.telemetry(), truncated);
  const segments = timeline.clips.map((clip) => ({
    id: clip.segment,
    topic: videoTopic(clip.cameraName),
    startNanoseconds: clip.startNanoseconds,
    endNanoseconds: clip.endNanoseconds,
    // WHY: A still frame can cross a window boundary without a second packet.
    displayUntilNanoseconds:
      clip.startNanoseconds === clip.endNanoseconds
        ? clip.startNanoseconds +
          BigInt(Math.round(clip.durationSeconds * NANOSECONDS_PER_SECOND))
        : undefined,
    width: clip.width,
    height: clip.height,
  }));
  return {
    timeline,
    videoWindow: (startingAt, endingBefore, signal) =>
      readVideoWindow(source.video, segments, startingAt, endingBefore, signal),
  };
}

export function recordingBounds(timeline: RecordingTimeline): {
  start: number;
  end: number;
} {
  // CONSTRAINT: The server snapshot can replay command records from before recording began.
  // Metadata is written at recorder startup, so those records cannot extend playback.
  const recordingStartedAt = timeline.events.find(
    (event) => event.topic === "/recording/metadata",
  )?.timestamp;
  const values = [
    ...timeline.clips.flatMap((clip) => [
      clip.startTime,
      clip.startTime + clip.durationSeconds,
    ]),
    ...timeline.events
      .filter(
        (event) =>
          recordingStartedAt === undefined ||
          event.timestamp >= recordingStartedAt,
      )
      .map((event) => event.timestamp),
    ...(timeline.state?.times.length
      ? [timeline.state.times[0] ?? 0, timeline.state.times.at(-1) ?? 0]
      : []),
  ];
  if (values.length === 0) return { start: 0, end: 0 };
  let start = Number.POSITIVE_INFINITY;
  let end = Number.NEGATIVE_INFINITY;
  for (const timestamp of values) {
    start = Math.min(start, timestamp);
    end = Math.max(end, timestamp);
  }
  return { start, end };
}

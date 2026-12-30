import { readFileSync } from "node:fs";
import { RemoteFileError } from "@hebbian/mcap-tools/http-range-readable";
import { type IReadable, McapWriter, TempBuffer } from "@mcap/core";
import { expect, test } from "vitest";
import { recordedRunTelemetry } from "../src/recorded-run.js";
import {
  loadRecording,
  type RecordingTimeline,
  recordingBounds,
} from "../src/recording-timeline.js";
import { finalizedRecording, finishRecording } from "./recording-fixture.js";

// CONSTRAINT: Migrated from the Rust recorder's MCAP output (zstd chunks): one control group sample,
// an empty one, a command, an observation, two span updates and a bad sample.
const take = new Uint8Array(
  readFileSync(new URL("fixtures/take.mcap", import.meta.url)),
);

function bytesReadable(bytes: Uint8Array): IReadable {
  return {
    size: async () => BigInt(bytes.length),
    read: async (offset, length) =>
      bytes.slice(Number(offset), Number(offset + length)),
  };
}

test("a finalized recording requires an explicit status even with malformed telemetry", async () => {
  await expect(loadRecording(bytesReadable(take))).rejects.toThrow(
    "Finalized recording is missing /recording/status",
  );
});

test.each([true, false])(
  "reads the final status without a chunk index (summary present = %s)",
  async (withSummary) => {
    const recording = new TempBuffer();
    const writer = new McapWriter({
      writable: recording,
      useChunks: false,
      useStatistics: withSummary,
      repeatChannels: withSummary,
      useSummaryOffsets: withSummary,
    });
    await writer.start();
    await finishRecording(writer, 1n);

    const { timeline } = await loadRecording(recording);
    expect(timeline.outcome).toEqual({ status: "complete" });
  },
);

test("replays each group's own joint labels and command samples in one recording", async () => {
  const recording = new TempBuffer();
  const writer = new McapWriter({ writable: recording, useChunks: false });
  await writer.start();
  const channelId = await writer.registerChannel({
    topic: "/server/state",
    schemaId: 0,
    messageEncoding: "json",
    metadata: new Map(),
  });
  const turntable = {
    control_group: "table",
    joint_names: ["spin"],
    measured_joints: [0.25],
  };
  const wrist = {
    control_group: "wrist",
    joint_names: ["yaw", "pitch"],
    measured_joints: [1, 2],
    commanded_joints: [1.2, 2.1],
  };
  const snapshots = [
    [turntable, wrist],
    [{ ...turntable, mode: "disconnected", sampled_unix_nano: "2" }, wrist],
    [
      { ...turntable, mode: "new_sensor_mode", sampled_unix_nano: "3" },
      { ...wrist, sampled_unix_nano: null, commanded_joints: null },
    ],
  ];
  for (const [sequence, groups] of snapshots.entries()) {
    const logTime = BigInt(sequence + 1) * 1_000_000_000n;
    await writer.addMessage({
      channelId,
      sequence,
      logTime,
      publishTime: logTime,
      data: new TextEncoder().encode(
        JSON.stringify({ control_groups: groups }),
      ),
    });
  }
  await finishRecording(writer, 4_000_000_000n);
  const { timeline } = await loadRecording(recording);
  expect(timeline.state?.controlGroups).toMatchObject([
    {
      controlGroup: "table",
      jointNames: ["spin"],
      measuredJoints: [[0.25, null, null]],
    },
    {
      controlGroup: "wrist",
      jointNames: ["yaw", "pitch"],
      measuredJoints: [
        [1, 1, null],
        [2, 2, null],
      ],
      commandedJoints: [
        [1.2, 1.2, null],
        [2.1, 2.1, null],
      ],
    },
  ]);
});

test("builds aligned control group tracks, events and spans from a recorder-written MCAP", async () => {
  const { timeline } = await loadRecording(
    await finalizedRecording(take, 3_000_000_000n),
  );
  expect(timeline.state?.times).toEqual([1, 2]);
  const [controlGroup] = timeline.state?.controlGroups ?? [];
  expect(timeline.state?.controlGroups).toHaveLength(1);
  expect(controlGroup?.measuredJoints).toEqual([[0.2, null]]);
  expect(controlGroup?.commandedJoints).toEqual([[0.5, null]]);
  expect(controlGroup?.destinationJoints).toEqual([[0.8], null]);
  expect(controlGroup?.gripperOpening).toEqual([0.4, null]);
  expect(timeline.events).toHaveLength(3);
  expect(timeline.events[1]?.data).toMatchObject({
    event: { cameras: ["front"] },
  });
  expect(timeline.events.at(-1)?.topic).toBe("/server/recording_errors");
  expect(timeline.spans).toHaveLength(1);
  expect(timeline.spans[0]?.end_time_unix_nano).toBe("1300000000");
  expect(timeline.spans[0]?.attributes).not.toHaveProperty("hebbian.active");
});

test.each([0, 5001])(
  "replays task and token events after %i recording statistics",
  async (statisticsCount) => {
    const recording = new TempBuffer();
    const writer = new McapWriter({ writable: recording });
    await writer.start();
    const register = (topic: string) =>
      writer.registerChannel({
        topic,
        schemaId: 0,
        messageEncoding: "json",
        metadata: new Map(),
      });
    const statisticsChannel = await register("/server/recording_statistics");
    const modelChannel = await register("/model/events");
    const statusChannel = await register("/recording/status");
    const encoder = new TextEncoder();
    const writeEvent = (
      channelId: number,
      sequence: number,
      values: unknown,
    ) => {
      const logTime = BigInt(sequence + 1) * 1_000_000_000n;
      return writer.addMessage({
        channelId,
        sequence,
        logTime,
        publishTime: logTime,
        data: encoder.encode(JSON.stringify(values)),
      });
    };
    for (let index = 0; index < statisticsCount; index++) {
      await writeEvent(statisticsChannel, index, {
        camera: "front",
        received: index,
        encoded: index,
      });
    }
    const firstUsage = {
      run_id: "sample",
      turns: 1,
      input_tokens: 42,
      cached_input_tokens: 8,
      output_tokens: 12,
      reasoning_tokens: 3,
    };
    const cumulativeUsage = {
      run_id: "sample",
      turns: 2,
      input_tokens: 60,
      cached_input_tokens: 10,
      output_tokens: 20,
      reasoning_tokens: 5,
    };
    const continuationUsage = {
      run_id: "continuation",
      turns: 1,
      input_tokens: 7,
      cached_input_tokens: 2,
      output_tokens: 4,
      reasoning_tokens: 1,
    };
    const events = [
      { type: "run_started", task: "Sample playback task" },
      { type: "notes_update", notes: ["Block located"] },
      { type: "usage_update", usage: firstUsage },
      { type: "usage_update", usage: cumulativeUsage },
      { type: "usage_update", usage: continuationUsage },
      { type: "observation", cameras: { front: "synthetic image" } },
    ];
    for (const [index, event] of events.entries()) {
      const sequence = statisticsCount + index;
      await writeEvent(modelChannel, sequence, {
        seq: index,
        received_unix_nano: String(BigInt(sequence + 1) * 1_000_000_000n),
        event,
      });
    }
    await writeEvent(statusChannel, statisticsCount + events.length, {
      status: "complete",
    });
    await writer.end();

    const { timeline } = await loadRecording(recording);
    const { memoryUpdates, usageUpdates } = recordedRunTelemetry(timeline);
    expect(timeline.outcome).toEqual({ status: "complete" });
    expect(memoryUpdates.at(-1)?.memory).toEqual({
      task: "Sample playback task",
      plan: null,
      notes: ["Block located"],
    });
    expect(usageUpdates.map(({ usage }) => usage)).toEqual([
      firstUsage,
      cumulativeUsage,
      {
        run_id: "continuation",
        turns: 3,
        input_tokens: 67,
        cached_input_tokens: 12,
        output_tokens: 24,
        reasoning_tokens: 6,
      },
    ]);
    expect(recordingBounds(timeline).end).toBe(statisticsCount + events.length);
    expect(timeline.events).toHaveLength(
      Math.min(5000, statisticsCount) + events.length,
    );
    expect(timeline.events.at(-1)?.data).toMatchObject({
      event: { type: "observation", cameras: ["front"] },
    });
  },
);

test("a remote index read failure never triggers a full recording download", async () => {
  const recording = bytesReadable(take);
  const size = await recording.size();
  const failedRead = new RemoteFileError("HTTP 503");
  await expect(
    loadRecording({
      size: recording.size,
      async read(offset, length) {
        if (offset > 0n && offset + length === size) throw failedRead;
        return recording.read(offset, length);
      },
    }),
  ).rejects.toBe(failedRead);
});

test("a recording cut off mid-write keeps what was read before the cut", async () => {
  const { timeline } = await loadRecording(
    bytesReadable(take.slice(0, take.length - 40)),
  );
  expect(timeline.outcome.status).toBe("unfinalized");
  expect(timeline.state?.times).toEqual([1, 2]);
  expect(timeline.events).toContainEqual(
    expect.objectContaining({
      topic: "/model/events",
      data: expect.objectContaining({
        event: { type: "observation", cameras: ["front"] },
      }),
    }),
  );
});

test("single-frame display time stops at the next segment of the same camera", async () => {
  const recording = new TempBuffer();
  const writer = new McapWriter({ writable: recording });
  const encoder = new TextEncoder();
  const origin = 1_700_000_000_000_000_000n;
  await writer.start();

  const segments = [
    {
      camera: "ended-only",
      name: "ended-only",
      offset: -10_000_000n,
      markers: ["ended_unix_nano"],
    },
    {
      camera: "pending",
      name: "pending",
      offset: -5_000_000n,
      markers: ["started_unix_nano"],
    },
    {
      camera: "front",
      name: "first",
      offset: 0n,
      markers: ["started_unix_nano", "ended_unix_nano"],
    },
    {
      camera: "side",
      name: "side",
      offset: 5_000_000n,
      markers: ["started_unix_nano", "ended_unix_nano"],
    },
    {
      camera: "front",
      name: "second",
      offset: 10_000_000n,
      markers: ["started_unix_nano", "ended_unix_nano"],
    },
  ];
  const channels = new Map<string, number>();
  for (const segment of segments) {
    const { camera, name, offset, markers } = segment;
    let channelId = channels.get(camera);
    if (channelId === undefined) {
      channelId = await writer.registerChannel({
        topic: `/cameras/${camera}/segments`,
        schemaId: 0,
        messageEncoding: "json",
        metadata: new Map(),
      });
      channels.set(camera, channelId);
    }
    const logTime = origin + offset;
    for (const [sequence, time] of markers.entries()) {
      await writer.addMessage({
        channelId,
        sequence,
        logTime,
        publishTime: logTime,
        data: encoder.encode(
          JSON.stringify({ camera, segment: name, [time]: String(logTime) }),
        ),
      });
    }
  }
  await finishRecording(writer, origin + 20_000_000n);

  const { timeline } = await loadRecording(recording);
  const [endedOnly, pending, first, side, second] = timeline.clips;
  if (!endedOnly || !pending || !first || !side || !second)
    throw new Error("missing clips");
  expect(endedOnly.durationSeconds).toBe(0);
  expect(pending.durationSeconds).toBe(0);
  expect(first.durationSeconds).toBeCloseTo(0.01);
  expect(side.durationSeconds).toBeCloseTo(1 / 30);
  expect(second.durationSeconds).toBeCloseTo(1 / 30);
  expect(recordingBounds(timeline).end).toBeCloseTo(
    1_700_000_000 + 0.01 + 1 / 30,
  );
});

test("playback bounds exclude replayed events and support many camera segments", () => {
  const timeline: RecordingTimeline = {
    clips: [],
    events: [],
    spans: [],
    state: null,
    outcome: { status: "complete" },
  };
  expect(recordingBounds(timeline)).toEqual({ start: 0, end: 0 });
  timeline.events = [
    { timestamp: 1, topic: "/server/command_records", data: {} },
    { timestamp: 10, topic: "/recording/metadata", data: {} },
    { timestamp: 20, topic: "/server/command_records", data: {} },
  ];
  expect(recordingBounds(timeline)).toEqual({ start: 10, end: 20 });
  timeline.clips = Array.from({ length: 200_000 }, (_, index) => ({
    cameraName: "front",
    segment: String(index),
    startTime: index + 10,
    durationSeconds: 2,
    startNanoseconds: 0n,
    endNanoseconds: 2_000_000_000n,
    width: 640,
    height: 480,
  }));
  expect(recordingBounds(timeline)).toEqual({ start: 10, end: 200_011 });
});

test.each([
  {
    label: "top-level joint_names",
    payload: {
      joint_names: ["shoulder", "elbow"],
      arms: [
        {
          arm: "left",
          measured_joints: [0.25, -0.5],
          commanded_joints: [0.3, -0.4],
          gripper_opening: 0.6,
        },
      ],
    },
  },
  {
    label: "per-arm joint_names",
    payload: {
      arms: [
        {
          arm: "left",
          joint_names: ["shoulder", "elbow"],
          measured_joints: [0.25, -0.5],
          commanded_joints: [0.3, -0.4],
          gripper_opening: 0.6,
        },
      ],
    },
  },
])(
  "replays archived arms /server/state snapshots with $label",
  async ({ payload }) => {
    const recording = new TempBuffer();
    const writer = new McapWriter({ writable: recording, useChunks: false });
    await writer.start();
    const channelId = await writer.registerChannel({
      topic: "/server/state",
      schemaId: 0,
      messageEncoding: "json",
      metadata: new Map(),
    });
    const logTime = 1_000_000_000n;
    await writer.addMessage({
      channelId,
      sequence: 0,
      logTime,
      publishTime: logTime,
      data: new TextEncoder().encode(JSON.stringify(payload)),
    });
    await finishRecording(writer, 2_000_000_000n);

    const { timeline } = await loadRecording(recording);
    expect(timeline.events).toEqual([]);
    expect(timeline.state?.times).toEqual([1]);
    expect(timeline.state?.controlGroups).toMatchObject([
      {
        controlGroup: "left",
        jointNames: ["shoulder", "elbow"],
        measuredJoints: [[0.25], [-0.5]],
        commandedJoints: [[0.3], [-0.4]],
        gripperOpening: [0.6],
      },
    ]);
  },
);

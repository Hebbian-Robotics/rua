import { readFileSync } from "node:fs";
import "@vitest/web-worker";
import { RemoteFileError } from "@hebbian/mcap-tools/http-range-readable";
import { RecordingClock } from "@hebbian/mcap-tools/playback-clock";
import {
  ALL_FORMATS,
  BufferSource,
  EncodedPacketSink,
  Input,
} from "mediabunny";
import { expect, test, vi } from "vitest";
import { openRecording } from "../src/features/recordings/recording-client.js";
import {
  groupRecordingClips,
  type LoadedRecording,
  loadRecording,
  type RecordingClip,
  recordingBounds,
} from "../src/recording-timeline.js";
import { finalizedRecording, recordingResponse } from "./recording-fixture.js";

// CONSTRAINT: Migrated from the recorder's production output: camera "chest", three segments
// of 3, 1 and 1 frames at irregular times, the second one rotated.
const bytes = new Uint8Array(
  readFileSync(new URL("fixtures/with-video.mcap", import.meta.url)),
);
const readable = await finalizedRecording(bytes, 1_700_000_002_000_000_000n);

async function videoBytes(recording: LoadedRecording, clip: RecordingClip) {
  const window = await recording.videoWindow(
    clip.startNanoseconds,
    clip.startNanoseconds + 5_000_000_000n,
    new AbortController().signal,
  );
  const video = window.get(clip.segment);
  if (!video || video instanceof Error) throw video ?? new Error("No clip");
  return video.bytes;
}

test("segment markers become clips with their capture times and picture sizes", async () => {
  const { timeline } = await loadRecording(readable);
  expect(
    timeline.clips.map((clip) => [
      clip.cameraName,
      clip.width,
      clip.height,
      Math.round(Number(clip.endNanoseconds - clip.startNanoseconds) / 1000),
    ]),
  ).toEqual([
    ["chest", 16, 8, 175_111],
    ["chest", 8, 16, 0],
    ["chest", 32, 16, 0],
  ]);
  expect(timeline.clips[0]?.startTime).toBeCloseTo(1_700_000_000.123456, 5);
});

test("a clip's packets become an MP4 with the recorded timestamps", async () => {
  const recording = await loadRecording(readable);
  const clip = recording.timeline.clips[0];
  if (!clip) throw new Error("no clip");
  const mp4 = await videoBytes(recording, clip);
  const input = new Input({
    source: new BufferSource(mp4),
    formats: ALL_FORMATS,
  });
  const track = await input.getPrimaryVideoTrack();
  if (!track) throw new Error("no video track");
  expect(track.codec).toBe("avc");
  const timestamps: number[] = [];
  for await (const packet of new EncodedPacketSink(track).packets())
    timestamps.push(packet.timestamp);
  // CONSTRAINT: The MP4 clock ticks in whole units of its timescale, so allow a few microseconds.
  const expected = [0, 66_667, 175_111];
  expect(timestamps).toHaveLength(3);
  for (const [index, time] of timestamps.entries())
    expect(Math.abs(time * 1e6 - (expected[index] ?? 0))).toBeLessThan(20);
});

test.each([1, 2])("shows the recorded frame in segment %i", async (index) => {
  const recording = await loadRecording(readable);
  const clip = recording.timeline.clips[index];
  if (!clip) throw new Error("no clip");
  expect(clip.endNanoseconds).toBe(clip.startNanoseconds);
  const nextWindow = await recording.videoWindow(
    clip.startNanoseconds + 10_000_000n,
    clip.startNanoseconds + 50_000_000n,
    new AbortController().signal,
  );
  expect(nextWindow.get(clip.segment)).toMatchObject({
    startNanoseconds: clip.startNanoseconds,
  });

  const input = new Input({
    source: new BufferSource(await videoBytes(recording, clip)),
    formats: ALL_FORMATS,
  });
  const track = await input.getPrimaryVideoTrack();
  if (!track) throw new Error("no video track");
  const durations: number[] = [];
  for await (const packet of new EncodedPacketSink(track).packets())
    durations.push(packet.duration);
  expect(durations).toHaveLength(1);
  const [duration] = durations;
  if (duration === undefined) throw new Error("no frame duration");
  expect(duration).toBeGreaterThan(0);

  vi.stubGlobal(
    "requestAnimationFrame",
    vi.fn(() => 1),
  );
  vi.stubGlobal("cancelAnimationFrame", vi.fn());
  const video = {
    currentTime: 0,
    paused: true,
    playbackRate: 1,
    readyState: 4,
    seeking: false,
  } as HTMLVideoElement;
  const { start, end } = recordingBounds(recording.timeline);
  const setIdle = vi.fn();
  const clock = new RecordingClock(start, end, [
    {
      video,
      startTime: clip.startTime,
      durationSeconds: clip.durationSeconds,
      failed: false,
      setIdle,
    },
  ]);
  try {
    clock.seek(clip.startTime);
    expect(setIdle).toHaveBeenLastCalledWith(false);
    clock.seek(clip.startTime + duration / 2);
    expect(setIdle).toHaveBeenLastCalledWith(false);
    expect(clip.durationSeconds).toBeCloseTo(duration, 5);
  } finally {
    clock.destroy();
    vi.unstubAllGlobals();
  }
});

test("successive segments are grouped into one camera without discarding frames", async () => {
  const { timeline } = await loadRecording(readable);
  const cameras = groupRecordingClips(timeline.clips);
  expect([...cameras.keys()]).toEqual(["chest"]);
  expect(cameras.get("chest")).toEqual(timeline.clips);
});

test("the worker preserves retryable recording download errors", async () => {
  vi.stubGlobal("location", new URL("https://viewer.test/"));
  vi.stubGlobal("fetch", async () => new Response(null, { status: 404 }));
  try {
    await expect(
      openRecording("/missing.mcap", new AbortController().signal),
    ).rejects.toBeInstanceOf(RemoteFileError);
  } finally {
    vi.unstubAllGlobals();
  }
});

test("cancelling one seek leaves other windows playable and closing stops pending reads", async ({
  onTestFinished,
}) => {
  vi.stubGlobal("location", new URL("https://viewer.test/"));
  vi.stubGlobal("fetch", async (request: Request) =>
    recordingResponse(request, readable),
  );
  try {
    const recording = await openRecording(
      "/recording.mcap",
      new AbortController().signal,
    );
    onTestFinished(recording.close);
    const clip = recording.timeline.clips[0];
    if (!clip) throw new Error("No recording clip");
    const seek = new AbortController();
    const cancelled = recording.videoWindow(
      clip.startNanoseconds,
      clip.endNanoseconds,
      seek.signal,
    );
    const active = videoBytes(recording, clip);
    seek.abort();
    await expect(cancelled).rejects.toMatchObject({ name: "AbortError" });
    const input = new Input({
      source: new BufferSource(await active),
      formats: ALL_FORMATS,
    });
    expect((await input.getPrimaryVideoTrack())?.codec).toBe("avc");
    const pending = videoBytes(recording, clip);
    recording.close();
    await expect(pending).rejects.toMatchObject({ name: "AbortError" });
    await expect(videoBytes(recording, clip)).rejects.toMatchObject({
      name: "AbortError",
    });
  } finally {
    vi.unstubAllGlobals();
  }
});

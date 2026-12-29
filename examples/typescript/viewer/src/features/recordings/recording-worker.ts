import {
  httpRangeReadable,
  RemoteFileError,
} from "@hebbian/mcap-tools/http-range-readable";
import {
  type LoadedRecording,
  loadRecording,
} from "../../recording-timeline.js";

export type RecordingRequest =
  { url: string } | { startingAt: bigint; endingBefore: bigint };

export type RecordingReply<Result> =
  { result: Result } | { error: string; remote: boolean };

let recording: LoadedRecording;

self.onmessage = async ({
  data,
}: MessageEvent<RecordingRequest & { reply: MessagePort }>) => {
  const { reply } = data;
  try {
    if ("url" in data) {
      recording = await loadRecording(httpRangeReadable(data.url));
      reply.postMessage({ result: recording.timeline });
      return;
    }
    const request = new AbortController();
    reply.onmessage = () => request.abort();
    const result = await recording.videoWindow(
      data.startingAt,
      data.endingBefore,
      request.signal,
    );
    const buffers = [];
    for (const window of result.values()) {
      if (!(window instanceof Error)) buffers.push(window.bytes.buffer);
    }
    reply.postMessage({ result }, buffers);
  } catch (error) {
    // CONSTRAINT: Structured cloning does not preserve custom Error subclasses.
    reply.postMessage({
      error: error instanceof Error ? error.message : String(error),
      remote: error instanceof RemoteFileError,
    });
  } finally {
    reply.close();
  }
};

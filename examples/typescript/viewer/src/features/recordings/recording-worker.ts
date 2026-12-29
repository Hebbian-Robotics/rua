import {
  httpRangeReadable,
  RemoteFileError,
} from "@hebbian/mcap-tools/http-range-readable";
import {
  type LoadedRecording,
  loadRecording,
  type RecordingVideos,
} from "../../recording-timeline.js";

export type RecordingRequest =
  { url: string } | { startingAt: bigint; endingBefore: bigint };

export type RecordingResult<Request extends RecordingRequest> =
  Request extends { url: string }
    ? LoadedRecording["timeline"]
    : RecordingVideos;

export type RecordingReply<Request extends RecordingRequest> =
  { result: RecordingResult<Request> } | { error: string; remote: boolean };

let recording: LoadedRecording | undefined;

self.onmessage = async ({
  data,
}: MessageEvent<RecordingRequest & { reply: MessagePort }>) => {
  const { reply } = data;
  try {
    if ("url" in data) {
      recording = await loadRecording(httpRangeReadable(data.url));
      reply.postMessage({ result: recording.timeline } satisfies RecordingReply<
        typeof data
      >);
      return;
    }
    if (!recording) throw new Error("Open a recording before requesting video");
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
    reply.postMessage(
      { result } satisfies RecordingReply<typeof data>,
      buffers,
    );
  } catch (error) {
    // CONSTRAINT: Structured cloning does not preserve custom Error subclasses.
    reply.postMessage({
      error: error instanceof Error ? error.message : String(error),
      remote: error instanceof RemoteFileError,
    } satisfies RecordingReply<typeof data>);
  } finally {
    reply.close();
  }
};

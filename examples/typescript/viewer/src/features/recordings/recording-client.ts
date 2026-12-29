import {
  httpRangeReadable,
  RemoteFileError,
} from "@hebbian/mcap-tools/http-range-readable";
import {
  type LoadedRecording,
  loadRecording,
  type RecordingTimeline,
} from "../../recording-timeline.js";
import type { RecordingReply, RecordingRequest } from "./recording-worker.js";

function untilAborted<Result>(signal: AbortSignal, operation: Promise<Result>) {
  return new Promise<Result>((resolve, reject) => {
    const abort = () => reject(signal.reason);
    signal.addEventListener("abort", abort, { once: true });
    operation
      .then(resolve, reject)
      .finally(() => signal.removeEventListener("abort", abort));
  });
}

// WHY: A dedicated port pairs each reply and cancellation with its own request.
async function request<Result>(
  worker: Worker,
  message: RecordingRequest,
  signal: AbortSignal,
): Promise<Result> {
  signal.throwIfAborted();
  const { port1, port2 } = new MessageChannel();
  const response = new Promise<Result>((resolve, reject) => {
    port1.onmessage = ({ data }: MessageEvent<RecordingReply<Result>>) => {
      if ("result" in data) resolve(data.result);
      else
        reject(
          data.remote ? new RemoteFileError(data.error) : new Error(data.error),
        );
    };
    port1.onmessageerror = () =>
      reject(new Error("Could not read recording worker response"));
    worker.postMessage({ ...message, reply: port2 }, [port2]);
  });
  try {
    return await untilAborted(signal, response);
  } finally {
    if (signal.aborted) port1.postMessage(null);
    port1.close();
  }
}

export async function openRecording(
  url: string,
  signal: AbortSignal,
): Promise<LoadedRecording & { close(): void }> {
  signal.throwIfAborted();
  const absoluteUrl = new URL(url, location.href).href;
  const closed = new AbortController();
  const lifetime = AbortSignal.any([signal, closed.signal]);
  const close = () => closed.abort();
  if (typeof Worker === "undefined") {
    const recording = await untilAborted(
      lifetime,
      loadRecording(httpRangeReadable(absoluteUrl)),
    );
    return {
      timeline: recording.timeline,
      close,
      async videoWindow(startingAt, endingBefore, signal) {
        const active = AbortSignal.any([lifetime, signal]);
        active.throwIfAborted();
        return untilAborted(
          active,
          recording.videoWindow(startingAt, endingBefore, active),
        );
      },
    };
  }
  const worker = new Worker(new URL("./recording-worker.ts", import.meta.url), {
    type: "module",
  });
  lifetime.addEventListener("abort", () => worker.terminate(), { once: true });
  worker.onerror = (event) => closed.abort(new Error(event.message));
  try {
    const timeline = await request<RecordingTimeline>(
      worker,
      { url: absoluteUrl },
      lifetime,
    );
    return {
      timeline,
      close,
      videoWindow: (startingAt, endingBefore, signal) =>
        request(
          worker,
          { startingAt, endingBefore },
          AbortSignal.any([lifetime, signal]),
        ),
    };
  } catch (error) {
    close();
    throw error;
  }
}

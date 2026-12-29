import { RemoteFileError } from "@hebbian/mcap-tools/http-range-readable";
import type { LoadedRecording } from "../../recording-timeline.js";
import type {
  RecordingReply,
  RecordingRequest,
  RecordingResult,
} from "./recording-worker.js";

// WHY: A dedicated port pairs each reply and cancellation with its own request.
async function request<Request extends RecordingRequest>(
  worker: Worker,
  message: Request,
  ...signals: AbortSignal[]
) {
  const signal = AbortSignal.any(signals);
  signal.throwIfAborted();
  const { port1, port2 } = new MessageChannel();
  try {
    return await new Promise<RecordingResult<Request>>((resolve, reject) => {
      signal.onabort = () => {
        port1.postMessage(null);
        reject(signal.reason);
      };
      port1.onmessage = ({ data }: MessageEvent<RecordingReply<Request>>) => {
        if ("result" in data) resolve(data.result);
        else
          reject(
            data.remote
              ? new RemoteFileError(data.error)
              : new Error(data.error),
          );
      };
      port1.onmessageerror = () =>
        reject(new Error("Could not read recording worker response"));
      worker.postMessage({ ...message, reply: port2 }, [port2]);
    });
  } finally {
    signal.onabort = null;
    port1.close();
  }
}

export async function openRecording(
  url: string,
  signal: AbortSignal,
): Promise<LoadedRecording & { close(): void }> {
  signal.throwIfAborted();
  const closed = new AbortController();
  const lifetime = AbortSignal.any([signal, closed.signal]);
  const worker = new Worker(new URL("./recording-worker.ts", import.meta.url), {
    type: "module",
  });
  lifetime.onabort = () => worker.terminate();
  worker.onerror = (event) => closed.abort(new Error(event.message));
  try {
    const timeline = await request(
      worker,
      { url: new URL(url, location.href).href },
      lifetime,
    );
    return {
      timeline,
      close: () => closed.abort(),
      videoWindow: (startingAt, endingBefore, signal) =>
        request(worker, { startingAt, endingBefore }, lifetime, signal),
    };
  } catch (error) {
    closed.abort();
    throw error;
  }
}

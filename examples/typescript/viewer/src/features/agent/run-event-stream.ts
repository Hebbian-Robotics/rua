import { match } from "ts-pattern";
import {
  RUN_OUTPUT_LINE_LIMIT,
  RUN_STREAM_HEARTBEAT_EVENT,
  type Run,
  type RunEvent,
  runEventSchema,
} from "../../../shared/run-api.js";

const STREAM_IDLE_MILLISECONDS = 30_000;

export type RunStreamRecovery = "ready" | "waiting_for_poll";
export type RunStreamEvent = "stream_lost" | "poll_succeeded";

export function runStreamRecovery(event: RunStreamEvent): RunStreamRecovery {
  return event === "stream_lost" ? "waiting_for_poll" : "ready";
}

export function runStreamId(
  activeRunId: string | null,
  recovery: RunStreamRecovery,
): string | null {
  return recovery === "ready" ? activeRunId : null;
}

export function applyRunEvent(
  previous: Run | null,
  event: RunEvent,
): Run | null {
  return match(event)
    .with({ type: "snapshot" }, ({ run }) => run)
    .with({ type: "phase" }, ({ phase }) => previous && { ...previous, phase })
    .with(
      { type: "output" },
      ({ line }) =>
        previous && {
          ...previous,
          output: [...previous.output, line].slice(-RUN_OUTPUT_LINE_LIMIT),
        },
    )
    .exhaustive();
}

function parseRunEventIfWellFormed(data: string): RunEvent | null {
  let payload: unknown;
  try {
    payload = JSON.parse(data);
  } catch {
    return null;
  }
  const event = runEventSchema.safeParse(payload);
  return event.success ? event.data : null;
}

export function openRunEventStream(
  url: string,
  onEvent: (event: RunEvent) => void,
  onStreamLost: () => void,
): () => void {
  const source = new EventSource(url);
  let idleDeadline: ReturnType<typeof setTimeout> | undefined;
  const listeners = new AbortController();

  function closeStream() {
    if (listeners.signal.aborted) return;
    listeners.abort();
    clearTimeout(idleDeadline);
    source.close();
  }

  function fallBackToPolling() {
    closeStream();
    onStreamLost();
  }

  function resetIdleDeadline() {
    clearTimeout(idleDeadline);
    idleDeadline = setTimeout(fallBackToPolling, STREAM_IDLE_MILLISECONDS);
  }

  resetIdleDeadline();
  const options = { signal: listeners.signal };
  source.addEventListener(
    RUN_STREAM_HEARTBEAT_EVENT,
    resetIdleDeadline,
    options,
  );
  source.addEventListener("error", fallBackToPolling, options);
  source.addEventListener(
    "message",
    (message) => {
      resetIdleDeadline();
      const event = parseRunEventIfWellFormed(message.data);
      if (event === null) return;
      onEvent(event);
      if (event.type === "phase" && event.phase.state === "ended")
        closeStream();
    },
    options,
  );
  return closeStream;
}

import { Duration, Effect, Schedule } from "effect";
import { HttpClient } from "effect/http";
import { match, P } from "ts-pattern";
import { attempt, runSdkEffect, startBackground } from "./sdk-effect.js";
import {
  RuaConnectionError,
  RuaHttpError,
  RuaTimeoutError,
} from "./server-errors.js";
import {
  type IncomingServerMessage,
  parseServerEvent,
  readServerEvents,
  type ServerEvent,
} from "./server-events.js";
import {
  type createServerTransport,
  serverRouteUrl,
} from "./server-request.js";
import type {
  JobRun,
  LiveRun,
  RobotState,
  ServerMessage,
} from "./server-types.js";

type ConnectionPhase =
  "idle" | "connecting" | "refused" | "streaming" | "reconnecting" | "closed";

const RECONNECT_CAP_MILLISECONDS = 1000;
const RECONNECT_FIRST_BACKOFF_MILLISECONDS = 100;
export const reconnectSchedule = Schedule.exponential(
  RECONNECT_FIRST_BACKOFF_MILLISECONDS,
).pipe(
  Schedule.jittered,
  Schedule.modifyDelay(({ duration }) =>
    Effect.succeed(
      Math.max(
        RECONNECT_FIRST_BACKOFF_MILLISECONDS,
        Math.min(Duration.toMillis(duration), RECONNECT_CAP_MILLISECONDS),
      ),
    ),
  ),
);

/** How long to wait for a connection, or for the first state. */
const CONNECT_TIMEOUT_MILLISECONDS = 10_000;
const EVENT_READ_TIMEOUT_MILLISECONDS = 30_000;
/** How long a request, or an awaited state, waits before it is given up on. */
const REPLY_TIMEOUT_MILLISECONDS = 30_000;

class ServerReplayGap extends RuaConnectionError {}

/** A model loop's run telemetry, in order, each record once. */
export type RunRecord = Extract<
  ServerMessage,
  { kind: "run_event" | "run_span" | "run_resync" }
>;

function networkFailureReason(error: unknown): string {
  if (error instanceof RuaHttpError) return `HTTP ${error.status}`;
  if (error instanceof RuaTimeoutError) return "timeout";
  if (error instanceof ServerReplayGap) return "event snapshot required";
  return "transport or protocol failure";
}

interface WaitDeadline {
  milliseconds: number;
  error: () => Error;
}

function asError(error: unknown): Error {
  return error instanceof Error ? error : new Error(String(error));
}

export interface LiveServer {
  /** Connect, and keep reconnecting while the page is open. */
  start(): void;
  close(): void;
  /**
   * Rejects on initial refusal. After a successful handshake, waits through
   * reconnect attempts for up to 10 s.
   */
  waitUntilConnected(): Promise<void>;
  onJobRun(listener: (job: JobRun | null) => void): () => void;
  /** The latest state, waiting up to 10 s for the first one. */
  state(): Promise<RobotState>;
  /**
   * Wait for a state frame that satisfies `predicate`, checking the latest frame
   * first, and return it. Rejects with `RuaTimeoutError` after 30 s.
   */
  waitForState(
    predicate: (state: RobotState) => boolean,
    options?: {
      fresh?: boolean;
      signal?: AbortSignal;
      timeoutMilliseconds?: number;
    },
  ): Promise<RobotState>;
  onState(listener: (state: RobotState) => void): () => void;
  /** The live view of a model loop's run: a snapshot after each change. */
  onRun(listener: (run: LiveRun) => void): () => void;
  /** Run events, spans and resyncs from now on, each record once. */
  onRunRecord(listener: (record: RunRecord) => void): () => void;
  onConnectionChange(listener: (connected: boolean) => void): () => void;
  getState(): RobotState | null;
  isConnected(): boolean;
}

export function createServerLifecycle(
  serverAddress: string,
  provideServerHttpClient: ReturnType<typeof createServerTransport>["provide"],
  initialRunSequence: number | undefined,
) {
  const stateListeners = new Set<(state: RobotState) => void>();
  const runListeners = new Set<(run: LiveRun) => void>();
  const runRecordListeners = new Set<(record: RunRecord) => void>();
  const jobRunListeners = new Set<(job: JobRun | null) => void>();
  let latestJobRun: JobRun | null | undefined;
  const connectionListeners = new Set<(connected: boolean) => void>();
  const changeListeners = new Set<() => void>();
  let operationLifetime = new AbortController();
  let runAfter = initialRunSequence;
  let runInstance: string | undefined;
  let eventCursor: string | null = null;
  let phase: ConnectionPhase = "idle";
  const isClosed = () => phase === "closed";
  const isConnected = () => phase === "streaming";
  let latestState: RobotState | null = null;
  let stateFrameCount = 0;

  function requestSignal(signal?: AbortSignal): AbortSignal {
    return signal
      ? AbortSignal.any([signal, operationLifetime.signal])
      : operationLifetime.signal;
  }

  function notify(): void {
    for (const listener of [...changeListeners]) listener();
  }

  function transition(next: ConnectionPhase): void {
    const previous = phase;
    phase = next;
    if (!isConnected()) latestState = null;
    if (next === "closed") {
      latestJobRun = undefined;
      // WHY: An explicit restart needs a snapshot to repopulate the discarded
      // state and job cache. Run telemetry has its own independent cursor.
      eventCursor = null;
      operationLifetime.abort(
        new RuaConnectionError("The server connection is closed"),
      );
    }
    // WHY: A listener may close and restart the client during delivery.
    if (next !== "connecting" && previous !== next) {
      for (const listener of connectionListeners) {
        if (phase !== next) return;
        listener(isConnected());
      }
    }
    notify();
  }

  /**
   * Wait until `check` returns a value; it runs again after every change. A
   * check that throws rejects the wait, and so does closing the connection.
   */
  function waitForEffect<Result>(
    check: () => Result | undefined,
    timeout?: WaitDeadline,
  ): Effect.Effect<Result, Error> {
    const changes = Effect.callback<Result, Error>((resume) => {
      function finish(result: Effect.Effect<Result, Error>): void {
        changeListeners.delete(evaluate);
        resume(result);
      }
      function evaluate(): void {
        if (isClosed()) {
          finish(
            Effect.fail(
              new RuaConnectionError("The server connection is closed"),
            ),
          );
          return;
        }
        try {
          const value = check();
          if (value !== undefined) finish(Effect.succeed(value));
        } catch (error) {
          finish(Effect.fail(asError(error)));
        }
      }
      changeListeners.add(evaluate);
      evaluate();
      return Effect.sync(() => {
        changeListeners.delete(evaluate);
      });
    });
    return timeout === undefined
      ? changes
      : changes.pipe(
          Effect.timeoutOrElse({
            duration: timeout.milliseconds,
            orElse: () => Effect.fail(timeout.error()),
          }),
        );
  }

  function advanceRunCursor(sequence: number, streamInstance: string): void {
    // WHY: Pair the instance with the sequence before listeners run. A listener may
    // close, restart or throw, and the next reconnect must not send the new sequence
    // with the old instance.
    runAfter = sequence;
    runInstance = streamInstance;
  }

  function deliverRunRecord(
    record: Extract<RunRecord, { seq: number }>,
    streamInstance: string,
  ): void {
    if (runAfter !== undefined && record.seq <= runAfter) return;
    advanceRunCursor(record.seq, streamInstance);
    for (const listener of runRecordListeners) listener(record);
  }

  function receive(
    incoming: IncomingServerMessage,
    streamInstance: string,
  ): void {
    if (incoming.kind === "unknown") {
      console.warn("Ignoring unknown server event", incoming.wireKind);
    }
    if (incoming.kind !== "known") return;
    match(incoming.message)
      .with({ kind: "state" }, ({ state }) => {
        latestState = state;
        stateFrameCount += 1;
        for (const listener of stateListeners) listener(state);
      })
      .with({ kind: "run" }, ({ run }) => {
        for (const listener of runListeners) listener(run);
      })
      .with({ kind: P.union("run_event", "run_span") }, (record) =>
        deliverRunRecord(record, streamInstance),
      )
      .with({ kind: "run_resync" }, (message) => {
        advanceRunCursor(message.newest, streamInstance);
        for (const listener of runRecordListeners) listener(message);
      })
      .with({ kind: "job_run_state" }, ({ job_run: jobRun }) => {
        latestJobRun = jobRun ?? null;
        for (const listener of jobRunListeners) listener(latestJobRun);
        notify();
      })
      .with({ kind: "frame" }, () => undefined)
      .exhaustive();
  }

  function applyServerEvent(
    event: ServerEvent,
    runStreamInstance: string,
    reader: AbortSignal,
  ): Effect.Effect<void, unknown> {
    return Effect.gen(function* () {
      const incoming = yield* attempt(() => parseServerEvent(event));
      if (incoming.kind === "resync_required")
        return yield* Effect.fail(
          new ServerReplayGap("Server event replay requires a snapshot"),
        );
      if (incoming.kind === "ignored_event") {
        console.warn("Ignoring unknown server stream event", incoming.wireKind);
        return;
      }
      if (event.kind === "run" && incoming.kind !== "snapshot") {
        yield* attempt(() => {
          if (reader.aborted) return;
          receive(incoming, runStreamInstance);
        });
        return;
      }
      const previousStateFrameCount = stateFrameCount;
      yield* attempt(() => {
        if (reader.aborted) return;
        if (incoming.kind === "snapshot") {
          if (incoming.serverInstanceId !== runStreamInstance)
            throw new RuaConnectionError(
              "Event snapshot belongs to another server",
            );
          latestState = null;
          if (
            latestJobRun &&
            !incoming.messages.some(
              (item) =>
                item.kind === "known" && item.message.kind === "job_run_state",
            )
          ) {
            latestJobRun = null;
            for (const listener of jobRunListeners) listener(null);
          }
          runAfter ??= incoming.runSequence;
          runInstance ??= incoming.serverInstanceId;
          for (const message of incoming.messages) {
            if (reader.aborted) return;
            receive(message, runStreamInstance);
          }
        } else {
          receive(incoming, runStreamInstance);
        }
        if (reader.aborted) return;
        eventCursor = event.id || eventCursor;
        if (!isConnected()) transition("streaming");
        else if (stateFrameCount !== previousStateFrameCount) notify();
      });
    });
  }

  function consumeEventStream(
    url: URL,
    reader: AbortSignal,
  ): Effect.Effect<void, unknown> {
    return Effect.gen(function* () {
      const client = HttpClient.withScope(yield* HttpClient.HttpClient);
      while (true) {
        yield* Effect.scoped(
          Effect.gen(function* () {
            const cursor = eventCursor;
            const response = yield* client
              .get(url, {
                headers: {
                  ...(cursor === null ? {} : { "Last-Event-ID": cursor }),
                  "X-RUA-Run-Cursor":
                    runAfter === undefined
                      ? "latest"
                      : runInstance === undefined
                        ? String(runAfter)
                        : `${runInstance}:${runAfter}`,
                },
              })
              .pipe(
                Effect.timeoutOrElse({
                  duration: CONNECT_TIMEOUT_MILLISECONDS,
                  orElse: () =>
                    Effect.fail(
                      new RuaTimeoutError("Server event handshake timed out"),
                    ),
                }),
              );
            if (response.status < 200 || response.status >= 300)
              return yield* Effect.fail(
                new RuaHttpError(
                  response.status,
                  "",
                  `Server event stream returned ${response.status}`,
                ),
              );
            const runStreamInstance = response.headers["x-rua-run-cursor"];
            if (!runStreamInstance)
              return yield* Effect.fail(
                new RuaConnectionError(
                  "Missing server instance in X-RUA-Run-Cursor",
                ),
              );
            let rotated = false;
            const initialStateFrameCount = stateFrameCount;
            const replayGap = yield* readServerEvents(
              response.stream,
              (event) => {
                if (event.kind === "rua_stream_rotate") {
                  rotated =
                    stateFrameCount > initialStateFrameCount && isConnected();
                  return Effect.void;
                }
                rotated = false;
                return applyServerEvent(event, runStreamInstance, reader);
              },
              EVENT_READ_TIMEOUT_MILLISECONDS,
            ).pipe(
              Effect.as(false),
              Effect.catch((error) =>
                error instanceof ServerReplayGap
                  ? Effect.succeed(true)
                  : Effect.fail(error),
              ),
            );
            // WHY: The gateway rotates healthy streams to recheck authorization.
            // A clean, marked end can resume the cursor.
            if (rotated && !replayGap) return;
            if (!replayGap)
              return yield* Effect.fail(
                new RuaConnectionError("Server event stream ended"),
              );
            const retry = eventCursor !== null && !isConnected();
            eventCursor = null;
            if (!retry)
              return yield* Effect.fail(
                new ServerReplayGap("Server event replay requires a snapshot"),
              );
          }),
        );
      }
    }).pipe(
      Effect.provideService(HttpClient.TracerPropagationEnabled, false),
      provideServerHttpClient,
    );
  }

  function connect(): void {
    if (phase !== "idle" && !isClosed()) return;
    const url = serverRouteUrl(serverAddress, "/events");
    if (isClosed()) operationLifetime = new AbortController();
    const reader = operationLifetime.signal;
    transition("connecting");
    if (reader.aborted) return;
    const fiber = startBackground(
      consumeEventStream(url, reader).pipe(
        Effect.catch((error) =>
          Effect.suspend(() => {
            if (reader.aborted) return Effect.interrupt;
            const wasConnected = isConnected();
            if (wasConnected || phase === "connecting") {
              console.warn(
                wasConnected
                  ? "Server event stream disconnected. Reconnecting."
                  : "Server event stream could not connect. Retrying.",
                { reason: networkFailureReason(error) },
              );
            }
            transition(
              wasConnected || phase === "reconnecting"
                ? "reconnecting"
                : "refused",
            );
            if (reader.aborted) return Effect.interrupt;
            // WHY: Retry immediately after a healthy connection. Subsequent
            // attempts back off until another server event has been applied.
            return wasConnected ? Effect.void : Effect.fail(error);
          }),
        ),
        Effect.retry(reconnectSchedule),
        Effect.forever,
      ),
      "Server event reconnect stopped",
      reader,
    );
    fiber.addObserver(() => {
      if (!reader.aborted) transition("idle");
    });
  }

  function ensureConnecting(): void {
    if (isClosed())
      throw new RuaConnectionError("The server connection is closed");
    connect();
  }

  function noConnection(): RuaConnectionError {
    return new RuaConnectionError(`No connection to ${serverAddress}`);
  }

  const connected = Effect.gen(function* () {
    yield* attempt(ensureConnecting);
    yield* waitForEffect(
      () => {
        if (isConnected()) return true;
        if (phase === "refused")
          throw new RuaConnectionError("The server refused the connection");
        return undefined;
      },
      { milliseconds: CONNECT_TIMEOUT_MILLISECONDS, error: noConnection },
    );
  });

  const serverState = Effect.gen(function* () {
    yield* attempt(ensureConnecting);
    return yield* waitForEffect(() => latestState ?? undefined, {
      milliseconds: CONNECT_TIMEOUT_MILLISECONDS,
      error: () =>
        new RuaTimeoutError("Timed out waiting for the server state"),
    });
  });

  function waitForStateEffect(
    predicate: (state: RobotState) => boolean,
    options: { fresh?: boolean; timeoutMilliseconds?: number } = {},
  ) {
    const afterFrameCount = options.fresh ? stateFrameCount : undefined;
    return Effect.gen(function* () {
      yield* attempt(ensureConnecting);
      return yield* waitForEffect(
        () =>
          latestState !== null &&
          (afterFrameCount === undefined ||
            stateFrameCount > afterFrameCount) &&
          predicate(latestState)
            ? latestState
            : undefined,
        {
          milliseconds:
            options.timeoutMilliseconds ?? REPLY_TIMEOUT_MILLISECONDS,
          error: () =>
            new RuaTimeoutError(
              "Timed out waiting for the awaited server state",
            ),
        },
      );
    });
  }

  function waitForStateEvent(instance: string, sequence: string) {
    const prefix = `${instance}:`;
    const requiredSequence = BigInt(sequence);
    return waitForEffect(
      () => {
        if (!isConnected()) return true;
        return latestState !== null &&
          eventCursor?.startsWith(prefix) &&
          BigInt(eventCursor.slice(prefix.length)) >= requiredSequence
          ? true
          : undefined;
      },
      {
        milliseconds: REPLY_TIMEOUT_MILLISECONDS,
        error: () =>
          new RuaTimeoutError(
            "Timed out waiting for the server state after command completion",
          ),
      },
    );
  }

  const live: LiveServer = {
    start: connect,
    close() {
      if (!isClosed()) transition("closed");
    },
    waitUntilConnected: () => runSdkEffect(connected, requestSignal()),
    onJobRun(listener) {
      jobRunListeners.add(listener);
      if (latestJobRun !== undefined) listener(latestJobRun);
      return () => {
        jobRunListeners.delete(listener);
      };
    },
    state: () => runSdkEffect(serverState, requestSignal()),
    waitForState: (predicate, options) =>
      runSdkEffect(
        waitForStateEffect(predicate, options),
        requestSignal(options?.signal),
      ),
    getState: () => latestState,
    isConnected,
    onState(listener) {
      stateListeners.add(listener);
      return () => {
        stateListeners.delete(listener);
      };
    },
    onRun(listener) {
      runListeners.add(listener);
      return () => {
        runListeners.delete(listener);
      };
    },
    onRunRecord(listener) {
      runRecordListeners.add(listener);
      return () => {
        runRecordListeners.delete(listener);
      };
    },
    onConnectionChange(listener) {
      connectionListeners.add(listener);
      return () => {
        connectionListeners.delete(listener);
      };
    },
  };
  function connectedInstance() {
    if (!isConnected() || !eventCursor) return undefined;
    return /^([^:]+):[0-9]+$/.exec(eventCursor)?.[1];
  }

  return { live, requestSignal, waitForStateEvent, connectedInstance };
}

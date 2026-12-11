import { context, isSpanContextValid, trace } from "@opentelemetry/api";
import {
  Cause,
  Duration,
  Effect,
  Exit,
  Fiber,
  Schedule,
  Scope,
  Semaphore,
} from "effect";
import { HttpClient } from "effect/http";
import { match, P } from "ts-pattern";
import type { z } from "zod";
import {
  type AgentHistoryEventReceiptSchemaType,
  type AgentHistoryEventSchemaType,
  type AgentHistoryPageSchemaType,
  type ArmDescriptorSchemaType,
  type ArmStateSchemaType,
  type CompilationOutcomeSchemaType,
  type CompiledJobSchemaType,
  type ControllerDescriptorSchemaType,
  commandSubmissionRequestSchema,
  compiledJobSchema,
  type ExecutionTraceSchemaType,
  type HistoryMatchesSchemaType,
  historyQuerySchema,
  type JobCameraHistorySchemaType,
  type JobOperatorSchemaType,
  type JobTraceContextSchemaType,
  jobSchema,
  type ObservationAnswerSchemaType,
  type ObservationRequestSchemaType,
  type OperationStatusSchemaType,
  type PosePreviewBatchResponseSchemaType,
  posePreviewBatchRequestSchema,
  type RobotDescriptionSchemaType,
  runSpansRequestSchema,
  serverMessageSchema,
  submitJobRunRequestSchema,
} from "./generated/api-schemas.js";
import { armPowerCommands } from "./generated/arm-commands.js";
import { createServerEffectApi } from "./generated/http-routes.js";
import { attempt, runSdkEffect } from "./sdk-effect.js";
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
  initialServerLifecycle,
  type ServerLifecycleEvent,
  transitionServerLifecycle,
} from "./server-lifecycle.js";
import {
  type BearerToken,
  createServerTransport,
  serverRouteUrl,
} from "./server-request.js";
import type {
  ClientMessage,
  CommandAnswer,
  ControlCommand,
  Job,
  JobRun,
  LiveRun,
  PreviewAnswer,
  PreviewPose,
  RobotState,
  ServerMessage,
  TraceContext,
} from "./server-types.js";

function networkFailureReason(error: unknown): string {
  if (error instanceof RuaHttpError) return `HTTP ${error.status}`;
  if (error instanceof RuaTimeoutError) return "timeout";
  if (error instanceof ServerReplayGap) return "event snapshot required";
  return "transport or protocol failure";
}

export type JobTraceContext = JobTraceContextSchemaType;

function jobTraceContext(
  explicit?: JobTraceContext,
): JobTraceContext | undefined {
  if (explicit?.trace != null) return explicit;
  const active = trace.getSpanContext(context.active());
  if (!active || !isSpanContextValid(active)) return explicit;
  const flags = active.traceFlags.toString(16).padStart(2, "0");
  return {
    ...explicit,
    trace: {
      traceparent: `00-${active.traceId}-${active.spanId}-${flags}`,
      tracestate: active.traceState?.serialize() ?? null,
    },
  };
}

const RECONNECT_CAP_MILLISECONDS = 1000;
const RECONNECT_FIRST_BACKOFF_MILLISECONDS = 100;
/** How long to wait for a connection, or for the first state. */
const CONNECT_TIMEOUT_MILLISECONDS = 10_000;
const EVENT_READ_TIMEOUT_MILLISECONDS = 30_000;
const TELEMETRY_FLUSH_TIMEOUT_MILLISECONDS = 5_000;
/** How long a request, or an awaited state, waits before it is given up on. */
const REPLY_TIMEOUT_MILLISECONDS = 30_000;

class ServerReplayGap extends RuaConnectionError {}

/** A model loop's run telemetry, in order, each record once. */
export type RunRecord = Extract<
  ServerMessage,
  { kind: "run_event" | "run_span" | "run_resync" }
>;

interface JobRequests {
  /** Start an ordered job and return its durable job handle. */
  startJobExecution(
    job: Job,
    purpose: string,
    captureCameras?: readonly string[],
    options?: {
      operationId?: string;
      /** Receive a cancellation function for this job ID before submission. */
      onSubmission?: (cancel: () => Promise<void>) => void;
      signal?: AbortSignal;
      expectedRevisions?: Readonly<Record<string, number>>;
      demonstrationLabel?: string;
      operator?: JobOperatorSchemaType;
      requiredCameras?: readonly string[];
      traceContext?: JobTraceContext;
    },
  ): Promise<JobRunHandle>;
  /** Start new work linked to a retained terminal execution. */
  continueJobExecution(
    priorJobRunId: string,
    remaining: Job,
    purpose: string,
    options?: {
      captureCameras?: readonly string[];
      traceContext?: JobTraceContext;
      requiredCameras?: readonly string[];
      expectedRevisions?: Readonly<Record<string, number>>;
      operationId?: string;
    },
  ): Promise<JobRunHandle>;
  /** Submit a retained compilation with fresh admission checks. */
  startCompiledJobExecution(
    compilationId: string,
    purpose: string,
    expectedRevisions?: Record<string, number>,
    priorJobRunId?: string,
    traceContext?: JobTraceContext,
    requiredCameras?: readonly string[],
    operationId?: string,
  ): Promise<JobRunHandle>;
}

export interface RuaClientOptions {
  /**
   * Resume the run telemetry stream after this sequence number; 0 replays
   * everything retained, and without one the stream starts at the newest record.
   */
  readonly runAfter?: number;
  /** Send this token as a bearer credential to the configured RUA server origin. */
  readonly bearerToken?: BearerToken;
}

/** How a command is sent and what is waited for. */
export interface ArmCommandOptions {
  /** Stable ID for retries, status, and cancellation. Generated if omitted. */
  readonly operationId?: string;
  /** Aborting ends the client wait. */
  readonly signal?: AbortSignal;
  /** Parents the command's span on the server. */
  readonly traceContext?: TraceContext;
  /** Wait for the command's outcome (default), or resolve once the server accepts it. */
  readonly waitForOutcome?: boolean;
}

/** An accepted job and the server instance that admitted it. */
export interface JobRunHandle {
  readonly id: string;
  status(): Promise<JobRun>;
  wait(options?: {
    signal?: AbortSignal;
    timeoutMilliseconds?: number;
  }): Promise<JobRun>;
  cancel(): Promise<void>;
}

export interface RuaClient extends JobRequests {
  /** The server HTTP base URL captured when the connection was created. */
  baseUrl?(): string;
  /** Connect, and keep reconnecting while the page is open. */
  start(): void;
  close(): void;
  /**
   * Resolves once connected; rejects at once when the server refuses the
   * connection, and after 10 s when it does not answer.
   */
  waitUntilConnected(): Promise<void>;
  /**
   * Immediate controls for one arm: `enable`, `disable`,
   * `clear_fault`, `approve_recovery` and `stop`. They run to their outcome
   * unless `waitForOutcome` is false.
   */
  arm(
    arm: string,
    options?: ArmCommandOptions,
  ): ReturnType<typeof armPowerCommands<Promise<CommandAnswer>>>;
  captureObservation(
    selection: ObservationRequestSchemaType,
    signal?: AbortSignal,
  ): Promise<ObservationAnswerSchemaType>;
  getOperation(operationId: string): Promise<OperationStatusSchemaType>;
  preview(arm: string, pose: PreviewPose): Promise<PreviewAnswer>;
  previewPoses(
    body: z.input<typeof posePreviewBatchRequestSchema>,
    signal?: AbortSignal,
  ): Promise<PosePreviewBatchResponseSchemaType>;
  compileJob(source: Job): Promise<CompilationOutcomeSchemaType>;
  importCompiledJob(
    artifact: z.input<typeof compiledJobSchema>,
  ): Promise<CompilationOutcomeSchemaType>;
  inspectCompiledJob(compilationId: string): Promise<CompiledJobSchemaType>;
  inspectRun(jobRunId: string): Promise<JobRun>;
  describeRobot(): Promise<RobotDescriptionSchemaType>;
  listArms(): Promise<ArmDescriptorSchemaType[]>;
  listControllers(): Promise<ControllerDescriptorSchemaType[]>;
  getArmState(armId: string): Promise<ArmStateSchemaType>;
  inspectExecutionTrace(runId: string): Promise<ExecutionTraceSchemaType>;
  getJobCameraHistory?(
    executionId: string,
    signal?: AbortSignal,
  ): Promise<JobCameraHistorySchemaType | null>;
  /** Wait for a terminal result. Aborting or timing out ends the wait; cancel the job run to stop motion. */
  waitForJobRun(
    jobRunId: string,
    options?: { signal?: AbortSignal; timeoutMilliseconds?: number },
  ): Promise<JobRun>;
  cancelJobRun(jobRunId: string): Promise<void>;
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
  /** Report a model-loop event to the viewer's live run. */
  recordRunEvent(event: unknown): void;
  recordAgentHistoryEvent(
    event: AgentHistoryEventSchemaType,
  ): Promise<AgentHistoryEventReceiptSchemaType>;
  readTaskHistoryEvents(
    taskId: string,
    after?: string,
  ): Promise<AgentHistoryPageSchemaType>;
  searchHistory(
    query: z.input<typeof historyQuerySchema>,
  ): Promise<HistoryMatchesSchemaType>;
  /** Report trace spans: running ones as they start, then finished. */
  recordRunSpans(
    spans: Extract<ClientMessage, { kind: "run_spans" }>["spans"],
  ): void;
  /** Wait up to five seconds for queued run telemetry to be sent. */
  flushRunTelemetry(): Promise<void>;
  onConnectionChange(listener: (connected: boolean) => void): () => void;
  getState(): RobotState | null;
  isConnected(): boolean;
}

interface WaitDeadline {
  milliseconds: number;
  error: () => Error;
}

function asError(error: unknown): Error {
  return error instanceof Error ? error : new Error(String(error));
}

/** Generate a UUID v4 even on LAN pages without a secure context. */
export function newOperationId(): string {
  const randomBytes = crypto.getRandomValues(new Uint8Array(16));
  randomBytes[6] = ((randomBytes[6] ?? 0) & 0x0f) | 0x40;
  randomBytes[8] = ((randomBytes[8] ?? 0) & 0x3f) | 0x80;
  const hexadecimal = Array.from(randomBytes, (byte) =>
    byte.toString(16).padStart(2, "0"),
  ).join("");
  return `${hexadecimal.slice(0, 8)}-${hexadecimal.slice(8, 12)}-${hexadecimal.slice(12, 16)}-${hexadecimal.slice(16, 20)}-${hexadecimal.slice(20)}`;
}

export function createRuaClient(
  serverUrl: string | (() => string),
  options: RuaClientOptions = {},
): RuaClient {
  const stateListeners = new Set<(state: RobotState) => void>();
  const runListeners = new Set<(run: LiveRun) => void>();
  const runRecordListeners = new Set<(record: RunRecord) => void>();
  const jobRunListeners = new Set<(job: JobRun | null) => void>();
  let latestJobRun: JobRun | null | undefined;
  const serverAddress = typeof serverUrl === "string" ? serverUrl : serverUrl();
  const connectionListeners = new Set<(connected: boolean) => void>();
  const changeListeners = new Set<() => void>();
  const api = createServerEffectApi(serverAddress);
  const { provide: provideServerHttpClient, run: runServerEffect } =
    createServerTransport(serverAddress, options.bearerToken);
  let operationLifetime = new AbortController();
  let runAfter = options.runAfter;
  let runInstance: string | undefined;
  let eventReader: Scope.Closeable | undefined;
  let eventCursor: string | null = null;
  let lifecycle = initialServerLifecycle;
  const isClosed = () => lifecycle.connection.kind === "closed";
  const isConnected = () => lifecycle.connection.kind === "streaming";
  let latestState: RobotState | null = null;
  let stateFrameCount = 0;
  const telemetry = Semaphore.makeUnsafe(1);

  function startBackground<Value>(
    operation: Effect.Effect<Value, unknown>,
    message: string,
    signal?: AbortSignal,
  ) {
    const fiber = Effect.runFork(operation, { signal });
    fiber.addObserver((exit) => {
      if (Exit.isFailure(exit) && !Cause.hasInterruptsOnly(exit.cause))
        console.warn(message, Cause.squash(exit.cause));
    });
    return fiber;
  }

  function reportTelemetry(
    send: Effect.Effect<void, unknown, HttpClient.HttpClient>,
  ): void {
    if (isClosed()) return;
    startBackground(
      telemetry.withPermit(send).pipe(provideServerHttpClient),
      "Run telemetry unavailable",
      operationLifetime.signal,
    );
  }

  function requestSignal(signal?: AbortSignal): AbortSignal {
    return signal
      ? AbortSignal.any([signal, operationLifetime.signal])
      : operationLifetime.signal;
  }

  function notify(): void {
    for (const listener of [...changeListeners]) listener();
  }

  function stopScope(scope: Scope.Closeable, message: string): void {
    startBackground(Scope.close(scope, Exit.void), message);
  }

  function startScoped<Value>(
    scope: Scope.Closeable,
    operation: Effect.Effect<Value, unknown>,
    message: string,
  ) {
    return startBackground(
      Effect.forkIn(operation, scope).pipe(Effect.flatMap(Fiber.join)),
      message,
    );
  }

  function dispatch(event: ServerLifecycleEvent): boolean {
    const previous = lifecycle;
    const next = transitionServerLifecycle(previous, event);
    if (previous === next) return false;
    lifecycle = next;

    if (
      event.kind === "close" ||
      event.kind === "stream_disconnected" ||
      event.kind === "reader_stopped"
    )
      latestState = null;

    if (event.kind === "close") {
      const reader = eventReader;
      eventReader = undefined;
      operationLifetime.abort(
        new RuaConnectionError("The server connection is closed"),
      );
      if (reader) stopScope(reader, "Could not stop the event reader");
    }
    // WHY: A listener can close or reopen the connection while notifications are in flight.
    if (
      lifecycle.connection === next.connection &&
      previous.connection !== next.connection
    ) {
      if (event.kind !== "start") {
        const connected = isConnected();
        for (const listener of connectionListeners) {
          if (lifecycle.connection !== next.connection) break;
          listener(connected);
        }
      }
      notify();
    }
    return true;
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

  function deliverRunRecord(record: Extract<RunRecord, { seq: number }>): void {
    if (runAfter !== undefined && record.seq <= runAfter) return;
    runAfter = record.seq;
    for (const listener of runRecordListeners) listener(record);
  }

  function receive(incoming: IncomingServerMessage): void {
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
      .with({ kind: P.union("run_event", "run_span") }, deliverRunRecord)
      .with({ kind: "run_resync" }, (message) => {
        runAfter = message.newest;
        for (const listener of runRecordListeners) listener(message);
      })
      .with({ kind: "job_run_state" }, ({ job_run: jobRun }) => {
        latestJobRun = jobRun ?? null;
        for (const listener of jobRunListeners) listener(latestJobRun);
        notify();
      })
      .with(
        {
          kind: P.union(
            "job_accepted",
            "hello",
            "frame",
            "command_answer",
            "preview_answer",
            "refused",
          ),
        },
        () => undefined,
      )
      .exhaustive();
  }

  function applyServerEvent(
    event: ServerEvent,
    runStreamInstance: string | null,
    reader: Scope.Closeable,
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
          if (eventReader !== reader) return;
          receive(incoming);
          if (eventReader !== reader) return;
          runInstance = runStreamInstance ?? runInstance;
        });
        return;
      }
      const previousStateFrameCount = stateFrameCount;
      yield* attempt(() => {
        if (eventReader !== reader) return;
        if (incoming.kind === "snapshot") {
          latestState = null;
          runAfter ??= incoming.runSequence;
          runInstance ??= incoming.serverInstanceId;
          for (const message of incoming.messages) {
            if (eventReader !== reader) return;
            receive(message);
          }
        } else {
          receive(incoming);
        }
        if (eventReader !== reader) return;
        eventCursor = event.id || eventCursor;
        if (!isConnected()) dispatch({ kind: "stream_ready" });
        else if (stateFrameCount !== previousStateFrameCount) notify();
      });
    });
  }

  function consumeEventStream(
    url: URL,
    reader: Scope.Closeable,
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
                return applyServerEvent(
                  event,
                  response.headers["x-rua-run-cursor"] ?? null,
                  reader,
                );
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
    if (lifecycle.connection.kind !== "idle" && !isClosed()) return;
    const url = serverRouteUrl(baseUrl(), "/events");
    if (isClosed()) operationLifetime = new AbortController();
    const reader = Scope.makeUnsafe();
    let reportedOutage = false;
    eventReader = reader;
    dispatch({ kind: "start" });
    // WHY: Ending a healthy session starts a fresh retry budget. Opening HTTP
    // successfully is insufficient until we have applied a server event.
    const fiber = startScoped(
      reader,
      consumeEventStream(url, reader).pipe(
        Effect.catch((error) =>
          Effect.suspend(() => {
            if (eventReader !== reader) return Effect.interrupt;
            const wasConnected = isConnected();
            if (wasConnected || !reportedOutage) {
              console.warn(
                wasConnected
                  ? "Server event stream disconnected. Reconnecting."
                  : "Server event stream could not connect. Retrying.",
                {
                  reason: networkFailureReason(error),
                },
              );
              reportedOutage = true;
            }
            dispatch({
              kind: "stream_disconnected",
              refusal: "The server refused the connection",
            });
            if (eventReader !== reader) return Effect.interrupt;
            const phase = lifecycle.connection;
            return phase.kind === "disconnected" && phase.refusal !== null
              ? Effect.fail(
                  new RuaConnectionError(phase.refusal, { cause: error }),
                )
              : Effect.void;
          }),
        ),
        Effect.retry(
          Schedule.exponential(RECONNECT_FIRST_BACKOFF_MILLISECONDS).pipe(
            Schedule.jittered,
            Schedule.modifyDelay(({ duration }) =>
              Effect.succeed(
                Math.max(
                  RECONNECT_FIRST_BACKOFF_MILLISECONDS,
                  Math.min(
                    Duration.toMillis(duration),
                    RECONNECT_CAP_MILLISECONDS,
                  ),
                ),
              ),
            ),
          ),
        ),
        Effect.forever,
      ),
      "Server event reconnect stopped",
    );
    fiber.addObserver(() => {
      if (eventReader !== reader) return;
      eventReader = undefined;
      stopScope(reader, "Could not stop the event reader");
      dispatch({ kind: "reader_stopped" });
    });
  }

  function ensureConnecting(): void {
    if (isClosed())
      throw new RuaConnectionError("The server connection is closed");
    connect();
  }

  function noConnection(): RuaConnectionError {
    return new RuaConnectionError(`No connection to ${baseUrl()}`);
  }

  const connected = Effect.gen(function* () {
    yield* attempt(ensureConnecting);
    yield* waitForEffect(
      () => {
        const phase = lifecycle.connection;
        if (phase.kind === "streaming") return true;
        if (phase.kind === "disconnected" && phase.refusal !== null)
          throw new RuaConnectionError(phase.refusal);
        return undefined;
      },
      { milliseconds: CONNECT_TIMEOUT_MILLISECONDS, error: noConnection },
    );
  });

  function sendCommand(
    arm: string,
    command: ControlCommand,
    expectedRevision?: number,
    traceContext?: TraceContext,
    signal?: AbortSignal,
    awaitCompletion = false,
    operationId?: string,
  ): Promise<CommandAnswer> {
    return runCommandSubmission(
      (identity) =>
        api.submitCommandHttp(
          commandSubmissionRequestSchema.parse({
            ...identity,
            arm,
            command,
            ...(expectedRevision === undefined
              ? {}
              : { expected_revision: expectedRevision }),
            ...(traceContext ? { trace_context: traceContext } : {}),
          }),
        ),
      signal,
      awaitCompletion,
      operationId,
    );
  }

  function runCommandSubmission(
    submit: (identity: {
      operation_id: string;
      server_instance_id: string;
    }) => Effect.Effect<unknown, unknown, HttpClient.HttpClient>,
    signal?: AbortSignal,
    awaitCompletion = false,
    operationId?: string,
  ): Promise<CommandAnswer> {
    const lifetime = requestSignal(signal);
    return runServerEffect(
      Effect.gen(function* () {
        const { id: server_instance_id } = yield* api.getServerInstance();
        const operation_id = operationId ?? newOperationId();
        const request = yield* attempt(() =>
          submit({ operation_id, server_instance_id }),
        );
        return yield* submitHttpCommand(
          request,
          { operation_id, server_instance_id },
          awaitCompletion,
        );
      }),
      lifetime,
    );
  }

  function parseCommandAnswer(
    operationId: string,
    answer: unknown,
  ): CommandAnswer {
    const message = serverMessageSchema.parse({
      kind: "command_answer",
      request_id: operationId,
      answer,
    });
    if (message.kind !== "command_answer")
      throw new RuaConnectionError("Unexpected command response");
    return message.answer;
  }

  function retryOperationEffect<Result, Requirements>(
    request: Effect.Effect<Result, unknown, Requirements>,
  ): Effect.Effect<Result, unknown, Requirements> {
    return request.pipe(
      Effect.retry({
        schedule: Schedule.spaced(100),
        while: (error) => error instanceof TypeError,
      }),
      Effect.timeoutOrElse({
        duration: REPLY_TIMEOUT_MILLISECONDS,
        orElse: () =>
          Effect.fail(new RuaTimeoutError("Server request timed out")),
      }),
    );
  }

  function submitHttpCommand(
    request: Effect.Effect<unknown, unknown, HttpClient.HttpClient>,
    identity: {
      operation_id: string;
      server_instance_id: string;
    },
    awaitCompletion: boolean,
  ) {
    const { operation_id, server_instance_id } = identity;
    const completion = waitForCompletion(
      api.waitOperationHttp(operation_id, { id: server_instance_id }),
    );

    return Effect.gen(function* () {
      const answer = yield* retryOperationEffect(request).pipe(
        Effect.flatMap((response) =>
          attempt(() => parseCommandAnswer(operation_id, response)),
        ),
      );
      if (answer.status === "refused") return answer;
      if (!awaitCompletion) return answer;
      const result = yield* completion;
      if (isConnected()) {
        const prefix = `${server_instance_id}:`;
        const requiredSequence = BigInt(result.state_sequence);
        yield* waitForEffect(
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
      return yield* attempt(() =>
        parseCommandAnswer(operation_id, {
          status: "accepted",
          records: result.records,
        }),
      );
    });
  }

  function waitForCompletion<Value, Requirements>(
    request: Effect.Effect<Value | null, unknown, Requirements>,
  ) {
    const poll = retryOperationEffect(request);
    return Effect.gen(function* () {
      while (true) {
        const result = yield* poll;
        if (result !== null) return result;
      }
    });
  }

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

  function baseUrl(): string {
    return serverAddress;
  }

  function sendAs(
    arm: string,
    options: ArmCommandOptions,
  ): (
    command: ControlCommand,
    expectedRevision?: number,
  ) => Promise<CommandAnswer> {
    return (command, expectedRevision) =>
      runCommand(
        arm,
        command,
        expectedRevision,
        options.signal,
        options.traceContext,
        options.waitForOutcome,
        options.operationId,
      );
  }

  function runCommand(
    arm: string,
    command: ControlCommand,
    expectedRevision?: number,
    signal?: AbortSignal,
    traceContext?: TraceContext,
    waitForOutcome = true,
    operationId?: string,
  ): Promise<CommandAnswer> {
    return sendCommand(
      arm,
      command,
      expectedRevision,
      traceContext,
      signal,
      waitForOutcome,
      operationId,
    );
  }

  function submitJob(
    request: Omit<
      z.input<typeof submitJobRunRequestSchema>,
      "request_id" | "server_instance_id"
    >,
    operationId?: string,
    onSubmission?: (cancel: () => Promise<void>) => void,
  ) {
    return Effect.gen(function* () {
      const payload = structuredClone(request);
      const request_id = operationId ?? newOperationId();
      const cancel = () =>
        runServerEffect(api.cancelJobRunHttp(request_id), requestSignal());
      onSubmission?.(cancel);
      const { id: server_instance_id } = yield* api.getServerInstance();
      const submission = yield* attempt(() =>
        api.submitJobRunHttp(
          submitJobRunRequestSchema.parse({
            ...payload,
            request_id,
            server_instance_id,
          }),
        ),
      );
      const executionId = yield* retryOperationEffect(submission);
      return {
        id: executionId,
        status: () =>
          runServerEffect(api.inspectRun(executionId), requestSignal()),
        wait: (options?: Parameters<JobRunHandle["wait"]>[0]) =>
          waitForJobRun(
            executionId,
            api.waitJobRunCompletion(executionId),
            options,
          ),
        cancel: () =>
          runServerEffect(api.cancelJobRunHttp(executionId), requestSignal()),
      } satisfies JobRunHandle;
    });
  }

  async function waitForJobRun(
    jobRunId: string,
    request: ReturnType<typeof api.waitJobRunCompletion>,
    options: Parameters<JobRunHandle["wait"]>[0] = {},
  ) {
    const { signal, timeoutMilliseconds } = options;
    if (
      timeoutMilliseconds !== undefined &&
      (!Number.isFinite(timeoutMilliseconds) ||
        timeoutMilliseconds > 4_294_967_295)
    )
      throw new RangeError("Invalid job timeout");
    const completion = waitForCompletion(request);
    const wait =
      timeoutMilliseconds === undefined
        ? completion
        : completion.pipe(
            Effect.timeoutOrElse({
              duration: Math.max(0, Math.trunc(timeoutMilliseconds)),
              orElse: () =>
                Effect.fail(
                  new RuaTimeoutError(`Timed out waiting for job ${jobRunId}`),
                ),
            }),
          );
    return runServerEffect(wait, requestSignal(signal));
  }

  function startJob(
    job: Job,
    purpose: string,
    captureCameras?: readonly string[],
    options?: Parameters<JobRequests["startJobExecution"]>[3],
  ) {
    return submitJob(
      {
        program: { kind: "source", job },
        expected_revisions: options?.expectedRevisions,
        demonstration_label: options?.demonstrationLabel,
        operator: options?.operator,
        required_cameras: options?.requiredCameras
          ? [...options.requiredCameras]
          : undefined,
        purpose,
        trace_context: jobTraceContext(options?.traceContext),
        ...(captureCameras?.length
          ? { capture_cameras: [...captureCameras] }
          : {}),
      },
      options?.operationId,
      options?.onSubmission,
    );
  }

  const jobRequests: JobRequests = {
    async startCompiledJobExecution(
      compilationId,
      purpose,
      expectedRevisions = {},
      priorJobRunId,
      traceContext,
      requiredCameras,
      operationId,
    ) {
      const prior = priorJobRunId
        ? await runServerEffect(api.inspectRun(priorJobRunId), requestSignal())
        : undefined;
      const attemptedSteps =
        prior?.phase.state === "stopped" &&
        prior.phase.failure.stage === "admission_unknown"
          ? Math.max(prior.steps.length, prior.phase.failure.step + 1)
          : (prior?.steps.length ?? 0);
      return runServerEffect(
        submitJob(
          {
            program: {
              kind: "compiled",
              compilation_id: compilationId,
              continuation: priorJobRunId
                ? {
                    prior_job_run_id: priorJobRunId,
                    parent_attempted_steps: attemptedSteps,
                  }
                : null,
            },
            required_cameras: requiredCameras
              ? [...requiredCameras]
              : undefined,
            trace_context: jobTraceContext(traceContext),
            purpose,
            expected_revisions: expectedRevisions,
          },
          operationId,
        ),
        requestSignal(),
      );
    },
    startJobExecution(job, purpose, captureCameras, options) {
      return runServerEffect(
        startJob(job, purpose, captureCameras, options),
        requestSignal(options?.signal),
      );
    },
    continueJobExecution(priorJobRunId, remaining, purpose, options) {
      return runServerEffect(
        submitJob(
          {
            program: {
              kind: "continue",
              prior_job_run_id: priorJobRunId,
              remaining,
            },
            expected_revisions: options?.expectedRevisions,
            required_cameras: options?.requiredCameras
              ? [...options.requiredCameras]
              : undefined,
            trace_context: jobTraceContext(options?.traceContext),
            purpose,
            capture_cameras: options?.captureCameras
              ? [...options.captureCameras]
              : undefined,
          },
          options?.operationId,
        ),
        requestSignal(),
      );
    },
  };

  const previewPoses = (body: Parameters<RuaClient["previewPoses"]>[0]) =>
    attempt(() => posePreviewBatchRequestSchema.parse(body)).pipe(
      Effect.flatMap(api.previewPoses),
    );

  const connection: RuaClient = {
    ...jobRequests,
    baseUrl,
    start: connect,
    close: () => {
      dispatch({ kind: "close" });
    },
    waitUntilConnected: () => runSdkEffect(connected, requestSignal()),
    arm: (arm, options = {}) => armPowerCommands(sendAs(arm, options)),
    captureObservation: (selection, signal) =>
      runServerEffect(
        api.captureObservationHttp(selection),
        requestSignal(signal),
      ),
    getOperation: (operationId) =>
      runServerEffect(api.getOperation(operationId), requestSignal()),
    inspectRun: (id) => runServerEffect(api.inspectRun(id), requestSignal()),
    getJobCameraHistory: (id, signal) =>
      runServerEffect(api.getJobCameraHistory(id), requestSignal(signal)),
    waitForJobRun: (jobRunId, options) =>
      waitForJobRun(jobRunId, api.waitJobRunCompletion(jobRunId), options),
    cancelJobRun: (id) =>
      runServerEffect(api.cancelJobRunHttp(id), requestSignal()),
    onJobRun(listener) {
      jobRunListeners.add(listener);
      if (latestJobRun !== undefined) listener(latestJobRun);
      return () => {
        jobRunListeners.delete(listener);
      };
    },
    preview: (arm, pose) =>
      runServerEffect(
        Effect.gen(function* () {
          const response = yield* previewPoses({
            arm,
            poses: [
              {
                id: newOperationId(),
                pose: { ...pose, orientation: pose.orientation ?? null },
                label: null,
              },
            ],
          });
          const result = response.results[0];
          if (!result)
            return yield* Effect.fail(
              new RuaConnectionError("Preview result is missing"),
            );
          const message = yield* attempt(() =>
            serverMessageSchema.parse({
              kind: "preview_answer",
              request_id: null,
              answer: result.answer,
            }),
          );
          if (message.kind !== "preview_answer")
            return yield* Effect.fail(
              new RuaConnectionError("Unexpected preview result"),
            );
          return message.answer;
        }),
        requestSignal(),
      ),
    compileJob: (source) =>
      runServerEffect(
        attempt(() => jobSchema.parse(source)).pipe(
          Effect.flatMap(api.compileJob),
        ),
        requestSignal(),
      ),
    importCompiledJob: (artifact) =>
      runServerEffect(
        attempt(() => compiledJobSchema.parse(artifact)).pipe(
          Effect.flatMap(api.importCompiledJob),
        ),
        requestSignal(),
      ),
    inspectCompiledJob: (id) =>
      runServerEffect(api.inspectCompiledJob(id), requestSignal()),
    describeRobot: () => runServerEffect(api.describeRobot(), requestSignal()),
    listArms: () => runServerEffect(api.listArms(), requestSignal()),
    listControllers: () =>
      runServerEffect(api.listControllers(), requestSignal()),
    getArmState: (armId) =>
      runServerEffect(api.getArmState(armId), requestSignal()),
    inspectExecutionTrace: (runId) =>
      runServerEffect(api.inspectExecutionTrace(runId), requestSignal()),
    previewPoses: (body, signal) =>
      runServerEffect(previewPoses(body), requestSignal(signal)),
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
    recordRunEvent(event) {
      reportTelemetry(api.recordRunEventHttp(event));
    },
    recordAgentHistoryEvent: (event) =>
      runServerEffect(
        retryOperationEffect(
          api.recordAgentHistoryEventHttp(structuredClone(event)),
        ),
        requestSignal(),
      ),
    readTaskHistoryEvents: (taskId, after = "0") =>
      runServerEffect(
        api.readTaskHistoryEvents(taskId, after),
        requestSignal(),
      ),
    searchHistory: (query) =>
      runServerEffect(
        api.searchHistory(historyQuerySchema.parse(query)),
        requestSignal(),
      ),
    recordRunSpans(spans) {
      reportTelemetry(
        attempt(() => runSpansRequestSchema.parse({ spans })).pipe(
          Effect.flatMap(api.recordRunSpansHttp),
        ),
      );
    },
    flushRunTelemetry() {
      return Effect.runPromise(
        telemetry
          .withPermit(Effect.void)
          .pipe(
            Effect.timeoutOption(TELEMETRY_FLUSH_TIMEOUT_MILLISECONDS),
            Effect.asVoid,
          ),
      );
    },
    onConnectionChange(listener) {
      connectionListeners.add(listener);
      return () => {
        connectionListeners.delete(listener);
      };
    },
  };
  return connection;
}

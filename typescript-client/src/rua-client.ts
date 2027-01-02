import { context, isSpanContextValid, trace } from "@opentelemetry/api";
import { Effect, Semaphore } from "effect";
import type { HttpClient } from "effect/http";
import type { z } from "zod";
import {
  type AgentHistoryEventSchemaType,
  type AgentHistoryPageSchemaType,
  type CompilationOutcomeSchemaType,
  type CompiledJobSchemaType,
  type ControlGroupStateSchemaType,
  commandSubmissionRequestSchema,
  compiledJobSchema,
  type ExecutionTraceSchemaType,
  type HistoryMatchesSchemaType,
  historyQuerySchema,
  type JobCameraHistorySchemaType,
  type JobOperatorSchemaType,
  type JobTraceContextSchemaType,
  jobInputSchema,
  jobSchema,
  type ObservationAnswerSchemaType,
  type ObservationRequestSchemaType,
  type OperationStatusSchemaType,
  type PosePreviewBatchResponseSchemaType,
  posePreviewBatchRequestSchema,
  type RecordingStatusSchemaType,
  type RobotDescriptionSchemaType,
  runSpansRequestSchema,
  type ServerCapabilitiesSchemaType,
  submitJobRunRequestSchema,
} from "./generated/api-schemas.js";
import { controlGroupPowerCommands } from "./generated/control-group-commands.js";
import { createServerEffectApi } from "./generated/http-routes.js";
import {
  createInteractiveJob,
  type InteractiveJob,
  type InteractiveJobOptions,
  type InteractiveRequest,
} from "./interactive-job.js";
import {
  createRobotConnection,
  type RobotConnection,
} from "./robot-session.js";
import { attempt, startBackground } from "./sdk-effect.js";
import { RuaTimeoutError } from "./server-errors.js";
import {
  createServerLifecycle,
  type LiveServer,
  reconnectSchedule,
} from "./server-lifecycle.js";
import { type BearerToken, createServerTransport } from "./server-request.js";
import type {
  CommandAnswer,
  ControlCommand,
  Job,
  JobRun,
  TraceContext,
  TraceSpan,
} from "./server-types.js";
import {
  type SourceFrameReadings,
  sharedFrameReadings,
  sourceFrameReadings,
} from "./source-frame.js";
import { tracingEnabled } from "./telemetry.js";

export type JobTraceContext = JobTraceContextSchemaType;

function jobTraceContext(
  enabled: boolean,
  explicit?: JobTraceContext,
): JobTraceContext | undefined {
  if (!enabled || explicit?.trace != null) return explicit;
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

const TELEMETRY_FLUSH_TIMEOUT_MILLISECONDS = 5_000;
/** How long a request, or an awaited state, waits before it is given up on. */
const REPLY_TIMEOUT_MILLISECONDS = 30_000;
/** Allow time for groups that return home before disabling. */
const RETURN_HOME_TIMEOUT_MILLISECONDS = 5 * 60_000;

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
  readonly telemetry?: boolean;
}

/** How a command is sent and what is waited for. */
export interface ControlGroupCommandOptions {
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

export interface RuaClient extends JobRequests, LiveServer, RobotConnection {
  /** The server HTTP base URL captured when the connection was created. */
  baseUrl?(): string;
  startInteractiveJob(
    options: InteractiveJobOptions,
  ): InteractiveJob & Omit<JobRunHandle, "id">;
  dispatchInteractive(request: InteractiveRequest): Promise<string>;
  getServerCapabilities(): Promise<ServerCapabilitiesSchemaType>;
  recordingEnabled(): Promise<boolean>;
  recordingStatus(): Promise<RecordingStatusSchemaType>;
  /**
   * Immediate controls for one control group, including `enable`, `disable`,
   * `clear_fault`, `approve_recovery` and `stop`. They run to their outcome
   * unless `waitForOutcome` is false.
   */
  controlGroup(
    controlGroup: string,
    options?: ControlGroupCommandOptions,
  ): ReturnType<typeof controlGroupPowerCommands<Promise<CommandAnswer>>>;
  captureObservation(
    selection: ObservationRequestSchemaType,
    signal?: AbortSignal,
  ): Promise<ObservationAnswerSchemaType>;
  /**
   * Wait for readings from one shared source frame across control groups, in argument
   * order. Pass the previous frame ID to wait for the next scene. Rejects with
   * `RuaTimeoutError` when no shared frame arrives in time.
   */
  waitForSourceFrame(
    controlGroups: readonly string[],
    previous?: string | null,
    options?: { signal?: AbortSignal; timeoutMilliseconds?: number },
  ): Promise<ControlGroupStateSchemaType[]>;
  getOperation(operationId: string): Promise<OperationStatusSchemaType>;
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
  /** Report a model-loop event to the viewer's live run. */
  recordRunEvent(event: unknown): void;
  /** Save a harness event under its task and the active session. */
  recordAgentHistoryEvent(event: AgentHistoryEventSchemaType): Promise<void>;
  readTaskHistoryEvents(
    taskId: string,
    after?: string,
  ): Promise<AgentHistoryPageSchemaType>;
  searchHistory(
    query: z.input<typeof historyQuerySchema>,
  ): Promise<HistoryMatchesSchemaType>;
  /** Report trace spans: running ones as they start, then finished. */
  recordRunSpans(spans: TraceSpan[]): void;
  /** Wait up to five seconds for queued run telemetry to be sent. */
  flushRunTelemetry(): Promise<void>;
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

/**
 * A client for one robot, at its robot URL (`{api}/v1/robots/{robot_id}`).
 * Use `connectRobot` or `createRuaApi(...).openRobot` to address a robot by API URL.
 */
export function createRuaClient(
  serverUrl: string | (() => string),
  options: RuaClientOptions = {},
): RuaClient {
  const serverAddress = typeof serverUrl === "string" ? serverUrl : serverUrl();
  const api = createServerEffectApi(serverAddress);
  const transport = createServerTransport(
    serverAddress,
    options.bearerToken,
    options.telemetry,
    () => connectionId(),
  );
  const { provide: provideServerHttpClient, run: runServerEffect } = transport;
  const { live, requestSignal, waitForStateEvent, connectedInstance } =
    createServerLifecycle(
      serverAddress,
      provideServerHttpClient,
      options.runAfter,
    );
  const { connectionId, ...robotConnection } = createRobotConnection(
    serverAddress,
    api,
    transport,
    requestSignal,
  );
  const automaticTracing = tracingEnabled(options.telemetry);
  const telemetry = Semaphore.makeUnsafe(1);

  function reportTelemetry(
    send: Effect.Effect<void, unknown, HttpClient.HttpClient>,
  ): void {
    if (requestSignal().aborted) return;
    startBackground(
      telemetry.withPermit(send).pipe(provideServerHttpClient),
      "Run telemetry unavailable",
      requestSignal(),
    );
  }

  function sendCommand(
    controlGroup: string,
    command: ControlCommand,
    expectedRevision?: number,
    traceContext?: TraceContext,
    signal?: AbortSignal,
    awaitCompletion = false,
    operationId?: string,
  ): Promise<CommandAnswer> {
    return runServerEffect(
      Effect.gen(function* () {
        const server_instance_id =
          connectedInstance() ?? (yield* api.getServerInstance()).id;
        const operation_id = operationId ?? newOperationId();
        const submission = yield* attempt(() =>
          commandSubmissionRequestSchema.parse({
            operation_id,
            server_instance_id,
            control_group: controlGroup,
            command,
            expected_revision: expectedRevision,
            trace_context: traceContext,
          }),
        );
        const answer = yield* retryOperationEffect(
          api.submitCommandHttp(submission),
          command.kind === "disable" && !command.immediately
            ? RETURN_HOME_TIMEOUT_MILLISECONDS
            : REPLY_TIMEOUT_MILLISECONDS,
        );
        if (answer.status === "refused" || !awaitCompletion) return answer;
        const result = yield* waitForCompletion(
          api.waitOperationHttp(operation_id, { id: server_instance_id }),
        );
        yield* waitForStateEvent(server_instance_id, result.state_sequence);
        return { status: "accepted" as const, records: result.records };
      }),
      requestSignal(signal),
    );
  }

  /**
   * Repeat a request until it is answered. Each attempt names the same operation,
   * so a later attempt follows the work that an earlier one started.
   */
  function retryOperationEffect<Result, Requirements>(
    request: Effect.Effect<Result, unknown, Requirements>,
    timeLimitMilliseconds = REPLY_TIMEOUT_MILLISECONDS,
  ): Effect.Effect<Result, unknown, Requirements> {
    return request.pipe(
      Effect.retry({
        schedule: reconnectSchedule,
        while: (error) =>
          error instanceof TypeError || error instanceof RuaTimeoutError,
      }),
      Effect.timeoutOrElse({
        duration: timeLimitMilliseconds,
        orElse: () =>
          Effect.fail(new RuaTimeoutError("Server request timed out")),
      }),
    );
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

  function baseUrl(): string {
    return serverAddress;
  }

  function sendAs(
    controlGroup: string,
    options: ControlGroupCommandOptions,
  ): (
    command: ControlCommand,
    expectedRevision?: number,
  ) => Promise<CommandAnswer> {
    return (command, expectedRevision) =>
      runCommand(
        controlGroup,
        command,
        expectedRevision,
        options.signal,
        options.traceContext,
        options.waitForOutcome,
        options.operationId,
      );
  }

  function runCommand(
    controlGroup: string,
    command: ControlCommand,
    expectedRevision?: number,
    signal?: AbortSignal,
    traceContext?: TraceContext,
    waitForOutcome = true,
    operationId?: string,
  ): Promise<CommandAnswer> {
    return sendCommand(
      controlGroup,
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
      const server_instance_id =
        connectedInstance() ?? (yield* api.getServerInstance()).id;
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
        trace_context: jobTraceContext(automaticTracing, options?.traceContext),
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
            trace_context: jobTraceContext(automaticTracing, traceContext),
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
            trace_context: jobTraceContext(
              automaticTracing,
              options?.traceContext,
            ),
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

  async function dispatchInteractive(
    request: InteractiveRequest,
  ): Promise<string> {
    if (request.kind === "start") {
      const run = await runServerEffect(
        submitJob({
          program: {
            kind: "interactive",
            control_group: request.control_group,
            max_joint_speed: request.max_joint_speed,
          },
          expected_revisions: {
            [request.control_group]: request.expected_revision,
          },
          purpose: "Interactive control",
        }),
        requestSignal(),
      );
      return run.id;
    }
    const { id, input } = request;
    await runServerEffect(
      api.sendJobInputHttp(id, jobInputSchema.parse(input)),
      requestSignal(),
    );
    if (input.kind === "finish") {
      const result = await waitForJobRun(id, api.waitJobRunCompletion(id));
      if (result.phase.state !== "completed")
        throw new Error(`Interactive job ended: ${result.phase.state}`);
    }
    return id;
  }

  async function waitForSourceFrame(
    controlGroups: readonly string[],
    previous?: string | null,
    options: { signal?: AbortSignal; timeoutMilliseconds?: number } = {},
  ): Promise<ControlGroupStateSchemaType[]> {
    const requested = new Set(controlGroups);
    if (
      requested.size === 0 ||
      requested.size !== controlGroups.length ||
      requested.has("")
    )
      throw new RangeError("Pass one or more distinct control group names");
    let prior: SourceFrameReadings = new Map();
    let matched: ControlGroupStateSchemaType[] | null = null;
    await live.waitForState(
      (state) => {
        const current = sourceFrameReadings(state, controlGroups);
        const shared = sharedFrameReadings(
          prior,
          current,
          controlGroups,
          previous,
        );
        prior = current;
        matched = shared;
        return shared !== null;
      },
      {
        signal: options.signal,
        timeoutMilliseconds: options.timeoutMilliseconds,
      },
    );
    if (matched === null)
      throw new Error(
        "No shared source frame arrived for the requested groups",
      );
    return matched;
  }

  const connection: RuaClient = {
    waitForSourceFrame,
    dispatchInteractive,
    startInteractiveJob(options) {
      const job = createInteractiveJob(dispatchInteractive, options);
      return {
        ...job,
        status: async () => connection.inspectRun(await job.id),
        wait: async (options) =>
          connection.waitForJobRun(await job.id, options),
        cancel: async () => connection.cancelJobRun(await job.id),
      };
    },
    ...jobRequests,
    baseUrl,
    ...live,
    ...robotConnection,
    getServerCapabilities: () =>
      runServerEffect(api.getServerCapabilities(), requestSignal()),
    recordingEnabled: () =>
      runServerEffect(api.getRecordingEnabled(), requestSignal()),
    recordingStatus: () =>
      runServerEffect(api.recordingStatus(), requestSignal()),
    controlGroup: (controlGroup, options = {}) =>
      controlGroupPowerCommands(sendAs(controlGroup, options)),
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
    inspectExecutionTrace: (runId) =>
      runServerEffect(api.inspectExecutionTrace(runId), requestSignal()),
    previewPoses: (body, signal) =>
      runServerEffect(previewPoses(body), requestSignal(signal)),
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
  };
  return connection;
}

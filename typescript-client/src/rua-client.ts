import { context, isSpanContextValid, trace } from "@opentelemetry/api";
import { Effect, Schedule, Semaphore } from "effect";
import type { HttpClient } from "effect/http";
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
  type RecordingStatusSchemaType,
  type RobotDescriptionSchemaType,
  runSpansRequestSchema,
  serverMessageSchema,
  submitJobRunRequestSchema,
} from "./generated/api-schemas.js";
import { armPowerCommands } from "./generated/arm-commands.js";
import { createServerEffectApi } from "./generated/http-routes.js";
import { attempt, startBackground } from "./sdk-effect.js";
import { RuaConnectionError, RuaTimeoutError } from "./server-errors.js";
import { createServerLifecycle, type LiveServer } from "./server-lifecycle.js";
import { type BearerToken, createServerTransport } from "./server-request.js";
import type {
  ClientMessage,
  CommandAnswer,
  ControlCommand,
  Job,
  JobRun,
  PreviewAnswer,
  PreviewPose,
  TraceContext,
} from "./server-types.js";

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

const TELEMETRY_FLUSH_TIMEOUT_MILLISECONDS = 5_000;
/** How long a request, or an awaited state, waits before it is given up on. */
const REPLY_TIMEOUT_MILLISECONDS = 30_000;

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

export interface RuaClient extends JobRequests, LiveServer {
  /** The server HTTP base URL captured when the connection was created. */
  baseUrl?(): string;
  recordingEnabled(): Promise<boolean>;
  startRecording(): Promise<string>;
  ensureRecording(): Promise<string>;
  recordingStatus(): Promise<RecordingStatusSchemaType>;
  stopRecording(name?: string): Promise<void>;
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
  const serverAddress = typeof serverUrl === "string" ? serverUrl : serverUrl();
  const api = createServerEffectApi(serverAddress);
  const { provide: provideServerHttpClient, run: runServerEffect } =
    createServerTransport(serverAddress, options.bearerToken);
  const { live, requestSignal, waitForStateEvent } = createServerLifecycle(
    serverAddress,
    provideServerHttpClient,
    options.runAfter,
  );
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
      yield* waitForStateEvent(server_instance_id, result.state_sequence);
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
    ...live,
    recordingEnabled: () =>
      runServerEffect(api.getRecordingEnabled(), requestSignal()),
    startRecording: () =>
      runServerEffect(api.startRecording(), requestSignal()),
    ensureRecording: () =>
      runServerEffect(api.ensureRecording(), requestSignal()),
    recordingStatus: () =>
      runServerEffect(api.recordingStatus(), requestSignal()),
    stopRecording: (name) =>
      runServerEffect(api.stopRecording(name), requestSignal()),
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

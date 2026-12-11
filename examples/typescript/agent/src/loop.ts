import type { Span } from "@opentelemetry/api";
import type { BearerToken } from "hebbian-rua";
import {
  type AgentTask,
  ArmRecoveryEndedError,
  createRecordingClient,
  filterJobActions,
  newOperationId,
  type RobotToolsOptions,
  type RuaClient,
  RuaConnectionError,
  RuaHttpError,
  RuaTimeoutError,
  runAgentTask,
} from "hebbian-rua";
import { type RunEnvironment, reportEvent } from "./environment.js";
import {
  createAgentToolResult,
  runToolBatch,
  saveToolResults,
} from "./execution.js";
import {
  observe,
  type RevisedObservation,
  reuseBatchObservation,
} from "./observation.js";
import { isProviderError } from "./providers/errors.js";
import { startConversation } from "./providers/index.js";
import {
  type ConversationSettings,
  DEFAULT_INFERENCE_MODE,
  type InferenceMode,
  type ModelConversation,
  type ModelRefusal,
  type ModelTurn,
  type Observation,
  type Provider,
  type ReasoningEffort,
  type TokenUsage,
} from "./providers/types.js";
import type { FinishInput } from "./tools.js";
import { AGENT_TOOLS, systemPrompt, TaskProgress } from "./tools.js";
import { KIND_ATTRIBUTE, markSpanError, withServerTrace } from "./tracing.js";
import { estimateModelCost, RunUsage, type UsageSnapshot } from "./usage.js";

export interface LoopConfig {
  arm?: string;
  arms?: readonly string[];
  task: string;
  referenceImagesJpeg?: Uint8Array[];

  runId?: string;

  cameras: string[];

  optionalCameras: string[];
  provider: Provider;

  model: string;
  maxModelTurns?: number;
  motionLimits?: RobotToolsOptions["motionLimits"];
  reasoningEffort: ReasoningEffort;
  inferenceMode?: InferenceMode;

  record: boolean;
}

export interface ServerEndpoints {
  bearerToken?: BearerToken;
  connection: RuaClient;
  serverUrl: string;
}

export interface DriveOptions {
  openConversation?: (
    firstObservation: Observation,
    settings: ConversationSettings,
  ) => ModelConversation;

  signal?: AbortSignal;
  apiKey?: string;
  print?: (line: string) => void;
}

export interface DriveResult {
  result: string;

  cancelled: boolean;

  incomplete: boolean;
  taskOutcome: FinishInput["outcome"] | "abandoned";
  usage: UsageSnapshot;
}

type LoopEnding =
  | { incomplete: false; finish: FinishInput }
  | { incomplete: true; result: string };

const incompleteEnding = (result: string): LoopEnding => ({
  result,
  incomplete: true,
});

class RunCancelledError extends Error {
  constructor() {
    super("The run was cancelled");
  }
}

async function awaitModelTurn(
  conversation: ModelConversation,
  signal: AbortSignal | undefined,
): Promise<ModelTurn | ModelRefusal> {
  if (signal === undefined) return conversation.nextTurn();
  if (signal.aborted) throw new RunCancelledError();
  let onAbort: (() => void) | undefined;
  const cancelled = new Promise<never>((_resolve, reject) => {
    onAbort = () => reject(new RunCancelledError());
    signal.addEventListener("abort", onAbort, { once: true });
  });
  try {
    return await Promise.race([conversation.nextTurn(signal), cancelled]);
  } finally {
    if (onAbort !== undefined) signal.removeEventListener("abort", onAbort);
  }
}

const CANCELLED_RESULT = "Run cancelled.";

type ResolvedLoopConfig = LoopConfig & { arm: string; arms: readonly string[] };

export function requirePositiveModelTurnLimit(maxModelTurns: number): number {
  if (!Number.isSafeInteger(maxModelTurns) || maxModelTurns < 1) {
    throw new RangeError("The model turn limit must be a positive integer");
  }
  return maxModelTurns;
}

async function resolveSoleArm(connection: RuaClient): Promise<string> {
  const { arms } = await connection.state();
  const [soleArm, ...otherArms] = arms;
  if (soleArm === undefined) throw new Error("The server reports no arms");
  if (otherArms.length > 0) {
    throw new Error(
      `Select an arm from: ${arms.map(({ arm }) => arm).join(", ")}`,
    );
  }
  return soleArm.arm;
}

export function unsupportedRunMotionLimits({
  arms,
  motionLimits,
}: Pick<LoopConfig, "arms" | "motionLimits">): string | null {
  return (arms?.length ?? 0) > 1 &&
    (motionLimits?.max_joint_acceleration != null ||
      motionLimits?.max_joint_jerk != null)
    ? "Coordinated moves do not support joint acceleration or jerk limits. Select one arm to run with the saved limits."
    : null;
}

export async function drive(
  requested: LoopConfig,
  endpoints: ServerEndpoints,
  options: DriveOptions = {},
): Promise<DriveResult> {
  if (requested.maxModelTurns !== undefined)
    requirePositiveModelTurnLimit(requested.maxModelTurns);
  const motionSettingsProblem = unsupportedRunMotionLimits(requested);
  if (motionSettingsProblem !== null) throw new Error(motionSettingsProblem);
  const print = options.print ?? ((line: string) => console.log(line));
  return runAgentTask(
    endpoints.connection,
    {
      id: requested.runId,
      description: requested.task,
      signal: options.signal,
      reportError: print,
    },
    async (task) => {
      const result = await driveTask(
        requested,
        endpoints,
        options,
        task,
        print,
      );
      return { result, outcome: result.taskOutcome, detail: result.result };
    },
  );
}

async function driveTask(
  requested: LoopConfig,
  endpoints: ServerEndpoints,
  options: DriveOptions,
  task: AgentTask,
  print: (line: string) => void,
): Promise<DriveResult> {
  const { connection } = endpoints;
  const taskId = task.id;
  const arm =
    requested.arm ?? requested.arms?.[0] ?? (await resolveSoleArm(connection));
  const arms = requested.arms ?? [arm];
  if (!arms.includes(arm) || new Set(arms).size !== arms.length)
    throw new Error("Select distinct run arms including the primary arm");
  if (arms.length > 1) {
    const unavailable = unavailableRunArms(await connection.state(), arms);
    if (unavailable.length)
      throw new Error(
        `Enable these arms and wait for them to hold: ${unavailable.join(", ")}`,
      );
  }
  const config: ResolvedLoopConfig = { ...requested, arm, arms };
  const usage = new RunUsage(taskId);
  const robot = task
    .robotTools({
      arm: config.arm,
      ...(config.arms.length > 1
        ? { jobScope: { kind: "named", arms: config.arms } as const }
        : {}),
      cameras: config.cameras,
      optionalCameras: config.optionalCameras,
      ...(config.motionLimits === undefined
        ? {}
        : { motionLimits: config.motionLimits }),
    })
    .mapTools(filterJobActions((action) => action !== "joints"));
  try {
    const { bearerToken, serverUrl } = endpoints;
    const recording = config.record
      ? createRecordingClient(
          serverUrl,
          bearerToken === undefined ? {} : { bearerToken },
        )
      : undefined;
    if (recording) await recording.ensure(taskId);
    let taskEnded = false;
    let cancelled = false;
    let incomplete = false;
    let taskOutcome: DriveResult["taskOutcome"] = "unknown";
    const result = await withServerTrace(
      connection,
      "invoke_agent hebbian",
      {
        [KIND_ATTRIBUTE]: "run",
        "gen_ai.operation.name": "invoke_agent",
        "gen_ai.provider.name": config.provider,
        "gen_ai.request.model": config.model,
        "hebbian.arm": config.arm,
        "hebbian.task": config.task,
      },
      async (runSpan, withSpan, tracerProvider) => {
        const environment: RunEnvironment = {
          task,
          connection,
          robot,
          withSpan,
          tracerProvider,
          progress: new TaskProgress(config.task),
          arm: config.arm,
          cameras: config.cameras,
          print,
        };
        const outcome = await runLoop(config, environment, usage, options).then(
          (ending) => {
            taskEnded = true;
            incomplete = ending.incomplete;
            if (ending.incomplete) return ending.result;
            taskOutcome = ending.finish.outcome;
            return ending.finish.reason;
          },
          async (error: unknown) => {
            if (error instanceof ArmRecoveryEndedError) {
              taskEnded = true;
              incomplete = true;
              return error.message;
            }
            if (error instanceof RunCancelledError) {
              cancelled = true;
              taskOutcome = "abandoned";
              return CANCELLED_RESULT;
            }
            throw error;
          },
        );
        runSpan.setAttribute("hebbian.result", outcome);
        return outcome;
      },
    );
    if (taskEnded && recording) await recording.stop();
    return {
      result,
      cancelled,
      incomplete,
      taskOutcome,
      usage: usage.snapshot(),
    };
  } finally {
    await connection.flushRunTelemetry();
  }
}

function throwIfInterrupted(signal: AbortSignal | undefined): void {
  if (signal?.aborted) throw new RunCancelledError();
}

async function runLoop(
  config: ResolvedLoopConfig,
  environment: RunEnvironment,
  usage: RunUsage,
  options: DriveOptions,
): Promise<LoopEnding> {
  const { connection, robot } = environment;
  reportEvent(connection, {
    type: "run_started",
    task: config.task,
    arm: config.arm,
    ...(config.arms.length > 1 ? { arms: config.arms } : {}),
    provider: config.provider,
    model: config.model,
    cameras: config.cameras.length > 0 ? config.cameras.join(",") : null,
    optional_cameras:
      config.optionalCameras.length > 0
        ? config.optionalCameras.join(",")
        : null,
    speed_limit: null,
  });
  const first = await observe(
    environment,
    `Task: ${config.task}\nThe server's robot profile supplies the default and maximum joint speeds.`,
  );
  const firstObservation: Observation = config.referenceImagesJpeg
    ? { ...first.observation, referenceImagesJpeg: config.referenceImagesJpeg }
    : first.observation;
  const settings: ConversationSettings = {
    tracerProvider: environment.tracerProvider,
    model: config.model,
    systemPrompt: systemPrompt(
      JSON.stringify(await robot.context()),
      config.maxModelTurns,
    ),
    tools: [
      ...robot.tools.map((tool) => ({
        name: tool.name,
        description: tool.description,
        parametersSchema: tool.parameters as Record<string, unknown>,
      })),
      ...AGENT_TOOLS,
    ],
    firstObservation,
    reasoningEffort: config.reasoningEffort,
    inferenceMode: config.inferenceMode ?? DEFAULT_INFERENCE_MODE,
    ...(options.apiKey === undefined ? {} : { apiKey: options.apiKey }),
  };
  const conversation =
    options.openConversation?.(firstObservation, settings) ??
    startConversation(config.provider, settings);
  let ending: LoopEnding;
  try {
    ending = await runTurns(
      config,
      environment,
      conversation,
      usage,
      first,
      options.signal,
      settings.tools.map((tool) => tool.name),
    );
  } catch (error) {
    if (options.signal?.aborted) {
      throw new RunCancelledError();
    }
    if (!isProviderError(error)) throw error;
    // ROBOT-SAFETY: Cancel only jobs submitted by the failing agent.
    await environment.task.cancelJobs();
    ending = incompleteEnding(
      `Model provider error; loop stopped: ${error instanceof Error ? error.message : String(error)}`,
    );
  }
  const summary = usage.snapshot();
  environment.print(
    `${summary.turns} model calls, ${summary.input_tokens} input (${summary.cached_input_tokens} cached) and ${summary.output_tokens} output tokens`,
  );
  reportEvent(connection, {
    type: "run_finished",
    result: ending.incomplete ? ending.result : ending.finish.reason,
    usage: summary,
  });
  return ending;
}

function armRevisionChangedSinceObservation(
  state: Awaited<ReturnType<RuaClient["state"]>>,
  arms: readonly string[],
  observation: RevisedObservation,
): boolean {
  return state.arms.some(
    (snapshot) =>
      arms.includes(snapshot.arm) &&
      snapshot.revision !== observation.revisions[snapshot.arm],
  );
}

function selectedArmProblem(
  state: Awaited<ReturnType<RuaClient["state"]>>,
  arms: readonly string[],
): string | null {
  for (const arm of arms) {
    const snapshot = state.arms.find((candidate) => candidate.arm === arm);
    if (snapshot === undefined) return `Arm ${arm} is no longer available.`;
    if (snapshot.mode === "faulted")
      return `Arm fault; loop stopped: ${arm}: ${snapshot.fault}`;
    if (
      arms.length > 1 &&
      (snapshot.mode === "disconnected" || snapshot.mode === "reconnected")
    )
      return `Arm ${arm} lost its connection. Wait for all selected arms to hold before starting another run.`;
    if (snapshot.mode === "disabled") return `Arm ${arm} was disabled.`;
  }
  return null;
}

function unavailableRunArms(
  state: Awaited<ReturnType<RuaClient["state"]>>,
  arms: readonly string[],
): string[] {
  return arms.filter(
    (arm) =>
      !state.arms.some(
        (snapshot) => snapshot.arm === arm && snapshot.mode === "holding",
      ),
  );
}

function wireTurn(turn: ModelTurn | ModelRefusal) {
  const usage = turn.usage && wireUsage(turn.usage);
  return turn.kind === "refusal"
    ? { usage }
    : {
        tool_calls: turn.toolCalls.map((call) => ({
          call_id: call.id,
          name: call.name,
          arguments: call.arguments,
        })),
        reasoning_summaries: turn.reasoningSummaries,
        usage,
      };
}

function wireUsage(usage: TokenUsage) {
  return {
    model: usage.model,
    input_tokens: usage.inputTokens,
    cached_input_tokens: usage.cachedInputTokens,
    output_tokens: usage.outputTokens,
    reasoning_tokens: usage.reasoningTokens,
    cache_write_tokens: usage.cacheWriteTokens,
  };
}

async function setTurnAttributes(
  span: Span,
  turn: ModelTurn | ModelRefusal,
  provider: Provider,
  inferenceMode: InferenceMode | undefined,
): Promise<void> {
  if (turn.kind === "turn") {
    span.setAttribute(
      "hebbian.tool_calls",
      turn.toolCalls.map((call) => call.name),
    );
    if (turn.reasoningSummaries.length > 0)
      span.setAttribute("hebbian.reasoning_summaries", turn.reasoningSummaries);
  } else {
    span.setAttribute("hebbian.tool_calls", []);
    markSpanError(span, "The model declined the task");
  }
  if (turn.usage) {
    const estimatedCost = await estimateModelCost(
      provider,
      turn.usage,
      inferenceMode,
    );
    if (estimatedCost !== null)
      span.setAttribute("hebbian.estimated_cost_usd", estimatedCost);
    span.setAttributes({
      "gen_ai.response.model": turn.usage.model,
      "gen_ai.usage.input_tokens": turn.usage.inputTokens,
      "gen_ai.usage.output_tokens": turn.usage.outputTokens,
      "gen_ai.usage.cache_read.input_tokens": turn.usage.cachedInputTokens,
      "hebbian.usage.reasoning_tokens": turn.usage.reasoningTokens,
    });
  }
}

async function runTurns(
  config: ResolvedLoopConfig,
  environment: RunEnvironment,
  conversation: ModelConversation,
  usage: RunUsage,
  firstObservation: RevisedObservation,
  signal: AbortSignal | undefined,
  toolNames: readonly string[],
): Promise<LoopEnding> {
  const { connection, withSpan } = environment;
  const { arms } = config;
  let lastObservation = firstObservation;
  let modelTurns = 0;
  while (
    config.maxModelTurns === undefined ||
    modelTurns < config.maxModelTurns
  ) {
    throwIfInterrupted(signal);
    const stateBeforeTurn = await connection.state();
    const beforeTurnProblem = selectedArmProblem(stateBeforeTurn, arms);
    if (beforeTurnProblem !== null) return incompleteEnding(beforeTurnProblem);
    if (
      armRevisionChangedSinceObservation(stateBeforeTurn, arms, lastObservation)
    ) {
      lastObservation = await observe(
        environment,
        "Observation after an interruption.",
      );
      conversation.addObservation(lastObservation.observation);
      continue;
    }
    modelTurns += 1;
    const turnId = newOperationId();
    const turn = await withSpan(
      `chat ${config.provider}`,
      {
        [KIND_ATTRIBUTE]: "model",
        "gen_ai.operation.name": "chat",
        "gen_ai.provider.name": config.provider,
        "gen_ai.request.model": config.model,
      },
      async (span) => {
        const modelTurn = await awaitModelTurn(conversation, signal);
        await setTurnAttributes(
          span,
          modelTurn,
          config.provider,
          config.inferenceMode,
        );
        return modelTurn;
      },
    );
    await environment.task.record({
      kind: "model_turn",
      turn_id: turnId,
      provider: config.provider,
      model: turn.usage?.model ?? config.model,
      provider_response_id: turn.exchange?.responseId ?? null,
      settings: {
        reasoning_effort: config.reasoningEffort,
        inference_mode: config.inferenceMode ?? DEFAULT_INFERENCE_MODE,
      },
      input: turn.exchange?.input ?? null,
      output: turn.exchange?.output ?? wireTurn(turn),
      reasoning_summary:
        turn.kind === "turn" && turn.reasoningSummaries.length
          ? turn.reasoningSummaries.join("\n")
          : null,
      tool_calls:
        turn.kind === "turn"
          ? turn.toolCalls.map((call) => ({
              tool_call_id: call.id,
              name: call.name,
              arguments: call.arguments,
            }))
          : [],
    });
    throwIfInterrupted(signal);
    reportEvent(connection, { type: "model_turn", turn: wireTurn(turn) });
    if (turn.usage) {
      usage.turns.push(turn.usage);
      reportEvent(connection, {
        type: "usage_update",
        usage: usage.snapshot(),
      });
    }
    if (turn.kind === "refusal")
      return incompleteEnding(`The ${config.provider} model declined the task`);
    if (turn.toolCalls.length === 0) {
      lastObservation = await observe(
        environment,
        `Call a tool: ${toolNames.join(", ")}.`,
      );
      conversation.addObservation(lastObservation.observation);
      continue;
    }
    const stateAfterTurn = await connection.state();
    const afterTurnProblem = selectedArmProblem(stateAfterTurn, arms);
    if (afterTurnProblem !== null) return incompleteEnding(afterTurnProblem);
    const armDisconnected = stateAfterTurn.arms.some(
      (snapshot) =>
        arms.includes(snapshot.arm) &&
        (snapshot.mode === "disconnected" || snapshot.mode === "reconnected"),
    );
    if (
      armDisconnected ||
      armRevisionChangedSinceObservation(stateAfterTurn, arms, lastObservation)
    ) {
      const staleResults = turn.toolCalls.map((call) =>
        createAgentToolResult(
          call,
          "The arm was interrupted before this command ran. Re-evaluate from the fresh observation.",
          "error",
        ),
      );
      await saveToolResults(environment, turnId, staleResults);
      lastObservation = await observe(
        environment,
        "Observation after an interruption.",
      );
      conversation.addToolResults(staleResults, lastObservation.observation);
      continue;
    }
    let outcome: Awaited<ReturnType<typeof runToolBatch>>;
    try {
      outcome = await runToolBatch(
        environment,
        turn.toolCalls,
        lastObservation.revisions,
        turnId,
      );
    } catch (error) {
      if (
        !(
          error instanceof RuaConnectionError ||
          error instanceof RuaHttpError ||
          error instanceof RuaTimeoutError
        )
      )
        throw error;
      const detail = `Server communication error; loop stopped: ${error.message}`;
      try {
        await environment.task.cancelJobs();
      } catch (cancellationError) {
        return incompleteEnding(
          `${detail}. Could not confirm job cancellation: ${String(cancellationError)}`,
        );
      }
      return incompleteEnding(detail);
    }
    for (const result of outcome.results) {
      if (result.halt)
        return incompleteEnding(`Arm fault; loop stopped: ${result.text}`);
      if (result.jobOutcome?.kind === "uncertain")
        return incompleteEnding(
          `Job motion outcome uncertain; loop stopped: ${result.jobOutcome.failure.detail}`,
        );
    }
    if (outcome.kind === "finished") {
      signal?.throwIfAborted();
      return { incomplete: false, finish: outcome.finish };
    }
    const interrupted = outcome.results.some((result) => result.interrupted);
    if (outcome.kind === "observe_robot" || interrupted) {
      const { captured, results } = interrupted
        ? { captured: undefined, results: outcome.results }
        : reuseBatchObservation(outcome.results);
      lastObservation = await observe(
        environment,
        "Observation after the tools ran.",
        captured,
      );
      conversation.addToolResults(results, lastObservation.observation);
    } else {
      conversation.addToolResults(outcome.results);
    }
  }
  return incompleteEnding(`No task outcome after ${modelTurns} model turns`);
}

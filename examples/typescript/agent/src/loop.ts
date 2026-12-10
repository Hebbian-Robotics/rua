import { randomUUID } from "node:crypto";
import type { Span } from "@opentelemetry/api";
import type { BearerToken } from "hebbian-rua";
import {
  ArmRecoveryEndedError,
  createRecordingClient,
  createRobotTools,
  filterJobActions,
  LeaseLostError,
  type OnInterruption,
  type RobotToolsOptions,
  type RuaClient,
  RuaConnectionError,
  RuaHttpError,
  RuaTimeoutError,
} from "hebbian-rua";
import {
  type RunEnvironment,
  reportEvent,
  saveHistory,
} from "./environment.js";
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

const MAXIMUM_LEASE_LABEL_CHARACTERS = 200;

export interface LoopConfig {
  arm?: string;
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

  onInterruption: OnInterruption;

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

const CANCELLED_RESULT = "Run cancelled; the arm was stopped";

type ResolvedLoopConfig = LoopConfig & { arm: string };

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

export async function drive(
  requested: LoopConfig,
  endpoints: ServerEndpoints,
  options: DriveOptions = {},
): Promise<DriveResult> {
  if (requested.maxModelTurns !== undefined)
    requirePositiveModelTurnLimit(requested.maxModelTurns);
  const history = {
    taskId: requested.runId ?? randomUUID(),
    connection: endpoints.connection,
    print: options.print ?? ((line: string) => console.log(line)),
  };
  await saveHistory(history, {
    kind: "task_started",
    description: requested.task,
  });
  let outcome: DriveResult;
  try {
    outcome = await driveTask(requested, endpoints, options, history);
  } catch (error) {
    await saveHistory(history, {
      kind: "task_finished",
      outcome: "failed",
      detail: error instanceof Error ? error.message : String(error),
    });
    throw error;
  }
  await saveHistory(history, {
    kind: "task_finished",
    outcome: outcome.taskOutcome,
    detail: outcome.result,
  });
  return outcome;
}

async function driveTask(
  requested: LoopConfig,
  endpoints: ServerEndpoints,
  options: DriveOptions,
  history: Pick<RunEnvironment, "connection" | "taskId" | "print">,
): Promise<DriveResult> {
  const { connection, taskId, print } = history;
  const config: ResolvedLoopConfig = {
    ...requested,
    arm: requested.arm ?? (await resolveSoleArm(connection)),
  };
  const usage = new RunUsage(taskId);
  const label = config.task.slice(0, MAXIMUM_LEASE_LABEL_CHARACTERS);
  const leaseOptions = {
    requiredCameras: config.cameras,
    onInterruption: config.onInterruption,
  };
  const lease = await connection.acquireLease(label, leaseOptions);
  let leaseLost = false;
  const stopListeningForLease = connection.onLeaseLost(() => {
    leaseLost = true;
  });
  const robot = createRobotTools({
    connection,
    lease,
    arm: config.arm,
    cameras: config.cameras,
    optionalCameras: config.optionalCameras,
    ...(config.motionLimits === undefined
      ? {}
      : { motionLimits: config.motionLimits }),
    ...(options.signal === undefined ? {} : { signal: options.signal }),
  }).mapTools(filterJobActions((action) => action !== "joints"));
  let cancellationStop: Promise<void> | undefined;
  const stopOnAbort = (): void => {
    // INVARIANT: Return the lease even if another operation is still waiting to finish.
    cancellationStop = lease
      .stopArm(config.arm)
      .catch(() => undefined)
      .finally(() => lease.return());
  };
  options.signal?.addEventListener("abort", stopOnAbort, { once: true });
  if (options.signal?.aborted) stopOnAbort();
  try {
    if (config.record) {
      const { bearerToken, serverUrl } = endpoints;
      const recording = createRecordingClient(
        serverUrl,
        bearerToken === undefined ? {} : { bearerToken },
      );
      await recording.ensure();
    }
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
          taskId,
          connection,
          robot,
          lease,
          withSpan,
          tracerProvider,
          progress: new TaskProgress(config.task),
          arm: config.arm,
          cameras: config.cameras,
          leaseLost: () => leaseLost,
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
            if (error instanceof LeaseLostError) {
              incomplete = true;
              const state = await connection.state().catch(() => undefined);
              const arm = state?.arms.find(
                (snapshot) => snapshot.arm === config.arm,
              );
              if (arm?.mode === "faulted" && arm.sampled_unix_nano === null) {
                return `The lease was lost. Arm ${config.arm} has no feedback. Start a new run after it reconnects.`;
              }
              return "The lease was lost. If the arm disconnected, wait for feedback to return before starting a new run.";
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
    if (taskEnded) await lease.stopRecording();
    return {
      result,
      cancelled,
      incomplete,
      taskOutcome,
      usage: usage.snapshot(),
    };
  } finally {
    options.signal?.removeEventListener("abort", stopOnAbort);
    await cancellationStop;
    robot.close();
    stopListeningForLease();
    await lease.return().finally(() => connection.flushRunTelemetry());
  }
}

function throwIfInterrupted(
  environment: RunEnvironment,
  signal: AbortSignal | undefined,
): void {
  if (signal?.aborted) throw new RunCancelledError();
  if (environment.leaseLost()) throw new LeaseLostError();
}

async function runLoop(
  config: ResolvedLoopConfig,
  environment: RunEnvironment,
  usage: RunUsage,
  options: DriveOptions,
): Promise<LoopEnding> {
  const { connection, robot, lease } = environment;
  reportEvent(connection, {
    type: "run_started",
    task: config.task,
    arm: config.arm,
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
    if (environment.leaseLost()) throw new LeaseLostError();
    // ROBOT-SAFETY: Stop the arm rather than leave a motion queued after a provider error.
    await lease.stopArm(config.arm);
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
  arm: string,
  observation: RevisedObservation,
): boolean {
  const current = state.arms.find((snapshot) => snapshot.arm === arm);
  return (
    current !== undefined && current.revision !== observation.revisions[arm]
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
  const { connection, lease, withSpan, arm } = environment;
  let lastObservation = firstObservation;
  let modelTurns = 0;
  while (
    config.maxModelTurns === undefined ||
    modelTurns < config.maxModelTurns
  ) {
    throwIfInterrupted(environment, signal);
    if (
      armRevisionChangedSinceObservation(
        await connection.state(),
        arm,
        lastObservation,
      )
    ) {
      lastObservation = await observe(
        environment,
        "Observation after an interruption.",
      );
      conversation.addObservation(lastObservation.observation);
      continue;
    }
    const faultedArms = (await connection.state()).arms.filter(
      (snapshot) => snapshot.mode === "faulted",
    );
    if (faultedArms.length > 0)
      return incompleteEnding(
        `Arm fault; loop stopped: ${faultedArms.map((snapshot) => `${snapshot.arm}: ${snapshot.fault}`).join("; ")}`,
      );
    modelTurns += 1;
    const turnId = randomUUID();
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
    await saveHistory(environment, {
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
    throwIfInterrupted(environment, signal);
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
    const armState = stateAfterTurn.arms.find(
      (snapshot) => snapshot.arm === arm,
    );
    const armDisconnected =
      armState?.mode === "disconnected" || armState?.mode === "reconnected";
    if (
      armDisconnected ||
      armRevisionChangedSinceObservation(stateAfterTurn, arm, lastObservation)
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
      for (const snapshot of (await connection.state()).arms)
        await lease.stopArm(snapshot.arm);
      return incompleteEnding(
        `Server communication error; loop stopped: ${error.message}`,
      );
    }
    for (const result of outcome.results)
      if (result.halt)
        return incompleteEnding(`Arm fault; loop stopped: ${result.text}`);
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

import type { Span } from "@opentelemetry/api";
import type { BearerToken } from "hebbian-rua";
import {
  type AgentTask,
  ControlGroupRecoveryEndedError,
  type JobScope,
  type JobTarget,
  newOperationId,
  type RobotControlGroupCapabilitiesSchemaType,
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
  type ModelResponse,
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
  controlGroup?: string;
  controlGroups?: readonly string[];
  task: string;
  referenceImagesJpeg?: Uint8Array[];

  runId?: string;

  cameras: string[];

  provider: Provider;

  model: string;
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
): Promise<ModelResponse> {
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

type ResolvedLoopConfig = LoopConfig & {
  controlGroup: string;
  controlGroups: readonly string[];
};

function resolveSoleControlGroup(controlGroups: readonly string[]): string {
  const [soleControlGroup, ...otherControlGroups] = controlGroups;
  if (soleControlGroup === undefined)
    throw new Error("The server reports no control groups");
  if (otherControlGroups.length > 0) {
    throw new Error(`Choose a control group from ${controlGroups.join(", ")}`);
  }
  return soleControlGroup;
}

function agentJobScope(
  capabilities: ReadonlyMap<string, RobotControlGroupCapabilitiesSchemaType>,
  controlGroup: string,
  controlGroups: readonly string[],
): JobScope {
  function targetFor(name: string): JobTarget {
    const group = capabilities.get(name);
    if (group === undefined)
      throw new Error(`The server has no control group ${name}`);
    // WHY: The reference agent uses Cartesian goals wherever pose motion is available.
    return group.supports_pose_moves
      ? { capabilities: group, actions: ["pose", "gripper"] }
      : { capabilities: group };
  }
  return controlGroups.length === 1
    ? { kind: "single", target: targetFor(controlGroup) }
    : {
        kind: "named",
        controlGroups,
        targets: Object.fromEntries(
          controlGroups.map((name) => [name, targetFor(name)]),
        ),
      };
}

export function unsupportedRunMotionLimits({
  controlGroups,
  motionLimits,
}: Pick<LoopConfig, "controlGroups" | "motionLimits">): string | null {
  return (controlGroups?.length ?? 0) > 1 &&
    (motionLimits?.max_joint_acceleration != null ||
      motionLimits?.max_joint_jerk != null)
    ? "Coordinated moves do not support joint acceleration or jerk limits. Select one control group to run with the saved limits."
    : null;
}

export async function drive(
  requested: LoopConfig,
  endpoints: ServerEndpoints,
  options: DriveOptions = {},
): Promise<DriveResult> {
  const motionSettingsProblem = unsupportedRunMotionLimits(requested);
  if (motionSettingsProblem !== null) throw new Error(motionSettingsProblem);
  const print = options.print ?? ((line: string) => console.log(line));
  const { connection } = endpoints;
  return connection.withSession(
    { client: "RUA example agent", record: requested.record },
    () =>
      runAgentTask(
        connection,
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
      ),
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
  const capabilities = new Map(
    Object.entries((await connection.describeRobot()).control_groups),
  );
  const controlGroup =
    requested.controlGroup ??
    requested.controlGroups?.[0] ??
    resolveSoleControlGroup([...capabilities.keys()]);
  const controlGroups = requested.controlGroups ?? [controlGroup];
  if (
    !controlGroups.includes(controlGroup) ||
    new Set(controlGroups).size !== controlGroups.length
  )
    throw new Error(
      "Select distinct run control groups including the primary control group",
    );
  const config: ResolvedLoopConfig = {
    ...requested,
    controlGroup,
    controlGroups,
  };
  const usage = new RunUsage(taskId);
  const robot = task.robotTools({
    controlGroup: config.controlGroup,
    jobScope: agentJobScope(capabilities, controlGroup, controlGroups),
    cameras: config.cameras,
    ...(config.motionLimits === undefined
      ? {}
      : { motionLimits: config.motionLimits }),
  });
  if (controlGroups.length > 1) {
    const unavailable = unavailableRunControlGroups(
      await connection.state(),
      controlGroups,
    );
    if (unavailable.length)
      throw new Error(
        `Enable these control groups and wait for them to hold: ${unavailable.join(", ")}`,
      );
  }
  try {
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
        "hebbian.control_group": config.controlGroup,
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
          controlGroup: config.controlGroup,
          cameras: config.cameras,
          print,
        };
        const outcome = await runLoop(config, environment, usage, options).then(
          (ending) => {
            incomplete = ending.incomplete;
            if (ending.incomplete) return ending.result;
            taskOutcome = ending.finish.outcome;
            return ending.finish.reason;
          },
          async (error: unknown) => {
            if (error instanceof ControlGroupRecoveryEndedError) {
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
    control_group: config.controlGroup,
    ...(config.controlGroups.length > 1
      ? { control_groups: config.controlGroups }
      : {}),
    provider: config.provider,
    model: config.model,
    cameras: config.cameras.length > 0 ? config.cameras.join(",") : null,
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
    systemPrompt: systemPrompt(JSON.stringify(await robot.context())),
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
    ending = await stopForProviderFailure(environment.task, error.message);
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

async function stopForProviderFailure(
  task: AgentTask,
  message: string,
): Promise<LoopEnding> {
  // ROBOT-SAFETY: Cancel only jobs submitted by the failing agent.
  await task.cancelJobs();
  return incompleteEnding(`Model provider error; loop stopped: ${message}`);
}

function controlGroupRevisionChangedSinceObservation(
  state: Awaited<ReturnType<RuaClient["state"]>>,
  controlGroups: readonly string[],
  observation: RevisedObservation,
): boolean {
  return state.control_groups.some(
    (snapshot) =>
      controlGroups.includes(snapshot.control_group) &&
      snapshot.revision !== observation.revisions[snapshot.control_group],
  );
}

function selectedControlGroupProblem(
  state: Awaited<ReturnType<RuaClient["state"]>>,
  controlGroups: readonly string[],
): string | null {
  for (const controlGroup of controlGroups) {
    const snapshot = state.control_groups.find(
      (candidate) => candidate.control_group === controlGroup,
    );
    if (snapshot === undefined)
      return `Control group ${controlGroup} is no longer available.`;
    if (snapshot.mode === "faulted")
      return `Control group fault stopped the loop at ${controlGroup}: ${snapshot.fault}`;
    if (
      controlGroups.length > 1 &&
      (snapshot.mode === "disconnected" || snapshot.mode === "reconnected")
    )
      return `Control group ${controlGroup} lost its connection. Wait for all selected control groups to hold before starting another run.`;
    if (snapshot.mode === "disabled")
      return `Control group ${controlGroup} was disabled.`;
  }
  return null;
}

function unavailableRunControlGroups(
  state: Awaited<ReturnType<RuaClient["state"]>>,
  controlGroups: readonly string[],
): string[] {
  return controlGroups.filter(
    (controlGroup) =>
      !state.control_groups.some(
        (snapshot) =>
          snapshot.control_group === controlGroup &&
          snapshot.mode === "holding",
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
  turn: ModelResponse,
  provider: Provider,
  inferenceMode: InferenceMode | undefined,
): Promise<void> {
  if (turn.usage) {
    span.setAttributes({
      "gen_ai.response.model": turn.usage.model,
      "gen_ai.usage.input_tokens": turn.usage.inputTokens,
      "gen_ai.usage.output_tokens": turn.usage.outputTokens,
      "gen_ai.usage.cache_read.input_tokens": turn.usage.cachedInputTokens,
      "hebbian.usage.reasoning_tokens": turn.usage.reasoningTokens,
    });
  }
  if (turn.kind === "failed") {
    markSpanError(span, turn.message);
    return;
  }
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
  const { controlGroups } = config;
  let lastObservation = firstObservation;
  while (true) {
    throwIfInterrupted(signal);
    const stateBeforeTurn = await connection.state();
    const beforeTurnProblem = selectedControlGroupProblem(
      stateBeforeTurn,
      controlGroups,
    );
    if (beforeTurnProblem !== null) return incompleteEnding(beforeTurnProblem);
    if (
      controlGroupRevisionChangedSinceObservation(
        stateBeforeTurn,
        controlGroups,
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
    if (turn.usage) usage.turns.push(turn.usage);
    if (turn.kind === "failed") {
      throwIfInterrupted(signal);
      return stopForProviderFailure(environment.task, turn.message);
    }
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
    const afterTurnProblem = selectedControlGroupProblem(
      stateAfterTurn,
      controlGroups,
    );
    if (afterTurnProblem !== null) return incompleteEnding(afterTurnProblem);
    const controlGroupDisconnected = stateAfterTurn.control_groups.some(
      (snapshot) =>
        controlGroups.includes(snapshot.control_group) &&
        (snapshot.mode === "disconnected" || snapshot.mode === "reconnected"),
    );
    if (
      controlGroupDisconnected ||
      controlGroupRevisionChangedSinceObservation(
        stateAfterTurn,
        controlGroups,
        lastObservation,
      )
    ) {
      const staleResults = turn.toolCalls.map((call) =>
        createAgentToolResult(
          call,
          "The control group was interrupted before this command ran. Re-evaluate from the fresh observation.",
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
        return incompleteEnding(
          `Control group fault stopped the loop at ${result.text}`,
        );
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
}

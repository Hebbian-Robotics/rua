import type { Span } from "@opentelemetry/api";
import {
  parseModelData,
  type RobotToolCall,
  type RobotToolResult,
  type ToolCallWrapper,
} from "hebbian-rua";
import { z } from "zod";
import {
  type RunEnvironment,
  reportEvent,
  saveHistory,
} from "./environment.js";
import {
  FINISH_TOOL,
  type FinishInput,
  finishInputSchema,
  isProgressTool,
  type TASK_PROGRESS_TOOL,
  taskProgressInputSchema,
} from "./tools.js";
import {
  KIND_ATTRIBUTE,
  markSpanError,
  traceContextForSpan,
} from "./tracing.js";

type ProgressToolCall = RobotToolCall & { name: typeof TASK_PROGRESS_TOOL };

interface IndexedCall<Call extends RobotToolCall = RobotToolCall> {
  index: number;
  call: Call;
}

function isProgressToolCall(call: RobotToolCall): call is ProgressToolCall {
  return isProgressTool(call.name);
}

type BatchPlan =
  | { kind: "reject_finish" }
  | { kind: "finish"; call: RobotToolCall }
  | {
      kind: "run";
      progressCalls: IndexedCall<ProgressToolCall>[];
      robotCalls: IndexedCall[];
    };

// INVARIANT: Apply plan/notes updates in call order before motor calls so telemetry boundaries
// are recorded before motion; finish must be the only call in its batch.
function planToolBatch(calls: readonly RobotToolCall[]): BatchPlan {
  const finish = calls.find((call) => call.name === FINISH_TOOL);
  if (finish)
    return calls.length === 1
      ? { kind: "finish", call: finish }
      : { kind: "reject_finish" };
  const plan: BatchPlan = {
    kind: "run",
    progressCalls: [],
    robotCalls: [],
  };
  for (const [index, call] of calls.entries()) {
    if (isProgressToolCall(call)) plan.progressCalls.push({ index, call });
    else plan.robotCalls.push({ index, call });
  }
  return plan;
}

export function createAgentToolResult(
  call: RobotToolCall,
  text: string,
  outcome: "success" | "error",
): RobotToolResult {
  return {
    call,
    text,
    data: text,
    get modelData() {
      return parseModelData(this.text);
    },
    isError: outcome === "error",
    halt: false,
    interrupted: false,
  };
}

function invalidInput(call: RobotToolCall, error: z.ZodError): RobotToolResult {
  return createAgentToolResult(
    call,
    `Invalid input: ${z.prettifyError(error)}`,
    "error",
  );
}

function runProgressTool(
  environment: RunEnvironment,
  call: ProgressToolCall,
  span: Span,
): RobotToolResult {
  const parsed = taskProgressInputSchema.safeParse(call.arguments);
  if (!parsed.success) return invalidInput(call, parsed.error);
  const { plan, notes } = parsed.data;
  const { connection, progress } = environment;
  if (plan == null && notes == null)
    return createAgentToolResult(call, progress.modelSnapshot(), "success");
  const timestamp = (BigInt(Date.now()) * 1_000_000n).toString();
  const coordinates = { timestamp_unix_ns: timestamp, tool_call_id: call.id };
  if (notes != null) {
    progress.notes = notes;
    span.setAttributes({
      "hebbian.notes": notes,
      "hebbian.notes.updated_at_unix_ns": timestamp,
    });
    reportEvent(connection, { type: "notes_update", notes, ...coordinates });
  }
  if (plan != null) {
    progress.plan = plan;
    span.setAttributes({
      "hebbian.plan.steps": JSON.stringify(plan.steps),
      "hebbian.plan.note": plan.note ?? "",
      "hebbian.plan.updated_at_unix_ns": timestamp,
    });
    reportEvent(connection, {
      type: "plan_update",
      steps: plan.steps,
      note: plan.note ?? null,
      ...coordinates,
    });
  }
  span.setAttribute("hebbian.progress", progress.viewerSnapshot());
  return createAgentToolResult(call, "ok", "success");
}

function tracedCall(
  environment: RunEnvironment,
  call: RobotToolCall,
  run: (span: Span) => Promise<RobotToolResult>,
): Promise<RobotToolResult> {
  return environment.withSpan(
    `execute_tool ${call.name}`,
    {
      [KIND_ATTRIBUTE]: "tool",
      "gen_ai.operation.name": "execute_tool",
      "gen_ai.tool.name": call.name,
      "gen_ai.tool.call.id": call.id,
      "gen_ai.tool.call.arguments": JSON.stringify(call.arguments),
    },
    async (span) => {
      const result = await run(span);
      span.setAttribute("gen_ai.tool.call.result", result.text);
      if (result.isError) markSpanError(span, result.text);
      environment.print(
        `${call.name} ${JSON.stringify(call.arguments)} -> ${result.text}`,
      );
      return result;
    },
  );
}

type BatchOutcome = { results: RobotToolResult[] } & (
  | { kind: "finished"; finish: FinishInput }
  | { kind: "observe_robot" }
  | { kind: "continue" }
);

export async function runToolBatch(
  environment: RunEnvironment,
  calls: readonly RobotToolCall[],
  revisions: Record<string, number>,
  turnId: string,
): Promise<BatchOutcome> {
  const plan = planToolBatch(calls);
  let results: RobotToolResult[];
  let finish: FinishInput | null = null;
  if (plan.kind === "reject_finish") {
    results = calls.map((call) =>
      createAgentToolResult(
        call,
        "No calls executed: finish must be the only call in its turn.",
        "error",
      ),
    );
  } else if (plan.kind === "finish") {
    const { call } = plan;
    const parsed = finishInputSchema.safeParse(call.arguments);
    results = [
      await tracedCall(environment, call, async () =>
        parsed.success
          ? createAgentToolResult(call, "ok", "success")
          : invalidInput(call, parsed.error),
      ),
    ];
    if (parsed.success) finish = parsed.data;
  } else {
    const resultsByCallIndex = new Map<number, RobotToolResult>();
    for (const { index, call } of plan.progressCalls) {
      resultsByCallIndex.set(
        index,
        await tracedCall(environment, call, async (span) =>
          runProgressTool(environment, call, span),
        ),
      );
    }
    const wrap: ToolCallWrapper = (call, run) =>
      tracedCall(environment, call, (span) =>
        run(traceContextForSpan(span), {
          task_id: environment.taskId,
          turn_id: turnId,
        }),
      );
    const robotCalls = plan.robotCalls.map(({ call }) => call);
    if (new Set(robotCalls.map((call) => call.id)).size !== robotCalls.length)
      throw new Error("Robot tool call IDs must be unique within a batch");
    const robotResults = await environment.robot.execute(
      robotCalls,
      revisions,
      wrap,
    );
    const robotResultsById = new Map(
      robotResults.map((result) => [result.call.id, result]),
    );
    for (const { index, call } of plan.robotCalls) {
      const result = robotResultsById.get(call.id);
      if (!result) throw new Error(`Missing result for tool call ${call.id}`);
      resultsByCallIndex.set(index, result);
    }
    results = calls.map((call, index) => {
      const result = resultsByCallIndex.get(index);
      if (!result) throw new Error(`Missing result for tool call ${call.id}`);
      return result;
    });
  }
  await saveToolResults(environment, turnId, results);
  if (finish !== null) return { kind: "finished", finish, results };
  if (
    plan.kind === "run" &&
    plan.robotCalls.some(({ call }) => needsObservationAfter(call))
  )
    return { kind: "observe_robot", results };
  return { kind: "continue", results };
}

export async function saveToolResults(
  environment: RunEnvironment,
  turnId: string,
  results: readonly RobotToolResult[],
): Promise<void> {
  for (const result of results) {
    const wire = wireResult(result);
    reportEvent(environment.connection, {
      type: "tool_result",
      result: wire,
    });
    await saveHistory(environment, {
      kind: "tool_result",
      turn_id: turnId,
      tool_call_id: result.call.id,
      result: {
        ...wire,
        data: result.data,
        cameras: Object.fromEntries(
          Object.entries(result.cameras ?? {}).map(([name, jpeg]) => [
            name,
            Buffer.from(jpeg).toString("base64"),
          ]),
        ),
      },
    });
  }
}

function needsObservationAfter(call: RobotToolCall): boolean {
  if (call.name === "preview_pose") return false;
  const argumentsValue = call.arguments;
  const historyOnly =
    call.name === "observe_robot" &&
    typeof argumentsValue === "object" &&
    argumentsValue !== null &&
    "source" in argumentsValue &&
    argumentsValue.source === "last_job_run";
  return !historyOnly;
}

function wireResult(result: RobotToolResult) {
  return {
    call: {
      call_id: result.call.id,
      name: result.call.name,
      arguments: result.call.arguments,
    },
    text: result.text,
    is_error: result.isError,
    halt: result.halt,
    interrupted: result.interrupted,
  };
}

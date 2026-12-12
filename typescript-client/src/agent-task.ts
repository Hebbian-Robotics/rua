import type { AgentHistoryPayloadSchemaType } from "./generated/api-schemas.js";
import { createRobotTools, type RobotToolsOptions } from "./robot-tools.js";
import { newOperationId, type RuaClient } from "./rua-client.js";

type TaskFinished = Extract<
  AgentHistoryPayloadSchemaType,
  { kind: "task_finished" }
>;

export interface AgentTask {
  readonly id: string;
  /** Request cancellation of this task’s active jobs. Rejects when a request is unconfirmed. */
  cancelJobs(): Promise<void>;
  record(
    event: Exclude<
      AgentHistoryPayloadSchemaType,
      { kind: "task_started" | "task_finished" }
    >,
  ): Promise<void>;
  robotTools(
    options: Omit<RobotToolsOptions, "connection" | "signal" | "taskId">,
  ): ReturnType<typeof createRobotTools>;
}

/** Run a provider-independent task, recording its lifecycle and cancelling its jobs on explicit abort. */
export async function runAgentTask<Result>(
  connection: RuaClient,
  options: {
    description: string;
    id?: string;
    record?: boolean;
    signal?: AbortSignal;
    reportError: (message: string) => void;
  },
  run: (task: AgentTask) => Promise<{
    result: Result;
    outcome: TaskFinished["outcome"];
    detail?: string;
  }>,
): Promise<Result> {
  const { signal, reportError } = options;
  const id = options.id ?? newOperationId();
  const toolsets: ReturnType<typeof createRobotTools>[] = [];
  async function record(event: AgentHistoryPayloadSchemaType): Promise<void> {
    const eventId = newOperationId();
    try {
      const receipt = await connection.recordAgentHistoryEvent({
        event_id: eventId,
        task_id: id,
        occurred_unix_nano: (BigInt(Date.now()) * 1_000_000n).toString(),
        event,
      });
      if (receipt.recording_warning) {
        const phase = event.kind === "task_finished" ? "finalization" : "start";
        reportError(`Recording ${phase} failed: ${receipt.recording_warning}`);
      }
    } catch (error) {
      reportError(`Could not save history event ${eventId}: ${String(error)}`);
    }
  }
  const task: AgentTask = {
    id,
    record,
    async cancelJobs() {
      const cancellations = await Promise.allSettled(
        toolsets.map((robot) => robot.cancelActiveJobs()),
      );
      const errors = cancellations.flatMap((cancellation) =>
        cancellation.status === "rejected" ? [String(cancellation.reason)] : [],
      );
      if (errors.length) throw new Error(errors.join(", "));
    },
    robotTools(toolOptions) {
      signal?.throwIfAborted();
      const robot = createRobotTools({
        ...toolOptions,
        connection,
        taskId: id,
        ...(signal === undefined ? {} : { signal }),
      });
      toolsets.push(robot);
      return robot;
    },
  };

  let cancellation: Promise<void> | undefined;
  const cancel = () => {
    cancellation ??= task.cancelJobs().catch((error: unknown) => {
      reportError(`Could not confirm job cancellation: ${String(error)}`);
    });
  };
  signal?.addEventListener("abort", cancel, { once: true });
  let finished: TaskFinished = { kind: "task_finished", outcome: "unknown" };
  try {
    await record({
      kind: "task_started",
      description: options.description,
      record: options.record ?? false,
    });
    signal?.throwIfAborted();
    const completion = await run(task);
    finished = {
      kind: "task_finished",
      outcome: completion.outcome,
      detail: completion.detail,
    };
    return completion.result;
  } catch (error) {
    finished = {
      kind: "task_finished",
      outcome: "failed",
      detail: error instanceof Error ? error.message : String(error),
    };
    throw error;
  } finally {
    signal?.removeEventListener("abort", cancel);
    try {
      await cancellation;
    } finally {
      for (const robot of toolsets) robot.close();
      await record(
        signal?.aborted ? { ...finished, outcome: "abandoned" } : finished,
      );
    }
  }
}

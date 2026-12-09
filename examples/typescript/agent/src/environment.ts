import { randomUUID } from "node:crypto";
import type { TracerProvider } from "@opentelemetry/api";
import type { createRobotTools, Lease, RuaClient } from "hebbian-rua";
import {
  type AgentHistoryPayloadSchemaType,
  RuaConnectionError,
} from "hebbian-rua";
import type { TaskProgress } from "./tools.js";
import type { SpanRunner } from "./tracing.js";

type RobotTools = ReturnType<typeof createRobotTools>;

export interface RunEnvironment {
  taskId: string;
  connection: RuaClient;
  robot: RobotTools;

  lease: Lease;
  withSpan: SpanRunner;
  tracerProvider: TracerProvider;
  progress: TaskProgress;
  arm: string;

  cameras: readonly string[];

  leaseLost: () => boolean;

  print: (line: string) => void;
}

export async function saveHistory(
  environment: Pick<RunEnvironment, "connection" | "taskId" | "print">,
  event: AgentHistoryPayloadSchemaType,
): Promise<void> {
  const envelope = {
    event_id: randomUUID(),
    task_id: environment.taskId,
    occurred_unix_nano: (BigInt(Date.now()) * 1_000_000n).toString(),
    event,
  };
  try {
    await environment.connection.recordAgentHistoryEvent(envelope);
  } catch (error) {
    const detail = error instanceof Error ? error.message : String(error);
    environment.print(
      `Could not save history event ${envelope.event_id}: ${detail}`,
    );
  }
}

export function reportEvent(
  connection: RuaClient,
  event: Record<string, unknown>,
): void {
  try {
    connection.recordRunEvent(event);
  } catch (error) {
    if (!(error instanceof RuaConnectionError)) throw error;
  }
}

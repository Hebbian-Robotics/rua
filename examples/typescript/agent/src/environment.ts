import type { TracerProvider } from "@opentelemetry/api";
import type { AgentTask, createRobotTools, RuaClient } from "hebbian-rua";
import { RuaConnectionError } from "hebbian-rua";
import type { TaskProgress } from "./tools.js";
import type { SpanRunner } from "./tracing.js";

type RobotTools = ReturnType<typeof createRobotTools>;

export interface RunEnvironment {
  task: AgentTask;
  connection: RuaClient;
  robot: RobotTools;

  withSpan: SpanRunner;
  tracerProvider: TracerProvider;
  progress: TaskProgress;
  control_group: string;

  cameras: readonly string[];

  print: (line: string) => void;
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

// WHY: Names for the server contract types the viewer uses. The
// types and the zod schemas come from the Rust types (`uv run rua-dev contracts`);
// nothing here restates a field.

import type * as z from "zod";
import type {
  CommandOutcomeSchemaType,
  CompiledJobSchemaType,
  ControlCommandSchemaType,
  clientMessageSchema,
  ExecutionFailureSchemaType,
  ExecutionTraceSchemaType,
  JobContinuationSchemaType,
  JobRunSchemaType,
  LiveRunSchemaType,
  RobotStateSchemaType,
  ServerMessageSchemaType,
} from "./generated/api-schemas.js";

/** What the viewer sends: fields with defaults may be left out. */
export type ClientMessage = z.input<typeof clientMessageSchema>;
export type ServerMessage = ServerMessageSchemaType;
export type RobotState = RobotStateSchemaType;
export type ArmState = RobotState["arms"][number];
export type LiveRun = LiveRunSchemaType;
export type Interlock = ArmState["interlocks"][number];

export type ControlCommand = ControlCommandSchemaType;
export type RobotCommand = Extract<
  ClientMessage,
  { kind: "command" }
>["command"];
export type MoveArmsCommand = Extract<
  ClientMessage,
  { kind: "move_arms" }
>["command"];
export type PreviewPose = Extract<ClientMessage, { kind: "preview" }>["pose"];
export type Job = Extract<ClientMessage, { kind: "start_job" }>["job"];
export type JobStep = Job["steps"][number];
export type ArmCommand = JobStep["arms"][string];
export type CompiledJob = CompiledJobSchemaType;
export type JobRun = JobRunSchemaType;
export type JobContinuation = JobContinuationSchemaType;
export type ExecutionTrace = ExecutionTraceSchemaType;
export type PoseOrientation = NonNullable<PreviewPose["orientation"]>;

export type CommandAnswer = Extract<
  ServerMessage,
  { kind: "command_answer" }
>["answer"];
type Refusal = Extract<CommandAnswer, { status: "refused" }>;
type Records = JobRun["steps"][number];

export type JobOutcome = { records: Records } & (
  | { kind: Exclude<JobRun["phase"]["state"], "stopped"> }
  | { kind: "refused"; reason: Refusal["reason"]; detail: string }
  | { kind: "stopped" | "uncertain"; failure: ExecutionFailureSchemaType }
);

export type PreviewAnswer = Extract<
  ServerMessage,
  { kind: "preview_answer" }
>["answer"];
export type PoseProjection = Extract<
  PreviewAnswer,
  { status: "projected" }
>["projection"];
/** A command's record, as the state and the answers carry it. */
export type CommandRecord = NonNullable<ArmState["last_command"]>;

/** The caller's W3C trace context, which parents a command's span on the server. */
export type TraceContext = NonNullable<
  Extract<ClientMessage, { kind: "command" }>["trace_context"]
>;

/** The public outcome of a terminal command, including an interrupted controller. */
export function commandResult(record: CommandRecord | null | undefined):
  | {
      outcome: CommandOutcomeSchemaType;
      finished_unix_nano: string;
      detail?: string | null;
    }
  | undefined {
  const phase = record?.phase;
  if (!phase) return undefined;
  switch (phase.kind) {
    case "pending":
      return undefined;
    case "finished":
      return phase.completion;
    case "not_started":
      return phase;
    case "outcome_unknown":
      return {
        outcome: "interrupted",
        finished_unix_nano: phase.finished_unix_nano,
        detail: phase.detail,
      };
  }
  throw new Error(
    `Unknown command phase ${JSON.stringify(phase satisfies never)}`,
  );
}

/** The admitted path and its limits, when this command has a planned move. */
export function commandPlan(record: CommandRecord | null | undefined) {
  return record?.command.kind === "move" ? record.command : undefined;
}

/** Whether a planned move was adjusted before reaching the requested target. */
export function commandWasLimited(
  record: CommandRecord | null | undefined,
): boolean {
  const plan = commandPlan(record);
  return plan?.pose_limited != null || plan?.path_limited != null;
}

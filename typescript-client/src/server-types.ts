// WHY: Names for the server contract types the viewer uses. The
// types and the zod schemas come from the Rust types (`uv run rua-dev contracts`);
// nothing here restates a field.

import type * as z from "zod";
import type {
  CommandAnswerSchemaType,
  CommandOutcomeSchemaType,
  CompiledJobSchemaType,
  controlCommandSchema,
  ExecutionFailureSchemaType,
  ExecutionTraceSchemaType,
  JobContinuationSchemaType,
  JobRunSchemaType,
  jobSchema,
  LiveRunSchemaType,
  moveControlGroupsCommandSchema,
  PreviewAnswerSchemaType,
  previewPoseSchema,
  RobotStateSchemaType,
  robotCommandSchema,
  ServerMessageSchemaType,
  traceContextSchema,
  traceSpanSchema,
} from "./generated/api-schemas.js";

export type ServerMessage = ServerMessageSchemaType;
export type RobotState = RobotStateSchemaType;
export type ControlGroupState = RobotState["control_groups"][number];
export type LiveRun = LiveRunSchemaType;
export type Interlock = ControlGroupState["interlocks"][number];

export type ControlCommand = z.input<typeof controlCommandSchema>;
export type RobotCommand = z.input<typeof robotCommandSchema>;
export type MoveControlGroupsCommand = z.input<
  typeof moveControlGroupsCommandSchema
>;
export type PreviewPose = z.input<typeof previewPoseSchema>;
export type Job = z.input<typeof jobSchema>;
export type JobStep = Job["steps"][number];
export type ControlGroupCommand = JobStep["control_groups"][string];
export type CompiledJob = CompiledJobSchemaType;
export type JobRun = JobRunSchemaType;
export type JobContinuation = JobContinuationSchemaType;
export type ExecutionTrace = ExecutionTraceSchemaType;
export type PoseOrientation = NonNullable<PreviewPose["orientation"]>;

export type CommandAnswer = CommandAnswerSchemaType;
type Refusal = Extract<CommandAnswer, { status: "refused" }>;
type Records = JobRun["steps"][number];

export type JobOutcome = { records: Records } & (
  | { kind: Exclude<JobRun["phase"]["state"], "stopped"> }
  | { kind: "refused"; reason: Refusal["reason"]; detail: string }
  | { kind: "stopped" | "uncertain"; failure: ExecutionFailureSchemaType }
);

export type PreviewAnswer = PreviewAnswerSchemaType;
export type PoseProjection = Extract<
  PreviewAnswer,
  { status: "projected" }
>["projection"];
/** A command's record, as the state and the answers carry it. */
export type CommandRecord = NonNullable<ControlGroupState["last_command"]>;

/** The caller's W3C trace context, which parents a command's span on the server. */
export type TraceContext = z.input<typeof traceContextSchema>;
export type TraceSpan = z.input<typeof traceSpanSchema>;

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

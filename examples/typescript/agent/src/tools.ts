import { z } from "zod";
import type { ToolSpec } from "./providers/types.js";

export const FINISH_TOOL = "finish";
export const TASK_PROGRESS_TOOL = "task_progress";

export function isProgressTool(
  name: string,
): name is typeof TASK_PROGRESS_TOOL {
  return name === TASK_PROGRESS_TOOL;
}

const planStepSchema = z.object({
  text: z.string(),
  status: z.enum(["pending", "active", "done", "failed"]),
});
type PlanStep = z.infer<typeof planStepSchema>;

export const finishInputSchema = z
  .object({
    outcome: z.enum(["succeeded", "failed", "unknown"]),
    reason: z.string(),
  })
  .strict();
export type FinishInput = z.infer<typeof finishInputSchema>;

export const updatePlanInputSchema = z
  .object({
    steps: z.array(planStepSchema.strict()),
    note: z.string().nullish(),
  })
  .strict()
  .refine(
    (plan) => plan.steps.filter((step) => step.status === "active").length <= 1,
    {
      message: "A plan may have at most one active step",
    },
  );
export type UpdatePlanInput = z.infer<typeof updatePlanInputSchema>;

// WHY: nullish rather than optional, because some providers send null for omitted fields.
export const taskProgressInputSchema = z
  .object({
    plan: updatePlanInputSchema.nullish(),
    notes: z.array(z.string()).nullish(),
  })
  .strict();

interface ProgressSnapshot {
  task: string | null;
  plan: PlanStep[] | null;
  notes: string[];
}

export class TaskProgress {
  plan: UpdatePlanInput | null = null;
  notes: string[] = [];

  constructor(readonly task: string | null = null) {}

  modelSnapshot(): string {
    return JSON.stringify({ plan: this.plan, notes: this.notes });
  }

  viewerSnapshot(): string {
    const snapshot: ProgressSnapshot = {
      task: this.task,
      plan: this.plan?.steps ?? null,
      notes: this.notes,
    };
    return JSON.stringify(snapshot);
  }
}

function jsonSchema(schema: z.ZodType): Record<string, unknown> {
  const { $schema: _dialect, ...rest } = z.toJSONSchema(schema, {
    io: "input",
  });
  return rest;
}

export const AGENT_TOOLS: ToolSpec[] = [
  {
    name: TASK_PROGRESS_TOOL,
    description:
      "Keep the task plan and run notes. Pass plan, notes, or both; each replaces the whole previous value, and a field you omit is left unchanged. Plan steps have text and status (pending, active, done, failed). Call with neither field to read back the current plan and notes. The user sees both as you update them.",
    parametersSchema: jsonSchema(taskProgressInputSchema),
  },
  {
    name: FINISH_TOOL,
    description:
      "End the run and report the task outcome. Use unknown when you cannot verify it.",
    parametersSchema: jsonSchema(finishInputSchema),
  },
];

const AGENT_INSTRUCTIONS = `task_progress stores a task plan and run-local notes, and may accompany
motion tools in the same turn. Call it with no fields to read both back if earlier
turns were summarized away. Call finish, alone in its turn, to report the task outcome.
Operate the configured SO-101 using Cartesian targets and gripper actions.
Pose targets are in the server world frame. In the standard SO-101 layout,
+X is forward, +Y is left when facing +X, and +Z is up.
Camera image directions depend on the camera pose.
Choose the next useful action for the task. Preview answers a specific feasibility
question without moving the arm. The loop supplies arm state and available camera
images after action batches when the run continues. Observe can supply an additional
view or wait for a scene change.
For a limited move, pose_limited.advice, when present, describes the shortfall,
where the arm went, and a reachable alternative. A stopped_short move settled
outside tolerance. Its completion detail describes the remaining error, which
does not identify the cause on its own. Use the outcome and observations to
decide whether to revise the target or finish.`;

export function systemPrompt(
  robotContext: string,
  maxModelTurns?: number,
): string {
  const turnLimit =
    maxModelTurns === undefined
      ? ""
      : `\n\nThe run ends after ${maxModelTurns} model turns; call finish before then.`;
  return `Use the robot tools to carry out the task. You are operating in a supervised development workspace. Robot context: ${robotContext}\n\n${AGENT_INSTRUCTIONS}${turnLimit}`;
}

import { match } from "ts-pattern";
import { z } from "zod";
import {
  controlGroupCommandSchema,
  jobSchema,
  posePreviewBatchRequestSchema,
  posePreviewCandidateSchema,
} from "./generated/api-schemas.js";
import { robotToolInputUnits } from "./generated/robot-tools.js";
import type { RobotToolCall } from "./robot-tool-types.js";
import type { JobAction, JobScope, RobotToolName } from "./tool-catalog.js";

interface ToolInputContext {
  readonly controlGroup: string;
  readonly jobScope: JobScope;
  readonly jobActions: ReadonlySet<JobAction>;
  readonly availableToolNames: ReadonlyMap<string, RobotToolName>;
}

type ParsedRobotToolCall =
  | {
      readonly kind: "run_job";
      readonly call: RobotToolCall;
      readonly job: z.infer<typeof jobSchema>;
      readonly purpose: string;
    }
  | {
      readonly kind: "stop";
      readonly call: RobotToolCall;
      readonly controlGroup: string;
    }
  | {
      readonly kind: "preview";
      readonly call: RobotToolCall;
      readonly controlGroup: string;
      readonly poses: readonly Omit<
        z.infer<typeof posePreviewCandidateSchema>,
        "id"
      >[];
    }
  | {
      readonly kind: "observe_robot";
      readonly call: RobotToolCall;
      readonly wait: number;
      readonly source: "current" | "last_job_run";
    }
  | {
      readonly kind: "rehome";
      readonly call: RobotToolCall;
      readonly controlGroup: string;
    }
  | {
      readonly kind: "invalid";
      readonly call: RobotToolCall;
      readonly error: string;
    };

const argumentsObject = z.record(z.string(), z.unknown());
const observeArguments = z
  .object({
    wait_seconds: z.number().min(0).max(10).default(0),
    source: z.enum(["current", "last_job_run"]).default("current"),
  })
  .strict();
const runJobArguments = z
  .object({
    steps: z.array(z.unknown()).min(1),
    purpose: z.string().trim().min(1),
  })
  .strict();
const stopArguments = z.object({}).strict();

function convertModelArgumentsToServerUnits(value: unknown): unknown {
  if (Array.isArray(value))
    return value.map(convertModelArgumentsToServerUnits);
  if (typeof value !== "object" || value === null) return value;
  const converted: Record<string, unknown> = {};
  function scaleModelInputNumbers(value: unknown, factor: number): unknown {
    if (Array.isArray(value))
      return value.map((item) => scaleModelInputNumbers(item, factor));
    return typeof value === "number" ? value * factor : value;
  }
  for (const [key, item] of Object.entries(value)) {
    if (robotToolInputUnits.some((unit) => unit.server_field === key))
      throw new Error(`Use explicit model units for ${key}`);
    const unit = robotToolInputUnits.find((unit) => unit.model_field === key);
    if (unit !== undefined) {
      converted[unit.server_field] = scaleModelInputNumbers(
        item,
        unit.scale_to_server,
      );
    } else if (
      key === "control_groups" &&
      typeof item === "object" &&
      item !== null &&
      !Array.isArray(item)
    ) {
      converted[key] = Object.fromEntries(
        Object.entries(item).map(([controlGroup, target]) => [
          controlGroup,
          convertModelArgumentsToServerUnits(target),
        ]),
      );
    } else {
      converted[key] = convertModelArgumentsToServerUnits(item);
    }
  }
  return converted;
}

function addOrientationKind(value: unknown): unknown {
  if (typeof value !== "object" || value === null || Array.isArray(value))
    return value;
  if ("kind" in value) return value;
  if ("quaternion" in value) return { ...value, kind: "quaternion" };
  if ("approach" in value) return { ...value, kind: "grasp" };
  return value;
}

function addMovementOrientationKind(value: unknown): unknown {
  if (typeof value !== "object" || value === null || !("orientation" in value))
    return value;
  return { ...value, orientation: addOrientationKind(value.orientation) };
}

function addMovementKind(value: unknown): unknown {
  if (typeof value !== "object" || value === null || Array.isArray(value))
    return value;
  if ("kind" in value) return addMovementOrientationKind(value);
  const kind =
    "joints" in value ? "joints" : "position" in value ? "pose" : undefined;
  return addMovementOrientationKind(
    kind === undefined ? value : { ...value, kind },
  );
}

function toolControlGroup(
  args: Record<string, unknown>,
  context: ToolInputContext,
): string {
  return context.jobScope.kind === "single"
    ? context.controlGroup
    : z.string().parse(args["control_group"]);
}

// WHY: Scope the normalized operation so tool aliases cannot disagree about which control groups they control.
function targetedControlGroups(call: ParsedRobotToolCall): string[] {
  return match(call)
    .with(
      { kind: "preview" },
      { kind: "rehome" },
      { kind: "stop" },
      ({ controlGroup }) => [controlGroup],
    )
    .with({ kind: "run_job" }, ({ job }) =>
      job.steps.flatMap(({ control_groups: controlGroups }) =>
        Object.keys(controlGroups),
      ),
    )
    .with({ kind: "observe_robot" }, { kind: "invalid" }, () => [])
    .exhaustive();
}

export function parseRobotToolCall(
  call: RobotToolCall,
  context: ToolInputContext,
): ParsedRobotToolCall {
  try {
    const args = argumentsObject.parse(
      convertModelArgumentsToServerUnits(call.arguments),
    );
    const toolName = context.availableToolNames.get(call.name);
    if (toolName === undefined)
      throw new Error(`Tool ${call.name} is not available`);
    const parsed = match(toolName)
      .returnType<ParsedRobotToolCall>()
      .with("run_job", () => {
        const input = runJobArguments.parse(args);
        const job = jobSchema.parse({
          steps: input.steps.map((step) => {
            const controlGroupActions =
              context.jobScope.kind === "single"
                ? { [context.controlGroup]: step }
                : z
                    .object({ control_groups: argumentsObject })
                    .strict()
                    .parse(step).control_groups;
            if (Object.keys(controlGroupActions).length === 0)
              throw new Error("A step needs at least one control group");
            return {
              control_groups: Object.fromEntries(
                Object.entries(controlGroupActions).map(([name, rawAction]) => {
                  const raw = argumentsObject.parse(rawAction);
                  const action = controlGroupCommandSchema.parse({
                    ...raw,
                    kind: raw["kind"] ?? ("goal" in raw ? "move" : "gripper"),
                    ...(Array.isArray(raw["waypoints"])
                      ? {
                          waypoints: raw["waypoints"].map((value: unknown) => {
                            const point = argumentsObject.parse(value);
                            return {
                              ...point,
                              at: addMovementKind(point["at"]),
                            };
                          }),
                        }
                      : {}),
                    ...("goal" in raw
                      ? { goal: addMovementKind(raw["goal"]) }
                      : {}),
                  });
                  if (action.kind === "rehome")
                    throw new Error(
                      "Use the dedicated rehome tool to restore the saved pose",
                    );
                  if (
                    ("goal" in action &&
                      (!context.jobActions.has(action.goal.kind) ||
                        action.waypoints?.some(
                          (point) =>
                            !context.jobActions.has(point.at.kind) ||
                            (point.gripper_opening != null &&
                              !context.jobActions.has("gripper")),
                        ))) ||
                    (action.gripper_opening != null &&
                      !context.jobActions.has("gripper"))
                  )
                    throw new Error(
                      "This action is not available in the configured job",
                    );
                  return [name, action];
                }),
              ),
            };
          }),
        });
        return { kind: "run_job", call, job, purpose: input.purpose };
      })
      .with("preview_pose", () => {
        const poses = z
          .array(
            z
              .object({
                pose: z.unknown(),
              })
              .strict(),
          )
          .min(1)
          .parse(args["poses"]);
        const controlGroup = toolControlGroup(args, context);
        if (
          Object.keys(args).some(
            (key) =>
              key !== "poses" &&
              !(key === "control_group" && context.jobScope.kind === "named"),
          )
        )
          throw new Error("Unexpected preview arguments");
        const request = posePreviewBatchRequestSchema
          .omit({
            poses: true,
          })
          .parse({ control_group: controlGroup });
        return {
          kind: "preview",
          call,
          controlGroup: request.control_group,
          poses: poses.map((candidate) =>
            posePreviewCandidateSchema.omit({ id: true }).parse({
              pose: addMovementOrientationKind(candidate.pose),
            }),
          ),
        };
      })
      .with("stop", () => {
        const controlGroup = toolControlGroup(args, context);
        if (context.jobScope.kind === "single") stopArguments.parse(args);
        else z.object({ control_group: z.string() }).strict().parse(args);
        return { kind: "stop", call, controlGroup };
      })
      .with("rehome", () => {
        stopArguments.parse(args);
        return { kind: "rehome", call, controlGroup: context.controlGroup };
      })
      .with("observe_robot", () => {
        const input = observeArguments.parse(args);
        return {
          kind: "observe_robot",
          call,
          wait: input.wait_seconds,
          source: input.source,
        };
      })
      .exhaustive();
    const scope = context.jobScope;
    if (scope.kind === "named") {
      const unselectedControlGroup = targetedControlGroups(parsed).find(
        (controlGroup) => !scope.controlGroups.includes(controlGroup),
      );
      if (unselectedControlGroup !== undefined)
        throw new Error(
          `Control group ${unselectedControlGroup} is not available in this job`,
        );
    }
    return parsed;
  } catch (error) {
    return {
      kind: "invalid",
      call,
      error: `Invalid input: ${
        error instanceof z.ZodError ? z.prettifyError(error) : String(error)
      }`,
    };
  }
}

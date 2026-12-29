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
import {
  isDirectGoal,
  type JobAction,
  type JobScope,
  jobTargetFor,
  type RobotToolName,
  requiresControlGroup,
} from "./tool-catalog.js";

interface ToolInputContext {
  readonly controlGroup: string;
  readonly hasJointLimits?: boolean;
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
const implicitTarget = z.object({}).strict();
const namedTarget = z.object({ control_group: z.string() }).strict();

function convertModelArgumentsToServerUnits(value: unknown): unknown {
  if (Array.isArray(value))
    return value.map(convertModelArgumentsToServerUnits);
  if (typeof value !== "object" || value === null) return value;
  const converted: Record<string, unknown> = {};
  function scaleModelInputNumbers(
    value: unknown,
    modelUnitsPerServerUnit: number,
  ): unknown {
    if (Array.isArray(value))
      return value.map((item) =>
        scaleModelInputNumbers(item, modelUnitsPerServerUnit),
      );
    return typeof value === "number" ? value / modelUnitsPerServerUnit : value;
  }
  for (const [key, item] of Object.entries(value)) {
    if (robotToolInputUnits.some((unit) => unit.server_field === key))
      throw new Error(`Use explicit model units for ${key}`);
    const unit = robotToolInputUnits.find((unit) => unit.model_field === key);
    if (unit !== undefined) {
      converted[unit.server_field] = scaleModelInputNumbers(
        item,
        unit.model_units_per_server_unit,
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

const movementKinds = {
  joints: "joints",
  position: "pose",
  forward_meters: "planar",
  scalar: "scalar",
  binary: "binary",
} satisfies Record<string, JobAction>;

function addMovementKind(value: unknown): unknown {
  if (typeof value !== "object" || value === null || Array.isArray(value))
    return value;
  if ("kind" in value) return addMovementOrientationKind(value);
  const kind = Object.entries(movementKinds).find(([key]) => key in value)?.[1];
  return addMovementOrientationKind(
    kind === undefined ? value : { ...value, kind },
  );
}

function toolControlGroup(
  tool: "preview_pose" | "rehome" | "stop",
  args: Record<string, unknown>,
  context: ToolInputContext,
): string {
  const explicit = requiresControlGroup(context.jobScope, tool);
  const controlGroup = explicit
    ? namedTarget.parse(args).control_group
    : context.controlGroup;
  if (!explicit) implicitTarget.parse(args);
  const target = jobTargetFor(
    context.jobScope,
    context.jobActions,
    controlGroup,
  );
  if (!target.tools[tool])
    throw new Error(`${tool} is not available for ${controlGroup}`);
  return controlGroup;
}

function parseJobAction(
  rawAction: unknown,
  grouped: boolean,
  controlGroup: string,
  context: ToolInputContext,
): Exclude<z.infer<typeof controlGroupCommandSchema>, { kind: "rehome" }> {
  const raw = argumentsObject.parse(rawAction);
  const action = controlGroupCommandSchema.parse({
    ...raw,
    kind: raw["kind"] ?? ("goal" in raw ? "move" : "gripper"),
    ...(Array.isArray(raw["waypoints"])
      ? {
          waypoints: raw["waypoints"].map((value: unknown) => {
            const point = argumentsObject.parse(value);
            return { ...point, at: addMovementKind(point["at"]) };
          }),
        }
      : {}),
    ...("goal" in raw ? { goal: addMovementKind(raw["goal"]) } : {}),
  });
  if (action.kind === "rehome")
    throw new Error("Use the dedicated rehome tool to restore the saved pose");
  const {
    actions,
    jointNames,
    commandSpace,
    supportsPlannedMoves,
    supportsGroupedMoves,
  } = jobTargetFor(context.jobScope, context.jobActions, controlGroup);
  if (
    !actions.has("gripper") &&
    (action.gripper_opening != null ||
      (action.kind === "move" &&
        action.waypoints.some((point) => point.gripper_opening != null)))
  )
    throw new Error(`Gripper motion is not available for ${controlGroup}`);
  if (grouped && !supportsGroupedMoves)
    throw new Error(
      `Grouped motion requires planned joint motion for ${controlGroup}`,
    );
  if (action.kind === "gripper") return action;
  const direct = isDirectGoal(action.goal.kind);
  if (
    direct &&
    (context.hasJointLimits ||
      action.max_joint_speed != null ||
      action.gripper_opening != null)
  )
    throw new Error(
      `This goal for ${controlGroup} cannot include joint limits or a gripper opening`,
    );
  if (
    (grouped || direct || !supportsPlannedMoves) &&
    (action.waypoints.length > 0 ||
      action.at_seconds != null ||
      action.max_joint_acceleration != null ||
      action.max_joint_jerk != null)
  )
    throw new Error(
      `Waypoints, timing, acceleration and jerk require a single-group planned move for ${controlGroup}`,
    );
  if (action.waypoints.some(({ at }) => isDirectGoal(at.kind)))
    throw new Error(
      `A waypoint for ${controlGroup} requires a joint or pose goal`,
    );
  if (action.goal.kind === "planar" && commandSpace?.kind === "planar") {
    const { forward_meters, left_meters, yaw_radians } = action.goal;
    if (
      commandSpace.motion === "straight_or_turn" &&
      (left_meters !== 0 || (forward_meters !== 0 && yaw_radians !== 0))
    )
      throw new Error(
        `Drive straight or turn in place per step for ${controlGroup}. Sideways travel is unavailable.`,
      );
    if (
      Math.hypot(forward_meters, left_meters) >
        commandSpace.max_translation_meters ||
      Math.abs(yaw_radians) > commandSpace.max_yaw_radians
    )
      throw new Error(
        `Planar goal exceeds the configured limits for ${controlGroup}`,
      );
  }
  for (const goal of [
    action.goal,
    ...action.waypoints.map((point) => point.at),
  ]) {
    if (!actions.has(goal.kind))
      throw new Error(
        `${goal.kind} motion is not available for ${controlGroup}`,
      );
    if (
      goal.kind === "joints" &&
      jointNames !== undefined &&
      goal.joints.length !== jointNames.length
    )
      throw new Error(
        `Control group ${controlGroup} expects one angle per joint (${jointNames.join(", ")})`,
      );
  }
  return action;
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
    return match(toolName)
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
            const entries = Object.entries(controlGroupActions);
            if (entries.length === 0)
              throw new Error("A step needs at least one control group");
            return {
              control_groups: Object.fromEntries(
                entries.map(([name, rawAction]) => [
                  name,
                  parseJobAction(rawAction, entries.length > 1, name, context),
                ]),
              ),
            };
          }),
        });
        return { kind: "run_job", call, job, purpose: input.purpose };
      })
      .with("preview_pose", () => {
        const { poses: candidates, ...selection } = args;
        const poses = z
          .array(
            z
              .object({
                pose: z.unknown(),
              })
              .strict(),
          )
          .min(1)
          .parse(candidates);
        const controlGroup = toolControlGroup(
          "preview_pose",
          selection,
          context,
        );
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
      .with("stop", "rehome", (kind) => {
        const controlGroup = toolControlGroup(kind, args, context);
        return { kind, call, controlGroup };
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

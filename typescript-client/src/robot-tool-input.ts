import { match } from "ts-pattern";
import { z } from "zod";
import {
  armCommandSchema,
  clientMessageSchema,
  posePreviewBatchRequestSchema,
  posePreviewCandidateSchema,
} from "./generated/api-schemas.js";
import {
  armMotionCommands,
  armPowerCommands,
} from "./generated/arm-commands.js";
import { robotToolInputUnits } from "./generated/robot-tools.js";
import type { RobotToolCall } from "./robot-tool-types.js";
import type { RobotCommand } from "./server-types.js";
import type { JobAction, JobScope, RobotToolName } from "./tool-catalog.js";

interface ToolInputContext {
  readonly arm: string;
  readonly jobScope: JobScope;
  readonly jobActions: ReadonlySet<JobAction>;
  readonly availableToolNames: ReadonlyMap<string, RobotToolName>;
  readonly revisions?: Readonly<Record<string, number>>;
}

type ClientMessage = z.infer<typeof clientMessageSchema>;
type PreparedMessage =
  | Extract<ClientMessage, { kind: "command" | "move_arms" }>
  | (Extract<ClientMessage, { kind: "start_job" }> & { purpose: string });
type ParsedRobotToolCall =
  | {
      readonly kind: "message";
      readonly call: RobotToolCall;
      readonly message: PreparedMessage;
    }
  | {
      readonly kind: "preview";
      readonly call: RobotToolCall;
      readonly arm: string;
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
      readonly arm: string;
    }
  | { readonly kind: "describe_robot"; readonly call: RobotToolCall }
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
const gripperArguments = z
  .object({
    arm: z.string(),
    opening: z.number(),
    max_joint_speed: z.number().nullish(),
  })
  .strict();
const runJobArguments = z
  .object({
    steps: z.array(z.unknown()).min(1),
    purpose: z.string().trim().min(1),
  })
  .strict();
const stopArguments = z.object({}).strict();

function clientMessage(input: unknown) {
  return clientMessageSchema.parse(input);
}

function commandMessageForArm(arm: string) {
  const message = (command: RobotCommand, expectedRevision?: number) =>
    clientMessage({
      kind: "command",
      request_id: null,
      arm,
      command,
      expected_revision: expectedRevision ?? null,
    });
  return { ...armMotionCommands(message), ...armPowerCommands(message) };
}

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
      (key === "arms" || key === "goals") &&
      typeof item === "object" &&
      item !== null &&
      !Array.isArray(item)
    ) {
      converted[key] = Object.fromEntries(
        Object.entries(item).map(([arm, target]) => [
          arm,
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

function toolArm(
  args: Record<string, unknown>,
  context: ToolInputContext,
): string {
  return context.jobScope.kind === "single"
    ? context.arm
    : z.string().parse(args["arm"]);
}

// WHY: Scope the normalized operation so tool aliases cannot disagree about which arms they control.
function targetedArms(call: ParsedRobotToolCall): string[] {
  return match(call)
    .with({ kind: "preview" }, { kind: "rehome" }, ({ arm }) => [arm])
    .with({ kind: "message" }, ({ message }) =>
      match(message)
        .with({ kind: "command" }, ({ arm }) => [arm])
        .with({ kind: "move_arms" }, ({ command }) =>
          Object.keys(command.goals),
        )
        .with({ kind: "start_job" }, ({ job }) =>
          job.steps.flatMap(({ arms }) => Object.keys(arms)),
        )
        .exhaustive(),
    )
    .with(
      { kind: "observe_robot" },
      { kind: "describe_robot" },
      { kind: "invalid" },
      () => [],
    )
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
        const message = clientMessage({
          kind: "start_job",
          request_id: null,
          job: {
            steps: input.steps.map((step) => {
              const armActions =
                context.jobScope.kind === "single"
                  ? { [context.arm]: step }
                  : z.object({ arms: argumentsObject }).strict().parse(step)
                      .arms;
              if (Object.keys(armActions).length === 0)
                throw new Error("A step needs at least one arm");
              return {
                arms: Object.fromEntries(
                  Object.entries(armActions).map(([name, rawAction]) => {
                    const raw = argumentsObject.parse(rawAction);
                    const action = armCommandSchema.parse({
                      ...raw,
                      kind: raw["kind"] ?? ("goal" in raw ? "move" : "gripper"),
                      ...(Array.isArray(raw["waypoints"])
                        ? {
                            waypoints: raw["waypoints"].map(
                              (value: unknown) => {
                                const point = argumentsObject.parse(value);
                                return {
                                  ...point,
                                  at: addMovementKind(point["at"]),
                                };
                              },
                            ),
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
          },
          expected_revisions: context.revisions ?? {},
        });
        if (message.kind !== "start_job") throw new Error("Invalid job");
        return {
          kind: "message",
          call,
          message: { ...message, purpose: input.purpose },
        };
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
        const arm = toolArm(args, context);
        if (
          Object.keys(args).some(
            (key) =>
              key !== "poses" &&
              !(key === "arm" && context.jobScope.kind === "named"),
          )
        )
          throw new Error("Unexpected preview arguments");
        const request = posePreviewBatchRequestSchema
          .omit({
            poses: true,
          })
          .parse({ arm });
        return {
          kind: "preview",
          call,
          arm: request.arm,
          poses: poses.map((candidate) =>
            posePreviewCandidateSchema.omit({ id: true }).parse({
              pose: addMovementOrientationKind(candidate.pose),
            }),
          ),
        };
      })
      .with("move_arms", () => {
        const message = clientMessage({
          kind: "move_arms",
          request_id: null,
          command: {
            ...args,
            goals:
              typeof args["goals"] === "object" && args["goals"] !== null
                ? Object.fromEntries(
                    Object.entries(args["goals"]).map(([name, target]) => [
                      name,
                      addMovementKind(target),
                    ]),
                  )
                : args["goals"],
          },
          expected_revisions: context.revisions ?? {},
        });
        if (message.kind !== "move_arms") throw new Error("Invalid group move");
        return { kind: "message", call, message };
      })
      .with("set_arm_gripper", () => {
        const input = gripperArguments.parse(args);
        const { arm } = input;
        const message = commandMessageForArm(arm).setGripper(
          input.opening,
          input.max_joint_speed ?? undefined,
          context.revisions?.[arm],
        );
        if (message.kind !== "command")
          throw new Error("Invalid gripper command");
        return { kind: "message", call, message };
      })
      .with("stop", () => {
        const arm = toolArm(args, context);
        if (context.jobScope.kind === "single") stopArguments.parse(args);
        else z.object({ arm: z.string() }).strict().parse(args);
        const message = commandMessageForArm(arm).stop();
        if (message.kind !== "command") throw new Error("Invalid stop command");
        return { kind: "message", call, message };
      })
      .with("rehome", () => {
        stopArguments.parse(args);
        return { kind: "rehome", call, arm: context.arm };
      })
      .with("describe_robot", () => {
        stopArguments.parse(args);
        return { kind: "describe_robot", call };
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
      const unselectedArm = targetedArms(parsed).find(
        (arm) => !scope.arms.includes(arm),
      );
      if (unselectedArm !== undefined)
        throw new Error(`Arm ${unselectedArm} is not available in this job`);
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

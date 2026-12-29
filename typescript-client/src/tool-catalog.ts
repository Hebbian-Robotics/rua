import { z } from "zod";
import type { RobotControlGroupCapabilitiesSchemaType } from "./generated/api-schemas.js";
import {
  defaultToolNames,
  jobActionNames,
  robotToolSpecifications,
} from "./generated/robot-tools.js";
import { modelUnitsPerServerUnit } from "./units.js";

export type JobAction = (typeof jobActionNames)[number];

export function isDirectGoal(action: JobAction): boolean {
  return action === "planar" || action === "scalar" || action === "binary";
}

/** The selected group's entry from `describeRobot().control_groups` and any model restrictions. */
export interface JobTarget {
  readonly capabilities: RobotControlGroupCapabilitiesSchemaType;
  /** Restrict this target further, in addition to global job action filters. */
  readonly actions?: readonly JobAction[];
}
export type JobScope =
  | { readonly kind: "single"; readonly target?: JobTarget }
  | {
      readonly kind: "named";
      readonly controlGroups: readonly string[];
      readonly targets?: Readonly<Record<string, JobTarget>>;
    };
export type RobotToolName = (typeof robotToolSpecifications)[number]["name"];
export interface RobotToolCatalogConfiguration {
  readonly jobActions?: readonly JobAction[];
  readonly jobScope?: JobScope;
  readonly tools?: readonly RobotToolName[];
}

type JsonValue = string | number | boolean | null | JsonValue[] | JsonObject;
type JsonObject = { [key: string]: JsonValue };
const jsonObjectSchema = z.record(z.string(), z.json());

function schemaObject(value: JsonValue | undefined): JsonObject {
  if (value === null || typeof value !== "object" || Array.isArray(value))
    throw new Error("Expected a generated schema object");
  return value;
}

/** Resolve the same per-group permissions for tool schemas and submitted calls. */
export function jobTargetFor(
  scope: JobScope,
  jobActions: ReadonlySet<JobAction>,
  controlGroup?: string,
) {
  let target: JobTarget | undefined;
  if (scope.kind === "single") target = scope.target;
  else {
    if (
      controlGroup === undefined ||
      !scope.controlGroups.includes(controlGroup)
    )
      throw new Error(
        `Control group ${controlGroup} is not available in this job`,
      );
    if (scope.targets !== undefined) {
      if (!Object.hasOwn(scope.targets, controlGroup))
        throw new Error(
          `Missing capabilities for control group ${controlGroup}`,
        );
      target = scope.targets[controlGroup];
    }
  }
  const capabilities = target?.capabilities;
  const commandSpace = capabilities?.command_space;
  const supported = {
    planar: capabilities === undefined || commandSpace?.kind === "planar",
    scalar: capabilities === undefined || commandSpace?.kind === "scalar",
    binary: capabilities === undefined || commandSpace?.kind === "binary",
    pose: capabilities === undefined || capabilities.supports_pose_moves,
    joints: capabilities === undefined || capabilities.supports_joint_moves,
    gripper:
      capabilities === undefined ||
      capabilities.gripper_access === "commandable",
  } satisfies Record<JobAction, boolean>;
  const actions = new Set(
    [...jobActions].filter(
      (action) =>
        supported[action] && (target?.actions?.includes(action) ?? true),
    ),
  );
  if (
    actions.has("joints") &&
    capabilities !== undefined &&
    (capabilities.joint_count === 0 ||
      capabilities.joint_names.length !== capabilities.joint_count)
  )
    throw new Error("The server reported an inconsistent joint count");
  return {
    actions,
    jointNames: capabilities?.joint_names,
    commandSpace,
    hasGoal: [...actions].some((action) => action !== "gripper"),
    supportsGroupedMoves: supported.joints || commandSpace != null,
    supportsPlannedMoves:
      supported.joints && (actions.has("pose") || actions.has("joints")),
    tools: {
      run_job: actions.size > 0,
      preview_pose: supported.pose,
      rehome: supported.joints,
      stop: Object.values(supported).some(Boolean),
      observe_robot: true,
    } satisfies Record<RobotToolName, boolean>,
  };
}

export function requiresControlGroup(
  scope: JobScope,
  name: RobotToolName,
): boolean {
  return (
    scope.kind === "named" &&
    (name === "preview_pose" || name === "stop" || name === "rehome")
  );
}

function jobDescription(
  targets: readonly ReturnType<typeof jobTargetFor>[],
  scope: JobScope,
): string {
  const hasMotion = targets.some(({ hasGoal }) => hasGoal);
  const planned = targets.filter((target) => target.supportsPlannedMoves);
  let description = "Run steps in order, waiting for each to finish. ";
  if (!hasMotion)
    return `${description}A refusal or incomplete action ends the job; earlier steps may already have run. Contact does not confirm a grasp.`;
  if (planned.length > 0) {
    description +=
      "A move passes through waypoints and settles at its goal. Waypoints must pass through without stopping; make a required stop a goal in a separate step. ";
    if (scope.kind === "named")
      description +=
        "Waypoints, timing, and per-move acceleration or jerk require a single-group step. ";
    if (planned.some(({ actions }) => actions.has("gripper")))
      description += "A waypoint gripper_opening starts at that crossing. ";
  }
  if (targets.some(({ actions }) => [...actions].some(isDirectGoal)))
    description +=
      "Planar, scalar and binary goals take no waypoints, timing, joint limits or gripper opening. ";
  return `${description}A refusal, incomplete move, or limited goal ends the job; earlier steps may already have run.`;
}

function jobActionSchema(
  template: JsonObject,
  {
    actions,
    commandSpace,
    hasGoal,
    jointNames,
    supportsPlannedMoves,
  }: ReturnType<typeof jobTargetFor>,
): JsonObject {
  const action = structuredClone(template);
  const properties = schemaObject(action["properties"]);
  // WHY: The generated command description also lists actions outside the model's scope.
  delete action["description"];
  if (hasGoal) {
    const selectConfigurations = (goal: JsonObject) => {
      const variants = Array.isArray(goal["oneOf"]) ? goal["oneOf"] : [goal];
      const available = variants.filter((variant) => {
        const movementProperties = schemaObject(
          schemaObject(variant)["properties"],
        );
        if ("position_mm" in movementProperties) return actions.has("pose");
        if ("scalar" in movementProperties) return actions.has("scalar");
        if ("binary" in movementProperties) return actions.has("binary");
        if ("forward_mm" in movementProperties) {
          if (commandSpace?.kind === "planar") {
            const distance =
              commandSpace.max_translation_meters *
              modelUnitsPerServerUnit("forward_mm");
            const yaw =
              commandSpace.max_yaw_radians *
              modelUnitsPerServerUnit("yaw_degrees");
            for (const [field, limit] of [
              ["forward_mm", distance],
              ["left_mm", distance],
              ["yaw_degrees", yaw],
            ] as const) {
              const numeric = schemaObject(movementProperties[field]);
              numeric["minimum"] = -limit;
              numeric["maximum"] = limit;
            }
            const planar = schemaObject(variant);
            if (commandSpace.motion === "straight_or_turn") {
              movementProperties["left_mm"] = { type: "number", const: 0 };
              planar["anyOf"] = [
                { properties: { forward_mm: { const: 0 } } },
                { properties: { yaw_degrees: { const: 0 } } },
              ];
              planar["description"] =
                "Drive straight forward or backward, or turn in place. Use separate steps. Set left_mm to zero.";
            } else {
              planar["description"] =
                `Translate at most ${distance} mm in total in the starting chassis frame.`;
            }
          }
          return actions.has("planar");
        }
        if (!("joints_degrees" in movementProperties)) return false;
        if (jointNames !== undefined) {
          const angles = schemaObject(movementProperties["joints_degrees"]);
          angles["minItems"] = jointNames.length;
          angles["maxItems"] = jointNames.length;
          angles["description"] =
            `Use absolute angles in degrees in the listed joint order (${jointNames.join(", ")}).`;
        }
        return actions.has("joints");
      });
      return available.length === 1
        ? (available[0] ?? {})
        : { oneOf: available };
    };
    properties["goal"] = selectConfigurations(schemaObject(properties["goal"]));
    if (supportsPlannedMoves) {
      const point = schemaObject(
        schemaObject(schemaObject(properties["waypoints"])["items"])[
          "properties"
        ],
      );
      point["at"] = selectConfigurations(schemaObject(point["at"]));
      if (!actions.has("gripper")) delete point["gripper_opening"];
    }
  } else {
    delete properties["goal"];
  }
  if ([...actions].every(isDirectGoal))
    delete properties["max_joint_speed_degrees_per_second"];
  if (!supportsPlannedMoves) {
    delete properties["waypoints"];
    delete properties["at_seconds"];
    delete properties["max_joint_acceleration_degrees_per_second_squared"];
    delete properties["max_joint_jerk_degrees_per_second_cubed"];
  }
  if (!actions.has("gripper")) delete properties["gripper_opening"];
  const requirements = action["anyOf"];
  if (Array.isArray(requirements))
    action["anyOf"] = requirements.filter((requirement) => {
      const required = schemaObject(requirement)["required"];
      return (
        Array.isArray(required) &&
        required.every((name) => typeof name === "string" && name in properties)
      );
    });
  return action;
}

/** The Rust catalog owns field definitions; composition selects their availability. */
export function createRobotToolCatalog(
  configuration: RobotToolCatalogConfiguration = {},
) {
  const configuredActions = new Set(configuration.jobActions ?? jobActionNames);
  if ([...configuredActions].some((action) => !jobActionNames.includes(action)))
    throw new Error("Unknown job action");
  const jobScope = structuredClone<JobScope>(
    configuration.jobScope ?? { kind: "single" },
  );
  const requestedToolNames = configuration.tools ?? defaultToolNames;
  const toolNames = new Set(requestedToolNames);
  if (toolNames.size !== requestedToolNames.length)
    throw new Error("A tool appears more than once");
  if (
    jobScope.kind === "named" &&
    (jobScope.controlGroups.length === 0 ||
      jobScope.controlGroups.some(
        (controlGroup) => controlGroup.length === 0,
      ) ||
      new Set(jobScope.controlGroups).size !== jobScope.controlGroups.length)
  )
    throw new Error("Control group names must be nonempty and unique");
  const singleTarget =
    jobScope.kind === "single"
      ? jobTargetFor(jobScope, configuredActions)
      : undefined;
  const namedTargets =
    jobScope.kind === "named"
      ? jobScope.controlGroups.map((name) => ({
          name,
          ...jobTargetFor(jobScope, configuredActions, name),
        }))
      : [];
  const targets = singleTarget ? [singleTarget] : namedTargets;
  if (toolNames.has("run_job")) {
    if (singleTarget && !singleTarget.tools.run_job)
      throw new Error(
        "The selected control group has no available job actions",
      );
    const unavailable = namedTargets.find((target) => !target.tools.run_job);
    if (unavailable)
      throw new Error(
        `Control group ${unavailable.name} has no available job actions`,
      );
  }
  const jobActions = new Set(targets.flatMap(({ actions }) => [...actions]));
  const specificationsByName = new Map(
    robotToolSpecifications.map((tool) => [tool.name, tool]),
  );
  const tools = [...toolNames].flatMap((name) => {
    const tool = specificationsByName.get(name);
    if (tool === undefined)
      throw new Error("Unknown tool in catalog configuration");
    if (!targets.some((target) => target.tools[name])) return [];
    const parameters = jsonObjectSchema.parse(tool.parameters);
    if (tool.name === "run_job") {
      const steps = schemaObject(
        schemaObject(parameters["properties"])["steps"],
      );
      const template = schemaObject(steps["items"]);
      if (singleTarget) {
        steps["items"] = jobActionSchema(template, singleTarget);
      } else {
        steps["items"] = {
          type: "object",
          additionalProperties: false,
          required: ["control_groups"],
          properties: {
            control_groups: {
              type: "object",
              additionalProperties: false,
              minProperties: 1,
              properties: Object.fromEntries(
                namedTargets.map((target) => [
                  target.name,
                  jobActionSchema(template, target),
                ]),
              ),
            },
          },
        };
      }
    }
    if (requiresControlGroup(jobScope, name)) {
      const properties = schemaObject(parameters["properties"]);
      properties["control_group"] = {
        type: "string",
        enum: namedTargets
          .filter((target) => target.tools[name])
          .map((target) => target.name),
      };
      const required = parameters["required"];
      parameters["required"] = [
        ...new Set([
          ...(Array.isArray(required) ? required : []),
          "control_group",
        ]),
      ];
    }
    return [
      {
        ...tool,
        description:
          tool.name === "run_job"
            ? jobDescription(targets, jobScope)
            : tool.description,
        name,
        parameters,
      },
    ];
  });
  const capabilities = robotToolCapabilities({
    tools: tools.map(({ name }) => name),
    jobActions: [...jobActions],
    jobScope,
  });
  return { tools, jobActions, jobScope, capabilities };
}

export type RobotToolCapability =
  | {
      readonly name: "run_job";
      readonly scope: JobScope;
      readonly actions: readonly JobAction[];
    }
  | { readonly name: Exclude<RobotToolName, "run_job"> };
export type ToolTransformation = (
  capabilities: readonly RobotToolCapability[],
) => readonly RobotToolCapability[];

function robotToolCapabilities(
  configuration: RobotToolCatalogConfiguration = {},
): readonly RobotToolCapability[] {
  const scope: JobScope = configuration.jobScope ?? {
    kind: "single",
  };
  return (configuration.tools ?? defaultToolNames).map(
    (name): RobotToolCapability =>
      name === "run_job"
        ? {
            name,
            scope: structuredClone(scope),
            actions: [...(configuration.jobActions ?? jobActionNames)],
          }
        : { name },
  );
}

/** Start from the complete available set when replacing the default mapping. */
export function allRobotToolCapabilities(): readonly RobotToolCapability[] {
  return robotToolCapabilities({
    tools: robotToolSpecifications.map((tool) => tool.name),
  });
}

export const defaultRobotToolMapping: ToolTransformation = (capabilities) =>
  capabilities.filter((tool) =>
    defaultToolNames.some((name) => name === tool.name),
  );

/** Filter typed job actions before deriving either schemas or runtime permissions. */
export function filterJobActions(
  keep: (action: JobAction) => boolean,
): ToolTransformation {
  return (capabilities) =>
    capabilities.map((tool) =>
      tool.name === "run_job"
        ? { ...tool, actions: tool.actions.filter(keep) }
        : tool,
    );
}

export function configurationFromCapabilities(
  capabilities: readonly RobotToolCapability[],
  fallbackScope: JobScope = { kind: "single" },
): Required<RobotToolCatalogConfiguration> {
  const sequence = capabilities.find((tool) => tool.name === "run_job");
  const names = capabilities.map((tool) => tool.name);
  if (new Set(names).size !== names.length)
    throw new Error("A tool appears more than once");
  return {
    tools: names,
    jobActions: sequence?.actions ?? [],
    jobScope: sequence?.scope ?? fallbackScope,
  };
}

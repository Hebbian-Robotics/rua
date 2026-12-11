import { z } from "zod";
import { robotToolSpecifications } from "./generated/robot-tools.js";

export type JobAction = "pose" | "joints" | "gripper";
export type JobScope =
  | { readonly kind: "single" }
  | { readonly kind: "named"; readonly arms: readonly string[] };
export type RobotToolName =
  | "describe_robot"
  | "run_job"
  | "preview_pose"
  | "move_arms"
  | "set_arm_gripper"
  | "rehome"
  | "stop"
  | "observe_robot";
export interface RobotToolCatalogConfiguration {
  readonly jobActions?: readonly JobAction[];
  readonly jobScope?: JobScope;
  readonly tools?: readonly RobotToolName[];
}

type JsonValue = string | number | boolean | null | JsonValue[] | JsonObject;
type JsonObject = { [key: string]: JsonValue };
const jsonObjectSchema = z.record(z.string(), z.json());
const defaultToolNames: readonly RobotToolName[] = [
  "run_job",
  "preview_pose",
  "stop",
  "observe_robot",
];

function schemaObject(value: JsonValue | undefined): JsonObject {
  if (value === null || typeof value !== "object" || Array.isArray(value))
    throw new Error("Expected a generated schema object");
  return value;
}

function jobDescription(
  actions: ReadonlySet<JobAction>,
  scope: JobScope,
): string {
  const hasMotion = actions.has("pose") || actions.has("joints");
  const hasGripper = actions.has("gripper");
  let description = "Run steps in order, waiting for each to finish. ";
  if (!hasMotion)
    return `${description}A refusal or incomplete action ends the job; earlier steps may already have run. Contact does not confirm a grasp.`;
  description +=
    "A move passes through waypoints and settles at its goal. Waypoints must pass through without stopping; make a required stop a goal in a separate step. ";
  if (scope.kind === "named")
    description +=
      "Waypoints, timing, and per-move acceleration or jerk require a single-arm step. ";
  if (hasGripper)
    description += "A waypoint gripper_opening starts at that crossing. ";
  return `${description}A refusal, incomplete move, or limited goal ends the job; earlier steps may already have run.`;
}

/** The Rust catalog owns field definitions; composition selects their availability. */
export function createRobotToolCatalog(
  configuration: RobotToolCatalogConfiguration = {},
) {
  const defaults = configurationFromCapabilities(
    defaultRobotToolMapping(allRobotToolCapabilities()),
  );
  const jobActions = new Set(
    configuration.jobActions ?? defaults.jobActions ?? [],
  );
  if (
    [...jobActions].some(
      (action) => !["pose", "joints", "gripper"].includes(action),
    )
  )
    throw new Error("Unknown job action");
  const requestedScope = configuration.jobScope ??
    defaults.jobScope ?? { kind: "single" };
  const jobScope: JobScope =
    requestedScope.kind === "named"
      ? { kind: "named", arms: [...requestedScope.arms] }
      : { kind: "single" };
  const requestedToolNames = configuration.tools ?? defaults.tools;
  const toolNames = new Set(requestedToolNames);
  if (toolNames.size !== requestedToolNames.length)
    throw new Error("A tool appears more than once");
  if (toolNames.has("run_job") && jobActions.size === 0)
    throw new Error("A job needs at least one available action");
  if (
    jobScope.kind === "named" &&
    (jobScope.arms.length === 0 ||
      jobScope.arms.some((arm) => arm.length === 0) ||
      new Set(jobScope.arms).size !== jobScope.arms.length)
  )
    throw new Error("Named-arm jobs need a nonempty set of unique arm names");
  const specificationsByName = new Map(
    robotToolSpecifications.map((tool) => [tool.name, tool]),
  );
  const tools = [...toolNames].map((name) => {
    const tool = specificationsByName.get(name);
    if (tool === undefined)
      throw new Error("Unknown tool in catalog configuration");
    const parameters = jsonObjectSchema.parse(tool.parameters);
    if (tool.name === "run_job") {
      const steps = schemaObject(
        schemaObject(parameters["properties"])["steps"],
      );
      const action = schemaObject(steps["items"]);
      const properties = schemaObject(action["properties"]);
      if (jobActions.has("pose") || jobActions.has("joints")) {
        const selectConfigurations = (goal: JsonObject) => {
          const variants = Array.isArray(goal["oneOf"])
            ? goal["oneOf"]
            : [goal];
          const available = variants.filter((variant) => {
            const movementProperties = schemaObject(
              schemaObject(variant)["properties"],
            );
            return jobActions.has(
              "joints_degrees" in movementProperties ? "joints" : "pose",
            );
          });
          return available.length === 1
            ? (available[0] ?? {})
            : { oneOf: available };
        };
        properties["goal"] = selectConfigurations(
          schemaObject(properties["goal"]),
        );
        const point = schemaObject(
          schemaObject(schemaObject(properties["waypoints"])["items"])[
            "properties"
          ],
        );
        point["at"] = selectConfigurations(schemaObject(point["at"]));
        if (!jobActions.has("gripper")) delete point["gripper_opening"];
      } else {
        delete properties["goal"];
        delete properties["waypoints"];
      }
      if (!jobActions.has("gripper")) delete properties["gripper_opening"];
      const requirements = action["anyOf"];
      if (Array.isArray(requirements))
        action["anyOf"] = requirements.filter((requirement: unknown) => {
          if (
            requirement === null ||
            typeof requirement !== "object" ||
            !("required" in requirement)
          )
            return false;
          const required = requirement.required;
          return (
            Array.isArray(required) &&
            required.every(
              (name: unknown) => typeof name === "string" && name in properties,
            )
          );
        });
      if (jobScope.kind === "named") {
        steps["items"] = {
          type: "object",
          additionalProperties: false,
          required: ["arms"],
          properties: {
            arms: {
              type: "object",
              additionalProperties: false,
              minProperties: 1,
              properties: Object.fromEntries(
                jobScope.arms.map((arm) => [arm, action]),
              ),
            },
          },
        };
      }
    }
    if (jobScope.kind === "named") {
      const properties = schemaObject(parameters["properties"]);
      if (tool.name === "move_arms") {
        const goals = schemaObject(properties["goals"]);
        const goal = schemaObject(goals["additionalProperties"]);
        goals["properties"] = Object.fromEntries(
          jobScope.arms.map((arm) => [arm, goal]),
        );
        goals["additionalProperties"] = false;
      }
      if (
        tool.name === "preview_pose" ||
        tool.name === "stop" ||
        tool.name === "set_arm_gripper"
      ) {
        properties["arm"] = { type: "string", enum: [...jobScope.arms] };
        const required = parameters["required"];
        parameters["required"] = [
          ...new Set([...(Array.isArray(required) ? required : []), "arm"]),
        ];
      }
    }
    return {
      ...tool,
      description:
        tool.name === "run_job"
          ? jobDescription(jobActions, jobScope)
          : tool.description,
      name,
      parameters,
    };
  });
  const capabilities = robotToolCapabilities({
    tools: [...toolNames],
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
            actions: [
              ...(configuration.jobActions ?? ["pose", "joints", "gripper"]),
            ],
          }
        : { name },
  );
}

/** Start from the complete available set when replacing the default mapping. */
export function allRobotToolCapabilities(): readonly RobotToolCapability[] {
  return robotToolCapabilities({
    tools: robotToolSpecifications.map((tool) => tool.name as RobotToolName),
  });
}

export const defaultRobotToolMapping: ToolTransformation = (capabilities) =>
  capabilities.filter((tool) => defaultToolNames.includes(tool.name));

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
): Required<RobotToolCatalogConfiguration> {
  const sequence = capabilities.find((tool) => tool.name === "run_job");
  const names = capabilities.map((tool) => tool.name);
  if (new Set(names).size !== names.length)
    throw new Error("A tool appears more than once");
  return {
    tools: names,
    jobActions: sequence?.actions ?? [],
    jobScope: sequence?.scope ?? { kind: "single" },
  };
}

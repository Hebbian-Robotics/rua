import { readFileSync } from "node:fs";
import { expect, test, vi } from "vitest";
import {
  allRobotToolCapabilities,
  angularDegrees,
  angularRadians,
  createRobotToolCatalog,
  createRobotTools,
  createRuaClient,
  filterJobActions,
  jointRadians,
  positionMetres,
} from "../src/index.js";
import { parseRobotToolCall } from "../src/robot-tool-input.js";
import { stubMotionJob } from "./server-fakes.js";

const connection = createRuaClient("http://localhost");
const robot = createRobotTools({
  tools: ["run_job", "preview_pose", "rehome", "stop", "observe_robot"],
  connection,
  controlGroup: "follower",
});

test("rehome is the only opt-in capability in the robot tool catalog", () => {
  const defaults = createRobotToolCatalog().tools.map(({ name }) => name);
  expect(
    allRobotToolCapabilities().filter(({ name }) => !defaults.includes(name)),
  ).toEqual([{ name: "rehome" }]);
});

test("public SDK units produce the same server inputs", () => {
  expect(positionMetres([200, -100, 50], "mm")).toEqual([0.2, -0.1, 0.05]);
  expect(positionMetres([0.2, -0.1, 0.05], "m")).toEqual([0.2, -0.1, 0.05]);
  expect(angularRadians(90, "deg")).toBeCloseTo(Math.PI / 2);
  expect(angularDegrees(Math.PI / 2, "rad")).toBeCloseTo(90);
  expect(jointRadians([90, -180], "deg")).toEqual([Math.PI / 2, -Math.PI]);
});

function jobContext(
  catalog: ReturnType<typeof createRobotToolCatalog>,
  controlGroup: string,
) {
  return {
    controlGroup,
    jobScope: catalog.jobScope,
    jobActions: catalog.jobActions,
    availableToolNames: new Map(catalog.tools.map(({ name }) => [name, name])),
  };
}

function namedJobParser(context: ReturnType<typeof jobContext>) {
  return (controlGroups: Record<string, unknown>, hasJointLimits = false) =>
    parseRobotToolCall(
      {
        id: "move",
        name: "run_job",
        arguments: {
          purpose: "Check available actions",
          steps: [{ control_groups: controlGroups }],
        },
      },
      { ...context, hasJointLimits },
    );
}

test("named jobs require an explicit rehome target even without metadata", () => {
  const catalog = createRobotToolCatalog({
    tools: ["rehome"],
    jobScope: { kind: "named", controlGroups: ["left", "right"] },
  });
  const rehome = (args: Record<string, string>) =>
    parseRobotToolCall(
      { id: "home", name: "rehome", arguments: args },
      jobContext(catalog, "left"),
    );
  expect(rehome({ control_group: "right" })).toMatchObject({
    kind: "rehome",
    controlGroup: "right",
  });
  expect(rehome({}).kind).toBe("invalid");
  expect(rehome({ control_group: "other" }).kind).toBe("invalid");
});

test("named jobs reserve rehome and planned move options for groups with joint control", () => {
  const turntable = {
    joint_count: 1,
    joint_names: ["rotation"],
    supports_joint_moves: true,
    supports_pose_moves: false,
    gripper_access: null,
  };
  const catalog = createRobotToolCatalog({
    tools: ["run_job", "rehome"],
    jobScope: {
      kind: "named",
      controlGroups: ["policy", "turntable", "jaw"],
      targets: {
        turntable: { capabilities: turntable },
        policy: {
          capabilities: {
            ...turntable,
            supports_joint_moves: false,
            supports_pose_moves: true,
          },
        },
        jaw: {
          capabilities: {
            ...turntable,
            supports_joint_moves: false,
            gripper_access: "commandable",
          },
        },
      },
    },
  });
  const context = jobContext(catalog, "policy");
  const rehome = (controlGroup?: string) =>
    parseRobotToolCall(
      {
        id: "home",
        name: "rehome",
        arguments:
          controlGroup === undefined ? {} : { control_group: controlGroup },
      },
      context,
    );
  expect(
    catalog.tools.find((tool) => tool.name === "rehome")?.parameters,
  ).toMatchObject({
    required: ["control_group"],
    properties: { control_group: { enum: ["turntable"] } },
  });
  expect(rehome("turntable")).toMatchObject({
    kind: "rehome",
    controlGroup: "turntable",
  });
  for (const unavailable of [undefined, "jaw", "policy"])
    expect(rehome(unavailable).kind).toBe("invalid");

  const pose = {
    position_mm: [120, 0, 100],
    orientation: { quaternion: [0, 0, 0, 1] },
  };
  const runJob = namedJobParser(context);
  expect(runJob({ jaw: { gripper_opening: 0.5 } }).kind).toBe("run_job");
  expect(runJob({ jaw: { goal: pose } }).kind).toBe("invalid");
  expect(runJob({ policy: { goal: pose } }).kind).toBe("run_job");
  const rotation = { goal: { joints_degrees: [30] } };
  expect(runJob({ turntable: rotation, policy: { goal: pose } }).kind).toBe(
    "invalid",
  );
  for (const unsupported of [
    { waypoints: [{ at: pose }] },
    { at_seconds: 2 },
    { gripper_opening: 0.5 },
  ])
    expect(runJob({ policy: { goal: pose, ...unsupported } }).kind).toBe(
      "invalid",
    );
});

test("standard command spaces select their own goals and reject incompatible options", () => {
  const axis = {
    joint_count: 1,
    joint_names: ["position"],
    supports_joint_moves: false,
    supports_pose_moves: false,
    gripper_access: null,
  };
  const catalogFor = (motion: "holonomic" | "straight_or_turn") =>
    createRobotToolCatalog({
      tools: ["run_job", "rehome", "stop", "preview_pose"],
      jobScope: {
        kind: "named",
        controlGroups: ["base", "lift", "light"],
        targets: {
          base: {
            capabilities: {
              ...axis,
              joint_count: 3,
              joint_names: ["x", "y", "yaw"],
              command_space: {
                kind: "planar",
                motion,
                meters_per_radian: 0.1,
                max_translation_meters: 0.35,
                max_yaw_radians: Math.PI / 2,
              },
            },
          },
          lift: {
            capabilities: {
              ...axis,
              command_space: {
                kind: "scalar",
                zero_radians: 0,
                one_radians: 1,
              },
            },
          },
          light: {
            capabilities: {
              ...axis,
              command_space: { kind: "binary", off_radians: 0, on_radians: 1 },
            },
          },
        },
      },
    });
  const catalog = catalogFor("holonomic");
  expect(catalog.tools.map(({ name }) => name)).toEqual(["run_job", "stop"]);
  const schema = catalog.tools[0]?.parameters;
  expect(JSON.stringify(schema)).not.toMatch(
    /waypoints|joints_degrees|max_joint_speed|gripper_opening/,
  );
  expect(schema).toHaveProperty(
    "properties.steps.items.properties.control_groups.properties.base.properties.goal.properties.forward_mm.maximum",
    350,
  );
  const run = namedJobParser(jobContext(catalog, "base"));
  const drive = { forward_mm: 350, left_mm: 0, yaw_degrees: 90 };
  const restricted = catalogFor("straight_or_turn");
  const driveRover = namedJobParser(jobContext(restricted, "base"));
  expect(restricted.tools[0]?.parameters).toHaveProperty(
    "properties.steps.items.properties.control_groups.properties.base.properties.goal.properties.left_mm.const",
    0,
  );
  for (const [goal, kind] of [
    [{ ...drive, yaw_degrees: 0 }, "run_job"],
    [{ ...drive, forward_mm: 0 }, "run_job"],
    [{ ...drive, forward_mm: 0, left_mm: 1, yaw_degrees: 0 }, "invalid"],
    [drive, "invalid"],
  ] as const) {
    expect(driveRover({ base: { goal } }).kind).toBe(kind);
  }
  const valid = {
    base: { goal: drive },
    lift: { goal: { scalar: 0.5 } },
    light: { goal: { binary: false } },
  };
  expect(run(valid)).toMatchObject({
    kind: "run_job",
    job: {
      steps: [
        {
          control_groups: {
            base: {
              goal: {
                kind: "planar",
                forward_meters: 0.35,
                left_meters: 0,
                yaw_radians: Math.PI / 2,
              },
            },
            lift: { goal: { kind: "scalar", scalar: 0.5 } },
            light: { goal: { kind: "binary", binary: false } },
          },
        },
      ],
    },
  });
  expect(run(valid, true).kind).toBe("invalid");
  for (const invalid of [
    { base: { goal: { ...drive, left_mm: 1 } } },
    { base: { goal: { ...drive, yaw_degrees: 91 } } },
    { base: { goal: drive, max_joint_speed_degrees_per_second: 5 } },
    { lift: { goal: { scalar: -0.1 } } },
    { light: { goal: { scalar: 0.5 } } },
    { light: { goal: { binary: 1 } } },
    { light: { goal: { binary: false }, at_seconds: 2 } },
  ])
    expect(run(invalid).kind).toBe("invalid");
});

test("timing is available only to a move in its own step", () => {
  const catalog = createRobotToolCatalog({
    jobScope: { kind: "named", controlGroups: ["left", "right"] },
  });
  const run = namedJobParser(jobContext(catalog, "left"));
  const move = { goal: { joints_degrees: [30] } };
  const timed = { ...move, at_seconds: 1 };
  expect(run({ left: timed }).kind).toBe("run_job");
  expect(run({ left: move, right: move }).kind).toBe("run_job");
  expect(run({ left: move, right: timed }).kind).toBe("invalid");
});

test("timed sequences convert angles and retain waypoint and goal seconds", () => {
  const parsed = parseRobotToolCall(
    {
      id: "timed-move",
      name: "run_job",
      arguments: {
        purpose: "Check the commanded motion",
        steps: [
          {
            waypoints: [
              {
                at: { joints_degrees: [45, 0, 0] },
                at_seconds: 1.25,
              },
            ],
            goal: { joints_degrees: [90, 0, 0] },
            at_seconds: 2.5,
          },
        ],
      },
    },
    {
      controlGroup: "follower",
      jobScope: { kind: "single" },
      jobActions: new Set(["joints"]),
      availableToolNames: new Map([["run_job", "run_job"]]),
    },
  );
  expect(parsed).toMatchObject({
    kind: "run_job",
    purpose: "Check the commanded motion",
    job: {
      steps: [
        {
          control_groups: {
            follower: {
              waypoints: [
                {
                  at: { kind: "joints", joints: [Math.PI / 4, 0, 0] },
                  at_seconds: 1.25,
                },
              ],
              goal: { kind: "joints", joints: [Math.PI / 2, 0, 0] },
              at_seconds: 2.5,
            },
          },
        },
      ],
    },
  });
});

test("pose previews convert degree-based joint caps to server units", () => {
  const parsed = parseRobotToolCall(
    {
      id: "preview-caps",
      name: "preview_pose",
      arguments: {
        poses: [
          {
            pose: {
              position_mm: [200, 0, 100],
              max_joint_acceleration_degrees_per_second_squared: 90,
              max_joint_jerk_degrees_per_second_cubed: 180,
            },
          },
        ],
      },
    },
    {
      controlGroup: "follower",
      jobScope: { kind: "single" },
      jobActions: new Set(),
      availableToolNames: new Map([["preview_pose", "preview_pose"]]),
    },
  );
  expect(parsed).toMatchObject({
    kind: "preview",
    poses: [
      {
        pose: {
          position: [0.2, 0, 0.1],
          max_joint_acceleration: Math.PI / 2,
          max_joint_jerk: Math.PI,
        },
      },
    ],
  });
});

test("model tools return invalid inputs as errors to the model", async () => {
  const results = await robot.execute([
    {
      id: "1",
      name: "run_job",
      arguments: { purpose: "Check the commanded motion", steps: [] },
    },
    {
      id: "missing-purpose",
      name: "run_job",
      arguments: { steps: [{ gripper_opening: 0.5 }] },
    },
    {
      id: "blank-purpose",
      name: "run_job",
      arguments: { purpose: "  ", steps: [{ gripper_opening: 0.5 }] },
    },
    {
      id: "malformed-opening",
      name: "run_job",
      arguments: {
        purpose: "Check jaw motion",
        steps: [{ gripper_opening: "half" }],
      },
    },
    {
      id: "unknown",
      name: "fly",
      arguments: {},
    },
  ]);
  expect(results).toHaveLength(5);
  for (const result of results) {
    expect(result.isError).toBe(true);
    expect(result.text).toContain("Invalid input");
  }
  expect(results[3]?.text).toContain("gripper_opening");
  expect(results[4]?.text).toContain("fly");
});

test.each([
  { reason: "stale_revision", halt: false, interrupted: true },
  { reason: "interlocked", halt: false, interrupted: true },
  { reason: "faulted", halt: true, interrupted: false },
  { reason: "malformed", halt: false, interrupted: false },
] as const)(
  "classifies a $reason refusal for the model",
  async ({ reason, halt, interrupted }) => {
    const connection = createRuaClient("http://server");
    stubMotionJob(connection, () => ({
      status: "refused",
      reason,
      detail: "The server refused the command",
    }));
    const robot = createRobotTools({
      tools: ["run_job", "preview_pose", "rehome", "stop", "observe_robot"],
      connection,
      controlGroup: "follower",
    });
    try {
      const [stopped] = await robot.execute(
        [
          {
            id: "1",
            name: "rehome",
            arguments: {},
          },
        ],
        { follower: 3 },
      );
      expect(stopped).toMatchObject({
        isError: true,
        halt,
        interrupted,
        data: { reason },
      });
    } finally {
      robot.close();
      vi.restoreAllMocks();
    }
  },
);

test("model responses show readable units and preserve copyable orientations", async () => {
  const { modelResponse } = await import("../src/index.js");
  const fixtures = JSON.parse(
    readFileSync(
      new URL("../../tests/fixtures/model-response.json", import.meta.url),
      "utf8",
    ),
  ) as { input: unknown; expected: unknown }[];
  for (const fixture of fixtures)
    expect(modelResponse(fixture.input)).toEqual(fixture.expected);
});

test("concise views match the shared examples", async () => {
  const { conciseOutput, conciseResponse } = await import("../src/index.js");
  const fixtures = JSON.parse(
    readFileSync(
      new URL("../../tests/fixtures/model-concise.json", import.meta.url),
      "utf8",
    ),
  ) as {
    name: string;
    keep_server_context: boolean;
    input: unknown;
    concise: unknown;
    expected: unknown;
  }[];
  for (const fixture of fixtures) {
    const options = { keepServerContext: fixture.keep_server_context };
    expect(conciseOutput(fixture.input, options), fixture.name).toEqual(
      fixture.concise,
    );
    expect(conciseResponse(fixture.input, options), fixture.name).toEqual(
      fixture.expected,
    );
  }
});

test("single-group pose/gripper specialization hides and rejects joint targets and standalone actions", async () => {
  const original = createRobotTools({
    connection,
    controlGroup: "follower",
    descriptions: { preview_pose: "Preview poses before moving" },
  });
  const specialized = original
    .mapTools((capabilities) => capabilities.toReversed())
    .mapTools(filterJobActions((action) => action !== "joints"));
  expect(specialized.tools.map((tool) => tool.name)).toEqual([
    "observe_robot",
    "stop",
    "preview_pose",
    "run_job",
  ]);
  expect(
    JSON.stringify(
      original.tools.find((tool) => tool.name === "run_job")?.parameters,
    ),
  ).toContain("joints_degrees");
  expect(
    specialized.tools.find((tool) => tool.name === "preview_pose")?.description,
  ).toBe("Preview poses before moving");
  const schema = specialized.tools.find(
    (tool) => tool.name === "run_job",
  )?.parameters;
  expect(JSON.stringify(schema)).toContain("position_mm");
  expect(JSON.stringify(schema)).not.toContain("joints_degrees");
  expect(JSON.stringify(schema)).not.toContain('"control_groups"');
  const [hiddenJoint, standalone] = await specialized.execute([
    {
      id: "joint",
      name: "run_job",
      arguments: {
        purpose: "Check the commanded motion",
        steps: [{ goal: { joints_degrees: [0, 0, 0, 0, 0] } }],
      },
    },
    {
      id: "standalone",
      name: "rehome",
      arguments: {},
    },
  ]);
  expect(hiddenJoint?.isError).toBe(true);
  expect(hiddenJoint?.text).toContain("not available");
  expect(standalone?.isError).toBe(true);
  expect(standalone?.text).toContain("not available");
  specialized.close();
});

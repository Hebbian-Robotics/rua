import { readFileSync } from "node:fs";
import { expect, test, vi } from "vitest";
import {
  allRobotToolCapabilities,
  angularDegrees,
  angularRadians,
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
  control_group: "follower",
});

test("rehome is the only opt-in capability in the robot tool catalog", () => {
  expect(allRobotToolCapabilities().map((tool) => tool.name)).toEqual([
    "run_job",
    "preview_pose",
    "rehome",
    "stop",
    "observe_robot",
  ]);
});

test("public SDK units produce the same server inputs", () => {
  expect(positionMetres([200, -100, 50], "mm")).toEqual([0.2, -0.1, 0.05]);
  expect(positionMetres([0.2, -0.1, 0.05], "m")).toEqual([0.2, -0.1, 0.05]);
  expect(angularRadians(90, "deg")).toBeCloseTo(Math.PI / 2);
  expect(angularDegrees(Math.PI / 2, "rad")).toBeCloseTo(90);
  expect(jointRadians([90, -180], "deg")).toEqual([Math.PI / 2, -Math.PI]);
});

test("the named scope also applies to a tool whose control group is implicit", () => {
  const call = { id: "rehome", name: "rehome", arguments: {} };
  const context = {
    control_group: "left",
    jobScope: { kind: "named", control_groups: ["left", "right"] },
    jobActions: new Set(),
    availableToolNames: new Map([["rehome", "rehome"]]),
  } satisfies Parameters<typeof parseRobotToolCall>[1];
  expect(parseRobotToolCall(call, context)).toMatchObject({
    kind: "rehome",
    control_group: "left",
  });
  expect(
    parseRobotToolCall(call, { ...context, control_group: "spare" }),
  ).toMatchObject({
    kind: "invalid",
    error: expect.stringContaining("Control group spare is not available"),
  });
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
      control_group: "follower",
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
      control_group: "follower",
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
      control_group: "follower",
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
    control_group: "follower",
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

import { readFileSync } from "node:fs";
import { expect, test, vi } from "vitest";
import { commandRecordSchema } from "../src/generated/api-schemas.js";
import {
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
  tools: [
    "run_job",
    "preview_pose",
    "move_arms",
    "set_arm_gripper",
    "rehome",
    "stop",
    "observe_robot",
  ],
  connection,
  arm: "follower",
});

test("public SDK units produce the same server inputs", () => {
  expect(positionMetres([200, -100, 50], "mm")).toEqual([0.2, -0.1, 0.05]);
  expect(positionMetres([0.2, -0.1, 0.05], "m")).toEqual([0.2, -0.1, 0.05]);
  expect(angularRadians(90, "deg")).toBeCloseTo(Math.PI / 2);
  expect(angularDegrees(Math.PI / 2, "rad")).toBeCloseTo(90);
  expect(jointRadians([90, -180], "deg")).toEqual([Math.PI / 2, -Math.PI]);
});

test("tool input units match the server contract", () => {
  const fixture = JSON.parse(
    readFileSync(
      new URL("../../tests/fixtures/model-input-units.json", import.meta.url),
      "utf8",
    ),
  );
  const parsed = parseRobotToolCall(
    { id: "units", name: "move_arms", arguments: fixture.arguments },
    {
      arm: "position",
      jobScope: { kind: "single" },
      jobActions: new Set(),
      availableToolNames: new Map([["move_arms", "move_arms"]]),
    },
  );
  expect(parsed).toMatchObject({
    kind: "message",
    message: { kind: "move_arms", command: fixture.server_command },
  });
});

test("optional group moves and gripper commands cannot target unselected arms", () => {
  const context = {
    arm: "left",
    jobScope: { kind: "named", arms: ["left", "right"] },
    jobActions: new Set(),
    availableToolNames: new Map([
      ["move_arms", "move_arms"],
      ["set_arm_gripper", "set_arm_gripper"],
    ]),
  } satisfies Parameters<typeof parseRobotToolCall>[1];
  const target = { joints_degrees: [0, 0, 0, 0, 0] };
  for (const name of ["move_arms", "set_arm_gripper"] as const) {
    const args = (arm: string) =>
      name === "move_arms"
        ? { goals: { left: target, [arm]: target } }
        : { arm, opening: 0.4 };
    expect(
      parseRobotToolCall(
        { id: "selected", name, arguments: args("right") },
        context,
      ),
    ).toMatchObject({ kind: "message" });
    expect(
      parseRobotToolCall(
        { id: "excluded", name, arguments: args("spare") },
        context,
      ),
    ).toMatchObject({
      kind: "invalid",
      error: expect.stringContaining("Arm spare is not available"),
    });
  }
});

test("the named scope also applies to a tool whose arm is implicit", () => {
  const call = { id: "rehome", name: "rehome", arguments: {} };
  const context = {
    arm: "left",
    jobScope: { kind: "named", arms: ["left", "right"] },
    jobActions: new Set(),
    availableToolNames: new Map([["rehome", "rehome"]]),
  } satisfies Parameters<typeof parseRobotToolCall>[1];
  expect(parseRobotToolCall(call, context)).toMatchObject({
    kind: "rehome",
    arm: "left",
  });
  expect(parseRobotToolCall(call, { ...context, arm: "spare" })).toMatchObject({
    kind: "invalid",
    error: expect.stringContaining("Arm spare is not available"),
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
      arm: "follower",
      jobScope: { kind: "single" },
      jobActions: new Set(["joints"]),
      availableToolNames: new Map([["run_job", "run_job"]]),
    },
  );
  expect(parsed).toMatchObject({
    kind: "message",
    message: {
      kind: "start_job",
      job: {
        steps: [
          {
            arms: {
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
      arm: "follower",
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
      id: "2",
      name: "set_arm_gripper",
      arguments: { arm: "follower", opening: "half" },
    },
  ]);
  expect(results).toHaveLength(4);
  for (const result of results) {
    expect(result.isError).toBe(true);
    expect(result.text).toContain("Invalid input");
  }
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
      tools: [
        "run_job",
        "preview_pose",
        "move_arms",
        "set_arm_gripper",
        "rehome",
        "stop",
        "observe_robot",
      ],
      connection,
      arm: "follower",
    });
    try {
      const [stopped] = await robot.execute(
        [
          {
            id: "1",
            name: "set_arm_gripper",
            arguments: { arm: "follower", opening: 1 },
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

test("group outcomes match the shared examples", async () => {
  const examples = JSON.parse(
    readFileSync(
      new URL(
        "../../tests/fixtures/model-command-outcomes.json",
        import.meta.url,
      ),
      "utf8",
    ),
  ) as {
    name: string;
    record: unknown;
    expected_error: boolean;
    expected_status: string;
  }[];
  for (const example of examples) {
    const connection = createRuaClient("http://server");
    const record = commandRecordSchema.parse(example.record);
    stubMotionJob(connection, () => ({
      status: "accepted",
      records: [{ arm: "follower", record }],
    }));
    const robot = createRobotTools({
      tools: [
        "run_job",
        "preview_pose",
        "move_arms",
        "set_arm_gripper",
        "rehome",
        "stop",
        "observe_robot",
      ],
      connection,
      arm: "follower",
    });
    try {
      const [result] = await robot.execute([
        {
          id: example.name,
          name: "move_arms",
          arguments: {
            goals: { follower: { joints_degrees: [0, 0, 0, 0, 0] } },
          },
        },
      ]);
      expect(result?.isError).toBe(example.expected_error);
      expect(result?.data).toMatchObject({ status: example.expected_status });
    } finally {
      robot.close();
    }
  }
});

test("tool calls run concurrently and results retain input order", async () => {
  const connection = createRuaClient("http://server");
  const started: number[] = [];
  let releaseFirst: (() => void) | undefined;
  const firstFinished = new Promise<void>((resolve) => {
    releaseFirst = resolve;
  });
  stubMotionJob(connection, async (job) => {
    const action = job.steps[0]?.arms["follower"];
    const opening =
      action && "gripper_opening" in action ? action.gripper_opening : null;
    if (opening == null) throw new Error("unexpected command");
    started.push(opening);
    if (opening === 0.1) await firstFinished;
    return {
      status: "refused",
      reason: opening === 0.2 ? "stale_revision" : "malformed",
      detail: "refused",
    };
  });
  const robot = createRobotTools({
    tools: [
      "run_job",
      "preview_pose",
      "move_arms",
      "set_arm_gripper",
      "rehome",
      "stop",
      "observe_robot",
    ],
    connection,
    arm: "follower",
  });
  const calls = [0.1, 0.2, 0.3].map((opening) => ({
    id: String(opening),
    name: "set_arm_gripper",
    arguments: { arm: "follower", opening },
  }));
  const pending = robot.execute(calls);
  await Promise.resolve();
  expect(started).toEqual([0.1, 0.2, 0.3]);
  releaseFirst?.();
  const results = await pending;
  expect(started).toEqual([0.1, 0.2, 0.3]);
  expect(results.map((item) => item.call.id)).toEqual(["0.1", "0.2", "0.3"]);
  expect(results[1]?.interrupted).toBe(true);
  expect(results[2]?.isError).toBe(true);
  robot.close();
});

test("single-arm pose/gripper specialization hides and rejects joint targets and standalone actions", async () => {
  const original = createRobotTools({
    connection,
    arm: "follower",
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
  expect(JSON.stringify(schema)).not.toContain('"arms"');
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
      name: "set_arm_gripper",
      arguments: { arm: "follower", opening: 0.5 },
    },
  ]);
  expect(hiddenJoint?.isError).toBe(true);
  expect(hiddenJoint?.text).toContain("not available");
  expect(standalone?.isError).toBe(true);
  expect(standalone?.text).toContain("not available");
  specialized.close();
});

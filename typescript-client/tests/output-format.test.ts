import { expect, test, vi } from "vitest";
import {
  commandRecordSchema,
  createRobotTools,
  createRuaClient,
  defaultFormatter,
  fullFormatter,
  type OutputFormatter,
  observationAnswerSchema,
  type RobotOutput,
  type RobotToolCall,
  renderOutput,
  robotStateSchema,
  selectOutputCameras,
  summarizeOutput,
} from "../src/index.js";
import { commandRecord, stateMessage } from "./server-fakes.js";

test("formatting views retain full history and measured progress from a failed motion", async () => {
  const record = commandRecordSchema.parse({
    ...commandRecord("move"),
    command: {
      kind: "move",
      destination_joints: [0.3],
      joint_speed: 1,
      synchronized_move_id: null,
      destination_position: null,
      destination_quaternion: null,
      path_limited: null,
      pose_limited: null,
    },
    phase: {
      kind: "finished",
      completion: {
        outcome: "failed",
        finished_unix_nano: "2000000000",
        detail: "Motion failed",
        gripper: null,
      },
      achieved: {
        joints: [0.123456789],
        sampled_at: 2.123456789,
        joint_error_radians: null,
        joint_errors_radians: null,
        orientation: null,
        orientation_error_radians: null,
        position: null,
        position_error_meters: null,
        quaternion: null,
      },
    },
    checkpoints: [
      {
        label: "start",
        measured_joints: [0.123456789],
        destination_position: null,
        destination_quaternion: null,
      },
    ],
  });
  const connection = createRuaClient("http://server");
  vi.spyOn(connection, "controlGroup").mockReturnValue({
    ...connection.controlGroup("follower"),
    stop: async () => ({
      status: "accepted",
      records: [{ control_group: "follower", record }],
    }),
  });
  const robot = createRobotTools({
    connection,
    controlGroup: "follower",
  });
  const calls: RobotToolCall[] = [
    {
      id: "close",
      name: "stop",
      arguments: {},
    },
  ];
  try {
    const [summary] = await robot.execute(calls);
    expect(summary?.data).toEqual(record);
    expect(summary?.modelData).toMatchObject({
      achieved: { joints_degrees: [7.1] },
    });
    expect(summary?.modelData).not.toHaveProperty("checkpoints");
    const [full] = await robot
      .withOutputFormatter(fullFormatter)
      .execute(calls);
    expect(full?.modelData).toEqual(record);
    expect(full?.data).toEqual(summary?.data);
    expect(full).toMatchObject({
      isError: true,
      interrupted: false,
      halt: false,
    });

    const custom: OutputFormatter = (output) => {
      const content = defaultFormatter(output);
      if (typeof output.data === "object" && output.data !== null)
        Object.assign(output.data, { label: "Changed by formatter" });
      return { ...content, text: `Task view: ${content.text}` };
    };
    const [mapped] = await robot
      .withOutputFormatter(fullFormatter)
      .withOutputFormatter(custom)
      .mapTools((capabilities) => capabilities.toReversed())
      .execute(calls);
    expect(mapped?.text).toContain('"joints_degrees":[7.1]');
    expect(mapped?.modelData).toEqual(mapped?.text);
    expect(mapped?.data).toEqual(record);
    const [original] = await robot.execute(calls);
    expect(original?.modelData).toEqual(summary?.modelData);

    let completedCommands = 0;
    const broken = robot.withOutputFormatter(() => {
      throw new Error("Formatter failed");
    });
    await expect(
      broken.execute(calls, undefined, async (_call, run) => {
        const result = await run();
        completedCommands++;
        return result;
      }),
    ).rejects.toThrow("Formatter failed");
    expect(completedCommands).toBe(1);
  } finally {
    robot.close();
  }
});

test("output transforms compose before rendering without changing the source data or cameras", () => {
  const output: RobotOutput = {
    kind: "observation",
    data: {
      checkpoints: [{ label: "start", measured_joints: [0.123456789] }],
      achieved: { joints: [0.123456789] },
      completion: { outcome: "interrupted", detail: "Controller disconnected" },
    },
    selectedControlGroup: "follower",
    notes: ["Recovered connection"],
    cameras: {
      table: new Uint8Array([1]),
      side: new Uint8Array([2]),
    },
    missingOptionalCameras: ["wrist"],
  };
  const transformed = selectOutputCameras(summarizeOutput(output), ["table"]);
  expect(transformed.data).toEqual({
    achieved: { joints: [0.123456789] },
    completion: { outcome: "interrupted", detail: "Controller disconnected" },
  });
  const content = renderOutput(transformed);
  expect(content.text).toContain('"joints_degrees":[7.1]');
  expect(content.text).toContain("Controller disconnected");
  expect(content.text).toContain("Recovered connection");
  expect(content.text).toContain("Optional cameras unavailable: wrist");
  expect(content.cameras).toEqual({ table: new Uint8Array([1]) });
  expect(fullFormatter(output).text).toContain('"joints":[0.123456789]');
  expect(fullFormatter(output).text).toContain('"checkpoints":[{');
  expect(output.cameras).toEqual({
    table: new Uint8Array([1]),
    side: new Uint8Array([2]),
  });
});

test("observation views select presentation while retaining complete server data", async () => {
  const connection = createRuaClient("http://server");
  const state = robotStateSchema.parse(stateMessage([{}]).state);
  const controlGroup = state.control_groups[0];
  if (!controlGroup) throw new Error("Missing fixture control group");
  controlGroup.profile = "sim";
  controlGroup.measured_joints = [0.123456789];
  controlGroup.measured_joint_velocities = [0.5];
  const stateSpy = vi.spyOn(connection, "captureObservation").mockResolvedValue(
    observationAnswerSchema.parse({
      status: "observation_captured",
      state,
      cameras: {
        table: { jpeg_base64: "AQ==", retrieved_between_unix_seconds: [1, 2] },
      },
      missing_optional_cameras: ["wrist"],
    }),
  );
  const robot = createRobotTools({
    connection,
    controlGroup: "follower",
    cameras: ["table", "wrist"],
  });
  try {
    const summary = await robot.observe({
      note: "After the tools ran.",
      extraLines: ["Notes:", "- red block"],
    });
    expect(stateSpy).toHaveBeenCalledWith(
      {
        control_groups: [],
        required_cameras: [],
        optional_cameras: ["table", "wrist"],
      },
      expect.anything(),
    );
    expect(summary.cameras).toEqual({ table: new Uint8Array([1]) });
    const lines = summary.text.split("\n");
    expect(lines.slice(0, 4)).toEqual([
      "Notes:",
      "- red block",
      "After the tools ran.",
      "Selected control group: follower.",
    ]);
    expect(
      lines.filter((line) => line.startsWith("Control group state: ")),
    ).toHaveLength(1);
    expect(lines.at(-1)).toBe("Optional cameras unavailable: wrist");
    const stateLine = lines.find((line) =>
      line.startsWith("Control group state: "),
    );
    const modelState = JSON.parse(
      stateLine?.slice("Control group state: ".length) ?? "{}",
    );
    expect(modelState.control_groups[0].profile).toBe("sim");
    expect(summary.data).toEqual(state);
    expect(summary.text).toContain('"measured_joints_degrees":[7.1]');
    expect(summary.text).not.toContain("measured_joint_velocities");
    const full = await robot.withOutputFormatter(fullFormatter).observe();
    expect(full.data).toEqual(state);
    expect(full.text).toContain('"measured_joints":[0.123456789]');
    expect(full.text).toContain('"measured_joint_velocities":[0.5]');
    expect(full.revisions).toEqual(summary.revisions);
  } finally {
    robot.close();
    stateSpy.mockRestore();
  }
});

test("current observation tool results can select different cameras from direct observations", async () => {
  const connection = createRuaClient("http://server");
  const kinds: RobotOutput["kind"][] = [];
  const capture = vi.spyOn(connection, "captureObservation").mockResolvedValue(
    observationAnswerSchema.parse({
      status: "observation_captured",
      state: stateMessage([{}]).state,
      cameras: {
        table: { jpeg_base64: "AQ==", retrieved_between_unix_seconds: [1, 2] },
        wrist: { jpeg_base64: "Ag==", retrieved_between_unix_seconds: [2, 3] },
      },
      missing_optional_cameras: [],
    }),
  );
  const robot = createRobotTools({
    connection,
    controlGroup: "follower",
    cameras: ["table", "wrist"],
  }).withOutputFormatter((output) => {
    kinds.push(output.kind);
    return renderOutput(
      selectOutputCameras(output, [
        output.kind === "observation" ? "table" : "wrist",
      ]),
    );
  });
  try {
    const observation = await robot.observe();
    expect(observation.cameras).toEqual({ table: new Uint8Array([1]) });
    const [result] = await robot.execute([
      { id: "see", name: "observe_robot", arguments: { source: "current" } },
    ]);
    expect(result).toMatchObject({ isError: false, interrupted: false });
    expect(result?.cameras).toEqual({ wrist: new Uint8Array([2]) });
    expect(kinds).toEqual(["observation", "result"]);
    expect(capture).toHaveBeenCalledTimes(2);
  } finally {
    robot.close();
    capture.mockRestore();
  }
});

test("camera selection filters historical images as well as current images", () => {
  const output: RobotOutput = {
    kind: "observation",
    data: {},
    selectedControlGroup: "follower",
    notes: [],
    cameras: { front: new Uint8Array([9]) },
    missingOptionalCameras: [],
    jobImages: {
      callId: "move",
      missedSamples: 0,
      truncated: false,
      images: [
        {
          camera: "front",
          jpeg: new Uint8Array([1, 2, 3]),
          elapsedSeconds: 0,
          retrievedBetweenUnixSeconds: [100, 101],
          boundary: "start",
        },
      ],
    },
  };
  const rendered = renderOutput(selectOutputCameras(output, ["front"]));
  expect(rendered.cameras).toEqual({
    front: new Uint8Array([9]),
    "Job run move image 1: front, +0.000s, start; retrieved 100–101 Unix seconds":
      new Uint8Array([1, 2, 3]),
  });
  expect(rendered.text).toContain("historical");
  expect(renderOutput(selectOutputCameras(output, [])).cameras).toEqual({});
});

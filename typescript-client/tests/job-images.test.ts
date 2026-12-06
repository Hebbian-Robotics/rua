import { createServer } from "node:http";
import { expect, test, vi } from "vitest";
import { renderOutput } from "../src/output-format.js";

test("retained job images are optional and only exposed on request", async () => {
  const { createRobotTools, createRuaClient, apiSchemas } = await import(
    "../src/index.js"
  );
  const { fakeLease, stateMessage } = await import("./server-fakes.js");
  const state = apiSchemas.shape.RobotState.parse(stateMessage([{}]).state);
  let retainedImageBase64 = "AQID";
  const server = createServer((request, response) => {
    if (request.url === "/observations") {
      response.writeHead(200, { "Content-Type": "application/json" }).end(
        JSON.stringify({
          status: "observation_captured",
          state,
          cameras: {
            front: {
              jpeg_base64: "AQID",
              captured_at_unix_ns: null,
              retrieved_between_unix_seconds: [0, 0],
            },
          },
          missing_optional_cameras: [],
        }),
      );
      return;
    }
    if (request.url === "/job-runs/sequence/images") {
      response.writeHead(200, { "Content-Type": "application/json" }).end(
        JSON.stringify({
          images: [
            {
              camera: "front",
              frame: {
                jpeg_base64: retainedImageBase64,
                captured_at_unix_ns: null,
                retrieved_between_unix_seconds: [0, 0],
              },
              elapsed_seconds: 0,
              boundary: "end",
            },
          ],
          expires_in_seconds: 300,
          missed_samples: 0,
          truncated: false,
        }),
      );
      return;
    }
    response.writeHead(404).end();
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address();
  if (!address || typeof address === "string")
    throw new Error("Missing server address");
  const connection = createRuaClient(
    `http://127.0.0.1:${address.port}`,
    "agent",
  );
  const stateSpy = vi
    .spyOn(connection, "waitForState")
    .mockResolvedValue(state);
  const sequence = apiSchemas.shape.JobRun.parse({
    id: "sequence",
    arms: ["follower"],
    phase: { state: "completed" },
    requested_steps: [],
    compilation_id: "compilation",
    continuation: null,
    steps: [],
  });
  const robot = createRobotTools({
    connection,
    lease: fakeLease({
      startJobExecution: async () => ({
        id: sequence.id,
        serverInstanceId: "server",
        wait: async () => sequence,
        status: async () => sequence,
        cancel: async () => {},
      }),
    }),
    arm: "follower",
    cameras: ["front"],
  });
  try {
    const [missing] = await robot.execute([
      {
        id: "missing",
        name: "observe_robot",
        arguments: { source: "last_job_run" },
      },
    ]);
    expect(missing?.isError).toBe(true);
    expect(Object.keys(missing?.cameras ?? {})).toEqual([]);
    const [motion] = await robot.execute([
      {
        id: "move",
        name: "run_job",
        arguments: {
          purpose: "Check the commanded motion",
          steps: [{ gripper_opening: 0.5 }],
        },
      },
    ]);
    expect(motion?.isError).toBe(false);
    const exposed = robot.jobImages()?.images[0]?.jpeg;
    expect(exposed).toEqual(new Uint8Array([1, 2, 3]));
    exposed?.fill(0);
    expect(robot.jobImages()?.images[0]?.jpeg).toEqual(
      new Uint8Array([1, 2, 3]),
    );
    expect(Object.keys(motion?.cameras ?? {})).toEqual([]);
    expect(Object.keys((await robot.observe()).cameras)).toEqual(["front"]);
    for (let attempt = 0; attempt < 2; attempt++) {
      const [review] = await robot.execute([
        {
          id: `review-${attempt}`,
          name: "observe_robot",
          arguments: { source: "last_job_run" },
        },
      ]);
      expect(review?.isError).toBe(false);
      expect(review?.data).toMatchObject({
        source: "last_job_run",
        job_call_id: "move",
      });
      expect(Object.keys(review?.cameras ?? {}).length).toBeGreaterThan(0);
      expect(
        Object.keys(review?.cameras ?? {}).every((name) =>
          name.startsWith("Job run move"),
        ),
      ).toBe(true);
      expect(Object.keys((await robot.observe()).cameras)).toEqual(["front"]);
    }
    const hiddenView = robot.withOutputFormatter((output) =>
      renderOutput(
        output.jobImages
          ? {
              ...output,
              jobImages: { ...output.jobImages, images: [] },
            }
          : output,
      ),
    );
    const [hidden] = await hiddenView.execute([
      {
        id: "hidden",
        name: "observe_robot",
        arguments: { source: "last_job_run" },
      },
    ]);
    expect(hidden?.cameras).toEqual({});
    const [current] = await robot.execute([
      { id: "current", name: "observe_robot", arguments: {} },
    ]);
    expect(Object.keys(current?.cameras ?? {})).toEqual(["front"]);
    const broken = robot.withOutputFormatter(() => {
      throw new Error("presentation failed");
    });
    await expect(
      broken.execute([{ id: "broken", name: "observe_robot", arguments: {} }]),
    ).rejects.toThrow("presentation failed");
    const [invalid] = await robot.execute([
      {
        id: "invalid",
        name: "observe_robot",
        arguments: { source: "everything" },
      },
    ]);
    expect(invalid?.isError).toBe(true);
    retainedImageBase64 = "!invalid base64!";
    const [completed] = await robot.execute([
      {
        id: "move-with-malformed-history",
        name: "run_job",
        arguments: {
          purpose: "Check the commanded motion",
          steps: [{ gripper_opening: 0.5 }],
        },
      },
    ]);
    expect(completed?.isError).toBe(false);
    expect(completed?.data).toMatchObject({ phase: { state: "completed" } });
    expect(robot.jobImages()).toBeUndefined();
    const [unavailable] = await robot.execute([
      {
        id: "review-malformed-history",
        name: "observe_robot",
        arguments: { source: "last_job_run" },
      },
    ]);
    expect(unavailable?.isError).toBe(true);
    expect(unavailable?.text).toContain("No job image history is available");
  } finally {
    robot.close();
    stateSpy.mockRestore();
    server.closeAllConnections();
    await new Promise<void>((resolve, reject) =>
      server.close((error) => (error ? reject(error) : resolve())),
    );
  }
});

test("a delayed sequence submission reply cannot replace newer image history", async () => {
  const { createRobotTools, createRuaClient, apiSchemas } = await import(
    "../src/index.js"
  );
  const { fakeLease, stateMessage } = await import("./server-fakes.js");
  const connection = createRuaClient("http://unused.invalid", "agent");
  const state = apiSchemas.shape.RobotState.parse(stateMessage([{}]).state);
  vi.spyOn(connection, "waitForState").mockResolvedValue(state);
  vi.spyOn(connection, "getJobCameraHistory").mockImplementation(
    async (id) => ({
      images: [],
      expires_in_seconds: 300,
      missed_samples: id === "newer" ? 2 : 1,
      truncated: false,
    }),
  );

  function execution(id: string) {
    const record = apiSchemas.shape.JobRun.parse({
      id,
      arms: ["follower"],
      phase: { state: "completed" },
      requested_steps: [],
      compilation_id: "compilation",
      continuation: null,
      steps: [],
    });
    return {
      id,
      serverInstanceId: "server",
      status: async () => record,
      wait: async () => record,
      cancel: async () => {},
    };
  }

  let notifyOlderStarted: () => void = () => {};
  const olderStarted = new Promise<void>((resolve) => {
    notifyOlderStarted = resolve;
  });
  let resolveOlderReply: (value: ReturnType<typeof execution>) => void =
    () => {};
  const olderReply = new Promise<ReturnType<typeof execution>>((resolve) => {
    resolveOlderReply = resolve;
  });
  let submitted = 0;
  const robot = createRobotTools({
    connection,
    lease: fakeLease({
      startJobExecution: async () => {
        submitted += 1;
        if (submitted === 1) {
          notifyOlderStarted();
          return olderReply;
        }
        return execution("newer");
      },
    }),
    arm: "follower",
    cameras: ["front"],
  });
  const sequenceCall = (id: string) => ({
    id,
    name: "run_job",
    arguments: {
      purpose: "Check the commanded motion",
      steps: [{ gripper_opening: 0.5 }],
    },
  });
  try {
    const older = robot.execute([sequenceCall("older-call")]);
    await olderStarted;
    const [newer] = await robot.execute([sequenceCall("newer-call")]);
    expect(newer?.isError).toBe(false);
    resolveOlderReply(execution("older"));
    expect((await older)[0]?.isError).toBe(false);
    expect(robot.jobImages()).toMatchObject({
      callId: "newer-call",
      missedSamples: 2,
    });
  } finally {
    resolveOlderReply(execution("older"));
    robot.close();
    connection.close();
  }
});

import { afterEach, beforeEach, expect, test, vi } from "vitest";
import type { ModelConversation } from "../../../agent/src/providers/types.js";
import {
  ScriptedConversation,
  ScriptedServer,
  turn,
} from "../../../agent/tests/server-harness.js";
import {
  RUN_OUTPUT_LINE_LIMIT,
  type Run,
  type RunEvent,
  runRequestSchema,
} from "../../shared/run-api.js";
import {
  RunConflictError,
  RunManager,
  type RunManagerOptions,
  RunSettingsError,
} from "../src/run-manager.js";

const request = runRequestSchema.parse({
  arm: "follower",
  task: "stack",
  settings: { provider: "openai", model: "gpt-6.2-astra" },
});
let server: ScriptedServer;
let time: number;

let conversations: ModelConversation[];

function manager(
  options: Pick<
    Partial<RunManagerOptions>,
    "environment" | "openConversation"
  > = {},
) {
  let count = 0;
  return new RunManager({
    serverUrl: "http://server",
    environment: options.environment ?? { OPENAI_API_KEY: "key" },
    now: () => (time += 1),
    newId: () => `run-${++count}`,
    openConversation:
      options.openConversation ??
      (() => {
        const conversation = conversations.shift();
        if (conversation === undefined) throw new Error("No scripted model");
        return conversation;
      }),
  });
}

async function untilEnded(runs: RunManager, id: string): Promise<Run> {
  await server.run(
    new Promise<void>((resolve) => {
      const unsubscribe = runs.subscribe(id, (event) => {
        if (event.type === "phase" && event.phase.state === "ended") {
          unsubscribe();
          resolve();
        }
      });
    }),
  );
  return runs.get(id);
}

beforeEach(() => {
  server = new ScriptedServer();
  server.install();
  time = 1000;
  conversations = [];
});

afterEach(() => {
  vi.unstubAllGlobals();
});

test.each(["max_joint_acceleration", "max_joint_jerk"] as const)(
  "rejects a coordinated run with a saved %s limit before creating it",
  (limit) => {
    const runs = manager();
    expect(() =>
      runs.start({
        ...request,
        arms: ["follower", "second"],
        motionLimits: { [limit]: 0.5 },
      }),
    ).toThrow(RunSettingsError);
    expect(runs.current()).toBeNull();
  },
);

test("attached references reach the model and the live summary keeps their filenames", async () => {
  const imageBytes = Buffer.from([0xff, 0xd8, 0xff, 0xd9]);
  const jpegBase64 = imageBytes.toString("base64");
  const imageNames = [
    "first.png",
    "second.png",
    "third.png",
    "fourth.png",
    "fifth.png",
  ];
  const runs = manager({
    openConversation: (firstObservation) => {
      expect(firstObservation.referenceImagesJpeg).toEqual(
        imageNames.map(() => imageBytes),
      );
      return new ScriptedConversation([
        turn(["finish", { outcome: "succeeded", reason: "seen" }]),
      ]);
    },
  });
  const started = runs.start(
    runRequestSchema.parse({
      ...request,
      promptImages: imageNames.map((filename) => ({ filename, jpegBase64 })),
    }),
  );
  const ended = await untilEnded(runs, started.id);
  expect(ended.phase).toMatchObject({
    state: "ended",
    outcome: { kind: "completed" },
  });
  expect(ended.request).toMatchObject({
    attachmentFilenames: imageNames,
  });
  expect(JSON.stringify(ended)).not.toContain(jpegBase64);
});

test("completed output is available in the live session and the server captures the outcome", async () => {
  conversations.push(
    new ScriptedConversation([
      turn(["finish", { outcome: "succeeded", reason: "all done" }]),
    ]),
  );
  const runs = manager();
  const started = runs.start({ ...request, autoRecord: true });
  const events: RunEvent[] = [];
  runs.subscribe(started.id, (event) => events.push(event));
  expect(started.phase.state).toBe("running");
  const ended = await untilEnded(runs, started.id);
  expect(ended.phase).toMatchObject({
    state: "ended",
    outcome: { kind: "completed" },
    response: "all done",
  });
  expect(ended.output).toContain("all done");
  expect(events).toContainEqual({ type: "phase", phase: ended.phase });
  expect(server.historyEvents).toContainEqual(
    expect.objectContaining({
      task_id: started.id,
      event: {
        kind: "task_finished",
        outcome: "succeeded",
        detail: "all done",
      },
    }),
  );
  expect(server.requests).toContain("POST /recording/stop");
  expect(server.activeRecording).toBeNull();
});

test("explicit model settings are preserved in the run record", async () => {
  conversations.push(
    new ScriptedConversation([
      turn(["finish", { outcome: "succeeded", reason: "done" }]),
    ]),
  );
  const runs = manager();
  const explicitRequest = runRequestSchema.parse({
    ...request,
    settings: {
      provider: "openai",
      model: "custom-model",
      reasoningEffort: "low",
      inferenceMode: "fast",
    },
  });
  const started = runs.start(explicitRequest);
  expect(started.request).toEqual(explicitRequest);
  await untilEnded(runs, started.id);
});

test("stop aborts the loop and records the task stopped", async () => {
  const model = new ScriptedConversation([
    () => {
      runs.stop("run-1");
      return turn(["stop", {}]);
    },
  ]);
  conversations.push(model);
  const runs = manager();
  const run = runs.start({ ...request, autoRecord: true });
  const ended = await untilEnded(runs, run.id);
  expect(ended.phase).toMatchObject({ outcome: { kind: "stopped" } });
  expect(server.requests).toContain("POST /recording/stop");
  expect(server.activeRecording).toBeNull();
});

test("a loop that throws is a failed run and the manager keeps working", async () => {
  conversations.push(new ScriptedConversation([new Error("model exploded")]));
  conversations.push(
    new ScriptedConversation([
      turn(["finish", { outcome: "succeeded", reason: "ok" }]),
    ]),
  );
  const runs = manager();
  const failed = await untilEnded(
    runs,
    runs.start({ ...request, autoRecord: true }).id,
  );
  expect(failed.phase).toMatchObject({
    outcome: { kind: "failed", detail: "model exploded" },
  });
  expect(server.historyEvents).toContainEqual(
    expect.objectContaining({
      task_id: failed.id,
      event: {
        kind: "task_finished",
        outcome: "failed",
        detail: "model exploded",
      },
    }),
  );
  const next = await untilEnded(runs, runs.start(request).id);
  expect(next.phase).toMatchObject({ outcome: { kind: "completed" } });
  expect(server.requests).toContain("POST /recording/stop");
  expect(server.activeRecording).toBeNull();
});

test("a missing API key fails the run without touching the server", () => {
  const runs = manager({ environment: {} });
  expect(() => runs.start({ ...request, autoRecord: true })).toThrow("API key");
  expect(server.requests).toEqual([]);
});

test("only one run is active at a time", async () => {
  conversations.push(
    new ScriptedConversation([
      turn(["finish", { outcome: "succeeded", reason: "ok" }]),
    ]),
  );
  conversations.push(
    new ScriptedConversation([
      turn(["finish", { outcome: "succeeded", reason: "ok" }]),
    ]),
  );
  const runs = manager();
  const first = runs.start(request);
  expect(() => runs.start(request)).toThrow(RunConflictError);
  await untilEnded(runs, first.id);
  const second = runs.start(request);
  await untilEnded(runs, second.id);
});

test("output keeps the last lines and reaches subscribers", async () => {
  const noteUpdates = Array.from(
    { length: RUN_OUTPUT_LINE_LIMIT + 5 },
    (_, line): [string, unknown] => [
      "task_progress",
      { notes: [`line ${line}`] },
    ],
  );
  conversations.push(
    new ScriptedConversation([
      turn(...noteUpdates),
      turn(["finish", { outcome: "succeeded", reason: "Done keeping output" }]),
    ]),
  );
  const runs = manager();
  const run = runs.start(request);
  const events: RunEvent[] = [];
  runs.subscribe(run.id, (event) => events.push(event));
  const ended = await untilEnded(runs, run.id);
  const delivered = events.flatMap((event) =>
    event.type === "output" ? [event.line] : [],
  );
  expect(delivered[0]).toContain("line 0");
  expect(delivered).toEqual(
    expect.arrayContaining(
      noteUpdates.map((_, line) => expect.stringContaining(`"line ${line}"`)),
    ),
  );
  expect(delivered.at(-1)).toBe("Done keeping output");
  expect(ended.output).toEqual(delivered.slice(-RUN_OUTPUT_LINE_LIMIT));
});

test("shutdown aborts the active loop and records it interrupted", async () => {
  conversations.push(
    new ScriptedConversation([
      () => {
        void runs.shutdown();
        return turn(["stop", {}]);
      },
    ]),
  );
  const runs = manager();
  const run = runs.start({ ...request, autoRecord: true });
  const ended = await untilEnded(runs, run.id);
  expect(ended.phase).toMatchObject({ outcome: { kind: "interrupted" } });
  expect(server.requests).toContain("POST /recording/stop");
  expect(server.activeRecording).toBeNull();
});

test("shutdown while stopping records the run as interrupted", async () => {
  conversations.push(
    new ScriptedConversation([
      () => {
        runs.stop("run-1");
        void runs.shutdown();
        return turn(["stop", {}]);
      },
    ]),
  );
  const runs = manager();
  const run = runs.start(request);
  const ended = await untilEnded(runs, run.id);
  expect(ended.phase).toMatchObject({ outcome: { kind: "interrupted" } });
});

test("the viewer retains only the most recent session", async () => {
  conversations.push(
    new ScriptedConversation([
      turn(["finish", { outcome: "succeeded", reason: "a" }]),
    ]),
  );
  conversations.push(
    new ScriptedConversation([
      turn(["finish", { outcome: "succeeded", reason: "b" }]),
    ]),
  );
  const runs = manager();
  const first = runs.start(request);
  await untilEnded(runs, first.id);
  const second = runs.start(request);
  expect(() => runs.get(first.id)).toThrow("No run");
  expect(runs.current()?.id).toBe(second.id);
  await untilEnded(runs, second.id);
});

test("an existing manual recording continues after the task", async () => {
  server.activeRecording = "manual";
  conversations.push(
    new ScriptedConversation([
      turn(["finish", { outcome: "succeeded", reason: "done" }]),
    ]),
  );
  const runs = manager();
  const ended = await untilEnded(
    runs,
    runs.start({ ...request, autoRecord: true }).id,
  );
  expect(ended.phase).toMatchObject({ outcome: { kind: "completed" } });
  expect(server.requests).not.toContain("POST /recording/stop");
  expect(server.activeRecording).toBe("manual");
});

test("an incomplete run stops its recording without stopping a manual replacement", async () => {
  conversations.push(
    new ScriptedConversation([
      () => {
        expect(server.activeRecording).toBe("task-recording");
        server.activeRecording = "manual-replacement";
        return { kind: "refusal", usage: null };
      },
    ]),
  );
  const runs = manager();
  const ended = await untilEnded(
    runs,
    runs.start({ ...request, autoRecord: true }).id,
  );
  expect(ended.phase).toMatchObject({ outcome: { kind: "incomplete" } });
  expect(server.requests).toContain("POST /recording/stop");
  expect(server.activeRecording).toBe("manual-replacement");
});

test("a new task runs while the previous recording is stopping", async () => {
  server.recordingStopping = true;
  conversations.push(
    new ScriptedConversation([
      turn(["finish", { outcome: "succeeded", reason: "done" }]),
    ]),
  );
  const runs = manager();
  const ended = await untilEnded(
    runs,
    runs.start({ ...request, autoRecord: true }).id,
  );
  expect(ended.phase).toMatchObject({ outcome: { kind: "completed" } });
  expect(ended.output).toContainEqual(
    expect.stringContaining("A recording is stopping"),
  );
  expect(server.requests).not.toContain("POST /recording/stop");
});

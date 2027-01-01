import Anthropic from "@anthropic-ai/sdk";
import { context, TraceFlags, trace } from "@opentelemetry/api";
import {
  createRuaClient,
  type ExecutionFailureSchemaType,
  type JobRun,
  jobOutcome,
  jobRunSchema,
} from "hebbian-rua";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { commandRecord } from "../../../../typescript-client/tests/server-fakes.js";
import { drive, type LoopConfig } from "../src/loop.js";
import type { ToolSpec } from "../src/providers/types.js";
import {
  type Received,
  ScriptedConversation,
  ScriptedServer,
  turn,
} from "./server-harness.js";

const config: LoopConfig = {
  controlGroup: "follower",
  task: "Touch the block",
  cameras: ["cam"],
  provider: "anthropic",
  model: "claude-fable-5-2",
  reasoningEffort: "high",
  record: false,
};

let server: ScriptedServer;

beforeEach(() => {
  server = new ScriptedServer();
  server.install();
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.unstubAllEnvs();
});

async function runLoop(
  steps: ConstructorParameters<typeof ScriptedConversation>[0],
  overrides: Partial<LoopConfig> = {},
  signal?: AbortSignal,
) {
  const connection = createRuaClient("http://server");
  const conversation = new ScriptedConversation(steps);
  const tools: ToolSpec[] = [];
  const output: { line: string; requestsSent: number }[] = [];
  try {
    const outcome = await server.run(
      drive(
        { ...config, ...overrides },
        { connection, serverUrl: "http://server" },
        {
          openConversation: (_observation, settings) => {
            tools.push(...settings.tools);
            return conversation;
          },
          print: (line) =>
            output.push({ line, requestsSent: server.requests.length }),
          ...(signal ? { signal } : {}),
        },
      ),
    );
    return { ...outcome, conversation, output, tools };
  } finally {
    connection.close();
  }
}

const turntable = {
  joint_count: 1,
  joint_names: ["rotation"],
  supports_joint_moves: true,
  supports_pose_moves: false,
  gripper_access: null,
};

test("a turntable exposes a one-angle job and submits the goal and waypoint in radians", async () => {
  server.controlGroupNames = ["turntable"];
  server.capabilities.set("turntable", turntable);
  const { tools } = await runLoop(
    [
      turn([
        "run_job",
        {
          purpose: "Rotate the platform",
          steps: [
            {
              goal: { joints_degrees: [30] },
              waypoints: [{ at: { joints_degrees: [15] } }],
            },
          ],
        },
      ]),
      turn(["finish", { outcome: "succeeded", reason: "done" }]),
    ],
    { controlGroup: "turntable", task: "Rotate to 30 degrees" },
  );
  expect(tools.map((tool) => tool.name)).not.toContain("preview_pose");
  const schema = tools.find(
    (tool) => tool.name === "run_job",
  )?.parametersSchema;
  expect(JSON.stringify(schema)).not.toMatch(/position_mm|gripper_opening/);
  for (const target of ["goal", "waypoints.items.properties.at"])
    expect(schema).toHaveProperty(
      `properties.steps.items.properties.${target}.properties.joints_degrees`,
      expect.objectContaining({
        minItems: 1,
        maxItems: 1,
        description: expect.stringContaining("rotation"),
      }),
    );
  const [submission] = server.jobSubmissions.values();
  expect(submission).toHaveProperty(
    "program.job.steps.0.control_groups.turntable",
    expect.objectContaining({
      goal: { kind: "joints", joints: [Math.PI / 6] },
      waypoints: [{ at: { kind: "joints", joints: [Math.PI / 12] } }],
    }),
  );
});

test("mixed jobs enforce the capabilities and joint count of each target", async () => {
  server.controlGroupNames = ["arm", "turntable", "seven"];
  server.capabilities.set("turntable", turntable);
  server.capabilities.set("seven", {
    ...turntable,
    joint_count: 7,
    joint_names: ["a", "b", "c", "d", "e", "f", "g"],
  });
  const pose = {
    position_mm: [150, 0, 100],
    orientation: { quaternion: [0, 0, 0, 1] },
  };
  const rotation = { joints_degrees: [30] };
  const job = (controlGroups: Record<string, unknown>) =>
    turn([
      "run_job",
      {
        purpose: "Coordinate the groups",
        steps: [{ control_groups: controlGroups }],
      },
    ]);
  const { tools } = await runLoop(
    [
      job({ arm: { goal: { joints_degrees: [0, 0, 0, 0, 0] } } }),
      job({ seven: { goal: rotation } }),
      job({ turntable: { goal: pose } }),
      job({ turntable: { goal: rotation, gripper_opening: 0.5 } }),
      job({
        turntable: {
          goal: rotation,
          waypoints: [{ at: rotation, gripper_opening: 0.5 }],
        },
      }),
      job({
        turntable: {
          goal: rotation,
          waypoints: [{ at: { joints_degrees: [5, 10] } }],
        },
      }),
      turn(["preview_pose", { control_group: "turntable", poses: [{ pose }] }]),
      job({
        arm: { goal: pose, gripper_opening: 0.5 },
        turntable: { goal: rotation },
        seven: { goal: { joints_degrees: [0, 0, 0, 0, 0, 0, 0] } },
      }),
      turn(["finish", { outcome: "succeeded", reason: "done" }]),
    ],
    { controlGroup: "arm", controlGroups: server.controlGroupNames },
  );
  const parameters = (name: string) =>
    tools.find((tool) => tool.name === name)?.parametersSchema;
  expect(parameters("preview_pose")).toHaveProperty(
    "properties.control_group.enum",
    ["arm"],
  );
  const groups = "properties.steps.items.properties.control_groups.properties";
  expect(parameters("run_job")).toHaveProperty(
    `${groups}.seven.properties.goal.properties.joints_degrees`,
    expect.objectContaining({ minItems: 7, maxItems: 7 }),
  );
  expect(parameters("run_job")).toHaveProperty(
    `${groups}.arm.properties.goal.properties.position_mm`,
  );
  expect(server.requests).not.toContain("POST /pose_previews");
  expect(server.jobSubmissions.size).toBe(1);
  const [submission] = server.jobSubmissions.values();
  expect(submission).toHaveProperty("program.job.steps.0.control_groups", {
    arm: expect.objectContaining({
      goal: expect.objectContaining({ kind: "pose" }),
      gripper_opening: 0.5,
    }),
    turntable: expect.objectContaining({
      goal: { kind: "joints", joints: [Math.PI / 6] },
    }),
    seven: expect.objectContaining({
      goal: { kind: "joints", joints: [0, 0, 0, 0, 0, 0, 0] },
    }),
  });
});

test("a read-only group with gripper feedback cannot join a writable job", async () => {
  server.controlGroupNames = ["follower", "observer"];
  server.controlGroupModes.set("observer", "disabled");
  server.capabilities.set("observer", {
    ...turntable,
    gripper_access: "observation_only",
    supports_joint_moves: false,
  });
  await expect(
    runLoop([], { controlGroups: server.controlGroupNames }),
  ).rejects.toThrow("Control group observer has no available job actions");
});

test("Claude request telemetry is parented to the model turn without model content", async () => {
  vi.stubEnv("ANTHROPIC_BASE_URL", "http://claude.test");
  let submittedRequest: string | undefined;
  const serverFetch = globalThis.fetch;
  const modelEvents = [
    {
      type: "message_start",
      message: {
        id: "msg_1",
        type: "message",
        role: "assistant",
        content: [],
        model: "claude-sonnet-4-5",
        stop_reason: null,
        stop_sequence: null,
        usage: { input_tokens: 1, output_tokens: 0 },
      },
    },
    {
      type: "content_block_start",
      index: 0,
      content_block: {
        type: "tool_use",
        id: "call_1",
        name: "finish",
        input: {},
      },
    },
    {
      type: "content_block_delta",
      index: 0,
      delta: {
        type: "input_json_delta",
        partial_json: JSON.stringify({
          outcome: "succeeded",
          reason: "private result",
        }),
      },
    },
    { type: "content_block_stop", index: 0 },
    {
      type: "message_delta",
      delta: { stop_reason: "tool_use", stop_sequence: null },
      usage: { output_tokens: 1 },
    },
    { type: "message_stop" },
  ];
  vi.stubGlobal(
    "fetch",
    (input: string | URL | Request, init?: RequestInit) => {
      const url =
        input instanceof Request ? new URL(input.url) : new URL(input);
      if (url.host !== "claude.test") return serverFetch(input, init);
      if (typeof init?.body === "string") submittedRequest = init.body;
      return Promise.resolve(
        new Response(
          modelEvents
            .map(
              (event) =>
                `event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`,
            )
            .join(""),
          { headers: { "Content-Type": "text/event-stream" } },
        ),
      );
    },
  );

  const connection = createRuaClient("http://server");
  try {
    const outcome = await server.run(
      drive(
        { ...config, task: "private prompt" },
        { connection, serverUrl: "http://server" },
        { apiKey: "local-test-key" },
      ),
    );
    expect(outcome.result).toBe("private result");

    const spans = server.finishedSpans();
    const modelSpan = spans.find((span) => span.name === "chat anthropic");
    const requestSpans = spans.filter(
      (span) => span.parent_span_id === modelSpan?.span_id,
    );
    expect(submittedRequest).toContain(
      Buffer.from([1, 2, 3]).toString("base64"),
    );
    expect(requestSpans).toHaveLength(1);
    expect(requestSpans[0]).toMatchObject({ trace_id: modelSpan?.trace_id });
    expect(JSON.stringify(requestSpans)).not.toMatch(
      /private prompt|private result/,
    );
    const request = JSON.parse(submittedRequest ?? "{}");
    expect(server.historyEvents.map((entry) => entry["event"])).toContainEqual(
      expect.objectContaining({
        kind: "model_turn",
        provider_response_id: "msg_1",
        input: expect.objectContaining({ messages: request.messages }),
        output: expect.objectContaining({ id: "msg_1" }),
      }),
    );
  } finally {
    connection.close();
  }
});

function resultsOf(received: Received | undefined) {
  if (received?.kind !== "results") throw new Error("Expected tool results");
  return received;
}

test("task_progress updates one field at a time and an empty call reads both back", async () => {
  const plan = { steps: [{ text: "touch", status: "active" }] };
  const { conversation } = await runLoop([
    turn(["task_progress", { plan, notes: ["Red block"] }]),
    turn(["task_progress", { notes: ["Block moved"] }]),
    turn(["task_progress", {}]),
    turn(["finish", { outcome: "succeeded", reason: "done" }]),
  ]);
  const readBack = resultsOf(conversation.received[2]).texts[0] ?? "";
  expect(JSON.parse(readBack)).toEqual({ plan, notes: ["Block moved"] });
  const updates = server.eventsOfType("plan_update");
  expect(updates).toHaveLength(1);
  expect(server.eventsOfType("notes_update")).toHaveLength(2);
  const progressSpans = server
    .finishedSpans()
    .filter((span) => span.name === "execute_tool task_progress");
  expect(progressSpans).toHaveLength(3);
  expect(
    JSON.parse(String(progressSpans[1]?.attributes["hebbian.progress"])),
  ).toEqual({
    task: "Touch the block",
    plan: plan.steps,
    notes: ["Block moved"],
  });
});

test("a plan, a motion and a finish run end to end and are reported to the server", async () => {
  const plan = { steps: [{ text: "touch", status: "active" }] };
  const notes = { notes: ["Red block"] };
  const preview = { poses: [{ pose: { position_mm: [200, 0, 100] } }] };
  const motionTurn = turn(
    ["stop", {}],
    ["task_progress", { notes: notes.notes }],
    ["preview_pose", preview],
    ["task_progress", { plan }],
  );
  motionTurn.reasoningSummaries = ["Touch the red block"];
  const { result, conversation, output } = await runLoop([
    motionTurn,
    turn(["finish", { outcome: "succeeded", reason: "Touched the block" }]),
  ]);
  expect(result).toBe("Touched the block");

  const types = server.events.map((event) => event["type"]);
  expect(types[0]).toBe("run_started");
  expect(types.at(-1)).toBe("run_finished");
  expect(types).toEqual(
    expect.arrayContaining([
      "observation",
      "model_turn",
      "usage_update",
      "tool_result",
      "plan_update",
    ]),
  );
  expect(server.eventsOfType("model_turn")[0]).toEqual({
    type: "model_turn",
    turn: {
      tool_calls: [
        { call_id: "call-stop-0", name: "stop", arguments: {} },
        {
          call_id: "call-task_progress-1",
          name: "task_progress",
          arguments: { notes: notes.notes },
        },
        {
          call_id: "call-preview_pose-2",
          name: "preview_pose",
          arguments: preview,
        },
        {
          call_id: "call-task_progress-3",
          name: "task_progress",
          arguments: { plan },
        },
      ],
      reasoning_summaries: ["Touch the red block"],
      usage: {
        model: "scripted",
        input_tokens: 10,
        cached_input_tokens: 4,
        output_tokens: 5,
        reasoning_tokens: 2,
        cache_write_tokens: 0,
      },
    },
  });
  expect(server.eventsOfType("run_finished")[0]).toMatchObject({
    result: "Touched the block",
    usage: {
      turns: 2,
      input_tokens: 20,
      cached_input_tokens: 8,
      output_tokens: 10,
      reasoning_tokens: 4,
    },
  });
  expect(output.at(-1)?.line).toBe(
    "2 model calls, 20 input (8 cached) and 10 output tokens",
  );
  const commandRequest = server.requests.indexOf("POST /commands");
  const previewRequest = server.requests.indexOf("POST /pose_previews");
  expect(commandRequest).toBeGreaterThanOrEqual(0);
  expect(previewRequest).toBeGreaterThanOrEqual(0);
  const firstRobotRequest = Math.min(commandRequest, previewRequest);
  expect(output[0]?.line).toMatch(/^task_progress /);
  expect(output[1]?.line).toMatch(/^task_progress /);
  for (const entry of output.slice(0, 2)) {
    expect(entry.requestsSent).toBeLessThanOrEqual(firstRobotRequest);
  }

  const first = resultsOf(conversation.received[0]);
  expect(first.calls.map((call) => call.id)).toEqual([
    "call-stop-0",
    "call-task_progress-1",
    "call-preview_pose-2",
    "call-task_progress-3",
  ]);
  expect(first.errors).toEqual([false, false, false, false]);
  expect(first.texts[2]).toContain("No reachable pose");
  expect(first.observation?.text).not.toContain("Current plan:");
  expect(Object.keys(first.observation?.cameras ?? {})).toEqual(["cam"]);

  const finished = server.finishedSpans();
  const stopSpan = finished.find((span) => span.name === "execute_tool stop");
  const traceparent = server.commands[0]?.trace_context?.traceparent;
  expect(traceparent).toBe(`00-${stopSpan?.trace_id}-${stopSpan?.span_id}-01`);

  expect(finished.map((span) => span.name)).toEqual(
    expect.arrayContaining([
      "observe_robot",
      "chat anthropic",
      "execute_tool stop",
      "execute_tool task_progress",
      "execute_tool preview_pose",
      "execute_tool task_progress",
      "execute_tool finish",
      "invoke_agent hebbian",
    ]),
  );
  const root = finished.find((span) => span.name === "invoke_agent hebbian");
  expect(root?.parent_span_id).toBeNull();
  expect(root?.attributes["hebbian.result"]).toBe("Touched the block");
  expect(
    finished
      .filter((span) => span !== root)
      .every((span) => span.parent_span_id === root?.span_id),
  ).toBe(true);
  for (const span of finished) {
    const updates = server.spans.filter(
      (update) => update.span_id === span.span_id,
    );
    expect(
      updates.map((update) => update.attributes["hebbian.active"]),
    ).toEqual([true, undefined]);
    expect(updates[0]?.start_time_unix_nano).toBe(span.start_time_unix_nano);
    expect(BigInt(span.end_time_unix_nano)).toBeGreaterThanOrEqual(
      BigInt(span.start_time_unix_nano),
    );
  }
});

test("planning and previews return results without fresh images; observe refreshes once", async () => {
  const { conversation } = await runLoop([
    turn(
      [
        "task_progress",
        { plan: { steps: [{ text: "inspect", status: "active" }] } },
      ],
      ["task_progress", { notes: ["block is left"] }],
    ),
    turn([
      "preview_pose",
      { poses: [{ pose: { position_mm: [200, 0, 100] } }] },
    ]),
    turn(["observe_robot", { wait_seconds: 0 }]),
    turn(["finish", { outcome: "succeeded", reason: "done" }]),
  ]);
  const progress = resultsOf(conversation.received[0]);
  expect(progress.observation).toBeUndefined();
  expect(progress.texts).toEqual(["ok", "ok"]);
  const preview = resultsOf(conversation.received[1]);
  expect(preview.errors).toEqual([false]);
  expect(preview.texts[0]).toContain("No reachable pose");
  expect(preview.observation).toBeUndefined();
  const refresh = resultsOf(conversation.received[2]);
  expect(refresh.texts).toEqual(["ok"]);
  expect(refresh.observation?.text).not.toContain("Current plan:");
  expect(Object.keys(refresh.observation?.cameras ?? {})).toEqual(["cam"]);
  expect(
    server.requests.filter((request) => request.includes("/observations")),
  ).toHaveLength(2);
});

test("finish must be alone, so the rest of its turn is refused", async () => {
  const { result, conversation } = await runLoop([
    turn(
      [
        "task_progress",
        { plan: { steps: [{ text: "inspect", status: "active" }] } },
      ],
      ["finish", { outcome: "succeeded", reason: "done" }],
      ["stop", {}],
    ),
    turn(
      ["finish", { outcome: "succeeded", reason: "first" }],
      ["finish", { outcome: "succeeded", reason: "second" }],
    ),
    turn(["finish", { outcome: "succeeded", reason: "really done" }]),
  ]);
  expect(result).toBe("really done");
  expect(server.commands).toHaveLength(0);
  expect(server.eventsOfType("plan_update")).toHaveLength(0);
  const mixed = resultsOf(conversation.received[0]);
  const repeated = resultsOf(conversation.received[1]);
  expect(mixed.errors).toEqual([true, true, true]);
  expect(repeated.errors).toEqual([true, true]);
  expect([...mixed.texts, ...repeated.texts]).toEqual(
    Array(5).fill(expect.stringContaining("finish must be the only call")),
  );
});

test("a turn without tool calls gets a nudge observation", async () => {
  const { conversation } = await runLoop([
    turn(),
    turn([
      "finish",
      { outcome: "failed", reason: "Could not complete the task" },
    ]),
  ]);
  const nudge = conversation.received[0];
  expect(nudge?.kind).toBe("observation");
  expect(nudge?.observation?.text).toMatch(/^Call a tool: .*\bfinish\b.*\.$/m);
  const taskIds = new Set(
    server.historyEvents.map((entry) => entry["task_id"]),
  );
  expect(taskIds.size).toBe(1);
  expect(server.historyEvents.map((entry) => entry["event"])).toEqual([
    expect.objectContaining({ kind: "task_started" }),
    expect.objectContaining({ kind: "model_turn", tool_calls: [] }),
    expect.objectContaining({
      kind: "model_turn",
      tool_calls: [expect.objectContaining({ name: "finish" })],
    }),
    expect.objectContaining({ kind: "tool_result" }),
    expect.objectContaining({ kind: "task_finished", outcome: "failed" }),
  ]);
});

test.each([
  { stage: "admission_unknown", recordOutcome: "completed", uncertain: true },
  { stage: "runtime", recordOutcome: "completed", uncertain: true },
  { stage: "authority", recordOutcome: "completed", uncertain: true },
  { stage: "execution", recordOutcome: "interrupted", uncertain: true },
  { stage: "admission", recordOutcome: "completed", uncertain: false },
] as const)(
  "handles $stage after prior control group activity and preserves all control group records",
  async ({ stage, recordOutcome, uncertain }) => {
    const detail = "The third step stopped";
    const failure: ExecutionFailureSchemaType =
      stage === "admission"
        ? { stage, step: 2, detail, reason: "interlocked" }
        : { stage, step: 2, detail };
    const records: JobRun["steps"] = [
      [
        {
          control_group: "follower",
          record: commandRecord("follower-first", 2),
        },
      ],
      [
        {
          control_group: "follower",
          record: commandRecord("follower-second", 3),
        },
      ],
    ];
    if (recordOutcome === "interrupted") {
      records.push([
        {
          control_group: "follower",
          record: commandRecord("follower-third", 4, recordOutcome),
        },
      ]);
    }
    server.jobCompletion = {
      phase: { state: "stopped", failure },
      steps: records,
    };

    const outcome = await runLoop(
      [
        turn([
          "run_job",
          {
            steps: [
              { gripper_opening: 0.75 },
              { gripper_opening: 0.25 },
              { gripper_opening: 0.5 },
            ],
            purpose: "Move the gripper",
          },
        ]),
        turn(["finish", { outcome: "succeeded", reason: "Model resumed" }]),
      ],
      { cameras: [] },
    );

    const savedResult = server.historyEvents
      .map(
        (entry) =>
          entry["event"] as { kind: string; result?: { data?: unknown } },
      )
      .find((event) => event.kind === "tool_result")?.result;
    expect(typeof savedResult?.data, String(savedResult?.data)).toBe("object");
    const run = jobRunSchema.parse(savedResult?.data);
    expect(run.steps).toEqual(records);
    expect(jobOutcome(run)).toEqual({
      kind: uncertain ? "uncertain" : "stopped",
      failure,
      records: records.flat(),
    });
    expect(outcome.incomplete).toBe(uncertain);
    expect(outcome.result).toBe(
      uncertain
        ? `Job motion outcome uncertain; loop stopped: ${detail}`
        : "Model resumed",
    );
    expect(outcome.usage.turns).toBe(uncertain ? 1 : 2);
  },
);

test("jobs from one model turn carry its recorded task and turn IDs", async () => {
  await runLoop(
    [
      turn(
        [
          "run_job",
          { steps: [{ gripper_opening: 0.75 }], purpose: "Open for pickup." },
        ],
        [
          "run_job",
          {
            steps: [{ gripper_opening: 0.25 }],
            purpose: "Close after pickup.",
          },
        ],
      ),
      turn(["finish", { outcome: "succeeded", reason: "ok" }]),
    ],
    { cameras: [] },
  );
  const captured = server.historyEvents[1] as {
    task_id: string;
    event: { turn_id: string; tool_calls: { tool_call_id: string }[] };
  };
  const expected = captured.event.tool_calls.map(({ tool_call_id }) =>
    expect.objectContaining({
      task_id: captured.task_id,
      turn_id: captured.event.turn_id,
      tool_call_id,
      trace: expect.objectContaining({ traceparent: expect.any(String) }),
    }),
  );
  expect(
    [...server.jobSubmissions.values()].map((job) => job["trace_context"]),
  ).toEqual(expected);
  expect(
    [...server.jobSubmissions.values()].map((job) => job["purpose"]),
  ).toEqual(["Open for pickup.", "Close after pickup."]);
});

test("TypeScript job dispatches inherit active trace context unless supplied explicitly", async () => {
  const active = {
    traceId: "11223344556677889900aabbccddeeff",
    spanId: "1122334455667788",
    traceFlags: TraceFlags.SAMPLED,
  };
  const inherited = `00-${active.traceId}-${active.spanId}-01`;
  const explicit = "00-00112233445566778899aabbccddeeff-0011223344556677-01";
  const connection = createRuaClient("http://server");
  try {
    await server.run(
      context.with(trace.setSpanContext(context.active(), active), async () => {
        try {
          const job = {
            steps: [
              {
                control_groups: {
                  follower: {
                    kind: "gripper" as const,
                    gripper_opening: 0.5,
                    max_joint_speed: null,
                  },
                },
              },
            ],
          };
          const run = await connection.startJobExecution(
            job,
            "Check trace inheritance",
          );
          await connection.continueJobExecution(
            run.id,
            job,
            "Check continuation tracing",
          );
          await connection.startCompiledJobExecution(
            "compilation",
            "Check compiled tracing",
          );
          const explicitContext = {
            trace: { traceparent: explicit, tracestate: null },
          };
          await connection.startJobExecution(
            job,
            "Check explicit tracing",
            undefined,
            {
              traceContext: explicitContext,
            },
          );
          await connection.continueJobExecution(
            run.id,
            job,
            "Check explicit continuation tracing",
            { traceContext: explicitContext },
          );
          await connection.startCompiledJobExecution(
            "compilation",
            "Check explicit compiled tracing",
            {},
            undefined,
            explicitContext,
          );
          await connection.startJobExecution(
            job,
            "Check explicit tracing",
            undefined,
            {
              traceContext: {
                task_id: "task",
                turn_id: "turn",
                tool_call_id: "call",
              },
            },
          );
        } finally {
        }
      }),
    );
    expect(
      [...server.jobSubmissions.values()].map(
        (submission) => submission["trace_context"],
      ),
    ).toEqual([
      ...[inherited, inherited, inherited, explicit, explicit, explicit].map(
        (traceparent) =>
          expect.objectContaining({
            trace: { traceparent, tracestate: null },
          }),
      ),
      expect.objectContaining({
        task_id: "task",
        turn_id: "turn",
        tool_call_id: "call",
        trace: { traceparent: inherited, tracestate: null },
      }),
    ]);
  } finally {
    connection.close();
  }
});

test("a refusal ends the run with the provider named", async () => {
  const { result } = await runLoop([{ kind: "refusal", usage: null }]);
  expect(result).toBe("The anthropic model declined the task");
  expect(server.eventsOfType("model_turn")).toEqual([
    { type: "model_turn", turn: { usage: null } },
  ]);
  const span = server
    .finishedSpans()
    .find((candidate) => candidate.name === "chat anthropic");
  expect(span?.status.message).toBe("The model declined the task");
});

test("a failed response ends the task and counts usage without publishing a turn", async () => {
  const message = "Claude response failed schema enforcement";
  const { result } = await runLoop([
    { kind: "failed", message, usage: turn().usage },
  ]);
  expect(server.eventsOfType("model_turn")).toHaveLength(0);
  expect(server.commands).toHaveLength(0);
  expect(server.eventsOfType("run_finished")[0]).toMatchObject({
    usage: { turns: 1, input_tokens: 10, output_tokens: 5 },
  });
  expect(result).toBe(`Model provider error; loop stopped: ${message}`);
  expect(
    server.finishedSpans().find((span) => span.name === "chat anthropic"),
  ).toMatchObject({
    status: { code: "STATUS_CODE_ERROR", message },
    attributes: {
      "gen_ai.usage.input_tokens": 10,
      "gen_ai.usage.output_tokens": 5,
    },
  });
});

test("a provider connection error stops the run without adding usage", async () => {
  const { incomplete, result, usage } = await runLoop([
    new Anthropic.APIConnectionError({ message: "Disconnected" }),
  ]);
  expect(incomplete).toBe(true);
  expect(result).toBe("Model provider error; loop stopped: Disconnected");
  expect(usage.turns).toBe(0);
});

test("an observation that went stale gets error results and a fresh observation, not a command", async () => {
  const { conversation, result } = await runLoop([
    () => {
      server.revision = 1;
      server.emitState();
      return turn(["stop", {}]);
    },
    turn(["finish", { outcome: "succeeded", reason: "recovered" }]),
  ]);
  expect(result).toBe("recovered");
  expect(server.commands).toHaveLength(0);
  const stale = resultsOf(conversation.received[0]);
  expect(stale.texts[0]).toContain("The control group was interrupted");
  expect(stale.observation?.text).toContain(
    "Observation after an interruption.",
  );
});

test.each(["disconnected", "reconnected"])(
  "a %s secondary control group ends the run before another model turn",
  async (mode) => {
    server.controlGroupNames = ["follower", "second"];
    const { result, incomplete } = await runLoop(
      [
        () => {
          server.controlGroupModes.set("second", mode);
          server.emitState();
          return turn(["finish", { outcome: "succeeded", reason: "done" }]);
        },
      ],
      { controlGroups: server.controlGroupNames },
    );
    expect(incomplete).toBe(true);
    expect(result).toContain("Control group second lost its connection");
    expect(server.commands).toHaveLength(0);
  },
);

test("a control group that faulted ends the run during recovery", async () => {
  server.controlGroupMode = "faulted";
  const { result } = await runLoop([]);
  expect(result).toBe("Control group follower is faulted");
});

test("a run records its own session and disconnects when it ends", async () => {
  await runLoop([turn(["finish", { outcome: "succeeded", reason: "ok" }])], {
    record: true,
  });
  expect(server.recordedSessions).toEqual([true]);
  expect(server.requests.at(-1)).toBe("POST /session/disconnect");
  expect(server.historyEvents).toEqual(
    expect.arrayContaining([
      expect.objectContaining({
        event: expect.objectContaining({ kind: "task_started" }),
      }),
      expect.objectContaining({
        event: expect.objectContaining({
          kind: "task_finished",
          outcome: "succeeded",
        }),
      }),
    ]),
  );
});

test("cancelling before motion publishes a terminal task event", async () => {
  const cancellation = new AbortController();
  const { result } = await runLoop(
    [
      () => {
        cancellation.abort();
        return turn(["stop", {}]);
      },
    ],
    { record: true },
    cancellation.signal,
  );
  expect(result).toBe("Run cancelled.");
  expect(server.commands).toHaveLength(0);
  expect(server.historyEvents).toContainEqual(
    expect.objectContaining({
      event: expect.objectContaining({
        kind: "task_finished",
        outcome: "abandoned",
      }),
    }),
  );
});

test("cancellation prevents a pending model response from running tools", async () => {
  const connection = createRuaClient("http://server");
  const abort = new AbortController();
  let completeModelTurn: () => void = () => {};
  const conversation = new ScriptedConversation([]);
  conversation.nextTurn = () =>
    new Promise((resolve) => {
      completeModelTurn = () => resolve(turn(["stop", {}]));
      abort.abort();
    });
  const running = drive(
    config,
    { connection, serverUrl: "http://server" },
    { signal: abort.signal, openConversation: () => conversation },
  );
  try {
    const result = await server.run(running);
    expect(result.cancelled).toBe(true);
    // INVARIANT: A late provider response must not execute any of its proposed tools.
    completeModelTurn();
    await new Promise<void>((resolve) => setImmediate(resolve));
    expect(server.eventsOfType("tool_result")).toEqual([]);
    expect(server.commands).toHaveLength(0);
  } finally {
    connection.close();
  }
});

test.each([
  ["standard", 0.00028],
  ["fast", 0.00056],
] as const)(
  "records the requested %s estimate when Claude omits speed",
  async (inferenceMode, estimate) => {
    const response = turn(["finish", { outcome: "succeeded", reason: "done" }]);
    if (response.usage === null) throw new Error("Expected token usage");
    response.usage.model = "claude-fable-5-2";
    response.usage.cachedInputTokens = 0;
    await runLoop([response], { inferenceMode });
    const modelSpan = server
      .finishedSpans()
      .find((span) => span.name === "chat anthropic");
    expect(modelSpan?.attributes["hebbian.estimated_cost_usd"]).toBeCloseTo(
      estimate,
      10,
    );
  },
);

test("a history-only observe returns its result without another live capture", async () => {
  const { conversation } = await runLoop([
    turn(["observe_robot", { source: "last_job_run" }]),
    turn(["finish", { outcome: "succeeded", reason: "no retained sequence" }]),
  ]);
  const review = resultsOf(conversation.received[0]);
  expect(review.errors).toEqual([true]);
  expect(review.texts[0]).toContain("No job image history is available");
  expect(review.observation).toBeUndefined();
  expect(
    server.requests.filter((request) => request.includes("/observations")),
  ).toHaveLength(1);
});

import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { parseCommandLine } from "../src/cli.js";
import type { LoopConfig } from "../src/loop.js";
import {
  type AgentConfig,
  apiKeyFromEnvironment,
  runAgent,
} from "../src/run.js";
import {
  ScriptedConversation,
  ScriptedServer,
  turn,
} from "./server-harness.js";

const loopConfig: LoopConfig = {
  control_group: "follower",
  task: "Touch the block",
  cameras: ["cam"],
  provider: "anthropic",
  model: "claude-fable-5-2",
  reasoningEffort: "high",
  record: false,
};
const config: AgentConfig = {
  ...loopConfig,
  serverUrl: "http://server",
  apiKey: "unused",
};

let server: ScriptedServer;

beforeEach(() => {
  server = new ScriptedServer();
  server.install();
});

afterEach(() => {
  vi.unstubAllGlobals();
});

test("a task with no control group name uses the server's sole control group", async () => {
  const commandLine = parseCommandLine(
    [
      "--provider",
      "anthropic",
      "--model",
      "claude-fable-5-2",
      "--",
      "Touch the block",
    ],
    {},
  );
  if (commandLine === "help") throw new Error("expected a task");
  const lines: string[] = [];
  const outcome = await server.run(
    runAgent(
      {
        ...commandLine.config,
        serverUrl: config.serverUrl,
        apiKey: config.apiKey,
      },
      {
        openConversation: () =>
          new ScriptedConversation([
            turn(["finish", { outcome: "succeeded", reason: "done" }]),
          ]),
        onEvent: (event) => lines.push(event.line),
      },
    ),
  );
  expect(outcome).toMatchObject({
    kind: "completed",
    result: "done",
    usage: { turns: 1, input_tokens: 10 },
  });
  expect(lines.length).toBeGreaterThan(0);
  expect(server.eventsOfType("run_started")).toMatchObject([
    {
      control_group: "follower",
      task: "Touch the block",
      model: "claude-fable-5-2",
    },
  ]);
});

test("a task with no control group name on a multi-group server requires selection", async () => {
  server.controlGroupNames = ["left", "right"];
  const { control_group: _control_group, ...unnamedConfig } = config;
  const outcome = await server.run(runAgent(unnamedConfig));
  expect(outcome).toMatchObject({
    kind: "failed",
    reason: "Select a control group from: left, right",
  });
});

test("one viewer agent task submits both named control groups in a coordinated step", async () => {
  server.controlGroupNames = ["left", "right", "spare"];
  const outcome = await server.run(
    runAgent(
      { ...config, control_group: "left", control_groups: ["left", "right"] },
      {
        openConversation: () =>
          new ScriptedConversation([
            turn([
              "run_job",
              {
                purpose: "Try an unselected control group",
                steps: [
                  { control_groups: { spare: { gripper_opening: 0.4 } } },
                ],
              },
            ]),
            turn([
              "run_job",
              {
                purpose: "Open both grippers together",
                steps: [
                  {
                    control_groups: {
                      left: { gripper_opening: 0.4 },
                      right: { gripper_opening: 0.4 },
                    },
                  },
                ],
              },
            ]),
            turn(["finish", { outcome: "succeeded", reason: "done" }]),
          ]),
      },
    ),
  );
  expect(outcome.kind).toBe("completed");
  expect([...server.jobSubmissions.values()]).toMatchObject([
    {
      program: {
        kind: "source",
        job: {
          steps: [
            {
              control_groups: {
                left: { gripper_opening: 0.4 },
                right: { gripper_opening: 0.4 },
              },
            },
          ],
        },
      },
    },
  ]);
});

test("aborting ends the agent task as stopped", async () => {
  const cancellation = new AbortController();
  const outcome = await server.run(
    runAgent(config, {
      signal: cancellation.signal,
      openConversation: () =>
        new ScriptedConversation([
          () => {
            cancellation.abort();
            return turn(["stop", {}]);
          },
        ]),
    }),
  );
  expect(outcome.kind).toBe("stopped");
});

test("a loop that throws is a failed outcome, not a rejection", async () => {
  const outcome = await server.run(
    runAgent(config, {
      openConversation: () => new ScriptedConversation([new Error("boom")]),
    }),
  );
  expect(outcome).toMatchObject({ kind: "failed", reason: "boom" });
});

test("a missing API key names the variable and never a value", () => {
  expect(() => apiKeyFromEnvironment("openai", {})).toThrow("OPENAI_API_KEY");
  expect(apiKeyFromEnvironment("openai", { OPENAI_API_KEY: "k" })).toBe("k");
});

import { expect, test } from "vitest";
import {
  buildRunRequest,
  decideStart,
  defaultRunArms,
  formatElapsed,
  inferenceModeOptions,
  type Run,
  type RunFormValues,
  runStatusLine,
} from "../src/run-logic.js";

const startedAt = 1_000_000;

function runIn(phase: Run["phase"]): Run {
  return {
    id: "abc",
    createdAt: startedAt,
    request: {
      arm: "follower",
      task: "stack the cups",
      record: true,
      cameras: [],
      optionalCameras: [],
      settings: {
        provider: "openai",
        model: "gpt-6.2-astra",
        reasoningEffort: "high",
        inferenceMode: "standard",
      },
    },
    phase,
    output: [],
  };
}

const running = runIn({ state: "running", startedAt });
const stopping = runIn({ state: "stopping", startedAt });
function ended(
  outcome: Extract<Run["phase"], { state: "ended" }>["outcome"],
  endedAt: number,
) {
  return runIn({ state: "ended", startedAt, endedAt, outcome });
}

const form = {
  task: "  stack the cups  ",
  arm: "follower",
  cameras: "  chest,wrist_r ",
  optionalCameras: "",
  provider: "openai",
  model: "gpt-6.2-astra",
  reasoningEffort: "high",
  inferenceMode: "standard",
} satisfies RunFormValues;
const arms = ["follower", "other"];

test("a described task on a known arm may start, with a trimmed request", () => {
  const decision = decideStart(form, null, arms, false);
  expect(decision.kind).toBe("allowed");
  if (decision.kind !== "allowed") return;
  expect(decision.request).toMatchObject({
    task: "stack the cups",
    cameras: ["chest", "wrist_r"],
    settings: {
      provider: "openai",
      model: "gpt-6.2-astra",
      reasoningEffort: "high",
    },
  });
});

test("runs default to enabled arms even with a single arm", () => {
  expect(
    defaultRunArms([
      { arm: "left", mode: "holding" },
      { arm: "right", mode: "moving" },
      { arm: "spare", mode: "disabled" },
      { arm: "offline", mode: "reconnected" },
    ]),
  ).toEqual(["left", "right"]);
  expect(defaultRunArms([{ arm: "left", mode: "disabled" }])).toEqual([]);
  expect(defaultRunArms([{ arm: "left", mode: "holding" }])).toEqual(["left"]);
});

test("a coordinated task includes only the selected arms in one run", () => {
  const decision = decideStart(
    { ...form, arms },
    null,
    [...arms, "spare"],
    false,
  );
  expect(decision).toMatchObject({ kind: "allowed", request: { arms } });
  expect(decideStart({ ...form, arms }, null, ["follower"], false)).toEqual({
    kind: "blocked",
    reason: "Wait for all selected arms to connect.",
  });
});

test("run state, a blank task, an unknown arm or a missing model choice blocks Start", () => {
  expect(
    decideStart(
      form,
      ended({ kind: "completed" }, startedAt + 4000),
      arms,
      false,
    ).kind,
  ).toBe("allowed");
  expect(
    decideStart(form, ended({ kind: "stopped" }, startedAt + 4000), arms, false)
      .kind,
  ).toBe("allowed");
  for (const run of [running, stopping]) {
    expect(decideStart(form, run, arms, false)).toMatchObject({
      kind: "blocked",
      reason: expect.stringContaining(run.phase.state),
    });
  }
  expect(decideStart(form, null, arms, true)).toMatchObject({
    kind: "blocked",
    reason: expect.stringContaining("Starting"),
  });
  expect(
    decideStart({ ...form, task: "   " }, null, arms, false),
  ).toMatchObject({ kind: "blocked", reason: expect.stringContaining("task") });
  expect(
    decideStart({ ...form, arm: "ghost" }, null, arms, false),
  ).toMatchObject({ kind: "blocked", reason: "Choose an arm." });
  expect(
    decideStart({ ...form, provider: "", model: "" }, null, arms, false),
  ).toEqual({
    kind: "blocked",
    reason: "Choose a model provider.",
  });
  expect(decideStart({ ...form, model: "" }, null, arms, false)).toEqual({
    kind: "blocked",
    reason: "Choose a model.",
  });
  expect(decideStart(form, null, [], false)).toMatchObject({
    kind: "blocked",
    reason: expect.stringContaining("arms"),
  });
});

test("xhigh starts unless the chosen Gemini model lacks it", () => {
  const xhigh = { ...form, reasoningEffort: "xhigh" } as const;
  expect(decideStart(xhigh, null, arms, false)).toMatchObject({
    kind: "allowed",
    request: { settings: { reasoningEffort: "xhigh" } },
  });
  expect(
    decideStart(
      { ...xhigh, provider: "gemini", model: "gemini-4-hydrogen" },
      null,
      arms,
      false,
    ).kind,
  ).toBe("allowed");
  expect(
    decideStart(
      { ...xhigh, provider: "gemini", model: "gemini-4-carbon" },
      null,
      arms,
      false,
    ),
  ).toMatchObject({
    kind: "blocked",
    reason: expect.stringContaining("gemini-4-carbon"),
  });
});

test("model choices and blank cameras reach the request", () => {
  expect(
    buildRunRequest({
      ...form,
      provider: "openai",
      model: " custom ",
    }).settings,
  ).toEqual({
    provider: "openai",
    model: "custom",
    reasoningEffort: "high",
    inferenceMode: "standard",
  });
  expect(buildRunRequest({ ...form, cameras: "   " }).cameras).toEqual([]);
});

test("the viewer labels Gemini's fast tier Priority", () => {
  expect(inferenceModeOptions("gemini")).toContainEqual(
    expect.objectContaining({ label: "Priority" }),
  );
});

test("the viewer requests the selected inference mode and blocks an unsupported choice", () => {
  const ultrafast = {
    ...form,
    provider: "openai",
    model: "gpt-6-astra",
    inferenceMode: "ultrafast",
  } as const;
  expect(decideStart(ultrafast, null, arms, false)).toMatchObject({
    kind: "allowed",
    request: { settings: { inferenceMode: "ultrafast" } },
  });
  expect(
    decideStart({ ...ultrafast, model: "gpt-5.6" }, null, arms, false),
  ).toMatchObject({
    kind: "blocked",
    reason: expect.stringContaining("gpt-5.6"),
  });
});

test("the status line shows elapsed time against now, or the run's own duration once ended", () => {
  expect(runStatusLine(null, 5000)).toBe("No run yet.");
  expect(runStatusLine(running, 1012)).toBe("running · 12 s");
  expect(
    runStatusLine(
      ended({ kind: "failed", detail: "no key" }, startedAt + 34_000),
      9999,
    ),
  ).toBe("Last run failed · 34 s");
  expect(
    runStatusLine(
      ended({ kind: "incomplete", detail: "no server" }, startedAt + 5000),
      9999,
    ),
  ).toBe("Last run incomplete · 5 s");
});

test("elapsed time formats minutes and hours and never goes negative", () => {
  expect([0, 59.9, 65, 3725, -4].map(formatElapsed)).toEqual([
    "0 s",
    "59 s",
    "1 min 05 s",
    "1 h 02 min",
    "0 s",
  ]);
});

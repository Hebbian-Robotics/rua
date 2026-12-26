import { expect, test } from "vitest";
import {
  decideStart,
  defaultRunControlGroups,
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
      control_group: "follower",
      task: "stack the cups",
      record: true,
      cameras: [],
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
  control_group: "follower",
  cameras: "  chest,wrist_r ",
  provider: "openai",
  model: "gpt-6.2-astra",
  reasoningEffort: "high",
  inferenceMode: "standard",
} satisfies RunFormValues;
const control_groups = ["follower", "other"];

test("a described task on a known control group may start, with a trimmed request", () => {
  const decision = decideStart(form, null, control_groups, false);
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

test("runs default to enabled control groups even with a single control group", () => {
  expect(
    defaultRunControlGroups([
      { control_group: "left", mode: "holding" },
      { control_group: "right", mode: "moving" },
      { control_group: "spare", mode: "disabled" },
      { control_group: "offline", mode: "reconnected" },
    ]),
  ).toEqual(["left", "right"]);
  expect(
    defaultRunControlGroups([{ control_group: "left", mode: "disabled" }]),
  ).toEqual([]);
  expect(
    defaultRunControlGroups([{ control_group: "left", mode: "holding" }]),
  ).toEqual(["left"]);
});

test("a coordinated task includes only the selected control groups in one run", () => {
  const decision = decideStart(
    { ...form, control_groups },
    null,
    [...control_groups, "spare"],
    false,
  );
  expect(decision).toMatchObject({
    kind: "allowed",
    request: { control_groups },
  });
  expect(
    decideStart({ ...form, control_groups }, null, ["follower"], false),
  ).toEqual({
    kind: "blocked",
    reason: "Wait for all selected control groups to connect.",
  });
});

test("run state, a blank task, an unknown control group or a missing model choice blocks Start", () => {
  expect(
    decideStart(
      form,
      ended({ kind: "completed" }, startedAt + 4000),
      control_groups,
      false,
    ).kind,
  ).toBe("allowed");
  expect(
    decideStart(
      form,
      ended({ kind: "stopped" }, startedAt + 4000),
      control_groups,
      false,
    ).kind,
  ).toBe("allowed");
  for (const run of [running, stopping]) {
    expect(decideStart(form, run, control_groups, false)).toMatchObject({
      kind: "blocked",
      reason: expect.stringContaining(run.phase.state),
    });
  }
  expect(decideStart(form, null, control_groups, true)).toMatchObject({
    kind: "blocked",
    reason: expect.stringContaining("Starting"),
  });
  expect(
    decideStart({ ...form, task: "   " }, null, control_groups, false),
  ).toMatchObject({ kind: "blocked", reason: expect.stringContaining("task") });
  expect(
    decideStart(
      { ...form, control_group: "ghost" },
      null,
      control_groups,
      false,
    ),
  ).toMatchObject({ kind: "blocked", reason: "Choose a control group." });
  expect(
    decideStart(
      { ...form, provider: "", model: "" },
      null,
      control_groups,
      false,
    ),
  ).toEqual({
    kind: "blocked",
    reason: "Choose a model provider.",
  });
  expect(
    decideStart({ ...form, model: "" }, null, control_groups, false),
  ).toEqual({
    kind: "blocked",
    reason: "Choose a model.",
  });
  expect(decideStart(form, null, [], false)).toMatchObject({
    kind: "blocked",
    reason: expect.stringContaining("control_groups"),
  });
});

test("xhigh starts unless the chosen Gemini model lacks it", () => {
  const xhigh = { ...form, reasoningEffort: "xhigh" } as const;
  expect(decideStart(xhigh, null, control_groups, false)).toMatchObject({
    kind: "allowed",
    request: { settings: { reasoningEffort: "xhigh" } },
  });
  expect(
    decideStart(
      { ...xhigh, provider: "gemini", model: "gemini-4-hydrogen" },
      null,
      control_groups,
      false,
    ).kind,
  ).toBe("allowed");
  expect(
    decideStart(
      { ...xhigh, provider: "gemini", model: "gemini-4-carbon" },
      null,
      control_groups,
      false,
    ),
  ).toMatchObject({
    kind: "blocked",
    reason: expect.stringContaining("gemini-4-carbon"),
  });
});

test("the viewer labels Gemini's fast tier Priority", () => {
  expect(inferenceModeOptions("gemini")).toEqual([
    { value: "standard", label: "Standard" },
    { value: "fast", label: "Priority" },
  ]);
});

test("the viewer requests the selected inference mode and blocks an unsupported choice", () => {
  const ultrafast = {
    ...form,
    provider: "openai",
    model: "gpt-6-astra",
    inferenceMode: "ultrafast",
  } as const;
  expect(decideStart(ultrafast, null, control_groups, false)).toMatchObject({
    kind: "allowed",
    request: { settings: { inferenceMode: "ultrafast" } },
  });
  expect(
    decideStart(
      { ...ultrafast, model: "gpt-5.6" },
      null,
      control_groups,
      false,
    ),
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
  expect(
    runStatusLine(ended({ kind: "completed" }, startedAt), startedAt),
  ).toBe("Last run completed · 0 s");
  expect(
    runStatusLine(ended({ kind: "completed" }, startedAt + 59_900), 0),
  ).toBe("Last run completed · 59 s");
  expect(
    runStatusLine(ended({ kind: "completed" }, startedAt + 65_000), 0),
  ).toBe("Last run completed · 1 min 05 s");
  expect(
    runStatusLine(ended({ kind: "completed" }, startedAt + 3_725_000), 0),
  ).toBe("Last run completed · 1 h 02 min");
  expect(runStatusLine(running, 999)).toBe("running · 0 s");
});

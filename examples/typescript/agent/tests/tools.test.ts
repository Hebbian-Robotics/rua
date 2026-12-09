import { expect, test } from "vitest";
import {
  AGENT_TOOLS,
  TaskProgress,
  taskProgressInputSchema,
  updatePlanInputSchema,
} from "../src/tools.js";

test("a plan may have at most one active step", () => {
  const plan = (statuses: string[]) => ({
    steps: statuses.map((status, index) => ({ text: `step ${index}`, status })),
  });
  expect(
    updatePlanInputSchema.safeParse(plan(["done", "active", "pending"]))
      .success,
  ).toBe(true);
  expect(
    updatePlanInputSchema.safeParse(plan(["active", "active"])).success,
  ).toBe(false);
});

test("task progress snapshots the plan and notes for the viewer", () => {
  const progress = new TaskProgress("Touch the block");
  progress.plan = updatePlanInputSchema.parse({
    steps: [
      { text: "look\nclosely", status: "done" },
      { text: "reach", status: "active" },
    ],
    note: "n",
  });
  progress.notes = ["block is red\r\nand small"];
  expect(JSON.parse(progress.viewerSnapshot())).toEqual({
    task: "Touch the block",
    plan: progress.plan.steps,
    notes: ["block is red\r\nand small"],
  });
});

test("the loop's tools describe themselves with plain JSON schemas", () => {
  for (const tool of AGENT_TOOLS) {
    expect(tool.parametersSchema["type"]).toBe("object");
    expect(tool.parametersSchema).not.toHaveProperty("$schema");
  }
});

test("task progress input accepts a plan, notes, both or neither, and rejects unknown fields", () => {
  const plan = { steps: [{ text: "reach", status: "active" }] };
  expect(taskProgressInputSchema.safeParse({}).success).toBe(true);
  expect(taskProgressInputSchema.safeParse({ plan }).success).toBe(true);
  expect(taskProgressInputSchema.safeParse({ notes: ["a"] }).success).toBe(
    true,
  );
  expect(taskProgressInputSchema.safeParse({ plan, notes: null }).success).toBe(
    true,
  );
  expect(taskProgressInputSchema.safeParse({ memo: "x" }).success).toBe(false);
});

test("task progress reads back the current plan and notes", () => {
  const progress = new TaskProgress("Touch the block");
  expect(JSON.parse(progress.modelSnapshot())).toEqual({
    plan: null,
    notes: [],
  });
  progress.plan = updatePlanInputSchema.parse({
    steps: [{ text: "reach", status: "active" }],
  });
  progress.notes = ["block is red"];
  expect(JSON.parse(progress.modelSnapshot())).toEqual({
    plan: { steps: [{ text: "reach", status: "active" }] },
    notes: ["block is red"],
  });
});

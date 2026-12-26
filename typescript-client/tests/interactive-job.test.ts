import { expect, test } from "vitest";
import { createInteractiveJob } from "../src/interactive-job.js";

test("a slow link keeps the newest target and release drops any unsent input", async () => {
  const received: number[][] = [];
  const motion = createInteractiveJob(
    async (input) => {
      if (input.kind === "input" && input.input.kind === "target") {
        received.push(input.input.target.position);
      }
      return "run";
    },
    {
      control_group: "arm",
      expectedRevision: 1,
      onError(error) {
        throw error;
      },
    },
  );
  const send = (x: number) =>
    motion.update({ position: [x, 0, 0], orientation: null });
  send(1);
  await Promise.resolve();
  send(2);
  send(3);
  await Promise.resolve();
  send(4);
  await motion.finish();
  send(5);
  expect(received).toEqual([
    [1, 0, 0],
    [3, 0, 0],
  ]);
});

test("hold follows the pending target and precedes the next gesture", async () => {
  const received: string[] = [];
  let acknowledge = () => {};
  const pending = new Promise<void>((resolve) => {
    acknowledge = resolve;
  });
  const job = createInteractiveJob(
    async (request) => {
      if (request.kind === "input") {
        received.push(request.input.kind);
        if (received.length === 1) await pending;
      }
      return "run";
    },
    {
      control_group: "arm",
      expectedRevision: 1,
      onError(error) {
        throw error;
      },
    },
  );
  job.update({ position: [1, 0, 0], orientation: null });
  await Promise.resolve();
  const held = job.hold();
  job.update({ position: [2, 0, 0], orientation: null });
  await Promise.resolve();
  expect(received).toEqual(["target"]);
  acknowledge();
  await held;
  await Promise.resolve();
  expect(received).toEqual(["target", "hold", "target"]);
  await job.finish();
});

test("a failed finish can be retried without reopening motion", async () => {
  const received: string[] = [];
  const job = createInteractiveJob(
    async (request) => {
      if (request.kind === "input") {
        received.push(request.input.kind);
        if (received.length === 1) throw new Error("offline");
      }
      return "run";
    },
    {
      control_group: "arm",
      expectedRevision: 1,
      onError(error) {
        throw error;
      },
    },
  );
  await expect(job.finish()).rejects.toThrow("offline");
  job.update({ position: [1, 0, 0], orientation: null });
  await job.finish();
  expect(received).toEqual(["finish", "finish"]);
});

test("hold discards a pose still waiting for admission", async () => {
  const received: string[] = [];
  const job = createInteractiveJob(
    async (request) => {
      if (request.kind === "input") received.push(request.input.kind);
      return "run";
    },
    {
      control_group: "arm",
      expectedRevision: 1,
      onError(error) {
        throw error;
      },
    },
  );
  job.update({ position: [1, 0, 0], orientation: null });
  await job.hold();
  expect(received).toEqual(["hold"]);
});

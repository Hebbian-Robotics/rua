import { expect, test } from "vitest";
import { createLiveMotion } from "../src/live-motion.js";

test("a slow link keeps the newest target and release drops any unsent input", async () => {
  const received: number[][] = [];
  const motion = createLiveMotion(
    async (input) => {
      if (input.kind === "update") {
        received.push(input.target.position);
      }
      return { motion_id: "motion" };
    },
    {
      arm: "arm",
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

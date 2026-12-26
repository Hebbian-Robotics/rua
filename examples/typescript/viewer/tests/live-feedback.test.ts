import { expect, test } from "vitest";
import { createFeedbackTracker } from "../src/live-feedback.js";

test("feedback depends on when a new sample arrives, regardless of its Unix time", () => {
  let elapsed = 0;
  const feedback = createFeedbackTracker(() => elapsed);
  const recentControlGroup = {
    control_group: "recent",
    sampled_unix_nano: "1",
  };
  const delayedControlGroup = {
    control_group: "delayed",
    sampled_unix_nano: "9999999999999999999",
  };

  expect(feedback.receivingState()).toBe(false);
  feedback.observe([recentControlGroup, delayedControlGroup]);
  expect(feedback.hasRecentSample("recent")).toBe(true);

  elapsed = 501;
  feedback.observe([
    { ...recentControlGroup, sampled_unix_nano: "2" },
    delayedControlGroup,
  ]);
  expect(feedback.hasRecentSample("recent")).toBe(true);
  expect(feedback.hasRecentSample("delayed")).toBe(false);
  expect(feedback.receivingState()).toBe(true);

  elapsed += 2_000;
  expect(feedback.receivingState()).toBe(false);
  feedback.observe([{ ...recentControlGroup, sampled_unix_nano: "3" }]);
  feedback.reset();
  expect(feedback.hasRecentSample("recent")).toBe(false);
  expect(feedback.receivingState()).toBe(false);
});

import { expect, test } from "vitest";
import {
  controlGroupAcceptsManualControl,
  manualMoveBlockedReason,
  previewMatchesSelection,
} from "../src/features/control/manual-control-logic.js";

const ready = {
  ownershipReason: null,
  controlGroupMode: "holding" as const,
  hasTarget: true,
  hasConfirmedPreview: true,
  projectionValidity: true,
};

test("manual control requires an enabled control group and can take over while it moves", () => {
  expect(controlGroupAcceptsManualControl("holding")).toBe(true);
  expect(controlGroupAcceptsManualControl("moving")).toBe(true);
  for (const mode of [
    null,
    "disabled",
    "reconnected",
    "faulted",
    "disconnected",
  ] as const)
    expect(controlGroupAcceptsManualControl(mode)).toBe(false);
});

test("a move requires control, a holding control group, and a current validated preview", () => {
  expect(manualMoveBlockedReason(ready)).toBeNull();
  for (const change of [
    { ownershipReason: "An active job reserves this control group." },
    { controlGroupMode: "disabled" as const },
    { hasTarget: false },
    { hasConfirmedPreview: false },
  ])
    expect(manualMoveBlockedReason({ ...ready, ...change })).not.toBeNull();
});

test("preview safety checks distinguish pending evaluation from a blocked pose", () => {
  expect(manualMoveBlockedReason({ ...ready, projectionValidity: null })).toBe(
    "Checking preview safety.",
  );
  expect(manualMoveBlockedReason({ ...ready, projectionValidity: false })).toBe(
    "Preview blocked by the table surface or model unavailable.",
  );
});

test("a confirmed preview cannot be reused for a different control group, target, or orientation", () => {
  const base = {
    confirmed: {
      control_group: "left",
      requestPose: { position: [0.2, 0, 0.1] },
    },
    control_group: "left",
    projectionControlGroup: "left",
    target: [0.2, 0, 0.1],
    orientation: null,
  };
  expect(previewMatchesSelection(base)).toBe(true);
  expect(previewMatchesSelection({ ...base, control_group: "right" })).toBe(
    false,
  );
  expect(
    previewMatchesSelection({ ...base, projectionControlGroup: "right" }),
  ).toBe(false);
  expect(previewMatchesSelection({ ...base, target: [0.3, 0, 0.1] })).toBe(
    false,
  );
  expect(
    previewMatchesSelection({
      ...base,
      orientation: { kind: "grasp", approach: "down", jaw_yaw_radians: 0 },
    }),
  ).toBe(false);
});

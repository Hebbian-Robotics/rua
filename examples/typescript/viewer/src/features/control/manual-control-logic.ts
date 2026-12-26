import type { ControlGroupState } from "hebbian-rua";
import type { MotionLimits } from "../../../shared/run-api.js";
import { previewRequest } from "../../pose-projection.js";

export function controlGroupAcceptsManualControl(
  controlGroupMode: ControlGroupState["mode"] | null,
): boolean {
  return controlGroupMode === "holding" || controlGroupMode === "moving";
}

export function manualMoveBlockedReason({
  ownershipReason,
  controlGroupMode,
  hasTarget,
  hasConfirmedPreview,
  projectionValidity,
}: {
  ownershipReason: string | null;
  controlGroupMode: ControlGroupState["mode"] | null;
  hasTarget: boolean;
  hasConfirmedPreview: boolean;
  projectionValidity: boolean | null;
}): string | null {
  if (ownershipReason !== null) return ownershipReason;
  if (controlGroupMode === null) return "Waiting for robot state.";
  if (controlGroupMode !== "holding")
    return "Enable the control group and wait for it to hold.";
  if (!hasTarget) return "Set a goal first.";
  if (!hasConfirmedPreview) return "Waiting for a confirmed preview.";
  if (projectionValidity === null) return "Checking preview safety.";
  if (!projectionValidity)
    return "Preview blocked by the table surface or model unavailable.";
  return null;
}

// ROBOT-SAFETY: A confirmation applies only to the control group, target and orientation it solved.
export function previewMatchesSelection({
  confirmed,
  control_group,
  projectionControlGroup,
  target,
  orientation,
  motionLimits,
}: {
  confirmed: {
    control_group: string;
    requestPose: import("hebbian-rua").PreviewPose;
  } | null;
  control_group: string;
  projectionControlGroup: string | null;
  target: number[] | null;
  orientation: import("../../pose-projection.js").Orientation | null;
  motionLimits?: MotionLimits;
}): boolean {
  if (
    !confirmed ||
    !target ||
    confirmed.control_group !== control_group ||
    projectionControlGroup !== control_group
  )
    return false;
  const request = previewRequest(target, orientation, motionLimits);
  return JSON.stringify(confirmed.requestPose) === JSON.stringify(request);
}

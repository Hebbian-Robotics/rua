import type { ControlGroupState } from "hebbian-rua";

export function isPowerOff({ mode }: Pick<ControlGroupState, "mode">): boolean {
  return mode === "disabled" || mode === "reconnected";
}

export function controlModeLockReason(
  control_groups: readonly Pick<ControlGroupState, "mode">[],
  agentRunActive: boolean,
  changingControlGroupPower: boolean,
): string | null {
  if (control_groups.length === 0) return "Waiting for control group status.";
  if (agentRunActive) return "End the agent run before switching modes.";
  if (changingControlGroupPower)
    return "Wait for the control group power change to finish.";
  if (!control_groups.every(isPowerOff)) {
    return control_groups.length === 1
      ? "Disable the control group to switch modes."
      : "Disable all control groups to switch modes.";
  }
  return null;
}

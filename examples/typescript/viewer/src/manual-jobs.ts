import type { RobotCommand } from "hebbian-rua";
import { serverConnection } from "./viewer-connection.js";

let demonstrationLabel = "";

export const manualJobs = {
  get demonstrationLabel() {
    return demonstrationLabel;
  },
  setDemonstrationLabel(label: string): void {
    demonstrationLabel = label;
  },
  send(
    control_group: string,
    command: RobotCommand,
    expectedRevision: number,
    gripperOpening?: number,
  ) {
    return serverConnection.sendCommand(control_group, command, {
      expectedRevision,
      gripperOpening,
      demonstrationLabel: demonstrationLabel.trim() || undefined,
    });
  },
};

export function groupControl(control_group: string) {
  return serverConnection.controlGroup(control_group, {
    waitForOutcome: false,
  });
}

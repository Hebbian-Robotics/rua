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
    controlGroup: string,
    command: RobotCommand,
    expectedRevision: number,
    gripperOpening?: number,
  ) {
    return serverConnection.sendCommand(controlGroup, command, {
      expectedRevision,
      gripperOpening,
      demonstrationLabel: demonstrationLabel.trim() || undefined,
    });
  },
};

export function groupControl(controlGroup: string) {
  return serverConnection.controlGroup(controlGroup, {
    waitForOutcome: false,
  });
}

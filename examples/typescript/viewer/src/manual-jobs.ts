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
    arm: string,
    command: RobotCommand,
    expectedRevision: number,
    gripperOpening?: number,
  ) {
    return serverConnection.sendCommand(arm, command, {
      expectedRevision,
      gripperOpening,
      demonstrationLabel: demonstrationLabel.trim() || undefined,
    });
  },
  rehome(arm: string, signal: AbortSignal) {
    return serverConnection.sendCommand(
      arm,
      { kind: "rehome" },
      {
        waitForOutcome: true,
        signal,
        demonstrationLabel: demonstrationLabel.trim() || undefined,
      },
    );
  },
};

export function armControl(arm: string) {
  return serverConnection.arm(arm, { waitForOutcome: false });
}

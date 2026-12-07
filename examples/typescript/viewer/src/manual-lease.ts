import {
  armMotionCommands,
  type CommandAnswer,
  type Lease,
  LeaseHeldElsewhereError,
  type RobotCommand,
} from "hebbian-rua";
import {
  type AcquireOutcome,
  isLeaseHeldElsewhere,
  newManualLabel,
} from "./control-logic.js";
import { errorMessage } from "./errors.js";
import { serverConnection, type ViewerLease } from "./viewer-connection.js";

export interface ManualLease {
  readonly label: string;
  readonly demonstrationLabel: string;
  holdsLease(): boolean;

  acquire(mode?: "acquire" | "take"): Promise<AcquireOutcome>;

  returnLease(): Promise<void>;
  setDemonstrationLabel(label: string): void;

  send(
    arm: string,
    command: RobotCommand,
    signal?: AbortSignal,
    operationId?: string,
  ): Promise<CommandAnswer>;

  updateStreamGoal: Lease["updateStreamGoal"];
  finishStream: Lease["finishStream"];

  rehome(arm: string, signal: AbortSignal): Promise<CommandAnswer>;

  onChange(listener: () => void): () => void;
}

export function createManualLease(
  connection: Pick<typeof serverConnection, "acquireLease" | "onLeaseLost">,
  randomHex: () => string = () =>
    Math.floor(Math.random() * 0x10000)
      .toString(16)
      .padStart(4, "0"),
): ManualLease {
  const label = newManualLabel(randomHex());
  let held = false;
  let current: ViewerLease | null = null;
  let demonstrationLabel = "";
  let returningLease: Promise<void> | null = null;
  const listeners = new Set<() => void>();

  function setHeld(nowHeld: boolean): void {
    if (!nowHeld) current = null;
    if (held === nowHeld) return;
    held = nowHeld;
    for (const listener of listeners) listener();
  }
  connection.onLeaseLost(() => setHeld(false));

  return {
    label,
    holdsLease: () => held,
    async acquire(mode): Promise<AcquireOutcome> {
      try {
        await returningLease;
        const lease = await connection.acquireLease(label, mode);
        current = lease;
        setHeld(true);
        return { kind: "granted", leaseSeconds: lease.leaseSeconds };
      } catch (error: unknown) {
        if (error instanceof LeaseHeldElsewhereError) {
          const { status } = error.answer;
          return status
            ? { kind: "refused", heldBy: status }
            : { kind: "failed", message: "The lease was not granted" };
        }
        return {
          kind: "failed",
          message: `Could not reach the server: ${errorMessage(error)}`,
        };
      }
    },
    returnLease(): Promise<void> {
      if (returningLease) return returningLease;
      const lease = current;
      if (lease === null) return Promise.resolve();
      returningLease = lease
        .return()
        .catch((error: unknown) => {
          console.warn("Could not return manual lease", error);
        })
        .finally(() => {
          returningLease = null;
        });
      setHeld(false);
      return returningLease;
    },
    get demonstrationLabel() {
      return demonstrationLabel;
    },
    setDemonstrationLabel(label) {
      demonstrationLabel = label;
    },
    async send(
      arm: string,
      command: RobotCommand,
      signal?: AbortSignal,
      operationId?: string,
    ): Promise<CommandAnswer> {
      if (current === null) throw new Error("Manual control is not connected");
      const answer = await current.sendCommand(arm, command, {
        signal,
        operationId,
        demonstrationLabel: demonstrationLabel.trim() || undefined,
      });
      if (isLeaseHeldElsewhere(answer)) setHeld(false);
      return answer;
    },
    async updateStreamGoal(operationId, goal, signal) {
      if (current === null) throw new Error("Manual control is not connected");
      const answer = await current.updateStreamGoal(operationId, goal, signal);
      if (isLeaseHeldElsewhere(answer)) setHeld(false);
      return answer;
    },
    async finishStream(operationId, signal) {
      if (current === null) throw new Error("Manual control is not connected");
      const answer = await current.finishStream(operationId, signal);
      if (isLeaseHeldElsewhere(answer)) setHeld(false);
      return answer;
    },
    async rehome(arm: string, signal: AbortSignal): Promise<CommandAnswer> {
      if (current === null) throw new Error("Manual control is not connected");
      const answer = await current.rehome(arm, {
        signal,
        demonstrationLabel: demonstrationLabel.trim() || undefined,
      });
      if (isLeaseHeldElsewhere(answer)) setHeld(false);
      return answer;
    },
    onChange(listener: () => void): () => void {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
  };
}

export const manualLease: ManualLease = createManualLease(serverConnection);

export function sendArmCommand(
  arm: string,
  command: RobotCommand,
  lease: ManualLease = manualLease,
): Promise<CommandAnswer> {
  return lease.send(arm, command);
}

export function armMotion(
  arm: string,
  signal?: AbortSignal,
  operationId?: string,
) {
  return armMotionCommands((command) =>
    manualLease.send(arm, command, signal, operationId),
  );
}

export function armControl(arm: string) {
  return serverConnection.arm(arm, { waitForOutcome: false });
}

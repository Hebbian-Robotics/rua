import { commandResult, type RobotState } from "hebbian-rua";
import { useState } from "react";
import { Button } from "@/components/ui/button.js";
import {
  NativeSelect,
  NativeSelectOption,
} from "@/components/ui/native-select.js";
import { describeCommandOutcome } from "../../command-outcome.js";
import { errorMessage } from "../../errors.js";
import { armControl } from "../../manual-jobs.js";
import { ConfirmationDialog } from "../../shared/confirmation-dialog.js";
import {
  formatMotionDetail,
  isJointTargetOutsideLimits,
} from "../../shared/measurements.js";
import { serverConnection } from "../../viewer-connection.js";
import type { useRobotSession } from "../session/session-controls.js";
import { isPowerOff } from "./control-mode.js";
import { InterlockStatus } from "./interlock-status.js";

async function waitForServerState(
  predicate: (state: RobotState) => boolean,
): Promise<void> {
  const current = serverConnection.getState();
  if (current && predicate(current)) return;
  await new Promise<void>((resolve, reject) => {
    const deadline = window.setTimeout(() => {
      finish(() => reject(new Error("Timed out waiting for the arm state.")));
    }, 10000);
    const unsubscribe = serverConnection.onState((state) => {
      if (predicate(state)) finish(resolve);
    });
    function finish(settle: () => void): void {
      window.clearTimeout(deadline);
      unsubscribe();
      settle();
    }
  });
}

function canRequestDisable({ mode }: RobotState["arms"][number]): boolean {
  return mode === "holding" || mode === "moving";
}

type PowerChange = "enable" | "disable" | "disableImmediately";

export function ArmControl({
  robotSession,
  serverState,
  armName,
  onSelectArm,
  runActive,
  onPowerTransition,
  stopControl,
  stopFeedback,
}: {
  robotSession: ReturnType<typeof useRobotSession>;
  serverState: RobotState | null;
  armName: string;
  onSelectArm: (name: string) => void;
  runActive: boolean;
  onPowerTransition: (changing: boolean) => void;
  stopControl: React.ReactNode;
  stopFeedback: React.ReactNode;
}) {
  const [pending, setPending] = useState<PowerChange | null>(null);
  const [message, setMessage] = useState("");
  const { connectedToRobot, change, session } = robotSession;
  const busy = pending !== null || change.isPending;
  const canConnect = session?.phase.state !== "ending" && !busy && !runActive;
  const hasArmChoices = (serverState?.arms.length ?? 0) > 1;
  const arm = serverState?.arms.find((candidate) => candidate.arm === armName);
  const lastOutcome = arm?.last_command
    ? describeCommandOutcome(arm.last_command)
    : null;
  const powerOff = arm && isPowerOff(arm);
  const showDisable = arm && canRequestDisable(arm);
  const otherArmsOff = serverState?.arms.every(
    (item) => item.arm === armName || isPowerOff(item),
  );
  function allArmsOff(): boolean {
    const current = serverConnection.getState();
    return (
      !!current?.arms.length &&
      current.arms.every(isPowerOff) &&
      !!serverState?.arms.every(({ arm }) =>
        current.arms.some((item) => item.arm === arm),
      )
    );
  }
  const canDisable = showDisable && !busy && !runActive;

  async function changePower(kind: PowerChange): Promise<void> {
    if (!arm || busy) return;
    setPending(kind);
    onPowerTransition(true);
    setMessage("");
    try {
      if (kind === "enable" && !connectedToRobot) {
        try {
          await change.mutateAsync("connect");
        } catch {
          return;
        }
      }
      const answer = await armControl(arm.arm)[kind]();
      if (answer.status === "refused") throw new Error(answer.detail);
      const commandId = answer.records.find((item) => item.arm === arm.arm)
        ?.record.command_id;
      if (!commandId)
        throw new Error("The server did not return an arm command record.");
      await waitForServerState((state) =>
        state.arms.some(
          (item) =>
            item.arm === arm.arm &&
            item.last_command?.command_id === commandId &&
            item.last_command.phase.kind !== "pending",
        ),
      );
      const completion = commandResult(
        serverConnection.getState()?.arms.find((item) => item.arm === arm.arm)
          ?.last_command,
      );
      if (completion?.outcome !== "completed")
        throw new Error(completion?.detail ?? "The command did not complete.");
      if (kind !== "enable" && connectedToRobot && allArmsOff()) {
        change.mutate("disconnect");
      }
    } catch (error: unknown) {
      if (kind === "enable" && !connectedToRobot && allArmsOff())
        change.mutate("disconnect");
      const detail = errorMessage(error);
      setMessage(
        isJointTargetOutsideLimits(detail)
          ? `The saved home pose is outside the joint limits. ${detail} Enable the arm from a pose within its limits to save a new home pose.`
          : `Could not ${kind === "enable" ? "enable" : "disable"} the arm: ${detail}`,
      );
    } finally {
      setPending(null);
      onPowerTransition(false);
    }
  }
  return (
    <section className="arm-control" aria-label="Arm status and power">
      <div className="arm-control-heading">
        <h3>{arm?.arm ?? "Arm"}</h3>
        {arm && <span>{arm.mode}</span>}
      </div>
      {hasArmChoices && (
        <label htmlFor="selected-arm">
          Selected arm
          <NativeSelect
            id="selected-arm"
            value={armName}
            disabled={busy || runActive}
            onChange={(event) => onSelectArm(event.currentTarget.value)}
          >
            {serverState?.arms.map(({ arm: name }) => (
              <NativeSelectOption key={name} value={name}>
                {name}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </label>
      )}
      <div className="arm-power-actions">
        <div className="arm-power-control">
          {showDisable ? (
            <>
              {!connectedToRobot && arm?.mode === "holding" && (
                <Button
                  id="enable-arm"
                  disabled={!canConnect}
                  onClick={() => change.mutate("connect")}
                >
                  Connect
                </Button>
              )}
              <Button
                disabled={!canDisable}
                title="Return the arm home, then turn off its motors"
                onClick={() => void changePower("disable")}
              >
                {pending === "disable"
                  ? "Returning home…"
                  : connectedToRobot && otherArmsOff
                    ? "Disable & Disconnect"
                    : "Disable arm"}
              </Button>
              <ConfirmationDialog
                trigger={
                  <Button variant="outline" disabled={!canDisable}>
                    Disable in place…
                  </Button>
                }
                title={`Disable ${armName} in place?`}
                description="The arm will not return home first. It can drop, so support it before continuing."
                actionLabel="Disable in place"
                actionDisabled={!canDisable}
                onConfirm={() => {
                  if (canDisable) void changePower("disableImmediately");
                }}
              />
            </>
          ) : (
            <Button
              id="enable-arm"
              disabled={!powerOff || !canConnect}
              onClick={() => void changePower("enable")}
            >
              {connectedToRobot ? "Enable arm" : "Connect & Enable"}
            </Button>
          )}
        </div>
        {connectedToRobot && !serverState?.arms.some(canRequestDisable) && (
          <Button
            variant="outline"
            disabled={busy || runActive}
            onClick={() => change.mutate("disconnect")}
          >
            Disconnect
          </Button>
        )}
        {stopControl}
      </div>
      <div className="arm-feedback">
        {arm && <InterlockStatus arm={arm} onMessage={setMessage} />}
        {lastOutcome?.text &&
          (lastOutcome.isError ||
            commandResult(arm?.last_command)?.outcome === "stopped_short") &&
          !arm?.fault &&
          !arm?.active_trip && <p>{lastOutcome.text}</p>}
        {stopFeedback}
        <p className="empty:hidden" role="status">
          {formatMotionDetail(message)}
        </p>
      </div>
    </section>
  );
}

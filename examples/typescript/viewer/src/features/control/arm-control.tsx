import {
  type CommandAnswer,
  type CommandRecord,
  commandResult,
  commandWasLimited,
  type RobotState,
} from "hebbian-rua";
import { useEffect, useRef, useState } from "react";
import { Button } from "@/components/ui/button.js";
import {
  NativeSelect,
  NativeSelectOption,
} from "@/components/ui/native-select.js";
import { describeCommandOutcome } from "../../command-outcome.js";
import { errorMessage } from "../../errors.js";
import { armControl, manualJobs } from "../../manual-jobs.js";
import { ConfirmationDialog } from "../../shared/confirmation-dialog.js";
import {
  formatMotionDetail,
  isJointTargetOutsideLimits,
} from "../../shared/measurements.js";
import { serverConnection } from "../../viewer-connection.js";
import { InterlockStatus } from "./interlock-status.js";
import {
  groupArmChoices,
  useArmWorkspaceInventory,
} from "./workspace-arm-choices.js";

function completedArmCommand(
  answer: CommandAnswer,
  armName: string,
): CommandRecord {
  if (answer.status === "refused") throw new Error(answer.detail);
  const record = answer.records.find((entry) => entry.arm === armName)?.record;
  if (!record)
    throw new Error("The server did not return an arm command record.");
  const completion = commandResult(record);
  if (completion?.outcome !== "completed")
    throw new Error(completion?.detail ?? "The command did not complete.");
  if (commandWasLimited(record))
    throw new Error("The arm could not reach the requested home pose.");
  return record;
}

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

export function ArmControl({
  serverState,
  armName,
  onSelectArm,
  runActive,
  onPowerTransition,
  onRehomeTransition,
  stopRehomeRef,
  stopControl,
  stopFeedback,
}: {
  serverState: RobotState | null;
  armName: string;
  onSelectArm: (name: string) => void;
  runActive: boolean;
  onPowerTransition: (changing: boolean) => void;
  onRehomeTransition: (changing: boolean) => void;
  stopRehomeRef: React.RefObject<(() => void) | null>;
  stopControl: React.ReactNode;
  stopFeedback: React.ReactNode;
}) {
  const [pending, setPending] = useState(false);
  const [rehomeBeforeDisable, setRehomeBeforeDisable] = useState(true);
  const [message, setMessage] = useState("");
  const [rehoming, setRehoming] = useState(false);
  const rehomeCancellation = useRef<AbortController | null>(null);
  useEffect(() => {
    stopRehomeRef.current = () => rehomeCancellation.current?.abort();
    return () => {
      stopRehomeRef.current = null;
    };
  }, [stopRehomeRef]);
  const busy = pending || rehoming;
  const hasArmChoices = (serverState?.arms.length ?? 0) > 1;
  const inventory = useArmWorkspaceInventory(hasArmChoices);
  const armGroups = groupArmChoices(
    serverState?.arms.map(({ arm }) => arm) ?? [],
    inventory.data,
  );
  const arm = serverState?.arms.find((candidate) => candidate.arm === armName);
  const lastOutcome = arm?.last_command
    ? describeCommandOutcome(arm.last_command)
    : null;
  const powerOff = arm?.mode === "disabled" || arm?.mode === "reconnected";
  const canRehome =
    arm?.mode === "holding" &&
    arm.rest_pose !== null &&
    arm.interlocks.length === 0 &&
    !busy &&
    !runActive;
  const showDisable =
    arm !== undefined &&
    !["disabled", "reconnected", "disconnected"].includes(arm.mode);
  const canDisableInPlace =
    arm !== undefined &&
    !busy &&
    !runActive &&
    !["disabled", "reconnected", "disconnected"].includes(arm.mode);

  async function rehomeArm(disableAfterRehome: boolean): Promise<void> {
    if (!arm || !canRehome || rehomeCancellation.current !== null) return;
    const cancellation = new AbortController();
    rehomeCancellation.current = cancellation;
    setRehoming(true);
    onRehomeTransition(true);
    if (disableAfterRehome) onPowerTransition(true);
    setMessage(disableAfterRehome ? "Rehoming, then disabling…" : "Rehoming…");
    try {
      cancellation.signal.throwIfAborted();
      completedArmCommand(
        await manualJobs.rehome(arm.arm, cancellation.signal),
        arm.arm,
      );
      cancellation.signal.throwIfAborted();
      if (disableAfterRehome) {
        completedArmCommand(
          await serverConnection
            .arm(arm.arm, { signal: cancellation.signal })
            .disable(),
          arm.arm,
        );
      }
      setMessage(
        disableAfterRehome
          ? "Arm rehomed and disabled."
          : "Arm rehomed and holding.",
      );
    } catch (error: unknown) {
      const detail = errorMessage(error);
      setMessage(
        cancellation.signal.aborted
          ? "Rehome cancelled."
          : isJointTargetOutsideLimits(detail)
            ? `The saved home pose is outside the joint limits. ${detail} Enable the arm from a pose within its limits to save a new home pose.`
            : `Could not rehome the arm: ${detail}`,
      );
    } finally {
      rehomeCancellation.current = null;
      setRehoming(false);
      onRehomeTransition(false);
      if (disableAfterRehome) onPowerTransition(false);
    }
  }

  async function changePower(kind: "enable" | "disable"): Promise<void> {
    if (!arm || busy) return;
    setPending(true);
    onPowerTransition(true);
    setMessage("");
    try {
      const answer =
        kind === "enable"
          ? await armControl(arm.arm).enable()
          : await armControl(arm.arm).disable();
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
        throw new Error(completion?.detail ?? `Arm ${kind} did not complete.`);
    } catch (error: unknown) {
      setMessage(
        `Could not ${kind === "enable" ? "enable" : "disable"} the arm: ${errorMessage(error)}`,
      );
    } finally {
      setPending(false);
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
            {armGroups.map(({ id, label, arms }) => (
              <optgroup key={id} label={label}>
                {arms.map((name) => (
                  <NativeSelectOption key={name} value={name}>
                    {name}
                  </NativeSelectOption>
                ))}
              </optgroup>
            ))}
          </NativeSelect>
        </label>
      )}
      <div className="arm-power-actions">
        <div className="arm-power-control">
          {showDisable ? (
            rehomeBeforeDisable ? (
              <Button
                disabled={!canRehome}
                onClick={() => void rehomeArm(true)}
              >
                {rehoming ? "Rehoming…" : "Disable arm"}
              </Button>
            ) : (
              <ConfirmationDialog
                trigger={
                  <Button variant="outline" disabled={!canDisableInPlace}>
                    Disable arm…
                  </Button>
                }
                title={`Disable ${armName} in place?`}
                description="This can make it drop. Support the arm before continuing."
                actionLabel="Disable arm"
                actionDisabled={!canDisableInPlace}
                onConfirm={() => {
                  if (canDisableInPlace) void changePower("disable");
                }}
              />
            )
          ) : (
            <Button
              id="enable-arm"
              disabled={!powerOff || busy || runActive}
              onClick={() => void changePower("enable")}
            >
              Enable arm
            </Button>
          )}
          {showDisable && (
            <label htmlFor="rehome-before-disable">
              <input
                id="rehome-before-disable"
                type="checkbox"
                checked={rehomeBeforeDisable}
                disabled={busy || runActive}
                onChange={(event) =>
                  setRehomeBeforeDisable(event.currentTarget.checked)
                }
              />
              Rehome first
            </label>
          )}
        </div>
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
        {showDisable && rehomeBeforeDisable && arm?.rest_pose === null && (
          <p>
            No home pose is configured. Turn off Rehome first to disable in
            place.
          </p>
        )}
        <p className="empty:hidden" role="status">
          {formatMotionDetail(message)}
        </p>
      </div>
    </section>
  );
}

import { commandResult, type RobotState } from "hebbian-rua";
import { useState } from "react";
import { Button } from "@/components/ui/button.js";
import {
  NativeSelect,
  NativeSelectOption,
} from "@/components/ui/native-select.js";
import { describeCommandOutcome } from "../../command-outcome.js";
import { errorMessage } from "../../errors.js";
import { groupControl } from "../../manual-jobs.js";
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
      finish(() =>
        reject(new Error("Timed out waiting for the control group state.")),
      );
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

function canRequestDisable({
  mode,
}: RobotState["control_groups"][number]): boolean {
  return mode === "holding" || mode === "moving";
}

type PowerChange = "enable" | "disable" | "disableImmediately";

export function GroupControl({
  robotSession,
  serverState,
  controlGroupName,
  onSelectControlGroup,
  runActive,
  onPowerTransition,
  stopControl,
  stopFeedback,
}: {
  robotSession: ReturnType<typeof useRobotSession>;
  serverState: RobotState | null;
  controlGroupName: string;
  onSelectControlGroup: (name: string) => void;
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
  const hasControlGroupChoices = (serverState?.control_groups.length ?? 0) > 1;
  const control_group = serverState?.control_groups.find(
    (candidate) => candidate.control_group === controlGroupName,
  );
  const lastOutcome = control_group?.last_command
    ? describeCommandOutcome(control_group.last_command)
    : null;
  const powerOff = control_group && isPowerOff(control_group);
  const showDisable = control_group && canRequestDisable(control_group);
  const otherControlGroupsOff = serverState?.control_groups.every(
    (item) => item.control_group === controlGroupName || isPowerOff(item),
  );
  function allControlGroupsOff(): boolean {
    const current = serverConnection.getState();
    return (
      !!current?.control_groups.length &&
      current.control_groups.every(isPowerOff) &&
      !!serverState?.control_groups.every(({ control_group }) =>
        current.control_groups.some(
          (item) => item.control_group === control_group,
        ),
      )
    );
  }
  const canDisable = showDisable && !busy && !runActive;

  async function changePower(kind: PowerChange): Promise<void> {
    if (!control_group || busy) return;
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
      const answer = await groupControl(control_group.control_group)[kind]();
      if (answer.status === "refused") throw new Error(answer.detail);
      const commandId = answer.records.find(
        (item) => item.control_group === control_group.control_group,
      )?.record.command_id;
      if (!commandId)
        throw new Error(
          "The server did not return a control group command record.",
        );
      await waitForServerState((state) =>
        state.control_groups.some(
          (item) =>
            item.control_group === control_group.control_group &&
            item.last_command?.command_id === commandId &&
            item.last_command.phase.kind !== "pending",
        ),
      );
      const completion = commandResult(
        serverConnection
          .getState()
          ?.control_groups.find(
            (item) => item.control_group === control_group.control_group,
          )?.last_command,
      );
      if (completion?.outcome !== "completed")
        throw new Error(completion?.detail ?? "The command did not complete.");
      if (kind !== "enable" && connectedToRobot && allControlGroupsOff()) {
        change.mutate("disconnect");
      }
    } catch (error: unknown) {
      if (kind === "enable" && !connectedToRobot && allControlGroupsOff())
        change.mutate("disconnect");
      const detail = errorMessage(error);
      setMessage(
        isJointTargetOutsideLimits(detail)
          ? `The saved home pose is outside the joint limits. ${detail} Enable the control group from a pose within its limits to save a new home pose.`
          : `Could not ${kind === "enable" ? "enable" : "disable"} the control group: ${detail}`,
      );
    } finally {
      setPending(null);
      onPowerTransition(false);
    }
  }
  return (
    <section
      className="group-control"
      aria-label="Control group status and power"
    >
      <div className="group-control-heading">
        <h3>{control_group?.control_group ?? "ControlGroup"}</h3>
        {control_group && <span>{control_group.mode}</span>}
      </div>
      {hasControlGroupChoices && (
        <label htmlFor="selected-group">
          Selected control_group
          <NativeSelect
            id="selected-group"
            value={controlGroupName}
            disabled={busy || runActive}
            onChange={(event) =>
              onSelectControlGroup(event.currentTarget.value)
            }
          >
            {serverState?.control_groups.map(({ control_group: name }) => (
              <NativeSelectOption key={name} value={name}>
                {name}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </label>
      )}
      <div className="group-power-actions">
        <div className="group-power-control">
          {showDisable ? (
            <>
              {!connectedToRobot && control_group?.mode === "holding" && (
                <Button
                  id="enable-control-group"
                  disabled={!canConnect}
                  onClick={() => change.mutate("connect")}
                >
                  Connect
                </Button>
              )}
              <Button
                disabled={!canDisable}
                title="Return the control group home, then turn off its motors"
                onClick={() => void changePower("disable")}
              >
                {pending === "disable"
                  ? "Returning home…"
                  : connectedToRobot && otherControlGroupsOff
                    ? "Disable & Disconnect"
                    : "Disable control group"}
              </Button>
              <ConfirmationDialog
                trigger={
                  <Button variant="outline" disabled={!canDisable}>
                    Disable in place…
                  </Button>
                }
                title={`Disable ${controlGroupName} in place?`}
                description="The control group will not return home first. It can drop, so support it before continuing."
                actionLabel="Disable in place"
                actionDisabled={!canDisable}
                onConfirm={() => {
                  if (canDisable) void changePower("disableImmediately");
                }}
              />
            </>
          ) : (
            <Button
              id="enable-control-group"
              disabled={!powerOff || !canConnect}
              onClick={() => void changePower("enable")}
            >
              {connectedToRobot ? "Enable control group" : "Connect & Enable"}
            </Button>
          )}
        </div>
        {connectedToRobot &&
          !serverState?.control_groups.some(canRequestDisable) && (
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
      <div className="group-feedback">
        {control_group && (
          <InterlockStatus
            control_group={control_group}
            onMessage={setMessage}
          />
        )}
        {lastOutcome?.text &&
          (lastOutcome.isError ||
            commandResult(control_group?.last_command)?.outcome ===
              "stopped_short") &&
          !control_group?.fault &&
          !control_group?.active_trip && <p>{lastOutcome.text}</p>}
        {stopFeedback}
        <p className="empty:hidden" role="status">
          {formatMotionDetail(message)}
        </p>
      </div>
    </section>
  );
}

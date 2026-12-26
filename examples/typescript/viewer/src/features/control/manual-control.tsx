import {
  angularDegrees,
  angularRadians,
  type ControlGroupState,
  commandPlan,
  type PreviewPose,
  type RobotCommand,
  type RobotState,
} from "hebbian-rua";
import {
  useCallback,
  useEffect,
  useEffectEvent,
  useRef,
  useState,
} from "react";
import { MathUtils } from "three";
import { Button } from "@/components/ui/button.js";
import { Input } from "@/components/ui/input.js";
import {
  NativeSelect,
  NativeSelectOption,
} from "@/components/ui/native-select.js";
import { DEMONSTRATION_LABEL_LIMIT } from "../../../shared/manual-session.js";
import type { MotionLimits } from "../../../shared/run-api.js";
import { type CommandResult, commandMessage } from "../../control-logic.js";
import { errorMessage } from "../../errors.js";
import { viewerFeedback } from "../../live-feedback.js";
import { manualJobs } from "../../manual-jobs.js";
import {
  type Orientation,
  type ProposedPose,
  previewRequest,
  readCurrentOrientation,
} from "../../pose-projection.js";
import {
  describeApproach,
  moveCommandForPreview,
  syncCurrentPosePreview,
  unreachableYawLines,
} from "../../preview-move.js";
import {
  formatMotionDetail,
  metersToMillimeters,
  millimetersToMeters,
} from "../../shared/measurements.js";
import { serverConnection } from "../../viewer-connection.js";
import type { SceneProjection } from "../robot-scene/robot-scene.js";
import {
  controlGroupAcceptsManualControl,
  manualMoveBlockedReason,
  previewMatchesSelection,
} from "./manual-control-logic.js";
import {
  createProjectionController,
  interpretProjection,
} from "./projection-controller.js";

type Position = [number, number, number];
type ManualProps = {
  serverState: RobotState | null;
  motionLimits: MotionLimits;
  controlGroupName: string;
  changingControlGroupPower: boolean;
  active: boolean;
  target: Position | null;
  setTarget: (target: Position | null) => void;
  projection: SceneProjection | null;
  setProjection: (projection: SceneProjection | null) => void;
  projectionValidity: boolean | null;
  dragging: boolean;
};

type ProjectionController = ReturnType<typeof createProjectionController>;

async function requestManualCommand(
  control_group: string,
  command: RobotCommand,
  expectedRevision: number,
  gripperOpening?: number,
): Promise<CommandResult> {
  try {
    const answer = await manualJobs.send(
      control_group,
      command,
      expectedRevision,
      gripperOpening,
    );
    if (answer.status === "refused")
      return { kind: "rejected", message: answer.detail };
    const limited = commandPlan(answer.records[0]?.record)?.pose_limited;
    return limited
      ? { kind: "closest_pose", advice: limited.advice }
      : { kind: "accepted" };
  } catch (error: unknown) {
    return { kind: "rejected", message: errorMessage(error) };
  }
}

export function ManualControl({
  serverState,
  motionLimits,
  controlGroupName,
  changingControlGroupPower,
  active,
  target,
  setTarget,
  projection,
  setProjection,
  projectionValidity,
  dragging,
}: ManualProps) {
  const [follow, setFollow] = useState(false);
  const [pending, setPending] = useState(false);
  const [message, setMessage] = useState("");
  const [previewStatus, setPreviewStatus] = useState(
    "Set a goal to preview its reachable control group pose. Previewing never moves the motors.",
  );
  const [previewUnavailable, setPreviewUnavailable] = useState(false);
  const [confirmed, setConfirmed] = useState<{
    control_group: string;
    requestPose: PreviewPose;
    pose: ProposedPose;
  } | null>(null);
  const [jawRanges, setJawRanges] = useState<
    Parameters<typeof unreachableYawLines>[0]
  >([]);
  const [chosenOrientation, setChosenOrientation] =
    useState<Orientation | null>(null);
  const [orientation, setOrientation] = useState<Orientation | null>(null);
  const [approach, setApproach] = useState("solver");
  const [opening, setOpening] = useState(0);
  const [positionDraft, setPositionDraft] = useState<[string, string, string]>([
    "",
    "",
    "",
  ]);
  const control_group = serverState?.control_groups.find(
    (candidate) => candidate.control_group === controlGroupName,
  );
  const controlGroupCanBeManuallyControlled = controlGroupAcceptsManualControl(
    control_group?.mode ?? null,
  );
  const blockedReason = changingControlGroupPower
    ? "Wait for the control group power change to finish."
    : !control_group
      ? "Waiting for the selected control group."
      : !controlGroupCanBeManuallyControlled
        ? "Enable the control group to use manual control."
        : null;
  const latestControlGroup = useRef<ControlGroupState | undefined>(
    control_group,
  );
  const latestTarget = useRef<Position | null>(target);
  const latestOrientation = useRef<Orientation | null>(orientation);
  const latestProjection = useRef(projection);
  const latestOpening = useRef(opening);
  const requestedLimits =
    control_group?.controller === "ik" ? motionLimits : undefined;
  const latestMotionLimits = useRef(requestedLimits);
  const projectionActor = useRef<ProjectionController | null>(null);
  const commandInFlight = useRef(false);
  // INVARIANT: Bumped when the orientation changes; a late orientation read is stale.
  const orientationEpoch = useRef(0);
  const initializedGripperControlGroup = useRef<string | null>(null);
  latestControlGroup.current = control_group;
  latestTarget.current = target;
  latestOrientation.current = orientation;
  latestProjection.current = projection;
  latestOpening.current = opening;
  latestMotionLimits.current = requestedLimits;

  useEffect(() => {
    const actor = createProjectionController({
      currentRequest: () => {
        const currentControlGroup = latestControlGroup.current;
        const position = latestTarget.current;
        return currentControlGroup && position
          ? {
              control_group: currentControlGroup.control_group,
              position,
              pose: previewRequest(
                position,
                latestOrientation.current,
                latestMotionLimits.current,
              ),
            }
          : null;
      },
      preview: (controlGroupToPreview, pose) =>
        serverConnection.preview(controlGroupToPreview, pose),
      onPending: () => setConfirmed(null),
      onCalculating: () => {
        setPreviewUnavailable(false);
        setPreviewStatus("Calculating preview…");
      },
      onClear: () => {
        setConfirmed(null);
        setChosenOrientation(null);
        setJawRanges([]);
        setProjection(null);
        setPreviewUnavailable(false);
        setPreviewStatus(
          "Set a goal to preview its reachable control group pose.",
        );
      },
      onFailure: (detail) => {
        setPreviewUnavailable(true);
        setConfirmed(null);
        setProjection(
          latestProjection.current
            ? { ...latestProjection.current, stale: true }
            : null,
        );
        setPreviewStatus(
          `Preview unavailable: ${detail}. Any visible ghost is stale and cannot be moved to.`,
        );
      },
      onSolution: (solved, confirm) => {
        const currentControlGroup = latestControlGroup.current;
        if (
          !currentControlGroup ||
          currentControlGroup.control_group !== solved.control_group
        )
          return;
        const result = interpretProjection(solved, confirm);
        setJawRanges(result.jawYawRanges);
        setChosenOrientation(result.chosenOrientation);
        if (result.kind === "unavailable") {
          setPreviewUnavailable(true);
          setConfirmed(null);
          setProjection(
            latestProjection.current
              ? { ...latestProjection.current, stale: true }
              : null,
          );
          setPreviewStatus(
            `Preview unavailable: ${result.reason}. Any visible ghost is stale and cannot be moved to.`,
          );
          return;
        }
        setPreviewUnavailable(false);
        setProjection({
          control_group: currentControlGroup.control_group,
          joints: result.joints,
          opening: latestOpening.current,
          withinTolerance: result.withinTolerance,
          stale: false,
        });
        setConfirmed(
          result.confirmedPose
            ? {
                control_group: solved.control_group,
                requestPose: solved.requestPose,
                pose: result.confirmedPose,
              }
            : null,
        );
        setPreviewStatus(result.message);
      },
    });
    projectionActor.current = actor;
    return () => {
      actor.destroy();
      projectionActor.current = null;
    };
  }, [setProjection]);

  const following = active && follow && dragging && !blockedReason && !pending;
  const live = useRef<ReturnType<
    typeof serverConnection.startInteractiveJob
  > | null>(null);
  const releasing = useRef(false);
  const revision = control_group?.revision;
  const speed = requestedLimits?.max_joint_speed;
  useEffect(() => {
    if (!following || revision === undefined) return;
    const expectedRevision = revision;
    const initial = latestTarget.current;
    let ended = false;
    const stop = (reportFailure = true) => {
      ended = true;
      const motion = live.current;
      live.current = null;
      if (!motion) return;
      releasing.current = true;
      void motion
        .finish()
        .catch((error: unknown) => {
          if (reportFailure) setMessage(errorMessage(error));
        })
        .finally(() => {
          releasing.current = false;
        });
    };
    function disarm() {
      stop();
      setFollow(false);
    }
    function sendTarget() {
      if (ended || releasing.current) return;
      const position = latestTarget.current;
      if (
        !position ||
        document.hidden ||
        !serverConnection.isConnected() ||
        !serverConnection.isConnectedToRobot() ||
        !viewerFeedback.hasRecentSample(controlGroupName)
      ) {
        disarm();
        return;
      }
      // ROBOT-SAFETY: Grabbing a previously placed handle must not move the control_group.
      if (
        !live.current &&
        initial?.every((coordinate, index) => coordinate === position[index])
      )
        return;
      const motion =
        live.current ??
        serverConnection.startInteractiveJob({
          control_group: controlGroupName,
          expectedRevision,
          maxJointSpeed: speed,
          onError(error) {
            if (live.current !== motion) return;
            stop(false);
            setFollow(false);
            setMessage(errorMessage(error));
          },
        });
      live.current = motion;
      motion.update({ position, orientation: latestOrientation.current });
    }
    const timer = window.setInterval(sendTarget, 50);
    window.addEventListener("blur", disarm);
    document.addEventListener("visibilitychange", disarm);
    window.addEventListener("pointercancel", disarm);
    return () => {
      window.clearInterval(timer);
      window.removeEventListener("blur", disarm);
      document.removeEventListener("visibilitychange", disarm);
      window.removeEventListener("pointercancel", disarm);
      stop();
    };
  }, [following, controlGroupName, revision, speed]);

  // biome-ignore lint/correctness/useExhaustiveDependencies: Orientation and control group changes require a new projection.
  useEffect(() => {
    setConfirmed(null);
    if (target && !following) projectionActor.current?.targetChanged();
    else projectionActor.current?.clear();
  }, [target, orientation, controlGroupName, requestedLimits, following]);

  useEffect(() => {
    setPositionDraft(
      target
        ? [
            metersToMillimeters(target[0]).toFixed(1),
            metersToMillimeters(target[1]).toFixed(1),
            metersToMillimeters(target[2]).toFixed(1),
          ]
        : ["", "", ""],
    );
  }, [target]);

  useEffect(() => {
    if (
      control_group?.gripper_opening !== null &&
      control_group?.gripper_opening !== undefined &&
      initializedGripperControlGroup.current !== control_group.control_group
    ) {
      initializedGripperControlGroup.current = control_group.control_group;
      const measuredOpening = MathUtils.clamp(
        control_group.gripper_opening,
        0,
        1,
      );
      setOpening(measuredOpening);
    }
  }, [control_group]);

  const submit = useCallback(
    async (
      controlGroupToCommand: string,
      command: RobotCommand,
      expectedRevision: number,
      gripperOpening?: number,
    ): Promise<boolean> => {
      // INVARIANT: A second command while one is out is refused, not queued.
      if (commandInFlight.current) {
        setMessage("Waiting for the previous command to be submitted.");
        return false;
      }
      commandInFlight.current = true;
      setPending(true);
      try {
        const result = await requestManualCommand(
          controlGroupToCommand,
          command,
          expectedRevision,
          gripperOpening,
        );
        setMessage(commandMessage(result));
        return result.kind !== "rejected";
      } finally {
        commandInFlight.current = false;
        setPending(false);
      }
    },
    [],
  );

  function setCurrentTarget(): void {
    if (!control_group) return;
    syncCurrentPosePreview(control_group, setOpening, (position) =>
      setTarget([position[0] ?? 0, position[1] ?? 0, position[2] ?? 0]),
    );
  }

  const canStartTarget =
    active && blockedReason === null && control_group?.tool != null;
  const initializeTarget = useEffectEvent(() => {
    if (latestTarget.current === null) setCurrentTarget();
  });
  useEffect(() => {
    if (canStartTarget) initializeTarget();
  }, [canStartTarget]);

  function changeApproach(value: string): void {
    orientationEpoch.current += 1;
    setApproach(value);
    if (value === "solver") setOrientation(null);
    else if (value === "current" && control_group?.tool) {
      const loadEpoch = orientationEpoch.current;
      readCurrentOrientation(
        control_group.control_group,
        control_group.tool.position,
        control_group.tool.quaternion,
      )
        .then((loaded) => {
          if (loadEpoch !== orientationEpoch.current) return;
          if (loaded) setOrientation(loaded);
          else {
            setOrientation(null);
            setApproach("solver");
            setMessage(
              "The server could not read the control group's current orientation.",
            );
          }
        })
        .catch((error: unknown) => setMessage(errorMessage(error)));
    } else if (value === "down" || value === "forward")
      setOrientation({
        kind: "grasp",
        approach: value,
        jaw_yaw_radians:
          (orientation ?? chosenOrientation)?.jaw_yaw_radians ?? 0,
      });
  }

  function move(): void {
    if (
      !control_group ||
      !confirmed ||
      manualMoveBlockedReason({
        ownershipReason: blockedReason,
        controlGroupMode: control_group.mode,
        hasTarget: target !== null,
        hasConfirmedPreview: previewMatchesSelection({
          confirmed,
          control_group: control_group.control_group,
          projectionControlGroup: projection?.control_group ?? null,
          target,
          orientation,
          motionLimits: requestedLimits,
        }),
        projectionValidity,
      }) !== null
    )
      return;
    const command = moveCommandForPreview(
      control_group.controller,
      confirmed.pose,
      confirmed.requestPose.max_joint_speed,
      confirmed.requestPose,
    );
    if (!command) {
      setMessage(
        "Command not sent: the server gave no orientation for this goal.",
      );
      return;
    }
    void submit(
      control_group.control_group,
      command,
      control_group.revision,
      control_group.gripper_opening == null ? undefined : opening,
    );
  }

  const displayedOrientation = orientation ?? chosenOrientation;
  const displayedYawDegrees = Math.round(
    angularDegrees(displayedOrientation?.jaw_yaw_radians ?? 0, "rad"),
  );
  const confirmedForSelection = previewMatchesSelection({
    confirmed,
    control_group: controlGroupName,
    projectionControlGroup: projection?.control_group ?? null,
    target,
    orientation,
    motionLimits: requestedLimits,
  });
  const moveBlocked = manualMoveBlockedReason({
    ownershipReason: blockedReason,
    controlGroupMode: control_group?.mode ?? null,
    hasTarget: target !== null,
    hasConfirmedPreview: confirmedForSelection,
    projectionValidity,
  });
  return (
    <section className="manual-control" aria-label="Manual control">
      {!controlGroupCanBeManuallyControlled && !changingControlGroupPower && (
        <p>
          {control_group?.mode === "disabled" ||
          control_group?.mode === "reconnected" ? (
            <>
              <a href="#enable-control-group">Enable the control_group</a> to
              use manual control.
            </>
          ) : (
            "Connect the control group to use manual control."
          )}
        </p>
      )}
      <div className="mb-3 grid gap-1">
        <label htmlFor="demonstration-label">
          Demonstration label (optional)
        </label>
        <Input
          id="demonstration-label"
          type="text"
          maxLength={DEMONSTRATION_LABEL_LIMIT}
          defaultValue={manualJobs.demonstrationLabel}
          onChange={(event) =>
            manualJobs.setDemonstrationLabel(event.currentTarget.value)
          }
        />
      </div>
      <fieldset
        className="grid gap-3 border-0 p-0"
        disabled={
          !controlGroupCanBeManuallyControlled || changingControlGroupPower
        }
      >
        <legend className="sr-only">Manual controls</legend>
        <h3>Goal</h3>
        <label className="flex items-center gap-2">
          <input
            type="checkbox"
            checked={follow}
            disabled={pending || dragging}
            onChange={(event) => setFollow(event.target.checked)}
          />
          Follow target while dragging
        </label>
        <div className="control-actions">
          <Button
            variant="outline"
            disabled={!control_group?.tool || blockedReason !== null}
            onClick={setCurrentTarget}
          >
            Set goal to current position
          </Button>
          {target && (
            <Button
              variant="outline"
              onClick={() => {
                setTarget(null);
                setProjection(null);
              }}
            >
              Clear goal
            </Button>
          )}
        </div>
        {control_group?.gripper_opening != null && (
          <label>
            Gripper state: {Math.round(opening * 100)}% open
            <input
              type="range"
              min="0"
              max="100"
              step="1"
              value={Math.round(opening * 100)}
              disabled={blockedReason !== null}
              onChange={(event) => {
                const next = Number(event.currentTarget.value) / 100;
                setOpening(next);
                if (projection) setProjection({ ...projection, opening: next });
              }}
            />
          </label>
        )}
        <details className="control-options">
          <summary>Motion options</summary>
          <form
            className="target-coordinates"
            aria-label="Goal coordinates"
            onSubmit={(event) => {
              event.preventDefault();
              if (blockedReason !== null) return;
              if (positionDraft.some((value) => value.trim() === "")) {
                setMessage("Enter all three goal coordinates.");
                return;
              }
              const [x, y, z] = positionDraft;
              const coordinates: Position = [
                millimetersToMeters(Number(x)),
                millimetersToMeters(Number(y)),
                millimetersToMeters(Number(z)),
              ];
              if (!coordinates.every(Number.isFinite)) {
                setMessage("Goal coordinates must be finite numbers.");
                return;
              }
              setTarget(coordinates);
            }}
          >
            <div className="coordinate-fields">
              {(["X", "Y", "Z"] as const).map((axis, index) => (
                <label key={axis} htmlFor={`target-coordinate-${axis}`}>
                  {axis} (mm)
                  <Input
                    id={`target-coordinate-${axis}`}
                    type="number"
                    step="any"
                    value={positionDraft[index]}
                    onChange={(event) => {
                      const value = event.currentTarget.value;
                      setPositionDraft((previous) => {
                        const next: [string, string, string] = [...previous];
                        next[index] = value;
                        return next;
                      });
                    }}
                  />
                </label>
              ))}
            </div>
            <Button
              type="submit"
              variant="outline"
              className="w-fit"
              disabled={blockedReason !== null}
            >
              Preview coordinates
            </Button>
          </form>
          <label htmlFor="manual-approach">
            Approach
            <NativeSelect
              id="manual-approach"
              value={approach}
              onChange={(event) =>
                void changeApproach(event.currentTarget.value)
              }
            >
              <NativeSelectOption value="solver">
                Solver chooses
              </NativeSelectOption>
              <NativeSelectOption value="down">Down</NativeSelectOption>
              <NativeSelectOption value="forward">Forward</NativeSelectOption>
              <NativeSelectOption value="current">
                Current pose
              </NativeSelectOption>
            </NativeSelect>
          </label>
          {displayedOrientation && (
            <label>
              Jaw yaw {displayedYawDegrees}°
              <input
                type="range"
                min="0"
                max="360"
                step="1"
                value={displayedYawDegrees}
                onChange={(event) => {
                  orientationEpoch.current += 1;
                  setOrientation({
                    kind: "grasp",
                    approach: displayedOrientation.approach,
                    jaw_yaw_radians: angularRadians(
                      Number(event.currentTarget.value) % 360,
                      "deg",
                    ),
                  });
                }}
              />
            </label>
          )}
          {displayedOrientation && (
            <p>
              {describeApproach(displayedOrientation.approach)} ·{" "}
              {unreachableYawLines(jawRanges).join(" · ")}
            </p>
          )}
        </details>
        <div className="control-actions">
          <Button
            disabled={moveBlocked !== null || pending || following}
            onClick={move}
          >
            {pending ? "Sending move…" : "Move to goal"}
          </Button>
        </div>
        <p className="manual-target-status">
          {formatMotionDetail(
            following
              ? "Following live. Release to stop."
              : previewUnavailable
                ? previewStatus
                : dragging
                  ? "Release the goal to check the preview."
                  : target
                    ? projectionValidity === false ||
                      control_group?.mode !== "holding" ||
                      (confirmedForSelection && projectionValidity === null)
                      ? (moveBlocked ?? previewStatus)
                      : previewStatus
                    : "Drag a goal in the robot view or use the current pose.",
          )}
        </p>
      </fieldset>
      <div className="empty:hidden" role="status">
        {message && <p>{formatMotionDetail(message)}</p>}
      </div>
    </section>
  );
}

import type { PoseProjection, PreviewAnswer, PreviewPose } from "hebbian-rua";
import { errorMessage } from "../../errors.js";
import { createLatestOnly } from "../../lib/latest-only.js";

type ProjectionRequest = {
  controlGroup: string;
  pose: PreviewPose;
  position: number[];
};

export interface SolvedProjection {
  controlGroup: string;
  requestPose: PreviewPose;
  projection: PoseProjection;
  requestedPosition: number[];
}

// ROBOT-SAFETY: A stale target's preview may animate the ghost but cannot authorize a move;
// clearing the target invalidates all outstanding answers.
export function createProjectionController(dependencies: {
  currentRequest: () => ProjectionRequest | null;
  preview: (controlGroup: string, pose: PreviewPose) => Promise<PreviewAnswer>;
  onPending: () => void;
  onCalculating: () => void;
  onClear: () => void;
  onFailure: (message: string) => void;
  onSolution: (solved: SolvedProjection, confirm: boolean) => void;
}) {
  // INVARIANT: Bumped when the target is cleared or the controller is destroyed:
  // an answer or failure from an older epoch is dropped.
  let epoch = 0;
  let hasTarget = false;
  const latestRequest = createLatestOnly<ProjectionRequest>(
    async (request) => {
      const askedInEpoch = epoch;
      let answer: PreviewAnswer;
      try {
        answer = await dependencies.preview(request.controlGroup, request.pose);
      } catch (error: unknown) {
        if (askedInEpoch !== epoch) return;
        throw error;
      }
      if (askedInEpoch !== epoch) return;
      if (answer.status === "refused") throw new Error(answer.detail);
      const current = dependencies.currentRequest();
      dependencies.onSolution(
        {
          controlGroup: request.controlGroup,
          requestPose: request.pose,
          projection: answer.projection,
          requestedPosition: request.position,
        },
        JSON.stringify(current?.pose) === JSON.stringify(request.pose),
      );
    },
    (error) => {
      dependencies.onFailure(errorMessage(error));
    },
  );
  return {
    targetChanged(): void {
      if (!hasTarget) dependencies.onCalculating();
      hasTarget = true;
      dependencies.onPending();
      const request = dependencies.currentRequest();
      if (request) latestRequest.push(request);
    },
    clear(): void {
      epoch += 1;
      hasTarget = false;
      latestRequest.cancelPending();
      dependencies.onClear();
    },
    destroy(): void {
      epoch += 1;
      latestRequest.cancelPending();
    },
  };
}

export function interpretProjection(
  solved: SolvedProjection,
  confirm: boolean,
) {
  const { projection, requestedPosition } = solved;
  const { outcome } = projection;
  const orientation =
    projection.requested?.orientation ??
    (outcome.kind === "unavailable" ? null : outcome.pose.orientation);
  const chosenOrientation = orientation
    ? {
        kind: "grasp" as const,
        approach: orientation.approach,
        jaw_yaw_radians: orientation.jaw_yaw_radians,
      }
    : null;
  if (outcome.kind === "unavailable")
    return {
      kind: "unavailable" as const,
      chosenOrientation,
      jawYawRanges: projection.jaw_yaw_ranges,
      reason: outcome.reason,
    };
  const pose = outcome.pose;
  return {
    kind: "available" as const,
    chosenOrientation,
    jawYawRanges: projection.jaw_yaw_ranges,
    joints: pose.joints,
    withinTolerance: outcome.within_tolerance,
    message: outcome.within_tolerance
      ? "Goal reachable within tolerance. The ghost shows the proposed pose."
      : `Preview ready. The ghost shows an approximate pose: ${outcome.reason ?? "The goal was not met within tolerance."}`,
    confirmedPose: confirm
      ? {
          joints: pose.joints,
          position: pose.position,
          quaternion: pose.quaternion,
          requestedPosition,
          requestedQuaternion: projection.requested?.quaternion ?? null,
        }
      : null,
  };
}

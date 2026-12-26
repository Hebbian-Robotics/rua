import type { PoseOrientation, PoseProjection, PreviewPose } from "hebbian-rua";
import type { MotionLimits } from "../shared/run-api.js";
import { serverConnection } from "./viewer-connection.js";

export interface ProposedPose {
  joints: number[];

  position: number[];
  quaternion: number[];

  requestedPosition: number[];
  requestedQuaternion: number[] | null;
}

export type Orientation = Extract<PoseOrientation, { kind: "grasp" }>;

export type Approach = Orientation["approach"];
export type JawYawRange = PoseProjection["jaw_yaw_ranges"][number];

export function previewRequest(
  position: number[],
  orientation: Orientation | null,
  motionLimits?: MotionLimits,
): PreviewPose {
  return orientation
    ? { position, orientation, ...motionLimits }
    : { position, ...motionLimits };
}

async function askForProjection(
  control_group: string,
  request: PreviewPose,
): Promise<PoseProjection> {
  const answer = await serverConnection.preview(control_group, request);
  if (answer.status === "refused") throw new Error(answer.detail);
  return answer.projection;
}

function grasp(orientation: {
  approach: number[];
  jaw_yaw_radians: number;
}): Orientation {
  return {
    kind: "grasp",
    approach: orientation.approach,
    jaw_yaw_radians: orientation.jaw_yaw_radians,
  };
}

// WHY: Read approach and yaw back from the server at full precision rather than
// reconstructing them locally; resubmission must reproduce the same orientation.
export async function readCurrentOrientation(
  controlGroupName: string,
  position: number[],
  quaternion: number[],
): Promise<Orientation | null> {
  try {
    const projection = await askForProjection(controlGroupName, {
      position,
      orientation: { kind: "quaternion", quaternion },
    });
    return projection.requested
      ? grasp(projection.requested.orientation)
      : null;
  } catch {
    return null;
  }
}

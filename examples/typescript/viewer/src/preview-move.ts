import {
  angularDegrees,
  type ControlGroupState,
  type PreviewPose,
  type RobotCommand,
} from "hebbian-rua";
import { MathUtils } from "three";
import type { Approach, JawYawRange, ProposedPose } from "./pose-projection.js";

// ROBOT-SAFETY: A one-shot move must use the previewed gripper only after its control group command is accepted.
// CONSTRAINT: IK moves use the ghost's solved joints; a policy preview is only a rehearsal,
// so policy moves must use the requested pose instead. No quaternion means no move.
export function moveCommandForPreview(
  controller: ControlGroupState["controller"],
  pose: ProposedPose,
  maxJointSpeed: number | null | undefined,
  preview?: PreviewPose,
): Extract<RobotCommand, { kind: "move_to_joints" | "move_to_pose" }> | null {
  if (controller === "ik")
    return {
      kind: "move_to_joints",
      joints: pose.joints,
      ...(maxJointSpeed == null ? {} : { max_joint_speed: maxJointSpeed }),
      ...(preview?.max_joint_acceleration == null
        ? {}
        : { max_joint_acceleration: preview.max_joint_acceleration }),
      ...(preview?.max_joint_jerk == null
        ? {}
        : { max_joint_jerk: preview.max_joint_jerk }),
    };
  if (controller !== "policy" || !pose.requestedQuaternion) return null;
  return {
    kind: "move_to_pose",
    position: pose.requestedPosition,
    orientation: { kind: "quaternion", quaternion: pose.requestedQuaternion },
    ...(maxJointSpeed == null ? {} : { max_joint_speed: maxJointSpeed }),
  };
}

export function syncCurrentPosePreview(
  controlGroup: Pick<ControlGroupState, "tool" | "gripper_opening">,
  setOpening: (opening: number) => void,
  setPosition: (position: number[]) => void,
): boolean {
  const position = controlGroup.tool?.position;
  if (
    position === undefined ||
    position.length !== 3 ||
    !position.every(Number.isFinite)
  )
    return false;
  if (controlGroup.gripper_opening !== null)
    setOpening(MathUtils.clamp(controlGroup.gripper_opening, 0, 1));
  setPosition(position);
  return true;
}

export function describeApproach(approach: Approach): string {
  if (typeof approach === "string") return approach;
  return `custom (${approach.map((value) => value.toFixed(2)).join(", ")})`;
}

export function unreachableYawLines(ranges: JawYawRange[]): string[] {
  return ranges
    .filter((range) => !range.reachable)
    .map(
      (range) =>
        `${Math.round(angularDegrees(range.from_radians, "rad"))}°–${Math.round(angularDegrees(range.to_radians, "rad"))}°: ${range.reason ?? "unreachable"}`,
    );
}

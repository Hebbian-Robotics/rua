import type { RobotState } from "hebbian-rua";

export interface ArmTrack {
  arm: string;
  basePose: RobotState["arms"][number]["base_pose"];

  measuredJoints: (number | null)[][];
  commandedJoints: (number | null)[][];
  destinationJoints: (number[] | null)[];
  destinationLimited: boolean[];
  gripperOpening: (number | null)[];
}

export interface StateTrack {
  times: number[];
  jointNames: string[];
  arms: ArmTrack[];
}

import type { RobotState } from "hebbian-rua";

export interface ControlGroupTrack {
  control_group: string;
  basePose: RobotState["control_groups"][number]["base_pose"];

  measuredJoints: (number | null)[][];
  commandedJoints: (number | null)[][];
  destinationJoints: (number[] | null)[];
  destinationLimited: boolean[];
  gripperOpening: (number | null)[];
}

export interface StateTrack {
  times: number[];
  jointNames: string[];
  control_groups: ControlGroupTrack[];
}

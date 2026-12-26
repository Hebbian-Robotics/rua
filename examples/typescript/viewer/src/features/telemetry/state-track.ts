import type { RobotState } from "hebbian-rua";

// WHY: Older recordings may lack timestamps or give disconnected status reports a new time.
export function hasJointMeasurements(sample: {
  mode?: RobotState["control_groups"][number]["mode"] | "unknown" | undefined;
  sampled_unix_nano?: string | null | undefined;
}): boolean {
  return (
    sample.mode !== "disconnected" &&
    sample.mode !== "unknown" &&
    sample.sampled_unix_nano !== null
  );
}

export interface ControlGroupTrack {
  controlGroup: string;
  jointNames: string[];
  basePose: RobotState["control_groups"][number]["base_pose"];

  measuredJoints: (number | null)[][];
  commandedJoints: (number | null)[][];
  destinationJoints: (number[] | null)[];
  destinationLimited: boolean[];
  gripperOpening: (number | null)[];
}

export interface StateTrack {
  times: number[];
  controlGroups: ControlGroupTrack[];
}

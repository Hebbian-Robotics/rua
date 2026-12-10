import type { Interlock } from "hebbian-rua";
import { match } from "ts-pattern";
export function describeInterlock(interlock: Interlock): string {
  return match(interlock)
    .with({ kind: "arm_disconnected" }, () => "arm disconnected")
    .with(
      { kind: "recovery_approval_required" },
      ({ motors }) =>
        `recovery approval required${motors.length ? ` (motors ${motors.join(", ")} without torque)` : ""}`,
    )
    .with(
      { kind: "required_camera_unavailable" },
      ({ camera }) => `required camera ${camera} unavailable`,
    )
    .exhaustive();
}

export type CommandResult =
  | { kind: "accepted" }
  | { kind: "closest_pose"; advice: string }
  | { kind: "rejected"; message: string };

export function commandMessage(result: CommandResult): string {
  return match(result)
    .with(
      { kind: "accepted" },
      () => "Command accepted. See arm status for the outcome.",
    )
    .with({ kind: "closest_pose" }, ({ advice }) => advice)
    .with({ kind: "rejected" }, ({ message }) => `Command rejected: ${message}`)
    .exhaustive();
}

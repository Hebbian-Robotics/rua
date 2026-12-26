import type { Interlock } from "hebbian-rua";
import { match } from "ts-pattern";
export function describeInterlock(interlock: Interlock): string {
  return match(interlock)
    .with(
      { kind: "control_group_disconnected" },
      () => "control group disconnected",
    )
    .with(
      { kind: "control_ledger_unavailable" },
      () => "control request history unavailable",
    )
    .with(
      { kind: "recovery_approval_required" },
      ({ motors }) =>
        `recovery approval required${motors.length ? ` (motors ${motors.join(", ")} without torque)` : ""}`,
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
      () => "Command accepted. See control group status for the outcome.",
    )
    .with({ kind: "closest_pose" }, ({ advice }) => advice)
    .with({ kind: "rejected" }, ({ message }) => `Command rejected: ${message}`)
    .exhaustive();
}

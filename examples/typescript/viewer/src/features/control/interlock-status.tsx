import type { ControlGroupState } from "hebbian-rua";
import { Alert } from "@/components/ui/alert.js";
import { Button } from "@/components/ui/button.js";
import { describeInterlock } from "../../control-logic.js";
import { errorMessage } from "../../errors.js";
import { groupControl } from "../../manual-jobs.js";
import { formatMotionDetail } from "../../shared/measurements.js";

export function InterlockStatus({
  control_group,
  onMessage,
}: {
  control_group: ControlGroupState;
  onMessage: (message: string) => void;
}) {
  if (control_group.interlocks.length === 0) return null;
  const needsApproval = control_group.interlocks.some(
    (interlock) => interlock.kind === "recovery_approval_required",
  );
  return (
    <Alert role="status" variant="destructive" className="gap-2">
      Motion inhibited:{" "}
      {control_group.interlocks.map(describeInterlock).join(", ")}
      {control_group.recovery_issue?.detail &&
        `: ${formatMotionDetail(control_group.recovery_issue.detail)}`}
      {needsApproval && (
        <Button
          variant="outline"
          className="w-fit whitespace-normal"
          onClick={() => {
            void groupControl(control_group.control_group)
              .approveRecovery()
              .then((answer) => {
                if (answer.status === "refused") onMessage(answer.detail);
              })
              .catch((error: unknown) => onMessage(errorMessage(error)));
          }}
        >
          ControlGroup is supported — approve recovery
        </Button>
      )}
    </Alert>
  );
}

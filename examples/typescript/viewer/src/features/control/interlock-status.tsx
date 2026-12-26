import type { ControlGroupState } from "hebbian-rua";
import { Alert } from "@/components/ui/alert.js";
import { Button } from "@/components/ui/button.js";
import { describeInterlock } from "../../control-logic.js";
import { errorMessage } from "../../errors.js";
import { groupControl } from "../../manual-jobs.js";
import { formatMotionDetail } from "../../shared/measurements.js";

export function InterlockStatus({
  controlGroup,
  onMessage,
}: {
  controlGroup: ControlGroupState;
  onMessage: (message: string) => void;
}) {
  if (controlGroup.interlocks.length === 0) return null;
  const needsApproval = controlGroup.interlocks.some(
    (interlock) => interlock.kind === "recovery_approval_required",
  );
  return (
    <Alert role="status" variant="destructive" className="gap-2">
      Motion inhibited:{" "}
      {controlGroup.interlocks.map(describeInterlock).join(", ")}
      {controlGroup.recovery_issue?.detail &&
        `: ${formatMotionDetail(controlGroup.recovery_issue.detail)}`}
      {needsApproval && (
        <Button
          variant="outline"
          className="w-fit whitespace-normal"
          onClick={() => {
            void groupControl(controlGroup.control_group)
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

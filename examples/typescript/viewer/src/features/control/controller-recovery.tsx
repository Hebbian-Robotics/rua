import { useQuery } from "@tanstack/react-query";
import { controllerStatusSchema } from "hebbian-rua";
import { useId } from "react";
import type { z } from "zod";
import { Alert } from "@/components/ui/alert.js";
import { Badge } from "@/components/ui/badge.js";
import { serverJson } from "../../api.js";

const controllerGroupsKey = ["controller-groups"];
type ControllerStatus = z.infer<typeof controllerStatusSchema>;
type ControllerGroups = Record<string, ControllerStatus>;
const CONTROLLER = "Controller";

export function useControllerGroups() {
  return useQuery({
    queryKey: controllerGroupsKey,
    queryFn: async (): Promise<ControllerGroups> => ({
      [CONTROLLER]: controllerStatusSchema.parse(
        await serverJson("/api/controller"),
      ),
    }),
    refetchInterval: 1000,
    refetchIntervalInBackground: true,
    retry: false,
  });
}

const controllerPhaseLabel = {
  online: "connected",
  starting: "connecting",
  stopping: "stopping",
  unavailable: "offline",
} satisfies Record<Exclude<ControllerStatus["phase"], "unmanaged">, string>;

export function ControllerConnectionStatus({
  groups,
  statusUnavailable,
}: {
  groups: ControllerGroups | undefined;
  statusUnavailable: boolean;
}) {
  if (statusUnavailable)
    return (
      <Badge variant="outline" role="status">
        Controller status unavailable
      </Badge>
    );
  if (!groups) return null;
  const managedGroups = Object.entries(groups).filter(
    ([, status]) => status.phase !== "unmanaged",
  );
  return managedGroups.map(([group, status]) =>
    status.phase === "unmanaged" ? null : (
      <div
        key={group}
        role="status"
        title={"reason" in status ? (status.reason ?? undefined) : undefined}
      >
        <Badge
          variant={status.phase === "unavailable" ? "destructive" : "outline"}
        >
          {managedGroups.length > 1 ? group : "Controller"}{" "}
          {status.phase === "starting" && status.reason
            ? "connected"
            : controllerPhaseLabel[status.phase]}
        </Badge>
      </div>
    ),
  );
}

// WHY: Recovery instructions must remain available when the controller no longer supplies state.
export function ControllerRecovery({
  groups,
}: {
  groups: ControllerGroups | undefined;
}) {
  if (!groups) return null;
  return Object.entries(groups).map(([group, status]) =>
    status.phase === "online" || status.phase === "unmanaged" ? null : (
      <ControllerGroupRecovery key={group} group={group} status={status} />
    ),
  );
}

function ControllerGroupRecovery({
  group,
  status,
}: {
  group: string;
  status: Exclude<ControllerStatus, { phase: "online" | "unmanaged" }>;
}) {
  const titleId = useId();
  if (status.phase === "starting") {
    return (
      <Alert className="mx-6 mb-3 w-auto" role="status">
        {status.reason ?? `Checking feedback and faults for ${group}…`}
      </Alert>
    );
  }
  if (status.phase === "stopping") {
    return (
      <Alert className="mx-6 mb-3 w-auto" role="status">
        Controller group {group} is stopping…
      </Alert>
    );
  }
  return (
    <Alert
      variant="destructive"
      role="region"
      className="mx-6 mb-3 w-auto gap-2"
      aria-labelledby={titleId}
    >
      <h2 id={titleId}>Controller group {group} unavailable</h2>
      <p className="m-0">{status.reason}</p>
      <p className="m-0">
        Motor torque is unknown. Support all affected arms and check the
        controller and guard logs on the robot computer. Once the guard has
        released the device, restart the controller there and verify feedback
        before enabling motion.
      </p>
    </Alert>
  );
}

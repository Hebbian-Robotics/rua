import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { controllerStatusSchema } from "hebbian-rua";
import { useId, useState } from "react";
import { z } from "zod";
import { Alert } from "@/components/ui/alert.js";
import { Badge } from "@/components/ui/badge.js";
import { Button } from "@/components/ui/button.js";
import { serverJson } from "../../api.js";
import { errorMessage } from "../../errors.js";

const controllerGroupsKey = ["controller-groups"];
type ControllerStatus = z.infer<typeof controllerStatusSchema>;
/** The robot's controller, keyed by its display name. */
type ControllerGroups = Record<string, ControllerStatus>;
const CONTROLLER = "Controller";

function lastReport(reports: string[]): string | null {
  const report = reports.at(-1);
  if (!report) return null;
  try {
    const guard = z.object({ guard: z.string() }).safeParse(JSON.parse(report));
    return guard.success ? guard.data.guard : report;
  } catch {
    return report;
  }
}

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
  waiting_for_guard: "recovering",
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

// WHY: Recovery controls must remain available when the controller no longer supplies state.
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
  const queryClient = useQueryClient();
  const titleId = useId();
  const [supported, setSupported] = useState(false);

  const reconnect = useMutation({
    mutationFn: async () =>
      controllerStatusSchema.parse(
        await serverJson("/api/controller/reconnect", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ supported: true }),
        }),
      ),
    onSuccess: (updatedStatus) => {
      queryClient.setQueryData<ControllerGroups>(
        controllerGroupsKey,
        (current) => current && { ...current, [group]: updatedStatus },
      );
      setSupported(false);
    },
  });
  const error = reconnect.error
    ? `Could not reconnect: ${errorMessage(reconnect.error)}`
    : "";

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
  const report = lastReport(status.reports);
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
        {status.phase === "waiting_for_guard"
          ? "Waiting for the safety guard to release the connection."
          : status.guard_released
            ? "The previous controller and any guard have exited. Motor torque cannot be confirmed until the arm is checked."
            : "The safety guard may be supervising the arm. Motor torque cannot be confirmed."}
      </p>
      {report && (
        <p className="m-0">Latest controller or guard report: {report}</p>
      )}
      {status.phase === "unavailable" && (
        <>
          <label className="my-2" htmlFor={`${titleId}-supported`}>
            <input
              id={`${titleId}-supported`}
              type="checkbox"
              checked={supported}
              onChange={(event) => setSupported(event.currentTarget.checked)}
            />
            I have supported the arms in {group}.
          </label>
          <Button
            variant="outline"
            className="w-fit"
            disabled={!supported || reconnect.isPending}
            onClick={() => reconnect.mutate()}
          >
            {reconnect.isPending ? "Requesting…" : `Reconnect ${group}`}
          </Button>
          <p className="m-0">
            If the arm still cannot reconnect, check its power and USB
            connection. After supporting it, power cycle it if needed.
          </p>
        </>
      )}
      {error && <p role="alert">{error}</p>}
    </Alert>
  );
}

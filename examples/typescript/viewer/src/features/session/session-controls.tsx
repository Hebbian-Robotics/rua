import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  type RobotSessionSchemaType,
  type RuaClient,
  robotSessionSchema,
} from "hebbian-rua";
import { Alert } from "@/components/ui/alert.js";
import { Button } from "@/components/ui/button.js";
import { serverJson } from "../../api.js";
import { errorMessage } from "../../errors.js";
import { ConfirmationDialog } from "../../shared/confirmation-dialog.js";
import { useConnectedToRobot } from "../../use-server-state.js";
import { serverConnection } from "../../viewer-connection.js";

const SESSION_REFRESH_MILLISECONDS = 3_000;

type SessionChange = "connect" | "disconnect" | "end_for_everyone";

const CHANGE_FAILURES: Record<SessionChange, string> = {
  connect: "Could not connect",
  disconnect: "Could not disconnect",
  end_for_everyone: "Could not end the session",
};

export function useRobotSession(record: boolean) {
  const queryClient = useQueryClient();
  const connectedToRobot = useConnectedToRobot();
  const session = useQuery({
    // WHY: This tab's connection changes the session, so read it again.
    queryKey: ["robot-session", connectedToRobot],
    queryFn: async () =>
      robotSessionSchema.nullable().parse(await serverJson("/api/session")),
    refetchInterval: SESSION_REFRESH_MILLISECONDS,
    retry: false,
  });
  const change = useMutation({
    mutationFn: (kind: SessionChange) => {
      switch (kind) {
        case "connect":
          return serverConnection.connectToRobot(record);
        case "disconnect":
          return serverConnection.disconnectFromRobot();
        case "end_for_everyone":
          return serverConnection.disconnectEveryone();
      }
    },
    onSettled: () =>
      queryClient.invalidateQueries({ queryKey: ["robot-session"] }),
  });
  return {
    connectedToRobot,
    session: session.data ?? null,
    change,
  };
}

function connectedClients(session: RobotSessionSchemaType | null): string[] {
  return (session?.clients ?? []).flatMap((client) =>
    client.disconnected_unix_nano == null ? [client.client] : [],
  );
}

export function SessionControls({
  robotSession: { connectedToRobot, session, change },
  serverConnected,
  robotBusy,
  recordingPolicy,
}: {
  robotSession: ReturnType<typeof useRobotSession>;
  serverConnected: boolean;
  robotBusy: boolean;
  recordingPolicy: RecordingPolicy;
}) {
  const isEnding = session?.phase.state === "ending";
  const clients =
    session?.phase.state === "active" ? connectedClients(session) : [];
  const changeDisabled = change.isPending || !serverConnected || robotBusy;
  return (
    <section className="grid gap-2" aria-label="Robot session">
      <div className="flex flex-wrap gap-2">
        {connectedToRobot ? (
          <Button
            variant="outline"
            disabled={changeDisabled}
            onClick={() => change.mutate("disconnect")}
          >
            Disconnect
          </Button>
        ) : (
          <Button
            id="connect-robot"
            disabled={changeDisabled || isEnding}
            onClick={() => change.mutate("connect")}
          >
            {change.isPending && change.variables === "connect"
              ? "Connecting…"
              : "Connect"}
          </Button>
        )}
        {clients.length > (connectedToRobot ? 1 : 0) && (
          <ConfirmationDialog
            trigger={
              <Button variant="outline" disabled={change.isPending}>
                End for everyone…
              </Button>
            }
            title="End the session for everyone?"
            description={`This disconnects ${clients.join(", ")}. A running job finishes first, and arms keep their power.`}
            actionLabel="End session"
            onConfirm={() => change.mutate("end_for_everyone")}
          />
        )}
      </div>
      <p className="m-0 text-xs text-muted-foreground" role="status">
        {isEnding
          ? "The session is ending. Wait for the running job to finish."
          : clients.length > 0
            ? `Connected: ${clients.join(", ")}`
            : "Connect to enable arms and move the robot."}
      </p>
      {recordingPolicy === "required" && <p>Recording required by server.</p>}
      {change.error && (
        <Alert role="alert" variant="destructive">
          {CHANGE_FAILURES[change.variables]}: {errorMessage(change.error)}
          {change.variables === "connect" && recordingPolicy === "optional" && (
            <>
              {" "}
              To connect without a recording, turn off recording in{" "}
              <a href="#settings/recording">Settings</a>.
            </>
          )}
        </Alert>
      )}
    </section>
  );
}

export type RecordingPolicy =
  | "required"
  | "optional"
  | "unavailable"
  | "unknown";

export function useRecordingPolicy(client: RuaClient): RecordingPolicy {
  const { data } = useQuery({
    queryKey: ["server-capabilities"],
    queryFn: () => client.getServerCapabilities(),
  });
  if (!data) return "unknown";
  if (data.recording_required) return "required";
  return data.recording ? "optional" : "unavailable";
}

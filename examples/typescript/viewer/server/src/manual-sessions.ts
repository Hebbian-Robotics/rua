import { randomUUID } from "node:crypto";
import { hostname } from "node:os";
import {
  type BearerToken,
  type CommandAnswer,
  createRuaClient,
  type Job,
  type JobRun,
  jobOutcome,
  type RobotCommand,
} from "hebbian-rua";
import { Hono } from "hono";
import { streamSSE } from "hono/streaming";
import {
  manualRequest,
  type ViewerEvent,
} from "../../shared/manual-session.js";

const VIEWER_CLIENT_NAME = `Viewer on ${hostname().split(".")[0]}`.slice(
  0,
  100,
);

interface ManualSession {
  connection: ReturnType<typeof createRuaClient>;
  lastHeartbeat: number;
}

function finishedJobAnswer(
  run: JobRun,
): CommandAnswer | { status: "stopped"; detail: string } {
  const outcome = jobOutcome(run);
  if (outcome.kind === "canceled" && outcome.records.length === 0) {
    return { status: "stopped", detail: "Job canceled" };
  }

  if (outcome.kind === "refused") {
    return {
      status: "refused",
      reason: outcome.reason,
      detail: outcome.detail,
    };
  }
  if (
    (outcome.kind === "stopped" || outcome.kind === "uncertain") &&
    outcome.records.length === 0
  ) {
    return { status: "stopped", detail: outcome.failure.detail };
  }
  return { status: "accepted", records: outcome.records };
}

function manualJobCommand(
  command: RobotCommand,
  gripperOpening: number | undefined,
):
  | { action: Job["steps"][number]["control_groups"][string]; purpose: string }
  | undefined {
  switch (command.kind) {
    case "move_to_joints":
    case "move_to_pose": {
      const goal =
        command.kind === "move_to_pose"
          ? {
              kind: "pose" as const,
              position: command.position,
              orientation: command.orientation,
            }
          : {
              kind: "joints" as const,
              joints: command.joints,
            };
      return {
        action: {
          kind: "move",
          goal,
          gripper_opening: gripperOpening ?? null,
          max_joint_speed: command.max_joint_speed,
          max_joint_acceleration: command.max_joint_acceleration,
          max_joint_jerk: command.max_joint_jerk,
        },
        purpose:
          command.kind === "move_to_pose"
            ? "Move the control group to the pose selected by the operator."
            : "Move the control group to the joint positions selected by the operator.",
      };
    }
    case "set_gripper":
      return {
        action: {
          kind: "gripper",
          gripper_opening: command.opening,
          max_joint_speed: command.max_joint_speed,
        },
        purpose: "Set the gripper to the opening selected by the operator.",
      };
    case "rehome":
      return {
        action: { kind: "rehome" },
        purpose: "Return the control group to its saved home pose.",
      };
    case "enable":
    case "disable":
    case "approve_recovery":
    case "clear_fault":
    case "stop":
      return undefined;
  }
}

export function manualSessions(serverUrl: string, bearerToken?: BearerToken) {
  const sessions = new Map<string, ManualSession>();
  const app = new Hono();
  app.get("/events", (context) =>
    streamSSE(context, async (stream) => {
      const id = randomUUID();
      const connection = createRuaClient(
        serverUrl,

        bearerToken === undefined ? {} : { bearerToken },
      );
      const session: ManualSession = {
        connection,
        lastHeartbeat: Date.now(),
      };
      sessions.set(id, session);
      const latestPendingEventByKind = new Map<
        ViewerEvent["kind"],
        ViewerEvent
      >();
      let wake = () => {};
      let closed = false;
      function publish(event: ViewerEvent) {
        latestPendingEventByKind.set(event.kind, event);
        wake();
      }
      function close() {
        if (closed) return;
        closed = true;
        sessions.delete(id);
        // WHY: The server keeps the robot session for a short time, so a reloaded
        // tab can connect again without splitting its recording.
        connection.close();
        wake();
      }
      stream.onAbort(close);
      connection.onState((state) => publish({ kind: "state", state }));
      connection.onRun((run) => publish({ kind: "run", run }));
      connection.onJobRun((sequence) =>
        publish({ kind: "sequence", sequence }),
      );
      connection.onConnectionChange((connected) =>
        publish({ kind: "connected", connected }),
      );
      connection.onRobotSession((robotSession) =>
        publish({
          kind: "robot_connection",
          connectedToRobot: robotSession !== null,
        }),
      );
      const timer = setInterval(() => {
        if (Date.now() - session.lastHeartbeat > 12000) {
          close();
          stream.abort();
        } else publish({ kind: "heartbeat" });
      }, 3000);
      try {
        publish({ kind: "session", id });
        connection.start();
        while (!closed) {
          if (!latestPendingEventByKind.size)
            await new Promise<void>((resolve) => {
              wake = resolve;
            });
          const batch = [...latestPendingEventByKind.values()];
          latestPendingEventByKind.clear();
          for (const event of batch)
            await stream.writeSSE({ data: JSON.stringify(event) });
        }
      } finally {
        clearInterval(timer);
        close();
      }
    }),
  );
  app.post("/request", async (context) => {
    const sessionId = context.req.header("x-viewer-session") ?? "";
    const parsed = manualRequest.safeParse(
      await context.req.json().catch(() => null),
    );
    const session = sessions.get(sessionId);
    if (!session) return context.json({ detail: "Viewer session ended" }, 409);
    if (!parsed.success)
      return context.json({ detail: "Invalid viewer request" }, 400);
    const request = parsed.data;
    const connection = session.connection;
    switch (request.kind) {
      case "heartbeat":
        session.lastHeartbeat = Date.now();
        return context.body(null, 204);
      case "interactive":
        return context.json(
          await connection.dispatchInteractive(request.input),
        );
      case "preview": {
        const id = randomUUID();
        const response = await connection.previewPoses(
          {
            control_group: request.control_group,
            poses: [
              {
                id,
                label: null,
                pose: {
                  ...request.pose,
                  orientation: request.pose.orientation ?? null,
                },
              },
            ],
          },
          context.req.raw.signal,
        );
        const result = response.results.find(
          (candidate) => candidate.id === id,
        );
        if (!result) throw new Error("Preview result is missing");
        return context.json(result.answer);
      }
      case "connect":
        await connection.connectToRobot({
          client: VIEWER_CLIENT_NAME,
          record: request.record,
        });
        return context.body(null, 204);
      case "disconnect":
        await connection.disconnectFromRobot();
        return context.body(null, 204);
      case "disconnect_everyone":
        await connection.disconnectEveryone();
        return context.body(null, 204);
      case "power": {
        const control_group = connection.controlGroup(request.control_group, {
          waitForOutcome: request.waitForOutcome,
          signal: context.req.raw.signal,
        });
        return context.json(
          request.action === "disableImmediately"
            ? await control_group.disable({ immediately: true })
            : await control_group[request.action](),
        );
      }
      case "cancel":
        await connection.cancelJobRun(request.operationId);
        return context.body(null, 204);
      case "send": {
        const signal = context.req.raw.signal;
        const controlGroupCommand = manualJobCommand(
          request.command,
          request.gripperOpening,
        );
        if (controlGroupCommand) {
          const execution = await connection.startJobExecution(
            {
              steps: [
                {
                  control_groups: {
                    [request.control_group]: controlGroupCommand.action,
                  },
                },
              ],
            },
            controlGroupCommand.purpose,
            undefined,
            {
              operationId: request.operationId,
              expectedRevisions:
                request.expectedRevision === undefined
                  ? {}
                  : { [request.control_group]: request.expectedRevision },
              signal,
              demonstrationLabel: request.demonstrationLabel,
              operator: { holder: "manual", label: "Viewer" },
            },
          );
          const answer = finishedJobAnswer(await execution.wait({ signal }));
          return answer.status === "stopped"
            ? context.json({ detail: answer.detail }, 409)
            : context.json(answer);
        }
        return context.json(
          { detail: "Use the control group power route for this action" },
          400,
        );
      }
    }
  });
  return app;
}

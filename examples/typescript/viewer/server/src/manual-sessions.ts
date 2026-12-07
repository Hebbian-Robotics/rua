import { randomUUID } from "node:crypto";
import {
  type BearerToken,
  type CommandAnswer,
  createRuaClient,
  type Job,
  type JobRun,
  type Lease,
  LeaseHeldElsewhereError,
  type RobotCommand,
} from "hebbian-rua";
import { Hono } from "hono";
import { streamSSE } from "hono/streaming";
import {
  manualRequest,
  type ViewerEvent,
} from "../../shared/manual-session.js";

interface ManualSession {
  connection: ReturnType<typeof createRuaClient>;
  grant: { id: string; lease: Lease } | null;
  lastHeartbeat: number;
}

function finishedJobAnswer(run: JobRun): CommandAnswer {
  if (run.phase.state === "stopped") {
    const failure = run.phase.failure;
    return {
      status: "refused",
      reason: "reason" in failure ? failure.reason : "arm_busy",
      detail: failure.detail,
    };
  }
  return { status: "accepted", records: run.steps.flat() };
}

function manualJobCommand(
  command: RobotCommand,
):
  | { action: Job["steps"][number]["arms"][string]; purpose: string }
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
              max_joint_speed: null,
            }
          : {
              kind: "joints" as const,
              joints: command.joints,
              max_joint_speed: null,
            };
      return {
        action: {
          goal,
          gripper_opening: null,
          max_joint_speed: command.max_joint_speed,
          max_joint_acceleration: command.max_joint_acceleration,
          max_joint_jerk: command.max_joint_jerk,
        },
        purpose:
          command.kind === "move_to_pose"
            ? "Move the arm to the pose selected by the operator."
            : "Move the arm to the joint positions selected by the operator.",
      };
    }
    case "set_gripper":
      return {
        action: {
          gripper_opening: command.opening,
          max_joint_speed: command.max_joint_speed,
        },
        purpose: "Set the gripper to the opening selected by the operator.",
      };
    case "stream_joints":
      return {
        action: { ...command, kind: "joint_stream" },
        purpose: "Follow the operator’s live joint targets.",
      };
    case "rehome":
      return {
        action: { kind: "rehome" },
        purpose: "Return the arm to its saved home pose.",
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
        "manual",
        bearerToken === undefined ? {} : { bearerToken },
      );
      const session: ManualSession = {
        connection,
        grant: null,
        lastHeartbeat: Date.now(),
      };
      sessions.set(id, session);
      // WHY: Coalesce snapshots when the tab reads more slowly than the server produces them.
      const pending = new Map<ViewerEvent["kind"], ViewerEvent>();
      let wake = () => {};
      let closed = false;
      function publish(event: ViewerEvent) {
        pending.set(event.kind, event);
        wake();
      }
      function close() {
        if (closed) return;
        closed = true;
        sessions.delete(id);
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
      connection.onLeaseLost(() => {
        if (session.grant)
          publish({ kind: "leaseLost", leaseId: session.grant.id });
        session.grant = null;
      });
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
          if (!pending.size)
            await new Promise<void>((resolve) => {
              wake = resolve;
            });
          const batch = [...pending.values()];
          pending.clear();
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
      case "preview":
        return context.json(
          await connection.preview(request.arm, request.pose),
        );
      case "power":
        return context.json(
          await connection
            .arm(request.arm, {
              waitForOutcome: request.waitForOutcome,
              signal: context.req.raw.signal,
            })
            [request.action](),
        );
      case "acquire": {
        try {
          const lease = await (request.take
            ? connection.takeLease(request.label)
            : connection.acquireLease(request.label));
          if (!sessions.has(sessionId) || !lease.isHeld()) {
            if (lease.isHeld()) await lease.return();
            return context.json(
              { detail: "Viewer session ended during acquisition" },
              409,
            );
          }
          const id = randomUUID();
          session.grant = { id, lease };
          return context.json({
            leaseId: id,
            leaseSeconds: lease.leaseSeconds,
          });
        } catch (error) {
          if (error instanceof LeaseHeldElsewhereError)
            return context.json(error.answer, 409);
          throw error;
        }
      }
    }
    const grant = session.grant;
    if (!grant || grant.id !== request.leaseId || !grant.lease.isHeld())
      return context.json({ detail: "Manual lease ended" }, 409);
    switch (request.kind) {
      case "return":
        await grant.lease.return();
        return context.body(null, 204);
      case "cancel":
        await grant.lease.cancelOperation(request.operationId);
        return context.body(null, 204);
      case "finishStream": {
        const signal = context.req.raw.signal;
        const answer = await grant.lease.finishStream(
          request.operationId,
          signal,
        );
        if (answer.status === "accepted") {
          await session.connection.waitForJobRun(request.operationId, {
            signal,
            timeoutMilliseconds: 2_000,
          });
        }
        return context.json(answer);
      }
      case "goal":
        return context.json(
          await grant.lease.updateStreamGoal(
            request.operationId,
            request.goal,
            context.req.raw.signal,
          ),
        );
      case "rehome": {
        const signal = context.req.raw.signal;
        const execution = await grant.lease.startJobExecution(
          {
            steps: [{ arms: { [request.arm]: { kind: "rehome" } } }],
            expected_revisions: {},
          },
          "Return the arm to its saved home pose.",
          undefined,
          {
            operationId: request.operationId,
            signal,
            demonstrationLabel: request.demonstrationLabel,
          },
        );
        return context.json(
          finishedJobAnswer(await execution.wait({ signal })),
        );
      }
      case "send": {
        const signal = context.req.raw.signal;
        const armCommand = manualJobCommand(request.command);
        if (armCommand) {
          const execution = await grant.lease.startJobExecution(
            {
              steps: [
                {
                  arms: {
                    [request.arm]: armCommand.action,
                  },
                },
              ],
              expected_revisions: {},
            },
            armCommand.purpose,
            undefined,
            {
              operationId: request.operationId,
              signal,
              awaitFirstAdmission: true,
              demonstrationLabel: request.demonstrationLabel,
            },
          );
          const operation = await session.connection.getOperation(execution.id);
          if (operation.state === "active")
            return context.json({
              status: "accepted",
              records: operation.records,
            });
          return context.json(
            finishedJobAnswer(await execution.wait({ signal })),
          );
        }
        return context.json(
          await grant.lease.sendCommand(
            request.arm,
            request.command,
            undefined,
            undefined,
            signal,
            request.operationId,
          ),
        );
      }
    }
  });
  return app;
}

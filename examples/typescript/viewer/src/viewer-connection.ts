import {
  type ControlGroupCommandOptions,
  commandAnswerSchema,
  createInteractiveJob,
  type InteractiveJobOptions,
  type JobRun,
  type LiveRun,
  newOperationId,
  type PreviewPose,
  previewAnswerSchema,
  type RobotCommand,
  type RobotState,
} from "hebbian-rua";
import { type ManualRequest, viewerEvent } from "../shared/manual-session.js";

import { viewerFeedback } from "./live-feedback.js";

function subscriptions<T>() {
  const listeners = new Set<(value: T) => void>();
  return {
    subscribe(listener: (value: T) => void) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    notify(value: T) {
      for (const listener of listeners) listener(value);
    },
  };
}
const states = subscriptions<RobotState>();
const connectivity = subscriptions<boolean>();
const robotConnectivity = subscriptions<boolean>();
const sequences = subscriptions<JobRun | null>();
const runs = subscriptions<LiveRun>();
let latestState: RobotState | null = null;
let latestSequence: JobRun | null = null;
let connected = false;
let connectedToRobot = false;
let sessionId: string | null = null;
let events: EventSource | null = null;
let reconnectTimer: ReturnType<typeof setTimeout> | undefined;

async function request(
  body: ManualRequest,
  signal?: AbortSignal,
): Promise<unknown> {
  const id = sessionId;
  if (!id) throw new Error("Viewer is disconnected");
  const response = await fetch("/api/manual/request", {
    method: "POST",
    headers: { "Content-Type": "application/json", "X-Viewer-Session": id },
    body: JSON.stringify(body),
    signal,
  });
  if (id !== sessionId) throw new Error("Viewer session ended");
  if (response.status === 204) return null;
  const data: unknown = await response.json();
  if (!response.ok) {
    throw new Error(
      typeof data === "object" && data && "detail" in data
        ? String(data.detail)
        : `Viewer request failed (${response.status})`,
    );
  }
  return data;
}
function updateRobotConnection(next: boolean) {
  connectedToRobot = next;
  robotConnectivity.notify(next);
}
function clearLiveState() {
  connected = false;
  latestState = null;
  viewerFeedback.reset();
  latestSequence = null;
  connectivity.notify(false);
  sequences.notify(null);
}
function disconnected() {
  sessionId = null;
  updateRobotConnection(false);
  clearLiveState();
}
function closeSession() {
  clearTimeout(reconnectTimer);
  reconnectTimer = undefined;
  events?.close();
  events = null;
  disconnected();
}

function start() {
  if (events || reconnectTimer !== undefined) return;
  const source = new EventSource("/api/manual/events");
  events = source;
  source.onerror = () => {
    if (events !== source) return;
    // WHY: EventSource retries transport interruptions itself, but a closed
    // source will never retry when the viewer backend becomes available.
    if (source.readyState === EventSource.CLOSED) {
      events = null;
      reconnectTimer = setTimeout(() => {
        reconnectTimer = undefined;
        start();
      }, 1000);
    }
    disconnected();
  };
  source.onmessage = (message) => {
    if (events !== source) return;
    const event = viewerEvent.parse(JSON.parse(message.data));
    switch (event.kind) {
      case "session":
        sessionId = event.id;
        break;
      case "heartbeat":
        void request({ kind: "heartbeat" }).catch(() => {});
        break;
      case "connected":
        if (!event.connected) {
          clearLiveState();
          break;
        }
        connected = true;
        connectivity.notify(true);
        break;
      case "robot_connection":
        updateRobotConnection(event.connectedToRobot);
        break;
      case "state":
        latestState = event.state;
        viewerFeedback.observe(event.state.control_groups);
        states.notify(event.state);
        break;
      case "run":
        runs.notify(event.run);
        break;
      case "sequence":
        latestSequence = event.sequence;
        sequences.notify(event.sequence);
        break;
    }
  };
}
interface ManualMotionOptions {
  gripperOpening?: number;
  expectedRevision?: number;
  signal?: AbortSignal;
  operationId?: string;
  demonstrationLabel?: string;
}

function motion(
  body: Extract<ManualRequest, { kind: "send" }>,
  signal?: AbortSignal,
) {
  signal?.throwIfAborted();
  // WHY: Admission can finish before motion does. Keep cancellation tied to its operation ID.
  signal?.addEventListener(
    "abort",
    () => {
      void request({
        kind: "cancel",
        operationId: body.operationId,
      }).catch(() => {});
    },
    { once: true },
  );
  return request(body, signal).then((answer) =>
    commandAnswerSchema.parse(answer),
  );
}
const motionRequests = {
  sendCommand: (
    controlGroup: string,
    command: RobotCommand,
    {
      signal,
      operationId = newOperationId(),
      demonstrationLabel,
      gripperOpening,
      expectedRevision,
    }: ManualMotionOptions = {},
  ) =>
    motion(
      {
        kind: "send",
        control_group: controlGroup,
        command,
        gripperOpening,
        expectedRevision,
        operationId,
        demonstrationLabel,
      },
      signal,
    ),
};
export const serverConnection = {
  start,
  ...motionRequests,
  getState: () => latestState,
  isConnected: () => connected,
  onState: states.subscribe,
  onConnectionChange: connectivity.subscribe,
  isConnectedToRobot: () => connectedToRobot,
  onRobotConnectionChange: robotConnectivity.subscribe,
  async connectToRobot(record: boolean): Promise<void> {
    await request({ kind: "connect", record });
  },
  async disconnectFromRobot(): Promise<void> {
    await request({ kind: "disconnect" });
  },
  async disconnectEveryone(): Promise<void> {
    await request({ kind: "disconnect_everyone" });
  },
  onRun: runs.subscribe,
  onJobRun(listener: (sequence: JobRun | null) => void) {
    listener(latestSequence);
    return sequences.subscribe(listener);
  },
  startInteractiveJob(options: InteractiveJobOptions) {
    const owner = sessionId;
    return createInteractiveJob(async (input) => {
      if (!owner || sessionId !== owner)
        throw new Error("Viewer session ended");
      const id = await request({ kind: "interactive", input });
      if (typeof id !== "string") throw new Error("Missing job ID");
      return id;
    }, options);
  },
  async preview(controlGroup: string, pose: PreviewPose) {
    const answer = await request({
      kind: "preview",
      control_group: controlGroup,
      pose,
    });
    return previewAnswerSchema.parse(answer);
  },
  controlGroup(controlGroup: string, options: ControlGroupCommandOptions = {}) {
    const power = async (
      action: Extract<ManualRequest, { kind: "power" }>["action"],
    ) =>
      commandAnswerSchema.parse(
        await request(
          {
            kind: "power",
            control_group: controlGroup,
            action,
            waitForOutcome: options.waitForOutcome,
          },
          options.signal,
        ),
      );
    return {
      enable: () => power("enable"),
      disable: () => power("disable"),
      disableImmediately: () => power("disableImmediately"),
      clearFault: () => power("clearFault"),
      approveRecovery: () => power("approveRecovery"),
      stop: () => power("stop"),
    };
  },
};
if (typeof window !== "undefined") {
  window.addEventListener("pagehide", closeSession);
  window.addEventListener("pageshow", (event) => {
    if (event.persisted) start();
  });
}

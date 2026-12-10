type ConnectionPhase =
  | { kind: "idle" }
  | { kind: "connecting" }
  | { kind: "streaming" }
  | { kind: "disconnected"; refusal: string | null }
  | { kind: "closed" };

export interface ServerLifecycle {
  readonly connection: ConnectionPhase;
}

export type ServerLifecycleEvent =
  | { kind: "start" }
  | { kind: "stream_ready" }
  | { kind: "stream_disconnected"; refusal: string }
  | { kind: "reader_stopped" }
  | { kind: "close" };
export const initialServerLifecycle: ServerLifecycle = {
  connection: { kind: "idle" },
};

export function transitionServerLifecycle(
  state: ServerLifecycle,
  event: ServerLifecycleEvent,
): ServerLifecycle {
  const { connection } = state;
  switch (event.kind) {
    case "start":
      return connection.kind === "idle" || connection.kind === "closed"
        ? { ...state, connection: { kind: "connecting" } }
        : state;
    case "stream_ready":
      return connection.kind === "connecting" ||
        connection.kind === "disconnected"
        ? { ...state, connection: { kind: "streaming" } }
        : state;
    case "stream_disconnected":
      if (connection.kind === "closed" || connection.kind === "idle")
        return state;
      return {
        connection: {
          kind: "disconnected",
          refusal: connection.kind === "streaming" ? null : event.refusal,
        },
      };
    case "reader_stopped":
    case "close":
      if (connection.kind === "closed") return state;
      return {
        connection: { kind: event.kind === "close" ? "closed" : "idle" },
      };
  }
}

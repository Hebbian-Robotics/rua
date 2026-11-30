type ConnectionPhase =
  | { kind: "idle" }
  | { kind: "connecting" }
  | { kind: "streaming" }
  | { kind: "disconnected"; refusal: string | null }
  | { kind: "closed" };

type LeasePhase =
  | { kind: "idle" }
  | { kind: "acquiring"; reservation: symbol }
  | { kind: "held"; token: string; seconds: number };

export interface StationLifecycle {
  readonly connection: ConnectionPhase;
  readonly generation: number;
  readonly lease: LeasePhase;
}

export type StationLifecycleEvent =
  | { kind: "start" }
  | { kind: "stream_ready" }
  | { kind: "stream_disconnected"; refusal: string }
  | { kind: "reader_stopped" }
  | { kind: "close" }
  | { kind: "reserve_lease" | "finish_acquisition"; reservation: symbol }
  | {
      kind: "install_lease";
      reservation: symbol;
      generation: number;
      token: string;
      seconds: number;
    }
  | { kind: "lose_lease" | "return_lease"; token: string };

export const initialStationLifecycle: StationLifecycle = {
  connection: { kind: "idle" },
  generation: 0,
  lease: { kind: "idle" },
};

export function canInstallLease(
  state: StationLifecycle,
  reservation: symbol,
  generation: number,
): boolean {
  return (
    state.connection.kind === "streaming" &&
    state.generation === generation &&
    state.lease.kind === "acquiring" &&
    state.lease.reservation === reservation
  );
}

export function transitionStationLifecycle(
  state: StationLifecycle,
  event: StationLifecycleEvent,
): StationLifecycle {
  const { connection, generation, lease } = state;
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
        generation: generation + Number(connection.kind === "streaming"),
        lease: lease.kind === "held" ? { kind: "idle" } : lease,
      };
    case "reader_stopped":
    case "close":
      if (connection.kind === "closed") return state;
      return {
        connection: { kind: event.kind === "close" ? "closed" : "idle" },
        generation: generation + Number(connection.kind === "streaming"),
        // WHY: A submitted request may still receive a grant that needs to be released.
        lease: lease.kind === "held" ? { kind: "idle" } : lease,
      };
    case "reserve_lease":
      return lease.kind === "idle"
        ? {
            ...state,
            lease: { kind: "acquiring", reservation: event.reservation },
          }
        : state;
    case "finish_acquisition":
      return lease.kind === "acquiring" &&
        lease.reservation === event.reservation
        ? { ...state, lease: { kind: "idle" } }
        : state;
    case "install_lease":
      return canInstallLease(state, event.reservation, event.generation)
        ? {
            ...state,
            lease: { kind: "held", token: event.token, seconds: event.seconds },
          }
        : state;
    case "lose_lease":
    case "return_lease":
      return lease.kind === "held" && lease.token === event.token
        ? { ...state, lease: { kind: "idle" } }
        : state;
  }
}

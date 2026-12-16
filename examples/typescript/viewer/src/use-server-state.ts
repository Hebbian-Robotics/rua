import { useEffect, useSyncExternalStore } from "react";
import { serverConnection } from "./viewer-connection.js";

export function useServerState() {
  const serverState = useSyncExternalStore(
    serverConnection.onState,
    serverConnection.getState,
  );
  const connected = useSyncExternalStore(
    serverConnection.onConnectionChange,
    serverConnection.isConnected,
  );

  useEffect(() => {
    serverConnection.start();
  }, []);

  return { serverState, connected };
}

export function useConnectedToRobot(): boolean {
  return useSyncExternalStore(
    serverConnection.onRobotConnectionChange,
    serverConnection.isConnectedToRobot,
  );
}

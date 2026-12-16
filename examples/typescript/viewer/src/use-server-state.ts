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

/** Whether this tab is connected to the robot, and so can enable and move it. */
export function useConnectedToRobot(): boolean {
  return useSyncExternalStore(
    serverConnection.onRobotConnectionChange,
    serverConnection.isConnectedToRobot,
  );
}

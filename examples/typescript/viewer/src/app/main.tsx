import {
  QueryClient,
  QueryClientProvider,
  useQuery,
} from "@tanstack/react-query";
import { createRuaClient } from "hebbian-rua";
import { createRoot } from "react-dom/client";
import { agentApi } from "../agent-api.js";
import { useCameraRoom } from "../features/cameras/live-cameras.js";
import { recordingNavigationLinks } from "../features/recordings/recording-navigation.js";
import { RecordingStatus } from "../features/recordings/recording-status.js";
import { useRecordingPolicy } from "../features/session/session-controls.js";
import { useViewerPreferences } from "../features/settings/use-viewer-preferences.js";
import { WorkspaceApp } from "./workspace.js";

const viewerClient = createRuaClient(new URL("/api", location.href).href);

function Viewer() {
  const backendUrl = globalThis.location.origin;
  const health = useQuery({
    queryKey: ["viewer-health", backendUrl],
    queryFn: () => agentApi.health(backendUrl),
  });
  if (!health.data) {
    return health.isError ? (
      <p role="alert">
        Could not connect to the viewer backend. Check that it is running, then
        reload.
      </p>
    ) : (
      <p role="status">Connecting to the viewer backend…</p>
    );
  }
  return <FullViewer />;
}

function FullViewer() {
  const viewerPreferences = useViewerPreferences();
  const { preferences } = viewerPreferences;
  const cameras = useCameraRoom();
  const recordingPolicy = useRecordingPolicy(viewerClient);

  return (
    <WorkspaceApp
      viewerPreferences={viewerPreferences}
      cameras={cameras}
      navigationLinks={recordingNavigationLinks}
      statusIndicator={
        <RecordingStatus
          client={viewerClient}
          roomMetadata={cameras.roomMetadata}
        />
      }
      recordingPolicy={recordingPolicy}
      record={
        recordingPolicy === "required" ||
        (recordingPolicy !== "unavailable" && preferences.recordWithControl)
      }
    />
  );
}

const root = document.getElementById("root");
if (!root) throw new Error("Viewer root is missing");
const queryClient = new QueryClient();
createRoot(root).render(
  <QueryClientProvider client={queryClient}>
    <Viewer />
  </QueryClientProvider>,
);

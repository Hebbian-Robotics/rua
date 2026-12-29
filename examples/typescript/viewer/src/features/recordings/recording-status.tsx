import { useQuery } from "@tanstack/react-query";
import type { RecordingStatusSchemaType, RuaClient } from "hebbian-rua";
import { CircleIcon } from "lucide-react";
import { Alert } from "@/components/ui/alert.js";
import { Badge } from "@/components/ui/badge.js";
import { errorMessage } from "../../errors.js";

function recordingProblem(
  status: RecordingStatusSchemaType | undefined,
): string {
  if (status?.state === "failed") return `Recording failed: ${status.detail}`;
  if (status?.state !== "finished") return "";
  switch (status.warning) {
    case "controller_interrupted":
      return "Recording saved with a gap in control group telemetry.";
    case "low_disk_space":
      return "Recording stopped early because the disk is nearly full. The rest of this session is not recorded.";
    default:
      return "";
  }
}

export function RecordingStatus({
  client,
  roomMetadata,
}: {
  client: RuaClient;
  roomMetadata: string | undefined;
}) {
  const { data: status, error } = useQuery({
    queryKey: ["recording-status"],
    queryFn: () => client.recordingStatus(),
    refetchInterval: 3000,
    refetchIntervalInBackground: true,
    retry: false,
  });
  const message =
    status?.state === "starting"
      ? "Starting recording…"
      : status?.state === "stopping"
        ? "Saving recording…"
        : status?.state === "recording" || roomIsRecording(roomMetadata)
          ? "Recording"
          : "";
  const problem = error
    ? `Recording status unavailable: ${errorMessage(error)}`
    : recordingProblem(status);
  return (
    <div className="empty:hidden" role="status">
      {message && (
        <Badge variant="outline" title={message}>
          <CircleIcon
            aria-hidden="true"
            className="fill-destructive text-destructive"
          />
          <span className="viewer-nav-label">{message}</span>
        </Badge>
      )}
      {problem && (
        <Alert role="presentation" variant="destructive">
          {problem}
        </Alert>
      )}
    </div>
  );
}

function roomIsRecording(roomMetadata: string | undefined): boolean {
  try {
    const metadata: unknown = JSON.parse(roomMetadata ?? "");
    return (
      typeof metadata === "object" &&
      metadata !== null &&
      "recording" in metadata &&
      metadata.recording === true
    );
  } catch {
    return false;
  }
}

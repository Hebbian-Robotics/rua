import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  type RecordingStatusSchemaType,
  recordingStatusSchema,
} from "hebbian-rua";
import { CircleIcon } from "lucide-react";
import { useRef } from "react";
import { z } from "zod";
import { Alert } from "@/components/ui/alert.js";
import { Badge } from "@/components/ui/badge.js";
import { Button } from "@/components/ui/button.js";
import { serverJson } from "../../api.js";
import { errorMessage } from "../../errors.js";
import type { Run } from "../../run-logic.js";

type RecordingAction = { kind: "start" } | { kind: "stop"; name: string };

const recordingStatusKey = ["recording-status"] as const;

export function useControlRecording() {
  const queryClient = useQueryClient();
  const enabled =
    useQuery({
      queryKey: ["recording-enabled"],
      queryFn: async () =>
        z.boolean().parse(await serverJson("/api/recording/enabled")),
      retry: false,
    }).data ?? false;
  const status = useQuery({
    queryKey: recordingStatusKey,
    queryFn: async (): Promise<RecordingStatusSchemaType> =>
      recordingStatusSchema.parse(await serverJson("/api/recording/status")),
    refetchInterval: 3000,
    refetchIntervalInBackground: true,
    retry: false,
  });
  const name =
    status.data?.state === "recording" || status.data?.state === "stopping"
      ? status.data.name
      : null;
  const pendingChange = useRef<Promise<void> | null>(null);
  const change = useMutation({
    mutationFn: async (action: RecordingAction) => {
      if (action.kind === "stop") {
        await serverJson(
          `/api/recording/stop?name=${encodeURIComponent(action.name)}`,
          { method: "POST" },
        );
      } else {
        const recordingName = z
          .string()
          .parse(await serverJson("/api/recording/start", { method: "POST" }));
        await queryClient.cancelQueries({ queryKey: recordingStatusKey });
        queryClient.setQueryData(recordingStatusKey, {
          state: "recording",
          name: recordingName,
        });
      }
    },
    onSettled: () =>
      queryClient.invalidateQueries({ queryKey: recordingStatusKey }),
  });

  function changeRecording(action: RecordingAction): Promise<void> {
    if (pendingChange.current) return pendingChange.current;
    if (action.kind === "start" && name) return Promise.resolve();
    const request = change
      .mutateAsync(action)
      .catch(() => {
        // WHY: The mutation exposes the failure in the recording controls.
      })
      .finally(() => {
        pendingChange.current = null;
      });
    pendingChange.current = request;
    return request;
  }

  const changeError = change.error ? errorMessage(change.error) : "";
  const error = change.error
    ? `Could not ${change.variables?.kind ?? "change"} recording: ${changeError} ${
        changeError.includes(
          "Stored data unavailable for this controller assignment",
        )
          ? "Ask your workspace administrator to check recording access for this arm."
          : "Check the recording status before retrying. If it keeps failing, ask your administrator to check recording storage."
      }`
    : status.error
      ? `Recording status unavailable: ${errorMessage(status.error)}`
      : status.data?.state === "failed"
        ? `Recording failed: ${status.data.detail}`
        : "";

  return {
    enabled,
    name,
    stopping: status.data?.state === "stopping",
    pending: change.isPending,
    error,
    controllerInterrupted:
      status.data?.state === "finished" &&
      status.data.warning === "controller_interrupted",
    changeRecording,
  };
}

export function RecordingControls({
  recording,
  run,
}: {
  recording: ReturnType<typeof useControlRecording>;
  run: Run | null;
}) {
  const runFailure = run?.output.find((line) =>
    /recording .* failed:/i.test(line),
  );
  const error = (recording.enabled && recording.error) || runFailure;
  if (!recording.enabled && !error && !recording.controllerInterrupted)
    return null;

  return (
    <section
      className="grid gap-2 border-t border-border p-4"
      aria-labelledby="recording-heading"
    >
      <h3 id="recording-heading">Session recording</h3>
      <div className="empty:hidden" role="status">
        {error ? (
          <Alert role="presentation" variant="destructive">
            {error}
          </Alert>
        ) : (
          recording.controllerInterrupted && (
            <Alert role="presentation">
              Recording saved with a gap in arm telemetry.
            </Alert>
          )
        )}
      </div>
      {recording.enabled && (
        <Button
          className="w-fit"
          variant="outline"
          disabled={recording.pending || recording.stopping}
          onClick={() =>
            void recording.changeRecording(
              recording.name
                ? { kind: "stop", name: recording.name }
                : { kind: "start" },
            )
          }
        >
          {recording.name ? "Stop recording" : "Record now"}
        </Button>
      )}
    </section>
  );
}

export function RecordingStatus({
  recording,
  roomMetadata,
}: {
  recording: ReturnType<typeof useControlRecording>;
  roomMetadata: string | undefined;
}) {
  const message = recording.stopping
    ? "Stopping recording…"
    : recording.name || roomIsRecording(roomMetadata)
      ? "Recording"
      : "";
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

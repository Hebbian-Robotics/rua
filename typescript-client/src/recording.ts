import { z } from "zod";
import { createServerEffectApi } from "./generated/http-routes.js";
import {
  type BearerToken,
  createServerTransport,
  serverParsedJsonEffect,
  serverRouteUrl,
  serverVoidEffect,
} from "./server-request.js";

export function createRecordingClient(
  serverUrl: string,
  options: { bearerToken?: BearerToken } = {},
) {
  const { run: runServerEffect } = createServerTransport(
    serverUrl,
    options.bearerToken,
  );
  const api = createServerEffectApi(serverUrl);
  const startForRun = (operation: "start" | "ensure", runId: string) =>
    runServerEffect(
      serverParsedJsonEffect(
        () =>
          serverRouteUrl(
            serverUrl,
            `/recording/${operation}?run_id=${encodeURIComponent(runId)}`,
          ),
        "POST",
        (payload) => z.string().parse(payload),
      ),
    );
  return {
    start: (runId?: string) =>
      runId === undefined
        ? runServerEffect(api.startRecording())
        : startForRun("start", runId),
    status: () => runServerEffect(api.recordingStatus()),
    stop: (name?: string) =>
      runServerEffect(
        name === undefined
          ? api.stopRecording()
          : serverVoidEffect(
              () =>
                serverRouteUrl(
                  serverUrl,
                  `/recording/stop?name=${encodeURIComponent(name)}`,
                ),
              "POST",
            ),
      ),
    ensure: (runId?: string) =>
      runId === undefined
        ? runServerEffect(api.ensureRecording())
        : startForRun("ensure", runId),
  };
}

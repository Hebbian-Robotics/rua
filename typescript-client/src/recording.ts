import { createServerEffectApi } from "./generated/http-routes.js";
import {
  type BearerToken,
  createServerTransport,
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
  return {
    start: () => runServerEffect(api.startRecording()),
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
    ensure: () => runServerEffect(api.ensureRecording()),
  };
}

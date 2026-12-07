import { createServerEffectApi } from "./generated/http-routes.js";
import { type BearerToken, createServerTransport } from "./server-request.js";

export function createRecordingClient(
  serverUrl: string,
  options: { bearerToken?: BearerToken } = {},
) {
  const { run: runServerEffect } = createServerTransport(
    serverUrl,
    options.bearerToken,
  );
  const api = createServerEffectApi(serverUrl, serverUrl);
  return {
    start: () => runServerEffect(api.startRecording()),
    status: () => runServerEffect(api.recordingStatus()),
    stop: () => runServerEffect(api.stopRecording()),
    ensure: () => runServerEffect(api.ensureRecording()),
  };
}

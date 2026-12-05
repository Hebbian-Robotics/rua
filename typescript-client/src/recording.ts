import { createServerEffectApi } from "./generated/http-routes.js";
import { runServerEffect } from "./server-request.js";

export function createRecordingClient(serverUrl: string) {
  const api = createServerEffectApi(serverUrl, serverUrl);
  return {
    start: () => runServerEffect(api.startRecording()),
    status: () => runServerEffect(api.recordingStatus()),
    stop: () => runServerEffect(api.stopRecording()),
    ensure: () => runServerEffect(api.ensureRecording()),
  };
}

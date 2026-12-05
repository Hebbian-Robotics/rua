import { createStationEffectApi } from "./generated/http-routes.js";
import { runStationEffect } from "./station-request.js";

export function createRecordingClient(serverUrl: string) {
  const api = createStationEffectApi(serverUrl, serverUrl);
  return {
    start: () => runStationEffect(api.startRecording()),
    status: () => runStationEffect(api.recordingStatus()),
    stop: () => runStationEffect(api.stopRecording()),
    ensure: () => runStationEffect(api.ensureRecording()),
  };
}

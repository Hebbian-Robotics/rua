import { createStationEffectApi } from "./generated/http-routes.js";
import { runStationEffect } from "./station-request.js";

export function createRecordingClient(stationUrl: string) {
  const api = createStationEffectApi(stationUrl, stationUrl);
  return {
    start: () => runStationEffect(api.startRecording()),
    status: () => runStationEffect(api.recordingStatus()),
    stop: () => runStationEffect(api.stopRecording()),
    ensure: () => runStationEffect(api.ensureRecording()),
  };
}

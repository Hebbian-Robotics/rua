import { Effect } from "effect";
import type { z } from "zod";
import { apiSchemas } from "./generated/api-schemas.js";
import { createStationEffectApi } from "./generated/http-routes.js";
import { CameraUnavailableError, StationHttpError } from "./station-errors.js";
import {
  runStationEffect,
  stationParsedJsonEffect,
  stationRouteUrl,
} from "./station-request.js";

export const DEFAULT_STATION_URL = "http://127.0.0.1:8792";
/** Default direct media address for clients opting out of forwarding. */
export const DEFAULT_MEDIA_URL = "http://127.0.0.1:8781";

const CAPTURED_AT_HEADER = "X-Captured-At-Unix-Ns";

export type PhoneInvite = z.infer<typeof apiSchemas.shape.PhoneInvite>;
export type TraceFile = z.infer<typeof apiSchemas.shape.TraceFile>;

/** One JPEG frame and when it was captured. */
export interface CameraJpeg {
  jpeg: Uint8Array;
  /** Receipt time for simulator cameras; null when the service sent none. */
  capturedAtUnixNanoseconds: bigint | null;
}

function snapshotProblem(
  camera: z.infer<typeof apiSchemas.shape.CameraStatus>,
): string | null {
  switch (camera.state) {
    case "resolving":
      return "Looking up the camera";
    case "starting":
      return "Waiting for the first local frame";
    case "disconnected":
      return "USB camera disconnected (no matching device)";
    case "ambiguous":
      return "USB camera is ambiguous (multiple matching devices). Use rua camera-devices and pass --camera NAME=DEVICE";
    case "stalled":
      return "Local camera capture stalled. Retrying";
    case "failed":
      return camera.detail;
    case "capturing":
      switch (camera.publication.state) {
        case "connecting":
          return "Local frames available. Connecting to LiveKit";
        case "reconnecting":
          return camera.publication.detail === null
            ? "Local frames available. LiveKit reconnecting"
            : `Local frames available. LiveKit reconnecting: ${camera.publication.detail}`;
        case "disabled":
        case "publishing":
          return null;
      }
  }
}

export function createStationHttpClient(
  options: { stationUrl?: string; mediaUrl?: string } = {},
) {
  const stationUrl = options.stationUrl ?? DEFAULT_STATION_URL;
  const api = createStationEffectApi(
    stationUrl,
    options.mediaUrl ?? stationUrl,
  );
  function cameraProblem(name: string) {
    return stationParsedJsonEffect(
      () => stationRouteUrl(stationUrl, "/media/status"),
      "GET",
      apiSchemas.shape.MediaStatusReport.parse,
    ).pipe(
      Effect.map((status) => {
        const camera = status.cameras[name];
        return camera ? snapshotProblem(camera) : null;
      }),
      Effect.orElseSucceed(() => null),
    );
  }

  function cameraJpeg(name: string) {
    return Effect.gen(function* () {
      const response = yield* api.getCamera(name).pipe(
        Effect.catch((error) => {
          if (!(error instanceof StationHttpError && error.status === 404))
            return Effect.fail(error);
          return Effect.gen(function* () {
            const listed = yield* api
              .listCameras()
              .pipe(Effect.orElseSucceed(() => []));
            const problem = yield* cameraProblem(name);
            return yield* Effect.fail(
              new CameraUnavailableError(name, listed, problem),
            );
          });
        }),
      );
      const capturedAt =
        response.headers[CAPTURED_AT_HEADER.toLowerCase()] ?? null;
      return {
        jpeg: response.bytes,
        capturedAtUnixNanoseconds:
          capturedAt !== null && /^[0-9]+$/.test(capturedAt)
            ? BigInt(capturedAt)
            : null,
      };
    });
  }
  return {
    /** Names of the cameras streaming now. */
    cameraNames(): Promise<string[]> {
      return runStationEffect(
        api
          .listCameras()
          .pipe(
            Effect.map((cameras) =>
              cameras
                .filter(({ available }) => available)
                .map(({ name }) => name),
            ),
          ),
      );
    },
    /** The newest JPEG frame from a camera. */
    cameraJpeg: (name: string): Promise<CameraJpeg> =>
      runStationEffect(cameraJpeg(name)),
    /** An invite to stream a phone as camera `phone_<label>`. */
    phoneInvite: (label: string): Promise<PhoneInvite> =>
      runStationEffect(api.phoneInvite({ label })),
    /** The station's trace files, newest first. */
    listTraces: (): Promise<TraceFile[]> => runStationEffect(api.listTraces()),
    /** A trace file's bytes exactly as served: gzip-compressed. */
    downloadTrace(traceId: string): Promise<Uint8Array> {
      return runStationEffect(
        api.getTraceFile(traceId).pipe(Effect.map(({ bytes }) => bytes)),
      );
    },
  };
}

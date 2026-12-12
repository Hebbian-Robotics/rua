import { Effect } from "effect";
import type { z } from "zod";
import {
  type cameraStatusSchema,
  mediaStatusReportSchema,
  type phoneInviteSchema,
  type traceFileSchema,
} from "./generated/api-schemas.js";
import { createServerEffectApi } from "./generated/http-routes.js";
import { CameraUnavailableError, RuaHttpError } from "./server-errors.js";
import {
  createServerTransport,
  serverParsedJsonEffect,
  serverRouteUrl,
} from "./server-request.js";

export const DEFAULT_RUA_URL = "http://127.0.0.1:8792";
/** Default direct media address for clients opting out of forwarding. */

const CAPTURED_AT_HEADER = "X-Captured-At-Unix-Ns";

export type PhoneInvite = z.infer<typeof phoneInviteSchema>;
export type TraceFile = z.infer<typeof traceFileSchema>;

/** One JPEG frame and when it was captured. */
export interface CameraJpeg {
  jpeg: Uint8Array;
  /** Receipt time for simulator cameras; null when the service sent none. */
  capturedAtUnixNanoseconds: bigint | null;
}

function snapshotProblem(
  camera: z.infer<typeof cameraStatusSchema>,
): string | null {
  switch (camera.state) {
    case "resolving":
      return "Looking up the camera";
    case "starting":
      return "Waiting for the first local frame";
    case "disconnected":
      return "USB camera disconnected (no matching device)";
    case "ambiguous":
      return "USB camera is ambiguous (multiple matching devices). Run hebbian-rua-server camera devices and pass --camera NAME=DEVICE at startup";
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

export function createRuaHttpClient(
  options: { serverUrl?: string; bearerToken?: string } = {},
) {
  const serverUrl = options.serverUrl ?? DEFAULT_RUA_URL;
  const { run: runServerEffect } = createServerTransport(
    serverUrl,
    options.bearerToken,
  );
  const api = createServerEffectApi(serverUrl);
  function cameraProblem(name: string) {
    return serverParsedJsonEffect(
      () => serverRouteUrl(serverUrl, "/media/status"),
      "GET",
      mediaStatusReportSchema.parse,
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
          if (!(error instanceof RuaHttpError && error.status === 404))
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
    /** Optional features configured on this server or controller. */
    getServerCapabilities: () => runServerEffect(api.getServerCapabilities()),
    /** The running server's package version and source commit. */
    getServerVersion: () => runServerEffect(api.getServerVersion()),
    /** Names of the cameras streaming now. */
    cameraNames(): Promise<string[]> {
      return runServerEffect(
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
      runServerEffect(cameraJpeg(name)),
    /** An invite to stream a phone as camera `phone_<label>`. */
    phoneInvite: (label: string): Promise<PhoneInvite> =>
      runServerEffect(api.phoneInvite({ label })),
    /** The server's trace files, newest first. */
    listTraces: (): Promise<TraceFile[]> => runServerEffect(api.listTraces()),
    /** A trace file's bytes exactly as served: gzip-compressed. */
    downloadTrace(traceId: string): Promise<Uint8Array> {
      return runServerEffect(
        api.getTraceFile(traceId).pipe(Effect.map(({ bytes }) => bytes)),
      );
    },
  };
}

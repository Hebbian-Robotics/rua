import {
  cameraListingSchema,
  RuaHttpError,
  roomAccessSchema,
} from "hebbian-rua";
import {
  ConnectionState,
  type RemoteTrack,
  Room,
  RoomEvent,
  Track,
} from "livekit-client";
import { TriangleAlertIcon } from "lucide-react";
import { memo, useEffect, useRef, useState } from "react";
import { createActor } from "xstate";
import { z } from "zod";
import { Badge } from "@/components/ui/badge.js";
import { Button } from "@/components/ui/button.js";
import { serverJson } from "../../api.js";
import { errorMessage } from "../../errors.js";
import { createCameraConnectionMachine } from "./camera-connection-machine.js";

const sharedCameraNamesSchema = z.array(z.string());

type CameraFeed = { name: string } & (
  | { kind: "room"; track: RemoteTrack }
  | { kind: "local" }
);
export type CameraRoomState = {
  status: string;
  localCamerasOnly: boolean;
  feeds: CameraFeed[];
  roomMetadata: string | undefined;
};

type CameraConnection =
  | "local"
  | "connecting"
  | "connected"
  | "reconnecting"
  | { error: string };

function connectionMessage(
  connection: CameraConnection,
  hasFeeds: boolean,
): string {
  switch (connection) {
    case "local":
      return hasFeeds
        ? "Showing local cameras. Remote cameras are disabled."
        : "Local cameras only. Waiting for a connected camera.";
    case "connecting":
      return "Connecting to LiveKit…";
    case "connected":
      return hasFeeds
        ? "LiveKit connected."
        : "LiveKit connected. Waiting for cameras.";
    case "reconnecting":
      return "Reconnecting to LiveKit…";
    default:
      return `Couldn’t connect to LiveKit. Retrying. ${connection.error}`;
  }
}

export function useCameraRoom(): CameraRoomState {
  const [state, setState] = useState<
    Omit<CameraRoomState, "status" | "localCamerasOnly"> & {
      connection: CameraConnection;
      sharedConnections: ReadonlyMap<string, CameraConnection>;
    }
  >({
    connection: "connecting",
    sharedConnections: new Map(),
    feeds: [],
    roomMetadata: undefined,
  });

  useEffect(() => {
    let active = true;
    const feeds = new Map<string, { room: Room; track: RemoteTrack }>();
    const sharedRooms = new Map<string, () => void>();
    type CameraAccess = { server_url: string; token: string };

    function updateFeeds(): void {
      if (!active) return;
      const orderedFeeds = [...feeds.entries()]
        .sort(
          ([first], [second]) =>
            Number(first.startsWith("phone_")) -
              Number(second.startsWith("phone_")) ||
            first.localeCompare(second),
        )
        .map(([name, { track }]) => ({ name, kind: "room" as const, track }));
      setState((previous) => ({ ...previous, feeds: orderedFeeds }));
    }

    async function loadAccess() {
      return roomAccessSchema.parse(
        await serverJson("/api/media/access-token"),
      );
    }

    function watchRoom(
      accessForConnection: () => Promise<CameraAccess>,
      sharedName?: string,
    ): () => void {
      const primary = sharedName === undefined;
      let room: Room | undefined;
      let closed = false;

      function removeRoom(connecting: Room): void {
        connecting.removeAllListeners();
        for (const [name, feed] of feeds)
          if (feed.room === connecting) feeds.delete(name);
        updateFeeds();
      }

      function updateConnection(connection: CameraConnection): void {
        if (primary) {
          setState((previous) => ({ ...previous, connection }));
        } else {
          setState((previous) => {
            const sharedConnections = new Map(previous.sharedConnections);
            sharedConnections.set(sharedName, connection);
            return { ...previous, sharedConnections };
          });
        }
      }

      async function connect(): Promise<void> {
        updateConnection("connecting");
        const connecting = new Room({ adaptiveStream: true });
        room = connecting;
        connecting
          .on(RoomEvent.ConnectionStateChanged, (connectionState) => {
            if (!active || closed) return;
            if (connectionState === ConnectionState.Connected)
              updateConnection("connected");
            else if (
              connectionState === ConnectionState.Reconnecting ||
              connectionState === ConnectionState.SignalReconnecting
            )
              updateConnection("reconnecting");
          })
          .on(RoomEvent.TrackSubscribed, (track, _publication, participant) => {
            if (!active || closed || track.kind !== Track.Kind.Video) return;
            const name = participant.identity;
            if (primary ? sharedRooms.has(name) : name !== sharedName) return;
            feeds.set(name, { room: connecting, track });
            updateFeeds();
          })
          .on(
            RoomEvent.TrackUnsubscribed,
            (track, _publication, participant) => {
              const name = participant.identity;
              const feed = feeds.get(name);
              if (feed?.room !== connecting || feed.track !== track) return;
              feeds.delete(name);
              updateFeeds();
            },
          )
          .on(RoomEvent.RoomMetadataChanged, () => {
            if (active && !closed && primary)
              setState((previous) => ({
                ...previous,
                roomMetadata: connecting.metadata,
              }));
          });
        try {
          const access = await accessForConnection();
          if (!active || closed) return;
          await connecting.connect(access.server_url, access.token);
          if (!active || closed) {
            await connecting.disconnect();
            return;
          }
          actor.send({ type: "CONNECTED" });
          if (primary)
            setState((previous) => ({
              ...previous,
              roomMetadata: connecting.metadata,
            }));
          connecting.on(RoomEvent.Disconnected, () => {
            if (!active || closed) return;
            removeRoom(connecting);
            updateConnection("reconnecting");
            if (primary)
              setState((previous) => ({
                ...previous,
                roomMetadata: undefined,
              }));
            actor.send({ type: "DISCONNECTED" });
          });
        } catch (error: unknown) {
          removeRoom(connecting);
          await connecting.disconnect();
          if (!active || closed) return;
          if (
            primary &&
            error instanceof RuaHttpError &&
            error.status === 409
          ) {
            for (const dispose of sharedRooms.values()) dispose();
            sharedRooms.clear();
            setState({
              feeds: [],
              connection: "local",
              sharedConnections: new Map(),
              roomMetadata: undefined,
            });
            actor.stop();
            return;
          }
          updateConnection({ error: errorMessage(error, "Unknown error.") });
          if (primary)
            setState((previous) => ({ ...previous, roomMetadata: undefined }));
          actor.send({ type: "FAILED" });
        }
      }

      const actor = createActor(createCameraConnectionMachine(connect));
      actor.start();
      return () => {
        closed = true;
        actor.stop();
        if (active && !primary)
          setState((previous) => {
            const sharedConnections = new Map(previous.sharedConnections);
            sharedConnections.delete(sharedName);
            return { ...previous, sharedConnections };
          });
        if (room) {
          removeRoom(room);
          void room.disconnect();
        }
      };
    }

    function removeUnassignedRooms(names: Iterable<string>) {
      const authorized = new Set(names);
      for (const [name, dispose] of sharedRooms) {
        if (authorized.has(name)) continue;
        dispose();
        sharedRooms.delete(name);
      }
    }

    function syncSharedRooms(
      sources: NonNullable<
        Awaited<ReturnType<typeof loadAccess>>["shared_cameras"]
      >,
    ) {
      removeUnassignedRooms(sources.map(({ name }) => name));
      for (const source of sources) {
        if (sharedRooms.has(source.name)) continue;
        let initialGrant: CameraAccess | undefined = source;
        const dispose = watchRoom(async () => {
          if (initialGrant) {
            const grant = initialGrant;
            initialGrant = undefined;
            return grant;
          }
          const refreshed = (await loadAccess()).shared_cameras?.find(
            (camera) => camera.name === source.name,
          );
          if (!refreshed) throw new Error("Camera access is unavailable");
          return refreshed;
        }, source.name);
        sharedRooms.set(source.name, dispose);
      }
    }
    let remote = false;
    let refreshing = false;
    const disposePrimary = watchRoom(async () => {
      const access = await loadAccess();
      if (active) {
        remote = true;
        syncSharedRooms(access.shared_cameras ?? []);
      }
      return access;
    });
    const updates = new AbortController();
    async function refreshSharedRooms() {
      if (!active || !remote || refreshing) return;
      refreshing = true;
      try {
        const names = sharedCameraNamesSchema.parse(
          await serverJson("/api/media/shared-cameras", {
            signal: updates.signal,
          }),
        );
        if (!active) return;
        removeUnassignedRooms(names);
        if (names.some((name) => !sharedRooms.has(name))) {
          const access = await loadAccess();
          if (active) syncSharedRooms(access.shared_cameras ?? []);
        }
      } catch {
        // WHY: The room connection and server-side revocation handle temporary outages.
      } finally {
        refreshing = false;
      }
    }
    const timer = window.setInterval(() => void refreshSharedRooms(), 2_000);
    return () => {
      window.clearInterval(timer);
      updates.abort();
      active = false;
      disposePrimary();
      for (const dispose of sharedRooms.values()) dispose();
    };
  }, []);
  const { connection, sharedConnections, ...roomState } = state;
  const localCamerasOnly = connection === "local";
  const localCameras = useQuery({
    queryKey: ["local-cameras"],
    queryFn: async ({ signal }) =>
      cameraListingSchema
        .array()
        .parse(await serverJson("/api/media/local-cameras", { signal })),
    enabled: localCamerasOnly,
    refetchInterval: 2000,
  });
  const feeds: CameraFeed[] = localCamerasOnly
    ? (localCameras.data ?? [])
        .filter(({ available }) => available)
        .map(({ name }) => ({ name, kind: "local" }))
    : roomState.feeds;
  return {
    ...roomState,
    feeds,
    localCamerasOnly,
    status:
      localCamerasOnly && localCameras.isError
        ? "Local camera service unavailable."
        : [
            connectionMessage(connection, feeds.length > 0),
            ...Array.from(sharedConnections, ([name, status]) => {
              const hasVideo = feeds.some((feed) => feed.name === name);
              return status === "connected" && hasVideo
                ? null
                : `${cameraTitle(name)}: ${connectionMessage(status, hasVideo)}`;
            }).filter((message) => message !== null),
          ].join(" "),
  };
}

function cameraTitle(name: string): string {
  return name.startsWith("phone_")
    ? `Phone · ${name.slice(6).replaceAll("_", " ")}`
    : name.replaceAll("_", " ");
}

const LOCAL_FRAME_INTERVAL_MILLISECONDS = 125;
const LOCAL_FRAME_RETRY_MILLISECONDS = 1000;

function waitOrAbort(milliseconds: number, signal: AbortSignal): Promise<void> {
  return new Promise((resolve) => {
    const stopWaiting = () => {
      clearTimeout(timer);
      resolve();
    };
    const timer = setTimeout(() => {
      signal.removeEventListener("abort", stopWaiting);
      resolve();
    }, milliseconds);
    signal.addEventListener("abort", stopWaiting, { once: true });
  });
}

// WHY: Short snapshot requests leave browser connections free for controls, and a failed
// fetch simply retries, so a preview recovers on its own after the camera comes back.
function useLatestLocalCameraFrame(
  cameraName: string | undefined,
): string | undefined {
  const [frameUrl, setFrameUrl] = useState<string>();
  useEffect(() => {
    if (cameraName === undefined) return;
    const stopped = new AbortController();
    let shownFrameUrl: string | undefined;
    void (async () => {
      while (!stopped.signal.aborted) {
        let delay = LOCAL_FRAME_INTERVAL_MILLISECONDS;
        try {
          const response = await fetch(
            `/api/cameras/${encodeURIComponent(cameraName)}`,
            { cache: "no-store", signal: stopped.signal },
          );
          if (!response.ok) throw new Error(`HTTP ${response.status}`);
          const nextFrameUrl = URL.createObjectURL(await response.blob());
          if (shownFrameUrl) URL.revokeObjectURL(shownFrameUrl);
          shownFrameUrl = nextFrameUrl;
          setFrameUrl(nextFrameUrl);
        } catch {
          delay = LOCAL_FRAME_RETRY_MILLISECONDS;
        }
        await waitOrAbort(delay, stopped.signal);
      }
    })();
    return () => {
      stopped.abort();
      if (shownFrameUrl) URL.revokeObjectURL(shownFrameUrl);
      setFrameUrl(undefined);
    };
  }, [cameraName]);
  return frameUrl;
}

export const CameraView = memo(function CameraView({
  feed,
  showLabel,
}: {
  feed: CameraFeed;
  showLabel: boolean;
}) {
  const video = useRef<HTMLVideoElement>(null);
  const container = useRef<HTMLElement>(null);
  const track = feed.kind === "room" ? feed.track : undefined;
  const localFrameUrl = useLatestLocalCameraFrame(
    feed.kind === "local" ? feed.name : undefined,
  );
  useEffect(() => {
    const element = video.current;
    if (!element || !track) return;
    track.attach(element);
    return () => {
      track.detach(element);
    };
  }, [track]);
  const label = `${cameraTitle(feed.name)} camera feed`;
  return (
    <article className="camera-view" ref={container}>
      {showLabel && (
        <header>
          <h3>{cameraTitle(feed.name)}</h3>
        </header>
      )}
      <div className="camera-picture">
        {feed.kind === "room" ? (
          <video ref={video} autoPlay muted playsInline aria-label={label} />
        ) : (
          <>
            {localFrameUrl && (
              <img src={localFrameUrl} alt={label} width={640} height={360} />
            )}
            <Badge
              variant="destructive"
              className="camera-fallback-label"
              title="Local fallback preview. Prefer LiveKit whenever it is available."
            >
              <TriangleAlertIcon aria-hidden="true" />
              Fallback · LiveKit unavailable
            </Badge>
          </>
        )}
        <Button
          variant="outline"
          onClick={() => {
            if (document.fullscreenElement) void document.exitFullscreen();
            else void container.current?.requestFullscreen();
          }}
        >
          Fullscreen
        </Button>
      </div>
    </article>
  );
});

import { useQuery } from "@tanstack/react-query";

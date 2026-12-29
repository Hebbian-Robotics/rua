import type { SyncedClip } from "@hebbian/mcap-tools/playback-clock";
import type { VideoWindow } from "@hebbian/mcap-tools/video-window";
import { useQuery } from "@tanstack/react-query";
import { useEffect, useRef, useState } from "react";
import { Button } from "@/components/ui/button.js";
import type {
  LoadedRecording,
  RecordingClip,
  RecordingVideos,
} from "../../recording-timeline.js";

const WINDOW_SECONDS = 5;
const WINDOW_NANOSECONDS = BigInt(WINDOW_SECONDS) * 1_000_000_000n;

type PlaybackWindow = {
  start: bigint;
  end: bigint;
  videos: "pending" | "error" | RecordingVideos;
};

function useVideoWindow(
  recording: LoadedRecording,
  path: string,
  start: bigint,
  enabled: boolean,
): PlaybackWindow {
  const end = start + WINDOW_NANOSECONDS;
  const query = useQuery({
    queryKey: ["video", path, enabled ? start.toString() : null],
    queryFn: ({ signal }) => recording.videoWindow(start, end, signal),
    enabled,
    // WHY: The mounted windows own the bytes. Keeping past queries would retain
    // a second copy of every MP4 after the browser releases the object URL.
    gcTime: 0,
    staleTime: Infinity,
    retry: false,
    structuralSharing: false,
  });
  return { start, end, videos: query.isSuccess ? query.data : query.status };
}

export function usePlaybackWindows(
  recording: LoadedRecording,
  path: string,
  time: number,
  playing: boolean,
) {
  const first = recording.timeline.clips[0];
  const index = Math.floor((time - (first?.startTime ?? 0)) / WINDOW_SECONDS);
  const start =
    (first?.startNanoseconds ?? 0n) + BigInt(index) * WINDOW_NANOSECONDS;
  const active = useVideoWindow(
    recording,
    path,
    start,
    Boolean(first) && index >= 0,
  );
  const prefetch =
    Boolean(first) &&
    playing &&
    index >= -1 &&
    (index < 0 || active.videos !== "pending");
  const next = useVideoWindow(recording, path, active.end, prefetch);
  return prefetch ? [active, next] : [active];
}

type RegisterClip = (segment: string, clip: SyncedClip | null) => void;

export function PlaybackVideo({
  clips,
  windows,
  register,
}: {
  clips: readonly RecordingClip[];
  windows: readonly PlaybackWindow[];
  register: RegisterClip;
}) {
  const [focused, setFocused] = useState(false);
  return (
    <figure className={`playback-video ${focused ? "is-focused" : ""}`}>
      <figcaption>{clips[0]?.cameraName.replaceAll("_", " ")}</figcaption>
      <div className="playback-picture">
        {windows.flatMap((window) =>
          clips.map((clip) => {
            const start = Math.max(clip.startTime, Number(window.start) / 1e9);
            const end = Math.min(
              clip.startTime + clip.durationSeconds,
              Number(window.end) / 1e9,
            );
            if (start >= end) return null;
            const id = `${window.start}/${clip.segment}`;
            const video =
              typeof window.videos === "string"
                ? window.videos
                : window.videos.get(clip.segment);
            return (
              <PlaybackSegment
                key={id}
                id={id}
                camera={clip.cameraName}
                start={start}
                duration={end - start}
                source={!video || video instanceof Error ? "error" : video}
                register={register}
              />
            );
          }),
        )}
        <p className="playback-gap">Not recording at this time</p>
        <Button variant="outline" onClick={() => setFocused((value) => !value)}>
          {focused ? "Restore size" : "Enlarge"}
        </Button>
      </div>
    </figure>
  );
}

function PlaybackSegment({
  id,
  camera,
  start,
  duration,
  source,
  register,
}: {
  id: string;
  camera: string;
  start: number;
  duration: number;
  source: VideoWindow | "pending" | "error";
  register: RegisterClip;
}) {
  const elementRef = useRef<HTMLVideoElement>(null);
  const [idle, setIdle] = useState(true);
  const [mediaState, setMediaState] = useState<"pending" | "ready" | "error">(
    "pending",
  );
  const state = typeof source === "string" ? source : mediaState;
  useEffect(() => {
    const element = elementRef.current;
    if (!element) return;
    const video = typeof source === "string" ? undefined : source;
    const url = video
      ? URL.createObjectURL(new Blob([video.bytes], { type: "video/mp4" }))
      : null;
    if (url) element.src = url;
    register(id, {
      video: element,
      startTime: start,
      durationSeconds: duration,
      prerollSeconds: video
        ? Math.max(0, start - Number(video.startNanoseconds) / 1e9)
        : 0,
      get failed() {
        return source === "error" || element.error !== null;
      },
      setIdle,
    });
    return () => {
      register(id, null);
      if (url) {
        element.removeAttribute("src");
        element.load();
        URL.revokeObjectURL(url);
      }
    };
  }, [id, start, duration, source, register]);
  return (
    <div className="playback-segment" hidden={idle}>
      <video
        ref={elementRef}
        onLoadStart={() => setMediaState("pending")}
        onLoadedData={() => setMediaState("ready")}
        onError={() => setMediaState("error")}
        muted
        playsInline
        preload="auto"
        aria-label={`${camera} recording`}
      />
      {state === "pending" && <p>Loading clip…</p>}
      {state === "error" && <p aria-hidden="true">Could not load this clip</p>}
      <span className="sr-only" role="status">
        {state === "error" ? "Could not load this clip" : ""}
      </span>
    </div>
  );
}

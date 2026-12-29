import type { SyncedClip } from "@hebbian/mcap-tools/playback-clock";
import type { VideoWindow } from "@hebbian/mcap-tools/video-window";
import { useQuery } from "@tanstack/react-query";
import { useCallback, useEffect, useRef, useState } from "react";
import { Button } from "@/components/ui/button.js";
import type {
  LoadedRecording,
  RecordingClip,
} from "../../recording-timeline.js";

const WINDOW_SECONDS = 5;
const WINDOW_NANOSECONDS = BigInt(WINDOW_SECONDS) * 1_000_000_000n;

function useVideoWindow(
  recording: LoadedRecording,
  path: string,
  start: bigint,
  enabled: boolean,
) {
  const end = start + WINDOW_NANOSECONDS;
  const query = useQuery({
    queryKey: ["video", path, start.toString()],
    queryFn: ({ signal }) => recording.videoWindow(start, end, signal),
    enabled,
    // WHY: The mounted windows own the bytes. Keeping past queries would retain
    // a second copy of every MP4 after the browser releases the object URL.
    gcTime: 0,
    staleTime: Infinity,
    retry: false,
    structuralSharing: false,
  });
  return { start, end, video: query.data, failed: query.isError };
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
    (index < 0 || active.video !== undefined || active.failed);
  const next = useVideoWindow(
    recording,
    path,
    active.end,
    prefetch && index >= -1,
  );
  return prefetch ? [active, next] : [active];
}

type RegisterClip = (segment: string, clip: SyncedClip | null) => void;

export function PlaybackVideo({
  clips,
  windows,
  register,
}: {
  clips: readonly RecordingClip[];
  windows: ReturnType<typeof usePlaybackWindows>;
  register: RegisterClip;
}) {
  const [activeSegments, setActiveSegments] = useState<ReadonlySet<string>>(
    () => new Set(),
  );
  const [focused, setFocused] = useState(false);
  const onActive = useCallback((segment: string, active: boolean) => {
    setActiveSegments((previous) => {
      if (previous.has(segment) === active) return previous;
      const next = new Set(previous);
      if (active) next.add(segment);
      else next.delete(segment);
      return next;
    });
  }, []);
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
            const video = window.video?.get(clip.segment);
            return (
              <PlaybackSegment
                key={id}
                id={id}
                camera={clip.cameraName}
                start={start}
                duration={end - start}
                video={video instanceof Error ? undefined : video}
                failed={
                  window.failed ||
                  Boolean(window.video && (!video || video instanceof Error))
                }
                register={register}
                onActive={onActive}
              />
            );
          }),
        )}
        {activeSegments.size === 0 && <p>Not recording at this time</p>}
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
  video,
  failed,
  register,
  onActive,
}: {
  id: string;
  camera: string;
  start: number;
  duration: number;
  video?: VideoWindow;
  failed: boolean;
  register: RegisterClip;
  onActive: (segment: string, active: boolean) => void;
}) {
  const elementRef = useRef<HTMLVideoElement>(null);
  const [idle, setIdle] = useState(true);
  const [state, setState] = useState<"loading" | "ready" | "failed">("loading");
  useEffect(() => {
    const element = elementRef.current;
    if (!element) return;
    let wasIdle = true;
    let loadFailed = failed;
    const loaded = () => setState("ready");
    const fail = () => {
      loadFailed = true;
      setState("failed");
    };
    element.addEventListener("loadeddata", loaded);
    element.addEventListener("error", fail);
    const url = video
      ? URL.createObjectURL(new Blob([video.bytes], { type: "video/mp4" }))
      : null;
    if (url) element.src = url;
    if (failed) fail();
    register(id, {
      video: element,
      startTime: start,
      durationSeconds: duration,
      prerollSeconds: video
        ? Math.max(0, start - Number(video.startNanoseconds) / 1e9)
        : 0,
      get failed() {
        return loadFailed;
      },
      setIdle(next) {
        if (next === wasIdle) return;
        wasIdle = next;
        setIdle(next);
        onActive(id, !next);
      },
    });
    return () => {
      register(id, null);
      onActive(id, false);
      element.removeEventListener("loadeddata", loaded);
      element.removeEventListener("error", fail);
      if (url) {
        element.removeAttribute("src");
        element.load();
        URL.revokeObjectURL(url);
      }
    };
  }, [id, start, duration, video, failed, register, onActive]);
  return (
    <div className="playback-segment" hidden={idle}>
      <video
        ref={elementRef}
        muted
        playsInline
        preload="auto"
        aria-label={`${camera} recording`}
      />
      {state === "loading" && <p>Loading clip…</p>}
      {state === "failed" && <p aria-hidden="true">Could not load this clip</p>}
      <span className="sr-only" role="status">
        {state === "failed" ? "Could not load this clip" : ""}
      </span>
    </div>
  );
}

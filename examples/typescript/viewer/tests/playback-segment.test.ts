// @vitest-environment jsdom

import type { SyncedClip } from "@hebbian/mcap-tools/playback-clock";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { expect, test, vi } from "vitest";
import { PlaybackVideo } from "../src/features/recordings/playback-video.js";
import type { RecordingClip } from "../src/recording-timeline.js";

test("a failed segment explains the clip load failure", async () => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  const container = document.createElement("div");
  const root = createRoot(container);
  const clips: RecordingClip[] = [
    {
      cameraName: "wrist",
      segment: "segment-1",
      startTime: 1,
      durationSeconds: 1,
      startNanoseconds: 1_000_000_000n,
      endNanoseconds: 2_000_000_000n,
      width: 16,
      height: 8,
    },
  ];
  function register(_segment: string, synced: SyncedClip | null) {
    synced?.setIdle(false);
  }
  const visibleMessages = () =>
    [...container.querySelectorAll("p")]
      .filter((message) => !message.closest("[hidden]"))
      .map((message) => message.textContent);
  let rejectClip!: (error: Error) => void;
  const clipLoad = new Promise<Uint8Array>((_resolve, reject) => {
    rejectClip = reject;
  });
  try {
    await act(async () => {
      root.render(
        createElement(PlaybackVideo, {
          clips,
          loadVideo: () => clipLoad,
          register,
        }),
      );
    });
    expect(visibleMessages()).toEqual(["Loading clip…"]);

    await act(async () => {
      rejectClip(new Error("Could not decode clip"));
      await clipLoad.catch(() => undefined);
    });
    expect(visibleMessages()).toEqual(["Could not load this clip"]);
  } finally {
    await act(async () => root.unmount());
    vi.unstubAllGlobals();
  }
});

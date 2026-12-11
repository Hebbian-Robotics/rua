// CONSTRAINT: Vitest reads the environment directive to provide browser globals.
// @vitest-environment jsdom

import { httpRangeReadable } from "@hebbian/mcap-tools/http-range-readable";
import { McapWriter, TempBuffer } from "@mcap/core";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { expect, test, vi } from "vitest";
import { loadRecording, recordingBounds } from "../src/recording-timeline.js";

vi.mock("@hebbian/mcap-tools/http-range-readable");

const gap =
  "The motor controller was unavailable during the recording; arm telemetry has a gap";

test.each([
  { caseName: "legacy", outcome: null, reason: null },
  { caseName: "complete", outcome: { status: "complete" }, reason: null },
  {
    caseName: "incomplete",
    outcome: { status: "incomplete", reason: gap },
    reason: gap,
  },
])(
  "plays $caseName recordings and announces incomplete outcomes",
  async ({ outcome, reason }) => {
    const recording = new TempBuffer();
    const writer = new McapWriter({ writable: recording });
    const encoder = new TextEncoder();
    const messages: [string, unknown][] = [
      ["/recording/metadata", {}],
      ["/server/command_records", {}],
    ];
    if (outcome) messages.push(["/recording/status", outcome]);
    await writer.start();
    for (const [index, [topic, value]] of messages.entries()) {
      const timestamp = BigInt(index + 1) * 1_000_000_000n;
      const channelId = await writer.registerChannel({
        topic,
        schemaId: 0,
        messageEncoding: "json",
        metadata: new Map(),
      });
      await writer.addMessage({
        channelId,
        sequence: 0,
        logTime: timestamp,
        publishTime: timestamp,
        data: encoder.encode(JSON.stringify(value)),
      });
    }
    await writer.end();

    const { timeline } = await loadRecording(recording);
    expect(timeline.truncated).toBe(false);
    expect(recordingBounds(timeline)).toEqual({ start: 1, end: 2 });

    const previousUrl = location.href;
    history.replaceState(null, "", "/recording.html?name=sample");
    vi.useFakeTimers();
    vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
    vi.stubGlobal(
      "EventSource",
      class {
        close() {}
      },
    );
    vi.stubGlobal("matchMedia", () => ({
      matches: false,
      addEventListener() {},
      removeEventListener() {},
    }));
    vi.stubGlobal("fetch", async () =>
      Response.json({
        recordings: [
          {
            name: "sample",
            mcapPath: "sample/recording.mcap",
            sizeBytes: Number(await recording.size()),
          },
        ],
      }),
    );
    vi.mocked(httpRangeReadable).mockReturnValue(recording);
    const queryClient = new QueryClient();
    const container = document.createElement("div");
    document.body.append(container);
    const root = createRoot(container);
    try {
      const { RecordingsApp } = await import(
        "../src/features/recordings/recordings-app.js"
      );
      await act(async () => {
        root.render(
          createElement(
            QueryClientProvider,
            { client: queryClient },
            createElement(RecordingsApp),
          ),
        );
      });
      const statusSelector = '[role="status"][aria-atomic="true"]';
      const statusBeforeLoad = container.querySelector(statusSelector);
      const textBeforeLoad = statusBeforeLoad?.textContent;
      for (let tick = 0; tick < 5; tick++) {
        await act(async () => vi.advanceTimersByTimeAsync(10));
      }
      expect(container.textContent).toContain("Recording time");
      if (reason) {
        const statusAfterLoad = container.querySelector(statusSelector);
        expect(statusAfterLoad?.textContent).toContain(reason);
        expect(statusAfterLoad).toBe(statusBeforeLoad);
        expect(textBeforeLoad).toBe("");
      } else {
        expect(container.textContent).not.toContain("Incomplete recording");
      }
    } finally {
      await act(async () => root.unmount());
      queryClient.clear();
      container.remove();
      history.replaceState(null, "", previousUrl);
      vi.clearAllTimers();
      vi.useRealTimers();
      vi.unstubAllGlobals();
    }
  },
);

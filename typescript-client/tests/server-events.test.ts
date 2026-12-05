import { Effect, Stream } from "effect";
import { expect, test } from "vitest";
import { readServerEvents, type ServerEvent } from "../src/server-events.js";

test("preserves the server cursor when mapping events for application handlers", async () => {
  const bytes = new TextEncoder().encode(
    ': keepalive\r\nid: server:7\r\nevent: server\r\ndata: {"label":\r\ndata: "café"}\r\n\r\nevent: resync_required\ndata: fell behind\n\n',
  );
  const body = new ReadableStream<Uint8Array>({
    start(controller) {
      controller.enqueue(bytes);
      controller.close();
    },
  });
  const events: ServerEvent[] = [];
  await Effect.runPromise(
    readServerEvents(
      Stream.fromReadableStream({
        evaluate: () => body,
        onError: (error) => error,
      }),
      (event) =>
        Effect.sync(() => {
          events.push(event);
        }),
    ),
  );
  expect(events).toEqual([
    { kind: "server", id: "server:7", data: '{"label":\n"café"}' },
    { kind: "resync_required", id: "server:7", data: "fell behind" },
  ]);
});
